//! Inter motion estimation: hex/diamond integer search and half/quarter-pel subpel refinement.

use h264r_common::frame::FrameBuf;
use h264r_common::inter::mc_luma;

use crate::config::Preset;
use crate::cost::{lambda_motion, sad_block, satd_16x16};

/// Result of motion estimation for one 16x16 macroblock.
#[derive(Debug, Clone, Copy)]
pub struct MeResult {
    /// Best quarter-pel motion vector `(mv_x, mv_y)`.
    pub mv: [i16; 2],
    /// SATD + MV bit cost.
    pub cost: u32,
}

#[inline]
pub(crate) fn mv_cost(mv: [i16; 2], mvp: [i16; 2], lambda: u32) -> u32 {
    let dx = (i32::from(mv[0]) - i32::from(mvp[0])).unsigned_abs();
    let dy = (i32::from(mv[1]) - i32::from(mvp[1])).unsigned_abs();
    let bits_x = if dx == 0 {
        1
    } else {
        2 * (32 - dx.leading_zeros()) + 1
    };
    let bits_y = if dy == 0 {
        1
    } else {
        2 * (32 - dy.leading_zeros()) + 1
    };
    lambda * (bits_x + bits_y)
}

/// Perform deterministic hex integer search + half-pel & quarter-pel refinement for a 16x16 MB.
#[must_use]
pub fn search_16x16(
    cur: &FrameBuf,
    ref_pic: &FrameBuf,
    mb_x: usize,
    mb_y: usize,
    mvp: [i16; 2],
    qp: u8,
) -> MeResult {
    search_16x16_with_preset(cur, ref_pic, mb_x, mb_y, mvp, qp, Preset::Balanced)
}

/// Perform deterministic motion estimation for a 16x16 MB under `preset`.
#[must_use]
pub fn search_16x16_with_preset(
    cur: &FrameBuf,
    ref_pic: &FrameBuf,
    mb_x: usize,
    mb_y: usize,
    mvp: [i16; 2],
    qp: u8,
    preset: Preset,
) -> MeResult {
    let lambda = lambda_motion(qp);
    let px = (mb_x * 16) as i32;
    let py = (mb_y * 16) as i32;
    let src_off = mb_y * 16 * cur.y_stride() + mb_x * 16;
    let src = &cur.y[src_off..];
    let src_stride = cur.y_stride();

    let mut pred_buf = [0u8; 256];
    let eval_sad = |mv: [i16; 2], buf: &mut [u8; 256]| -> u32 {
        mc_luma(
            &ref_pic.y,
            ref_pic.y_stride(),
            ref_pic.coded_width,
            ref_pic.coded_height,
            px * 4 + i32::from(mv[0]),
            py * 4 + i32::from(mv[1]),
            16,
            16,
            buf,
            16,
        );
        sad_block(src, src_stride, buf, 16, 16, 16) + mv_cost(mv, mvp, lambda)
    };

    // Start from zero MV and rounded integer MVP.
    let mut best_mv = [0i16, 0i16];
    let mut best_cost = eval_sad(best_mv, &mut pred_buf);

    let mvp_int = [(mvp[0] / 4) * 4, (mvp[1] / 4) * 4];
    if mvp_int != best_mv {
        let c = eval_sad(mvp_int, &mut pred_buf);
        if c < best_cost {
            best_cost = c;
            best_mv = mvp_int;
        }
    }

    let (hex_iters, mv_limit) = match preset {
        Preset::Balanced => (8usize, 128i16),
        Preset::FastScreen => (2usize, 32i16),
    };
    const HEX: [(i16, i16); 6] = [(-8, 0), (8, 0), (-4, -8), (4, -8), (-4, 8), (4, 8)];
    for _ in 0..hex_iters {
        let center = best_mv;
        let mut improved = false;
        for &(dx, dy) in &HEX {
            let cand = [
                (center[0] + dx).clamp(-mv_limit, mv_limit),
                (center[1] + dy).clamp(-mv_limit, mv_limit),
            ];
            let c = eval_sad(cand, &mut pred_buf);
            if c < best_cost {
                best_cost = c;
                best_mv = cand;
                improved = true;
            }
        }
        if !improved {
            break;
        }
    }

    // Fine 1-pel diamond refinement (step = 4 qpel).
    const DIAMOND: [(i16, i16); 4] = [(-4, 0), (4, 0), (0, -4), (0, 4)];
    let center = best_mv;
    for &(dx, dy) in &DIAMOND {
        let cand = [center[0] + dx, center[1] + dy];
        let c = eval_sad(cand, &mut pred_buf);
        if c < best_cost {
            best_cost = c;
            best_mv = cand;
        }
    }

    // Half-pel and quarter-pel SATD refinement.
    let eval_satd = |mv: [i16; 2], buf: &mut [u8; 256]| -> u32 {
        mc_luma(
            &ref_pic.y,
            ref_pic.y_stride(),
            ref_pic.coded_width,
            ref_pic.coded_height,
            px * 4 + i32::from(mv[0]),
            py * 4 + i32::from(mv[1]),
            16,
            16,
            buf,
            16,
        );
        satd_16x16(src, src_stride, buf, 16) + mv_cost(mv, mvp, lambda)
    };

    best_cost = eval_satd(best_mv, &mut pred_buf);
    for step in [2i16, 1i16] {
        let center = best_mv;
        for &(dx, dy) in &[(-step, 0), (step, 0), (0, -step), (0, step)] {
            let cand = [center[0] + dx, center[1] + dy];
            let c = eval_satd(cand, &mut pred_buf);
            if c < best_cost {
                best_cost = c;
                best_mv = cand;
            }
        }
    }

    MeResult {
        mv: best_mv,
        cost: best_cost,
    }
}

#[cfg(test)]
mod tests {
    use h264r_common::frame::{ColorFacts, FrameBuf};

    use super::*;

    #[test]
    fn fast_screen_limits_hex_search_range_versus_balanced() -> h264r_common::error::Result<()> {
        let mut cur = FrameBuf::new(64, 32, ColorFacts::BT709, 0)?;
        let mut ref_pic = FrameBuf::new(64, 32, ColorFacts::BT709, 0)?;

        let cur_stride = cur.y_stride();
        let ref_stride = ref_pic.y_stride();

        // Smooth 1D tent peak centered at `col = 8` in `cur` and shifted +12 px (+48 qpel)
        // in `ref_pic` so every 2-pel hex step moves monotonically closer to `mv_x = +48`.
        for row in 0usize..16 {
            for col in 0usize..64 {
                let cur_d = col.abs_diff(8);
                let ref_d = col.abs_diff(20);
                cur.y[row * cur_stride + col] = 235u8.saturating_sub((cur_d * 10) as u8).max(16);
                ref_pic.y[row * ref_stride + col] =
                    235u8.saturating_sub((ref_d * 10) as u8).max(16);
            }
        }

        let balanced = search_16x16_with_preset(&cur, &ref_pic, 0, 0, [0, 0], 22, Preset::Balanced);
        let fast = search_16x16_with_preset(&cur, &ref_pic, 0, 0, [0, 0], 22, Preset::FastScreen);

        assert!(balanced.mv[0] >= 40, "balanced mv={:?}", balanced.mv);
        assert!(fast.mv[0] <= 24, "fast mv={:?}", fast.mv);
        assert!(fast.mv[0] < balanced.mv[0]);
        Ok(())
    }
}
