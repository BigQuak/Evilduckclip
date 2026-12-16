//! Stateful deterministic H.264/AVC encoder (`Encoder`).

use std::collections::{BTreeMap, VecDeque};

use h264r_common::bits::BitWriter;
use h264r_common::deblock::BlockDeblockInfo;
use h264r_common::error::{Error, Result};
use h264r_common::frame::{FrameBuf, FrameView};
use h264r_common::nal::annexb::{write_annexb, write_length_prefixed};
use h264r_common::nal::avcc::AvccConfig;
use h264r_common::nal::{NalHeader, NalUnit, NalUnitType};
use h264r_common::params::sps::CropRect;
use h264r_common::params::{Pps, Profile, ScalingLists, Sps, Vui};
use h264r_common::tables::cavlc::CBP_INTER_420;
use h264r_common::tables::scan::chroma_qp;

use crate::config::{EncoderConfig, Packet, Preset};
use crate::cost::{lambda_motion, satd_16x16};
use crate::intra4x4::prepare_intra_4x4_mb;
use crate::mb::{
    deblock_recon, encode_intra_4x4_mb, encode_intra_16x16_mb, encode_luma_4x4_blocks_cavlc,
    prepare_intra_16x16_mb, prepare_p_mb, recon_p_16x16_luma, recon_p_skip_mb,
    write_and_recon_chroma,
};
use crate::me::{mv_cost, search_16x16_with_preset};
use crate::rate_control::RateController;

type AnchorMotion = (Vec<[i16; 2]>, Vec<Option<i32>>);

/// Deterministic pure-Rust H.264/AVC encoder.
#[derive(Debug)]
pub struct Encoder {
    config: EncoderConfig,
    sps: Sps,
    pps: Pps,
    sps_nal: Vec<u8>,
    pps_nal: Vec<u8>,
    rc: RateController,
    frame_index: u64,
    gop_display_idx: u32,
    frame_num: u32,
    idr_pic_id: u32,
    force_keyframe: bool,
    ref_frame: Option<FrameBuf>,
    ref_poc: i32,
    past_anchor_mv: Option<AnchorMotion>,
    lookahead: VecDeque<(FrameBuf, u32)>,
    dts_queue: VecDeque<i64>,
    last_dts: Option<i64>,
    last_recon: Option<FrameBuf>,
    recon_by_pts: BTreeMap<i64, FrameBuf>,
    packets: VecDeque<Packet>,
}

impl Encoder {
    /// Create and validate a new encoder for `config`.
    pub fn new(config: EncoderConfig) -> Result<Self> {
        config.validate()?;
        let has_b = config.b_frames > 0;
        let max_num_ref_frames = if has_b {
            config.num_refs.max(2)
        } else {
            config.num_refs
        };
        // EvilDuckClip patch: without B-frames POC is derived from frame_num, so frame_num must not wrap before the POC lsb does
        let log2_max_pic_order_cnt_lsb_minus4 = if has_b { 4 } else { 5 };
        let log2_max_frame_num_minus4 = if has_b { 0 } else { 4 };
        let bitstream_restriction = if has_b {
            let max_reorder = u32::from(config.b_frames);
            let max_buf = (u32::from(config.num_refs).max(2) + 1)
                .max(max_reorder)
                .min(16);
            Some((max_reorder, max_buf))
        } else {
            Some((0, u32::from(config.num_refs).max(2)))
        };

        let (profile_idc, constraint_flags) = config.profile.to_idc_and_flags();
        let width_in_mbs = config.width.div_ceil(16);
        let height_in_mbs = config.height.div_ceil(16);
        let coded_w = width_in_mbs * 16;
        let coded_h = height_in_mbs * 16;
        let crop = CropRect {
            left: 0,
            right: coded_w - config.width,
            top: 0,
            bottom: coded_h - config.height,
        };
        let vui = Vui::from_color_and_timing(
            config.color,
            Some((
                config.fps_den,
                config.fps_num.saturating_mul(2),
                config.fixed_frame_rate,
            )),
            bitstream_restriction,
        );
        let sps = Sps {
            profile_idc,
            constraint_flags,
            level_idc: config.level_idc(),
            id: 0,
            log2_max_frame_num_minus4,
            pic_order_cnt_type: 0,
            log2_max_pic_order_cnt_lsb_minus4,
            delta_pic_order_always_zero_flag: false,
            offset_for_non_ref_pic: 0,
            offset_for_top_to_bottom_field: 0,
            offset_for_ref_frame: Vec::new(),
            max_num_ref_frames,
            gaps_in_frame_num_allowed: false,
            width_in_mbs,
            height_in_mbs,
            direct_8x8_inference_flag: true,
            crop,
            scaling_matrix_present: false,
            scaling_lists: ScalingLists::flat(),
            vui: Some(vui),
        };
        let pps = Pps {
            id: 0,
            sps_id: 0,
            entropy_coding_mode_flag: matches!(config.profile, Profile::Main | Profile::High),
            pic_order_present_flag: false,
            num_ref_idx_l0_default_active_minus1: 0,
            num_ref_idx_l1_default_active_minus1: 0,
            weighted_pred_flag: false,
            weighted_bipred_idc: 0,
            pic_init_qp_minus26: 0,
            pic_init_qs_minus26: 0,
            chroma_qp_index_offset: 0,
            deblocking_filter_control_present_flag: true,
            constrained_intra_pred_flag: false,
            redundant_pic_cnt_present_flag: false,
            transform_8x8_mode_flag: config.profile == Profile::High,
            second_chroma_qp_index_offset: 0,
            scaling_lists: None,
        };

        let sps_nal = NalUnit {
            header: NalHeader {
                nal_ref_idc: 3,
                nal_unit_type: NalUnitType::Sps,
            },
            rbsp: sps.write_rbsp(),
        }
        .to_raw_bytes();
        let pps_nal = NalUnit {
            header: NalHeader {
                nal_ref_idc: 3,
                nal_unit_type: NalUnitType::Pps,
            },
            rbsp: pps.write_rbsp(),
        }
        .to_raw_bytes();

        let rc = RateController::new(config.rate_control, config.fps_num, config.fps_den);
        Ok(Self {
            config,
            sps,
            pps,
            sps_nal,
            pps_nal,
            rc,
            frame_index: 0,
            gop_display_idx: 0,
            frame_num: 0,
            idr_pic_id: 0,
            force_keyframe: false,
            ref_frame: None,
            ref_poc: 0,
            past_anchor_mv: None,
            lookahead: VecDeque::new(),
            dts_queue: VecDeque::new(),
            last_dts: None,
            last_recon: None,
            recon_by_pts: BTreeMap::new(),
            packets: VecDeque::new(),
        })
    }

    /// Build the ISO/IEC 14496-15 `avcC` (`AVCDecoderConfigurationRecord`) for this stream.
    pub fn config_record(&self) -> Result<Vec<u8>> {
        let cfg = AvccConfig {
            profile_idc: self.sps.profile_idc,
            profile_compatibility: self.sps.constraint_flags,
            level_idc: self.sps.level_idc,
            length_size: 4,
            sps_nals: vec![self.sps_nal.clone()],
            pps_nals: vec![self.pps_nal.clone()],
        };
        cfg.write()
    }

    /// Force the next submitted frame to be coded as an IDR keyframe.
    pub fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    /// Return the encoder's own last in-loop reconstructed frame (for round-trip checks).
    #[must_use]
    pub fn last_reconstructed_frame(&self) -> Option<&FrameBuf> {
        self.last_recon.as_ref()
    }

    /// Return recent in-loop reconstructed frames ordered by presentation timestamp (`pts`).
    #[must_use]
    pub fn last_reconstructed_frames(&self) -> Vec<&FrameBuf> {
        self.recon_by_pts.values().collect()
    }

    /// Return the in-loop reconstructed frame for `pts`, if retained in recent history.
    #[must_use]
    pub fn reconstructed_frame(&self, pts: i64) -> Option<&FrameBuf> {
        self.recon_by_pts.get(&pts)
    }

    /// Submit one borrowed frame (`NV12` or `I420`) with presentation timestamp `pts`.
    pub fn send(&mut self, frame: FrameView<'_>, pts: i64) -> Result<()> {
        if frame.width() != self.config.width || frame.height() != self.config.height {
            return Err(Error::InvalidFrame {
                field: "dimensions",
                value: frame.width() as usize,
                reason: "frame dimensions do not match EncoderConfig",
            });
        }
        let src = FrameBuf::from_view(frame, self.config.color, pts)?;
        let is_idr = self.frame_index == 0
            || self.force_keyframe
            || self
                .frame_index
                .is_multiple_of(u64::from(self.config.gop_length))
            || self.ref_frame.is_none();
        self.force_keyframe = false;

        if self.config.b_frames == 0 {
            return self.send_zero_delay(&src, pts, is_idr);
        }

        if self.dts_queue.is_empty() {
            self.dts_queue.push_back(pts.saturating_sub(1));
        }
        self.dts_queue.push_back(pts);

        if is_idr {
            self.flush()?;
            return self.encode_idr_frame(&src, pts);
        }

        self.lookahead.push_back((src, self.gop_display_idx));
        self.gop_display_idx += 1;
        self.frame_index += 1;
        if self.lookahead.len() > usize::from(self.config.b_frames) {
            self.emit_mini_gop()?;
        }
        Ok(())
    }

    /// Receive the next encoded packet, if available.
    pub fn receive(&mut self) -> Option<Packet> {
        self.packets.pop_front()
    }

    /// Flush any lookahead frames in decode order (no-op when `b_frames == 0`).
    pub fn flush(&mut self) -> Result<()> {
        while !self.lookahead.is_empty() {
            self.emit_mini_gop()?;
        }
        Ok(())
    }

    fn send_zero_delay(&mut self, src: &FrameBuf, pts: i64, is_idr: bool) -> Result<()> {
        if is_idr {
            self.frame_num = 0;
        }
        let poc_lsb = (self.frame_num * 2) % self.sps.max_pic_order_cnt_lsb();
        let frame_satd = estimate_frame_satd(src, self.ref_frame.as_ref());
        let qp = self.rc.choose_qp(frame_satd, is_idr);

        let mut recon = FrameBuf::new(
            self.config.width,
            self.config.height,
            self.config.color,
            pts,
        )?;
        let slice_nal = if is_idr {
            let nal = encode_i_slice(
                src,
                &mut recon,
                &self.sps,
                &self.pps,
                self.idr_pic_id,
                qp,
                self.config.preset,
            );
            self.idr_pic_id = (self.idr_pic_id + 1) & 1;
            nal
        } else {
            let ref_pic = self.ref_frame.as_ref().ok_or(Error::InvalidState {
                operation: "encode_p_slice",
                reason: "missing reference frame",
            })?;
            encode_p_slice(
                src,
                ref_pic,
                &mut recon,
                &self.sps,
                &self.pps,
                self.frame_num,
                poc_lsb,
                qp,
                self.config.threads,
                self.config.preset,
            )
        };

        let data = self.package_nals(is_idr, &slice_nal)?;
        self.rc.update(data.len() * 8);
        self.frame_index += 1;
        self.frame_num = (self.frame_num + 1) % self.sps.max_frame_num();
        self.ref_frame = Some(recon.clone());
        self.record_recon(pts, recon);
        self.packets.push_back(Packet {
            data,
            pts,
            dts: pts,
            is_keyframe: is_idr,
            qp,
        });
        Ok(())
    }

    fn encode_idr_frame(&mut self, src: &FrameBuf, pts: i64) -> Result<()> {
        self.frame_num = 0;
        self.gop_display_idx = 0;
        let frame_satd = estimate_frame_satd(src, None);
        let qp = self.rc.choose_qp(frame_satd, true);

        let mut recon = FrameBuf::new(
            self.config.width,
            self.config.height,
            self.config.color,
            pts,
        )?;
        let slice_nal = encode_i_slice(
            src,
            &mut recon,
            &self.sps,
            &self.pps,
            self.idr_pic_id,
            qp,
            self.config.preset,
        );
        self.idr_pic_id = (self.idr_pic_id + 1) & 1;

        let data = self.package_nals(true, &slice_nal)?;
        self.rc.update(data.len() * 8);
        let dts = self.next_dts(pts);

        self.frame_index += 1;
        self.frame_num = 1 % self.sps.max_frame_num();
        self.gop_display_idx = 1;
        self.ref_poc = 0;
        self.past_anchor_mv = None;
        self.ref_frame = Some(recon.clone());
        self.record_recon(pts, recon);
        self.packets.push_back(Packet {
            data,
            pts,
            dts,
            is_keyframe: true,
            qp,
        });
        Ok(())
    }

    fn emit_mini_gop(&mut self) -> Result<()> {
        let Some((anchor_src, anchor_disp_idx)) = self.lookahead.pop_back() else {
            return Ok(());
        };
        let past_ref = self.ref_frame.take().ok_or(Error::InvalidState {
            operation: "emit_mini_gop",
            reason: "missing past reference frame",
        })?;
        let past_poc = self.ref_poc;
        let anchor_poc = (anchor_disp_idx as i32).wrapping_mul(2);
        let anchor_pts = anchor_src.pts;
        let anchor_poc_lsb = (anchor_disp_idx * 2) % self.sps.max_pic_order_cnt_lsb();
        let anchor_satd = estimate_frame_satd(&anchor_src, Some(&past_ref));
        let anchor_qp = self.rc.choose_qp(anchor_satd, false);

        let mut anchor_recon = FrameBuf::new(
            self.config.width,
            self.config.height,
            self.config.color,
            anchor_pts,
        )?;
        let (p_nal, anchor_mv_l0, anchor_ref_idx_l0) = encode_p_slice_with_state(
            &anchor_src,
            &past_ref,
            &mut anchor_recon,
            &self.sps,
            &self.pps,
            self.frame_num,
            anchor_poc_lsb,
            anchor_qp,
            self.config.threads,
            self.config.preset,
        );
        let anchor_ref_poc_l0: Vec<Option<i32>> = anchor_ref_idx_l0
            .iter()
            .map(|&r| (r >= 0).then_some(past_poc))
            .collect();
        self.past_anchor_mv = Some((anchor_mv_l0, anchor_ref_poc_l0));

        let p_data = self.package_nals(false, &p_nal)?;
        self.rc.update(p_data.len() * 8);
        let p_dts = self.next_dts(anchor_pts);
        self.frame_num = (self.frame_num + 1) % self.sps.max_frame_num();
        self.record_recon(anchor_pts, anchor_recon.clone());
        self.packets.push_back(Packet {
            data: p_data,
            pts: anchor_pts,
            dts: p_dts,
            is_keyframe: false,
            qp: anchor_qp,
        });

        while let Some((b_src, b_disp_idx)) = self.lookahead.pop_front() {
            let b_pts = b_src.pts;
            let b_poc_lsb = (b_disp_idx * 2) % self.sps.max_pic_order_cnt_lsb();
            let b_satd = estimate_frame_satd(&b_src, Some(&past_ref));
            let b_qp = self.rc.choose_qp(b_satd, false);

            let mut b_recon = FrameBuf::new(
                self.config.width,
                self.config.height,
                self.config.color,
                b_pts,
            )?;
            let (anchor_mv, anchor_poc_l0) = match self.past_anchor_mv.as_ref() {
                Some((m, p)) => (m.as_slice(), p.as_slice()),
                None => (&[][..], &[][..]),
            };
            let b_nal = crate::b_frame::encode_b_slice_cabac(
                &b_src,
                &past_ref,
                past_poc,
                &anchor_recon,
                anchor_poc,
                anchor_mv,
                anchor_poc_l0,
                &mut b_recon,
                &self.sps,
                &self.pps,
                self.frame_num,
                b_poc_lsb,
                b_qp,
                self.config.threads,
                self.config.preset,
            );

            let b_data = self.package_nals(false, &b_nal)?;
            self.rc.update(b_data.len() * 8);
            let b_dts = self.next_dts(b_pts);
            self.record_recon(b_pts, b_recon);
            self.packets.push_back(Packet {
                data: b_data,
                pts: b_pts,
                dts: b_dts,
                is_keyframe: false,
                qp: b_qp,
            });
        }

        self.ref_frame = Some(anchor_recon);
        self.ref_poc = anchor_poc;
        Ok(())
    }

    fn package_nals(&self, is_idr: bool, slice_nal: &[u8]) -> Result<Vec<u8>> {
        let mut nals: Vec<&[u8]> = Vec::with_capacity(3);
        if is_idr && self.config.annexb {
            nals.push(&self.sps_nal);
            nals.push(&self.pps_nal);
        }
        nals.push(slice_nal);
        if self.config.annexb {
            Ok(write_annexb(&nals))
        } else {
            write_length_prefixed(&nals, 4)
        }
    }

    fn next_dts(&mut self, pts: i64) -> i64 {
        let candidate = self.dts_queue.pop_front().unwrap_or(pts).min(pts);
        let dts = if let Some(prev) = self.last_dts
            && candidate <= prev
        {
            (prev + 1).min(pts)
        } else {
            candidate
        };
        self.last_dts = Some(dts);
        dts
    }

    fn record_recon(&mut self, pts: i64, recon: FrameBuf) {
        if self.config.keep_reconstructed {
            self.last_recon = Some(recon.clone());
            self.recon_by_pts.insert(pts, recon);
            while self.recon_by_pts.len() > 128 {
                self.recon_by_pts.pop_first();
            }
        } else {
            self.last_recon = Some(recon);
        }
    }
}

fn estimate_frame_satd(src: &FrameBuf, prev: Option<&FrameBuf>) -> u64 {
    let mb_w = src.coded_width / 16;
    let mb_h = src.coded_height / 16;
    let src_stride = src.y_stride();
    let mut total = 0u64;
    let flat = [128u8; 256];
    for mb_y in 0..mb_h {
        for mb_x in 0..mb_w {
            let off = mb_y * 16 * src_stride + mb_x * 16;
            let cost = if let Some(p) = prev {
                let p_stride = p.y_stride();
                let p_off = mb_y * 16 * p_stride + mb_x * 16;
                satd_16x16(&src.y[off..], src_stride, &p.y[p_off..], p_stride)
            } else {
                satd_16x16(&src.y[off..], src_stride, &flat, 16)
            };
            total += u64::from(cost);
        }
    }
    total
}

pub(crate) struct EncState {
    pub(crate) mb_w: usize,
    pub(crate) mb_h: usize,
    pub(crate) nz_luma: Vec<u8>,
    pub(crate) nz_cb: Vec<u8>,
    pub(crate) nz_cr: Vec<u8>,
    pub(crate) deblock_info: Vec<BlockDeblockInfo>,
    pub(crate) mv_l0: Vec<[i16; 2]>,
    pub(crate) ref_idx_l0: Vec<i8>,
    pub(crate) mv_l1: Vec<[i16; 2]>,
    pub(crate) ref_idx_l1: Vec<i8>,
    pub(crate) mb_skip: Vec<bool>,
    pub(crate) mb_is_direct: Vec<bool>,
    pub(crate) mb_is_intra: Vec<bool>,
    pub(crate) mb_is_i_nxn: Vec<bool>,
    pub(crate) mb_transform_8x8: Vec<bool>,
    pub(crate) intra_4x4_mode: Vec<u8>,
    pub(crate) intra_chroma_mode: Vec<u8>,
    pub(crate) mb_cbp: Vec<u8>,
    pub(crate) mvd_l0: Vec<[i16; 2]>,
    pub(crate) mvd_l1: Vec<[i16; 2]>,
    pub(crate) cbf_luma_dc: Vec<bool>,
    pub(crate) cbf_luma_ac: Vec<bool>,
    pub(crate) cbf_cb_dc: Vec<bool>,
    pub(crate) cbf_cr_dc: Vec<bool>,
    pub(crate) cbf_cb_ac: Vec<bool>,
    pub(crate) cbf_cr_ac: Vec<bool>,
    pub(crate) prev_qp_delta_nz: bool,
}

impl EncState {
    pub(crate) fn new(mb_w: usize, mb_h: usize) -> Self {
        let total_mbs = mb_w * mb_h;
        let b4 = (mb_w * 4) * (mb_h * 4);
        let bc = (mb_w * 2) * (mb_h * 2);
        Self {
            mb_w,
            mb_h,
            nz_luma: vec![0; b4],
            nz_cb: vec![0; bc],
            nz_cr: vec![0; bc],
            deblock_info: vec![BlockDeblockInfo::default(); b4],
            mv_l0: vec![[0, 0]; b4],
            ref_idx_l0: vec![-1; b4],
            mv_l1: vec![[0, 0]; b4],
            ref_idx_l1: vec![-1; b4],
            mb_skip: vec![false; total_mbs],
            mb_is_direct: vec![false; total_mbs],
            mb_is_intra: vec![false; total_mbs],
            mb_is_i_nxn: vec![false; total_mbs],
            mb_transform_8x8: vec![false; total_mbs],
            intra_4x4_mode: vec![2; b4],
            intra_chroma_mode: vec![0; total_mbs],
            mb_cbp: vec![0; total_mbs],
            mvd_l0: vec![[0, 0]; b4],
            mvd_l1: vec![[0, 0]; b4],
            cbf_luma_dc: vec![false; total_mbs],
            cbf_luma_ac: vec![false; b4],
            cbf_cb_dc: vec![false; total_mbs],
            cbf_cr_dc: vec![false; total_mbs],
            cbf_cb_ac: vec![false; bc],
            cbf_cr_ac: vec![false; bc],
            prev_qp_delta_nz: false,
        }
    }

    #[inline]
    pub(crate) fn b4_idx(&self, bx: usize, by: usize) -> usize {
        by * (self.mb_w * 4) + bx
    }

    #[inline]
    pub(crate) fn bc_idx(&self, bx: usize, by: usize) -> usize {
        by * (self.mb_w * 2) + bx
    }

    #[inline]
    pub(crate) fn clear_block_motion(&mut self, idx: usize) {
        self.ref_idx_l0[idx] = -1;
        self.mv_l0[idx] = [0, 0];
        self.mvd_l0[idx] = [0, 0];
        self.ref_idx_l1[idx] = -1;
        self.mv_l1[idx] = [0, 0];
        self.mvd_l1[idx] = [0, 0];
    }

    fn neighbor_nc(arr: &[u8], stride: usize, bx: usize, by: usize) -> i8 {
        let left = (bx > 0).then(|| arr[by * stride + bx - 1]);
        let top = (by > 0).then(|| arr[(by - 1) * stride + bx]);
        match (left, top) {
            (Some(a), Some(b)) => ((u16::from(a) + u16::from(b) + 1) >> 1) as i8,
            (Some(a), None) => a as i8,
            (None, Some(b)) => b as i8,
            (None, None) => 0,
        }
    }

    pub(crate) fn luma_nc(&self, bx: usize, by: usize) -> i8 {
        Self::neighbor_nc(&self.nz_luma, self.mb_w * 4, bx, by)
    }

    pub(crate) fn chroma_nc(&self, is_cr: bool, bx: usize, by: usize) -> i8 {
        let arr = if is_cr { &self.nz_cr } else { &self.nz_cb };
        Self::neighbor_nc(arr, self.mb_w * 2, bx, by)
    }

    pub(crate) fn mvp_16x16(&self, mb_x: usize, mb_y: usize) -> [i16; 2] {
        self.mvp_16x16_list(&self.mv_l0, &self.ref_idx_l0, mb_x, mb_y, 0)
    }

    pub(crate) fn mvp_16x16_l1(&self, mb_x: usize, mb_y: usize) -> [i16; 2] {
        self.mvp_16x16_list(&self.mv_l1, &self.ref_idx_l1, mb_x, mb_y, 0)
    }

    pub(crate) fn neighbor_b4_abc(
        &self,
        mb_x: usize,
        mb_y: usize,
    ) -> (Option<usize>, Option<usize>, Option<usize>) {
        let bx = mb_x * 4;
        let by = mb_y * 4;
        let a = (bx > 0).then(|| self.b4_idx(bx - 1, by));
        let b = (by > 0).then(|| self.b4_idx(bx, by - 1));
        let c = if by > 0 && bx + 4 < self.mb_w * 4 {
            Some(self.b4_idx(bx + 4, by - 1))
        } else if by > 0 && bx > 0 {
            Some(self.b4_idx(bx - 1, by - 1))
        } else {
            None
        };
        (a, b, c)
    }

    pub(crate) fn mvp_16x16_list(
        &self,
        mv_list: &[[i16; 2]],
        ref_idx_list: &[i8],
        mb_x: usize,
        mb_y: usize,
        ref_idx: i8,
    ) -> [i16; 2] {
        let (a_idx, b_idx, c_idx) = self.neighbor_b4_abc(mb_x, mb_y);
        let a = a_idx.map(|idx| (mv_list[idx], ref_idx_list[idx]));
        let b = b_idx.map(|idx| (mv_list[idx], ref_idx_list[idx]));
        let c = c_idx.map(|idx| (mv_list[idx], ref_idx_list[idx]));
        let mut matched_mv = [0i16; 2];
        let mut match_count = 0usize;
        for n in [a, b, c].into_iter().flatten() {
            if n.1 == ref_idx {
                matched_mv = n.0;
                match_count += 1;
            }
        }
        if match_count == 1 {
            return matched_mv;
        }
        if b.is_none() && c.is_none() {
            return a.map_or([0, 0], |x| x.0);
        }
        let va = a.map_or([0, 0], |x| x.0);
        let vb = b.map_or([0, 0], |x| x.0);
        let vc = c.map_or([0, 0], |x| x.0);
        [
            va[0].max(vb[0]).min(vc[0].max(va[0].min(vb[0]))),
            va[1].max(vb[1]).min(vc[1].max(va[1].min(vb[1]))),
        ]
    }
}

pub(crate) fn write_i_slice_header(
    w: &mut BitWriter,
    sps: &Sps,
    pps: &Pps,
    idr_pic_id: u32,
    qp: u8,
) {
    w.write_ue(0); // first_mb_in_slice
    w.write_ue(2); // slice_type = I
    w.write_ue(u32::from(pps.id));
    w.write_bits(0, sps.log2_max_frame_num_minus4 + 4); // frame_num = 0
    w.write_ue(idr_pic_id);
    w.write_bits(0, sps.log2_max_pic_order_cnt_lsb_minus4 + 4); // poc_lsb = 0
    w.write_bit(false); // no_output_of_prior_pics_flag
    w.write_bit(false); // long_term_reference_flag
    w.write_se(i32::from(qp) - 26 - i32::from(pps.pic_init_qp_minus26)); // slice_qp_delta
    w.write_ue(0); // disable_deblocking_filter_idc = 0
    w.write_se(0); // slice_alpha_c0_offset_div2
    w.write_se(0); // slice_beta_offset_div2
}

pub(crate) fn write_p_slice_header(
    w: &mut BitWriter,
    sps: &Sps,
    pps: &Pps,
    frame_num: u32,
    poc_lsb: u32,
    qp: u8,
) {
    w.write_ue(0); // first_mb_in_slice
    w.write_ue(0); // slice_type = P
    w.write_ue(u32::from(pps.id));
    w.write_bits(frame_num, sps.log2_max_frame_num_minus4 + 4);
    w.write_bits(poc_lsb, sps.log2_max_pic_order_cnt_lsb_minus4 + 4);
    w.write_bit(false); // num_ref_idx_active_override_flag
    w.write_bit(false); // ref_pic_list_modification_flag_l0
    w.write_bit(false); // adaptive_ref_pic_marking_mode_flag (sliding window)
    if pps.entropy_coding_mode_flag {
        w.write_ue(0); // cabac_init_idc = 0
    }
    w.write_se(i32::from(qp) - 26 - i32::from(pps.pic_init_qp_minus26));
    w.write_ue(0); // disable_deblocking_filter_idc = 0
    w.write_se(0);
    w.write_se(0);
}

fn encode_i_slice(
    src: &FrameBuf,
    recon: &mut FrameBuf,
    sps: &Sps,
    pps: &Pps,
    idr_pic_id: u32,
    qp: u8,
    preset: Preset,
) -> Vec<u8> {
    if pps.entropy_coding_mode_flag {
        return crate::cabac_mb::encode_i_slice_cabac(src, recon, sps, pps, idr_pic_id, qp, preset);
    }
    let mb_w = sps.width_in_mbs as usize;
    let mb_h = sps.height_in_mbs as usize;
    let mut state = EncState::new(mb_w, mb_h);
    let mut w = BitWriter::with_capacity(mb_w * mb_h * 32);

    write_i_slice_header(&mut w, sps, pps, idr_pic_id, qp);

    let qp_c = chroma_qp(qp, 0);
    for mb_y in 0..mb_h {
        for mb_x in 0..mb_w {
            let i16x16 = prepare_intra_16x16_mb(src, recon, mb_x, mb_y, qp, qp_c);
            match preset {
                Preset::Balanced => {
                    let i4x4 = prepare_intra_4x4_mb(src, recon, &state, mb_x, mb_y, qp);
                    if i4x4.total_cost < i16x16.luma_satd {
                        encode_intra_4x4_mb(
                            &mut w, recon, &mut state, mb_x, mb_y, qp_c, &i4x4, &i16x16, 0,
                        );
                    } else {
                        encode_intra_16x16_mb(
                            &mut w, recon, &mut state, mb_x, mb_y, qp, qp_c, &i16x16, 0,
                        );
                    }
                }
                Preset::FastScreen => {
                    encode_intra_16x16_mb(
                        &mut w, recon, &mut state, mb_x, mb_y, qp, qp_c, &i16x16, 0,
                    );
                }
            }
        }
    }

    w.write_rbsp_trailing_bits();
    deblock_recon(recon, &state, pps, qp);

    NalUnit {
        header: NalHeader {
            nal_ref_idc: 3,
            nal_unit_type: NalUnitType::SliceIdr,
        },
        rbsp: w.into_bytes(),
    }
    .to_raw_bytes()
}

#[allow(clippy::too_many_arguments)]
fn encode_p_slice(
    src: &FrameBuf,
    ref_pic: &FrameBuf,
    recon: &mut FrameBuf,
    sps: &Sps,
    pps: &Pps,
    frame_num: u32,
    poc_lsb: u32,
    qp: u8,
    threads: usize,
    preset: Preset,
) -> Vec<u8> {
    encode_p_slice_with_state(
        src, ref_pic, recon, sps, pps, frame_num, poc_lsb, qp, threads, preset,
    )
    .0
}

#[allow(clippy::too_many_arguments)]
fn encode_p_slice_with_state(
    src: &FrameBuf,
    ref_pic: &FrameBuf,
    recon: &mut FrameBuf,
    sps: &Sps,
    pps: &Pps,
    frame_num: u32,
    poc_lsb: u32,
    qp: u8,
    threads: usize,
    preset: Preset,
) -> (Vec<u8>, Vec<[i16; 2]>, Vec<i8>) {
    if pps.entropy_coding_mode_flag {
        return crate::cabac_mb::encode_p_slice_cabac_with_state(
            src, ref_pic, recon, sps, pps, frame_num, poc_lsb, qp, threads, preset,
        );
    }
    let mb_w = sps.width_in_mbs as usize;
    let mb_h = sps.height_in_mbs as usize;
    let mut state = EncState::new(mb_w, mb_h);

    // Pre-compute deterministic per-MB motion vectors (parallelized by row when `threading` enabled).
    // Uses zero-MVP initial search per MB so results are strictly independent of thread count!
    let pre_mvs: Vec<[i16; 2]> =
        compute_deterministic_mvs(src, ref_pic, mb_w, mb_h, qp, threads, preset);

    let mut w = BitWriter::with_capacity(mb_w * mb_h * 24);
    write_p_slice_header(&mut w, sps, pps, frame_num, poc_lsb, qp);

    let mut skip_run = 0u32;
    let qp_c = chroma_qp(qp, 0);
    let lambda = lambda_motion(qp);
    let src_stride = src.y_stride();

    for mb_y in 0..mb_h {
        for mb_x in 0..mb_w {
            let mb_idx = mb_y * mb_w + mb_x;
            let src_off = mb_y * 16 * src_stride + mb_x * 16;
            let prep = prepare_p_mb(src, ref_pic, &state, mb_x, mb_y, pre_mvs[mb_idx], qp, qp_c);
            let pred_satd = satd_16x16(&src.y[src_off..], src_stride, &prep.pred_y, 16);
            // Bias mode SATDs by approximate `mb_type` / header bit overhead in P slices.
            let p_cost = pred_satd
                .saturating_add(mv_cost(prep.mv, prep.mvp, lambda))
                .saturating_add(lambda.saturating_mul(3));
            let i16x16 = prepare_intra_16x16_mb(src, recon, mb_x, mb_y, qp, qp_c);
            let i16_cost = i16x16.luma_satd.saturating_add(lambda.saturating_mul(6));
            let (i4x4, i4_cost, best_intra_cost) = match preset {
                Preset::Balanced => {
                    let i4 = prepare_intra_4x4_mb(src, recon, &state, mb_x, mb_y, qp);
                    let c4 = i4.total_cost.saturating_add(lambda.saturating_mul(4));
                    (Some(i4), c4, i16_cost.min(c4))
                }
                Preset::FastScreen => (None, u32::MAX, i16_cost),
            };

            // Check P_Skip eligibility: zero residual, MV equals P_Skip MV, and cheaper than intra.
            if prep.cbp_luma == 0
                && prep.chroma.4 == 0
                && prep.mv == prep.skip_mv
                && pred_satd <= best_intra_cost
            {
                skip_run += 1;
                recon_p_skip_mb(recon, &mut state, mb_x, mb_y, &prep);
                continue;
            }

            // Emit accumulated skip_run, then either Intra fallback (offset +5) or P_L0_16x16.
            w.write_ue(skip_run);
            skip_run = 0;

            if best_intra_cost < p_cost {
                if let Some(ref i4) = i4x4
                    && i4_cost < i16_cost
                {
                    encode_intra_4x4_mb(
                        &mut w, recon, &mut state, mb_x, mb_y, qp_c, i4, &i16x16, 5,
                    );
                } else {
                    encode_intra_16x16_mb(
                        &mut w, recon, &mut state, mb_x, mb_y, qp, qp_c, &i16x16, 5,
                    );
                }
                continue;
            }

            w.write_ue(0); // P_L0_16x16
            w.write_se(i32::from(prep.mv[0].wrapping_sub(prep.mvp[0])));
            w.write_se(i32::from(prep.mv[1].wrapping_sub(prep.mvp[1])));

            let cbp = (prep.chroma.4 << 4) | prep.cbp_luma;
            let cbp_code = CBP_INTER_420.iter().position(|&x| x == cbp).unwrap_or(0) as u32;
            w.write_ue(cbp_code);
            if cbp != 0 {
                w.write_se(0); // mb_qp_delta = 0
            }

            let tc_luma = encode_luma_4x4_blocks_cavlc(
                &mut w,
                &mut state,
                mb_x,
                mb_y,
                prep.cbp_luma,
                &prep.luma_q,
            );
            recon_p_16x16_luma(recon, &mut state, mb_x, mb_y, qp, &prep, &tc_luma);

            write_and_recon_chroma(&mut w, recon, &mut state, mb_x, mb_y, qp_c, &prep.chroma);
        }
    }

    if skip_run > 0 {
        w.write_ue(skip_run);
    }
    w.write_rbsp_trailing_bits();
    deblock_recon(recon, &state, pps, qp);

    let nal = NalUnit {
        header: NalHeader {
            nal_ref_idc: 2,
            nal_unit_type: NalUnitType::SliceNonIdr,
        },
        rbsp: w.into_bytes(),
    }
    .to_raw_bytes();
    (nal, state.mv_l0, state.ref_idx_l0)
}

pub(crate) fn compute_deterministic_mvs(
    src: &FrameBuf,
    ref_pic: &FrameBuf,
    mb_w: usize,
    mb_h: usize,
    qp: u8,
    threads: usize,
    preset: Preset,
) -> Vec<[i16; 2]> {
    #[cfg(feature = "threading")]
    if threads > 1 && mb_w > 0 {
        use rayon::prelude::*;
        let mut mvs = vec![[0i16; 2]; mb_w * mb_h];
        mvs.par_chunks_mut(mb_w)
            .enumerate()
            .for_each(|(mb_y, row)| {
                for (mb_x, slot) in row.iter_mut().enumerate() {
                    *slot =
                        search_16x16_with_preset(src, ref_pic, mb_x, mb_y, [0, 0], qp, preset).mv;
                }
            });
        return mvs;
    }
    let _ = threads;
    let mut mvs = Vec::with_capacity(mb_w * mb_h);
    for mb_y in 0..mb_h {
        for mb_x in 0..mb_w {
            mvs.push(search_16x16_with_preset(src, ref_pic, mb_x, mb_y, [0, 0], qp, preset).mv);
        }
    }
    mvs
}
