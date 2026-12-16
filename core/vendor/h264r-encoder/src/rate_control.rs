//! Rate control: CQP, CRF-style complexity-adaptive QP, and ABR.
//!
//! Strict invariant: every input frame produces exactly one output picture (zero frame skipping).

use crate::config::RateControl;

/// Deterministic rate controller state.
#[derive(Debug, Clone)]
pub struct RateController {
    mode: RateControl,
    target_bits_per_frame: f64,
    total_bits_spent: f64,
    frames_coded: u64,
    last_qp: f64,
    complexity_ema: f64,
}

impl RateController {
    /// Initialize rate controller for the given mode and framerate.
    #[must_use]
    pub fn new(mode: RateControl, fps_num: u32, fps_den: u32) -> Self {
        let fps = f64::from(fps_num) / f64::from(fps_den.max(1));
        let target_bits_per_frame = match mode {
            RateControl::Abr { bitrate_kbps } => (f64::from(bitrate_kbps) * 1000.0) / fps.max(1.0),
            _ => 0.0,
        };
        let init_qp = match mode {
            RateControl::Cqp(qp) => f64::from(qp),
            RateControl::Crf(crf) => f64::from(crf),
            RateControl::Abr { .. } => 26.0,
        };
        Self {
            mode,
            target_bits_per_frame,
            total_bits_spent: 0.0,
            frames_coded: 0,
            last_qp: init_qp,
            complexity_ema: 0.0,
        }
    }

    /// Choose a deterministic QP in `0..=51` for the next frame given its SATD complexity.
    pub fn choose_qp(&mut self, frame_satd: u64, is_keyframe: bool) -> u8 {
        match self.mode {
            RateControl::Cqp(qp) => qp.min(51),
            RateControl::Crf(crf) => {
                let c = (frame_satd.max(1) as f64).powf(0.6);
                if self.frames_coded == 0 {
                    self.complexity_ema = c;
                } else {
                    self.complexity_ema = 0.85 * self.complexity_ema + 0.15 * c;
                }
                let ratio = (c / self.complexity_ema.max(1.0)).clamp(0.5, 2.0);
                // Higher complexity raises QP slightly; lower complexity lowers QP slightly.
                let delta = 6.0 * ratio.log2();
                let key_offset = if is_keyframe { -2.0 } else { 0.0 };
                let qp = (f64::from(crf) + delta + key_offset)
                    .round()
                    .clamp(0.0, 51.0);
                self.last_qp = qp;
                qp as u8
            }
            RateControl::Abr { .. } => {
                let target_total = self.target_bits_per_frame * (self.frames_coded as f64 + 1.0);
                let buffer_err =
                    (self.total_bits_spent - target_total) / self.target_bits_per_frame.max(1.0);
                let adjust = (buffer_err * 2.0).clamp(-4.0, 4.0);
                let key_offset = if is_keyframe { -2.0 } else { 0.0 };
                let qp = (self.last_qp + adjust + key_offset)
                    .round()
                    .clamp(10.0, 51.0);
                self.last_qp = qp;
                qp as u8
            }
        }
    }

    /// Record actual encoded bits for the completed frame.
    pub fn update(&mut self, bits: usize) {
        self.total_bits_spent += bits as f64;
        self.frames_coded += 1;
    }
}
