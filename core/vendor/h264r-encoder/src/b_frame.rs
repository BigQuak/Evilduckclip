//! B-slice header serialization and CABAC B-slice macroblock encoding.

use h264r_common::bits::BitWriter;
use h264r_common::deblock::BlockDeblockInfo;
use h264r_common::frame::FrameBuf;
use h264r_common::inter::{avg_pred, mc_chroma, mc_luma};
use h264r_common::nal::{NalHeader, NalUnit, NalUnitType};
use h264r_common::params::{Pps, Sps};
use h264r_common::tables::scan::{BLOCK_4X4_XY, FLAT_SCALING_4X4, chroma_qp};
use h264r_common::transform::dct4::{add_residual_4x4, inverse_4x4};
use h264r_common::transform::quant::dequant_4x4;

use crate::cabac_mb::{
    CabacSliceKind, IntraCandidates, encode_and_recon_chroma_cabac, encode_best_intra_mb_cabac,
    encode_cbp_cabac, encode_luma_4x4_blocks_cabac, encode_mvd_comp_cabac, encode_use_8x8_cabac,
};
use crate::cabac_write::CabacEncoder;
use crate::config::Preset;
use crate::cost::{lambda_motion, satd_16x16};
use crate::encoder::{EncState, compute_deterministic_mvs};
use crate::mb::{copy_mb_planes, deblock_recon, quant_chroma_mb, quant_inter_luma_mb};
use crate::me::mv_cost;

/// Write an ITU-T H.264 B-slice header with `direct_spatial_mv_pred_flag = 1`.
pub(crate) fn write_b_slice_header(
    w: &mut BitWriter,
    sps: &Sps,
    pps: &Pps,
    frame_num: u32,
    poc_lsb: u32,
    qp: u8,
) {
    w.write_ue(0); // first_mb_in_slice
    w.write_ue(1); // slice_type = B
    w.write_ue(u32::from(pps.id));
    w.write_bits(frame_num, sps.log2_max_frame_num_minus4 + 4);
    w.write_bits(poc_lsb, sps.log2_max_pic_order_cnt_lsb_minus4 + 4);
    w.write_bit(true); // direct_spatial_mv_pred_flag = 1 (spatial)
    w.write_bit(false); // num_ref_idx_active_override_flag = 0 (L0=1, L1=1)
    w.write_bit(false); // ref_pic_list_modification_flag_l0 = 0
    w.write_bit(false); // ref_pic_list_modification_flag_l1 = 0
    if pps.entropy_coding_mode_flag {
        w.write_ue(0); // cabac_init_idc = 0
    }
    w.write_se(i32::from(qp) - 26 - i32::from(pps.pic_init_qp_minus26));
    w.write_ue(0); // disable_deblocking_filter_idc = 0
    w.write_se(0);
    w.write_se(0);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BPredMode {
    L0,
    L1,
    Bi,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DirectBlock {
    use_l0: bool,
    mv0: [i16; 2],
    use_l1: bool,
    mv1: [i16; 2],
}

/// Encode a non-reference CABAC B-slice between `ref_l0` and `ref_l1`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_b_slice_cabac(
    src: &FrameBuf,
    ref_l0: &FrameBuf,
    poc_l0: i32,
    ref_l1: &FrameBuf,
    poc_l1: i32,
    anchor_mv_l0: &[[i16; 2]],
    anchor_ref_poc_l0: &[Option<i32>],
    recon: &mut FrameBuf,
    sps: &Sps,
    pps: &Pps,
    frame_num: u32,
    poc_lsb: u32,
    qp: u8,
    threads: usize,
    preset: Preset,
) -> Vec<u8> {
    let mb_w = sps.width_in_mbs as usize;
    let mb_h = sps.height_in_mbs as usize;
    let total_mbs = mb_w * mb_h;
    let mut state = EncState::new(mb_w, mb_h);

    let pre_mvs_l0 = compute_deterministic_mvs(src, ref_l0, mb_w, mb_h, qp, threads, preset);
    let pre_mvs_l1 = compute_deterministic_mvs(src, ref_l1, mb_w, mb_h, qp, threads, preset);

    let mut w = BitWriter::with_capacity(total_mbs * 24);
    write_b_slice_header(&mut w, sps, pps, frame_num, poc_lsb, qp);
    w.align_to_byte_ones();

    let mut cabac = CabacEncoder::new(1, 0, qp);
    let qp_c = chroma_qp(qp, 0);
    let lambda = lambda_motion(qp);
    let src_stride = src.y_stride();

    for mb_y in 0..mb_h {
        for mb_x in 0..mb_w {
            let mb_idx = mb_y * mb_w + mb_x;
            let src_off = mb_y * 16 * src_stride + mb_x * 16;

            // 1. Evaluate spatial direct `B_Skip` matching Decoder Clause 8.4.1.2.2 bit-for-bit.
            let dir_blks = derive_spatial_direct(
                &state,
                mb_x,
                mb_y,
                sps.direct_8x8_inference_flag,
                anchor_mv_l0,
                anchor_ref_poc_l0,
            );
            let (dir_y, dir_u, dir_v) = mc_direct_mb(ref_l0, ref_l1, mb_x, mb_y, &dir_blks);
            let (_, dir_cbp_luma) = quant_inter_luma_mb(src, &dir_y, mb_x, mb_y, qp);
            let dir_chroma = quant_chroma_mb(src, &dir_u, &dir_v, mb_x, mb_y, qp_c, false);
            let dir_satd = satd_16x16(&src.y[src_off..], src_stride, &dir_y, 16);
            let skip_eligible = dir_cbp_luma == 0 && dir_chroma.4 == 0;

            // 2. Evaluate L0, L1, and Bi 16x16 candidates.
            let mv0 = pre_mvs_l0[mb_idx];
            let mv1 = pre_mvs_l1[mb_idx];
            let mvp0 = state.mvp_16x16(mb_x, mb_y);
            let mvp1 = state.mvp_16x16_l1(mb_x, mb_y);

            let (mut py0, mut pu0, mut pv0) = ([0u8; 256], [0u8; 64], [0u8; 64]);
            mc_blk_ref(
                ref_l0, mv0, mb_x, mb_y, 0, 0, 16, 16, &mut py0, &mut pu0, &mut pv0,
            );

            let (mut py1, mut pu1, mut pv1) = ([0u8; 256], [0u8; 64], [0u8; 64]);
            mc_blk_ref(
                ref_l1, mv1, mb_x, mb_y, 0, 0, 16, 16, &mut py1, &mut pu1, &mut pv1,
            );

            let (mut py_bi, mut pu_bi, mut pv_bi) = ([0u8; 256], [0u8; 64], [0u8; 64]);
            avg_pred(&py0, 16, &py1, 16, 16, 16, &mut py_bi, 16);
            avg_pred(&pu0, 8, &pu1, 8, 8, 8, &mut pu_bi, 8);
            avg_pred(&pv0, 8, &pv1, 8, 8, 8, &mut pv_bi, 8);

            let cost_l0 = satd_16x16(&src.y[src_off..], src_stride, &py0, 16)
                .saturating_add(mv_cost(mv0, mvp0, lambda))
                .saturating_add(lambda.saturating_mul(3));
            let cost_l1 = satd_16x16(&src.y[src_off..], src_stride, &py1, 16)
                .saturating_add(mv_cost(mv1, mvp1, lambda))
                .saturating_add(lambda.saturating_mul(3));
            let cost_bi = satd_16x16(&src.y[src_off..], src_stride, &py_bi, 16)
                .saturating_add(mv_cost(mv0, mvp0, lambda))
                .saturating_add(mv_cost(mv1, mvp1, lambda))
                .saturating_add(lambda.saturating_mul(6));

            let (best_mode, best_cost, best_y, best_u, best_v) =
                if cost_bi < cost_l0 && cost_bi < cost_l1 {
                    (BPredMode::Bi, cost_bi, py_bi, pu_bi, pv_bi)
                } else if cost_l1 < cost_l0 {
                    (BPredMode::L1, cost_l1, py1, pu1, pv1)
                } else {
                    (BPredMode::L0, cost_l0, py0, pu0, pv0)
                };

            let intra = IntraCandidates::prepare(
                src,
                recon,
                &state,
                pps,
                mb_x,
                mb_y,
                qp,
                qp_c,
                CabacSliceKind::B,
                preset,
            );
            let best_intra_cost = intra.best_cost();

            if skip_eligible && dir_satd <= best_cost.min(best_intra_cost) {
                encode_mb_skip_flag_b(&mut cabac, &state, mb_x, mb_y, true);
                recon_b_skip_mb(
                    recon, &mut state, mb_x, mb_y, poc_l0, poc_l1, &dir_blks, &dir_y, &dir_u,
                    &dir_v,
                );
            } else {
                encode_mb_skip_flag_b(&mut cabac, &state, mb_x, mb_y, false);
                if best_intra_cost < best_cost {
                    encode_best_intra_mb_cabac(
                        &mut cabac,
                        recon,
                        &mut state,
                        mb_x,
                        mb_y,
                        qp,
                        qp_c,
                        pps,
                        CabacSliceKind::B,
                        &intra,
                    );
                } else {
                    encode_b_16x16_mb_cabac(
                        &mut cabac, recon, &mut state, mb_x, mb_y, qp, qp_c, pps, best_mode, mv0,
                        mvp0, poc_l0, mv1, mvp1, poc_l1, &best_y, &best_u, &best_v, src,
                    );
                }
            }
            cabac.encode_terminate(u8::from(mb_idx + 1 == total_mbs));
        }
    }

    w.write_bytes(&cabac.into_bytes());
    deblock_recon(recon, &state, pps, qp);

    NalUnit {
        header: NalHeader {
            nal_ref_idc: 0,
            nal_unit_type: NalUnitType::SliceNonIdr,
        },
        rbsp: w.into_bytes(),
    }
    .to_raw_bytes()
}

#[inline]
fn min_non_neg(vals: [i8; 3]) -> i8 {
    let mut best = -1i8;
    for v in vals {
        if v >= 0 && (best < 0 || v < best) {
            best = v;
        }
    }
    best
}

fn derive_spatial_direct(
    state: &EncState,
    mb_x: usize,
    mb_y: usize,
    direct_8x8_inference: bool,
    anchor_mv_l0: &[[i16; 2]],
    anchor_ref_poc_l0: &[Option<i32>],
) -> [DirectBlock; 16] {
    let bx = mb_x * 4;
    let by = mb_y * 4;
    let (a, b, c) = state.neighbor_b4_abc(mb_x, mb_y);

    let ref_idx_l0 = min_non_neg([a, b, c].map(|o| o.map_or(-1, |i| state.ref_idx_l0[i])));
    let ref_idx_l1 = min_non_neg([a, b, c].map(|o| o.map_or(-1, |i| state.ref_idx_l1[i])));

    if ref_idx_l0 < 0 && ref_idx_l1 < 0 {
        return [DirectBlock {
            use_l0: true,
            mv0: [0, 0],
            use_l1: true,
            mv1: [0, 0],
        }; 16];
    }

    let use_l0 = ref_idx_l0 >= 0;
    let use_l1 = ref_idx_l1 >= 0;
    let mvp0 = if use_l0 {
        state.mvp_16x16_list(&state.mv_l0, &state.ref_idx_l0, mb_x, mb_y, ref_idx_l0)
    } else {
        [0, 0]
    };
    let mvp1 = if use_l1 {
        state.mvp_16x16_list(&state.mv_l1, &state.ref_idx_l1, mb_x, mb_y, ref_idx_l1)
    } else {
        [0, 0]
    };

    let mut out = [DirectBlock {
        use_l0: false,
        mv0: [0, 0],
        use_l1: false,
        mv1: [0, 0],
    }; 16];
    for dy in 0..4usize {
        for dx in 0..4usize {
            let col_dx = if direct_8x8_inference {
                (dx / 2) * 3
            } else {
                dx
            };
            let col_dy = if direct_8x8_inference {
                (dy / 2) * 3
            } else {
                dy
            };
            let col_idx = state.b4_idx(bx + col_dx, by + col_dy);
            let col_zero = anchor_ref_poc_l0.get(col_idx).copied().flatten().is_some()
                && anchor_mv_l0
                    .get(col_idx)
                    .is_some_and(|mv| mv[0].abs() <= 1 && mv[1].abs() <= 1);
            out[dy * 4 + dx] = DirectBlock {
                use_l0,
                mv0: if !use_l0 || (ref_idx_l0 == 0 && col_zero) {
                    [0, 0]
                } else {
                    mvp0
                },
                use_l1,
                mv1: if !use_l1 || (ref_idx_l1 == 0 && col_zero) {
                    [0, 0]
                } else {
                    mvp1
                },
            };
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn mc_blk_ref(
    ref_pic: &FrameBuf,
    mv: [i16; 2],
    mb_x: usize,
    mb_y: usize,
    ox: usize,
    oy: usize,
    pw: usize,
    ph: usize,
    py: &mut [u8],
    pu: &mut [u8],
    pv: &mut [u8],
) {
    let (cw, ch, cox, coy) = (pw / 2, ph / 2, ox / 2, oy / 2);
    mc_luma(
        &ref_pic.y,
        ref_pic.y_stride(),
        ref_pic.coded_width,
        ref_pic.coded_height,
        (mb_x * 16 + ox) as i32 * 4 + i32::from(mv[0]),
        (mb_y * 16 + oy) as i32 * 4 + i32::from(mv[1]),
        pw,
        ph,
        py,
        pw,
    );
    mc_chroma(
        &ref_pic.u,
        ref_pic.c_stride(),
        ref_pic.coded_width / 2,
        ref_pic.coded_height / 2,
        (mb_x * 8 + cox) as i32 * 8 + i32::from(mv[0]),
        (mb_y * 8 + coy) as i32 * 8 + i32::from(mv[1]),
        cw,
        ch,
        pu,
        cw,
    );
    mc_chroma(
        &ref_pic.v,
        ref_pic.c_stride(),
        ref_pic.coded_width / 2,
        ref_pic.coded_height / 2,
        (mb_x * 8 + cox) as i32 * 8 + i32::from(mv[0]),
        (mb_y * 8 + coy) as i32 * 8 + i32::from(mv[1]),
        cw,
        ch,
        pv,
        cw,
    );
}

fn combine_direct_planes(
    ref_l0: &FrameBuf,
    ref_l1: &FrameBuf,
    mb_x: usize,
    mb_y: usize,
    ox: usize,
    oy: usize,
    pw: usize,
    ph: usize,
    blk: DirectBlock,
    fy: &mut [u8],
    fu: &mut [u8],
    fv: &mut [u8],
) {
    let cw = pw / 2;
    let ch = ph / 2;
    let (mut py0, mut pu0, mut pv0) = ([0u8; 256], [0u8; 64], [0u8; 64]);
    let (mut py1, mut pu1, mut pv1) = ([0u8; 256], [0u8; 64], [0u8; 64]);
    if blk.use_l0 {
        mc_blk_ref(
            ref_l0,
            blk.mv0,
            mb_x,
            mb_y,
            ox,
            oy,
            pw,
            ph,
            &mut py0[..pw * ph],
            &mut pu0[..cw * ch],
            &mut pv0[..cw * ch],
        );
    }
    if blk.use_l1 {
        mc_blk_ref(
            ref_l1,
            blk.mv1,
            mb_x,
            mb_y,
            ox,
            oy,
            pw,
            ph,
            &mut py1[..pw * ph],
            &mut pu1[..cw * ch],
            &mut pv1[..cw * ch],
        );
    }
    match (blk.use_l0, blk.use_l1) {
        (true, true) => {
            avg_pred(&py0[..pw * ph], pw, &py1[..pw * ph], pw, pw, ph, fy, pw);
            avg_pred(&pu0[..cw * ch], cw, &pu1[..cw * ch], cw, cw, ch, fu, cw);
            avg_pred(&pv0[..cw * ch], cw, &pv1[..cw * ch], cw, cw, ch, fv, cw);
        }
        (true, false) => {
            fy.copy_from_slice(&py0[..pw * ph]);
            fu.copy_from_slice(&pu0[..cw * ch]);
            fv.copy_from_slice(&pv0[..cw * ch]);
        }
        _ => {
            fy.copy_from_slice(&py1[..pw * ph]);
            fu.copy_from_slice(&pu1[..cw * ch]);
            fv.copy_from_slice(&pv1[..cw * ch]);
        }
    }
}

fn mc_direct_mb(
    ref_l0: &FrameBuf,
    ref_l1: &FrameBuf,
    mb_x: usize,
    mb_y: usize,
    blks: &[DirectBlock; 16],
) -> ([u8; 256], [u8; 64], [u8; 64]) {
    let (mut y_out, mut u_out, mut v_out) = ([0u8; 256], [0u8; 64], [0u8; 64]);
    let first = blks[0];
    if blks.iter().all(|&b| b == first) {
        combine_direct_planes(
            ref_l0, ref_l1, mb_x, mb_y, 0, 0, 16, 16, first, &mut y_out, &mut u_out, &mut v_out,
        );
        return (y_out, u_out, v_out);
    }

    let (mut by, mut bu, mut bv) = ([0u8; 16], [0u8; 4], [0u8; 4]);
    for dy in 0..4usize {
        for dx in 0..4usize {
            let blk = blks[dy * 4 + dx];
            combine_direct_planes(
                ref_l0,
                ref_l1,
                mb_x,
                mb_y,
                dx * 4,
                dy * 4,
                4,
                4,
                blk,
                &mut by,
                &mut bu,
                &mut bv,
            );
            for r in 0..4usize {
                let dst = (dy * 4 + r) * 16 + dx * 4;
                y_out[dst..dst + 4].copy_from_slice(&by[r * 4..r * 4 + 4]);
            }
            for r in 0..2usize {
                let dst = (dy * 2 + r) * 8 + dx * 2;
                u_out[dst..dst + 2].copy_from_slice(&bu[r * 2..r * 2 + 2]);
                v_out[dst..dst + 2].copy_from_slice(&bv[r * 2..r * 2 + 2]);
            }
        }
    }
    (y_out, u_out, v_out)
}

fn encode_mb_skip_flag_b(
    cabac: &mut CabacEncoder,
    state: &EncState,
    mb_x: usize,
    mb_y: usize,
    skip: bool,
) {
    let mb_addr = mb_y * state.mb_w + mb_x;
    let ca = usize::from(mb_x > 0 && !state.mb_skip[mb_addr - 1]);
    let cb = usize::from(mb_y > 0 && !state.mb_skip[mb_addr - state.mb_w]);
    cabac.encode_decision(24 + ca + cb, u8::from(skip));
}

#[allow(clippy::too_many_arguments)]
fn recon_b_skip_mb(
    recon: &mut FrameBuf,
    state: &mut EncState,
    mb_x: usize,
    mb_y: usize,
    poc_l0: i32,
    poc_l1: i32,
    blks: &[DirectBlock; 16],
    pred_y: &[u8; 256],
    pred_u: &[u8; 64],
    pred_v: &[u8; 64],
) {
    let mb_addr = mb_y * state.mb_w + mb_x;
    copy_mb_planes(recon, mb_x, mb_y, pred_y, pred_u, pred_v);
    state.mb_skip[mb_addr] = true;
    state.mb_is_direct[mb_addr] = true;
    state.mb_is_intra[mb_addr] = false;
    state.mb_is_i_nxn[mb_addr] = false;
    state.mb_transform_8x8[mb_addr] = false;
    state.mb_cbp[mb_addr] = 0;
    state.cbf_luma_dc[mb_addr] = false;
    state.cbf_cb_dc[mb_addr] = false;
    state.cbf_cr_dc[mb_addr] = false;
    state.prev_qp_delta_nz = false;

    for dy in 0..4usize {
        for dx in 0..4usize {
            let blk = blks[dy * 4 + dx];
            let idx = state.b4_idx(mb_x * 4 + dx, mb_y * 4 + dy);
            let mv0 = if blk.use_l0 { blk.mv0 } else { [0, 0] };
            let mv1 = if blk.use_l1 { blk.mv1 } else { [0, 0] };
            state.nz_luma[idx] = 0;
            state.cbf_luma_ac[idx] = false;
            state.mv_l0[idx] = mv0;
            state.mvd_l0[idx] = [0, 0];
            state.ref_idx_l0[idx] = if blk.use_l0 { 0 } else { -1 };
            state.mv_l1[idx] = mv1;
            state.mvd_l1[idx] = [0, 0];
            state.ref_idx_l1[idx] = if blk.use_l1 { 0 } else { -1 };
            state.deblock_info[idx] = BlockDeblockInfo {
                is_intra: false,
                has_nz_coeff: false,
                ref_poc: [blk.use_l0.then_some(poc_l0), blk.use_l1.then_some(poc_l1)],
                mv: [mv0, mv1],
            };
        }
    }
    for dy in 0..2usize {
        for dx in 0..2usize {
            let bc = state.bc_idx(mb_x * 2 + dx, mb_y * 2 + dy);
            state.nz_cb[bc] = 0;
            state.nz_cr[bc] = 0;
            state.cbf_cb_ac[bc] = false;
            state.cbf_cr_ac[bc] = false;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_b_16x16_mb_cabac(
    cabac: &mut CabacEncoder,
    recon: &mut FrameBuf,
    state: &mut EncState,
    mb_x: usize,
    mb_y: usize,
    qp: u8,
    qp_c: u8,
    pps: &Pps,
    mode: BPredMode,
    mv0: [i16; 2],
    mvp0: [i16; 2],
    poc_l0: i32,
    mv1: [i16; 2],
    mvp1: [i16; 2],
    poc_l1: i32,
    pred_y: &[u8; 256],
    pred_u: &[u8; 64],
    pred_v: &[u8; 64],
    src: &FrameBuf,
) {
    let mb_addr = mb_y * state.mb_w + mb_x;
    let use_l0 = matches!(mode, BPredMode::L0 | BPredMode::Bi);
    let use_l1 = matches!(mode, BPredMode::L1 | BPredMode::Bi);

    let (luma_q, cbp_luma) = quant_inter_luma_mb(src, pred_y, mb_x, mb_y, qp);
    let chroma = quant_chroma_mb(src, pred_u, pred_v, mb_x, mb_y, qp_c, false);
    let cbp_chroma = chroma.4;

    // Encode `mb_type` (bin0 context uses `!mb_skip && !mb_is_direct`).
    let ca =
        usize::from(mb_x > 0 && !state.mb_skip[mb_addr - 1] && !state.mb_is_direct[mb_addr - 1]);
    let cb = usize::from(
        mb_y > 0
            && !state.mb_skip[mb_addr - state.mb_w]
            && !state.mb_is_direct[mb_addr - state.mb_w],
    );
    cabac.encode_decision(27 + ca + cb, 1);
    match mode {
        BPredMode::L0 => {
            cabac.encode_decision(30, 0);
            cabac.encode_decision(32, 0);
        }
        BPredMode::L1 => {
            cabac.encode_decision(30, 0);
            cabac.encode_decision(32, 1);
        }
        BPredMode::Bi => {
            cabac.encode_decision(30, 1);
            cabac.encode_decision(31, 0);
            cabac.encode_decision(32, 0);
            cabac.encode_decision(32, 0);
            cabac.encode_decision(32, 0);
        }
    }

    state.mb_is_intra[mb_addr] = false;
    state.mb_is_i_nxn[mb_addr] = false;
    state.mb_transform_8x8[mb_addr] = false;
    state.mb_skip[mb_addr] = false;
    state.mb_is_direct[mb_addr] = false;
    state.cbf_luma_dc[mb_addr] = false;

    if use_l0 {
        let mvd0 = [mv0[0].wrapping_sub(mvp0[0]), mv0[1].wrapping_sub(mvp0[1])];
        encode_mvd_comp_cabac(cabac, &mut state.mvd_l0, state.mb_w, mb_x, mb_y, mvd0);
    } else {
        clear_mvd_mb(&mut state.mvd_l0, state.mb_w, mb_x, mb_y);
    }
    if use_l1 {
        let mvd1 = [mv1[0].wrapping_sub(mvp1[0]), mv1[1].wrapping_sub(mvp1[1])];
        encode_mvd_comp_cabac(cabac, &mut state.mvd_l1, state.mb_w, mb_x, mb_y, mvd1);
    } else {
        clear_mvd_mb(&mut state.mvd_l1, state.mb_w, mb_x, mb_y);
    }

    encode_cbp_cabac(cabac, state, mb_x, mb_y, cbp_luma, cbp_chroma);
    if pps.transform_8x8_mode_flag && cbp_luma != 0 {
        encode_use_8x8_cabac(cabac, state, mb_x, mb_y, false);
    }
    if cbp_luma != 0 || cbp_chroma != 0 {
        cabac.encode_decision(60 + usize::from(state.prev_qp_delta_nz), 0);
    }
    state.prev_qp_delta_nz = false;

    let tc_luma = encode_luma_4x4_blocks_cabac(cabac, state, mb_x, mb_y, cbp_luma, false, &luma_q);

    copy_mb_planes(recon, mb_x, mb_y, pred_y, pred_u, pred_v);
    let y_stride = recon.y_stride();
    let stored_mv0 = if use_l0 { mv0 } else { [0, 0] };
    let stored_mv1 = if use_l1 { mv1 } else { [0, 0] };
    for (blk_idx, &(ox, oy)) in BLOCK_4X4_XY.iter().enumerate() {
        let bx = mb_x * 4 + usize::from(ox / 4);
        let by = mb_y * 4 + usize::from(oy / 4);
        let idx = state.b4_idx(bx, by);
        let tc = tc_luma[blk_idx];
        if (cbp_luma & (1 << (blk_idx / 4))) != 0 && tc > 0 {
            let dq = dequant_4x4(&luma_q[blk_idx], qp, &FLAT_SCALING_4X4);
            let res = inverse_4x4(&dq);
            let px = mb_x * 16 + usize::from(ox);
            let py = mb_y * 16 + usize::from(oy);
            add_residual_4x4(&mut recon.y[py * y_stride + px..], y_stride, &res);
        }
        state.nz_luma[idx] = tc;
        state.mv_l0[idx] = stored_mv0;
        state.ref_idx_l0[idx] = if use_l0 { 0 } else { -1 };
        state.mv_l1[idx] = stored_mv1;
        state.ref_idx_l1[idx] = if use_l1 { 0 } else { -1 };
        state.deblock_info[idx] = BlockDeblockInfo {
            is_intra: false,
            has_nz_coeff: tc > 0,
            ref_poc: [use_l0.then_some(poc_l0), use_l1.then_some(poc_l1)],
            mv: [stored_mv0, stored_mv1],
        };
    }

    encode_and_recon_chroma_cabac(cabac, recon, state, mb_x, mb_y, qp_c, false, &chroma);
}

fn clear_mvd_mb(mvd_list: &mut [[i16; 2]], mb_w: usize, mb_x: usize, mb_y: usize) {
    let stride = mb_w * 4;
    let bx0 = mb_x * 4;
    let by0 = mb_y * 4;
    for dy in 0..4usize {
        for dx in 0..4usize {
            mvd_list[(by0 + dy) * stride + bx0 + dx] = [0, 0];
        }
    }
}
