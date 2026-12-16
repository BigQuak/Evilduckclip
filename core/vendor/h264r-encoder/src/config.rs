//! Encoder configuration, rate control modes, and output packet types.

use h264r_common::error::{Error, Result};
use h264r_common::frame::ColorFacts;
use h264r_common::params::Profile;

/// Rate control mode for [`EncoderConfig`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RateControl {
    /// Constant Quantizer Parameter (`0..=51`).
    Cqp(u8),
    /// Constant quality (CRF-style, `0.0..=51.0`): QP adapts to frame SATD complexity.
    Crf(f32),
    /// Average bitrate in kilobits per second (strict 1-in-1-out, never drops frames).
    Abr {
        /// Target average bitrate in kbps.
        bitrate_kbps: u32,
    },
}

/// Encoding speed/quality preset for [`EncoderConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Preset {
    /// Full intra mode search and 8-iteration hex ME (`[-128, 128]` qpel).
    #[default]
    Balanced,
    /// Faster screen-content preset (`Intra_16x16` only, 2-iteration hex ME clamped to `[-32, 32]` qpel).
    FastScreen,
}

/// Configuration for [`crate::Encoder`].
#[derive(Debug, Clone, PartialEq)]
pub struct EncoderConfig {
    /// Display width in luma samples (must be even and > 0).
    pub width: u32,
    /// Display height in luma samples (must be even and > 0).
    pub height: u32,
    /// Output H.264 profile (`Profile::High` by default, or `Profile::ConstrainedBaseline`).
    pub profile: Profile,
    /// Fixed IDR keyframe period in frames (>= 1).
    pub gop_length: u32,
    /// Maximum consecutive B-frames (`0..=15`; must be `0` for Baseline / Constrained Baseline).
    pub b_frames: u8,
    /// Number of reference frames (`1..=16`).
    pub num_refs: u8,
    /// Rate control strategy.
    pub rate_control: RateControl,
    /// VUI colour metadata signalled in SPS (defaults to BT.709 limited range).
    pub color: ColorFacts,
    /// Framerate numerator (e.g. `30`).
    pub fps_num: u32,
    /// Framerate denominator (e.g. `1`).
    pub fps_den: u32,
    /// Worker thread count (`1` = single-threaded; output bytes are invariant to thread count).
    pub threads: usize,
    /// Emit Annex B start codes (`true`) or 4-byte length-prefixed (`false`).
    pub annexb: bool,
    /// Encoding speed/quality preset (`Preset::Balanced` by default).
    pub preset: Preset,
    /// Retain recent in-loop reconstructed frames for [`crate::Encoder::last_reconstructed_frames`] and [`crate::Encoder::reconstructed_frame`].
    pub keep_reconstructed: bool,
    /// VUI `fixed_frame_rate_flag` signalled in SPS (`true` by default; set `false` for VFR).
    pub fixed_frame_rate: bool,
}

impl EncoderConfig {
    /// Create a default High-profile config for `width x height` at 30 fps, CRF 23.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            profile: Profile::High,
            gop_length: 60,
            b_frames: 0,
            num_refs: 2,
            rate_control: RateControl::Crf(23.0),
            color: ColorFacts::BT709,
            fps_num: 30,
            fps_den: 1,
            threads: 1,
            annexb: true,
            preset: Preset::Balanced,
            keep_reconstructed: false,
            fixed_frame_rate: true,
        }
    }

    /// Validate all configuration parameters, returning a typed error naming the field and value.
    pub fn validate(&self) -> Result<()> {
        if self.width == 0 || self.width > 16384 {
            return Err(Error::InvalidValue {
                field: "width",
                value: i64::from(self.width),
                reason: "must be in 1..=16384",
            });
        }
        if !self.width.is_multiple_of(2) {
            return Err(Error::InvalidValue {
                field: "width",
                value: i64::from(self.width),
                reason: "4:2:0 requires even width",
            });
        }
        if self.height == 0 || self.height > 16384 {
            return Err(Error::InvalidValue {
                field: "height",
                value: i64::from(self.height),
                reason: "must be in 1..=16384",
            });
        }
        if !self.height.is_multiple_of(2) {
            return Err(Error::InvalidValue {
                field: "height",
                value: i64::from(self.height),
                reason: "4:2:0 requires even height",
            });
        }
        if self.gop_length == 0 {
            return Err(Error::InvalidValue {
                field: "gop_length",
                value: 0,
                reason: "must be >= 1",
            });
        }
        if self.num_refs == 0 || self.num_refs > 16 {
            return Err(Error::InvalidValue {
                field: "num_refs",
                value: i64::from(self.num_refs),
                reason: "must be in 1..=16",
            });
        }
        if self.b_frames > 15 {
            return Err(Error::InvalidValue {
                field: "b_frames",
                value: i64::from(self.b_frames),
                reason: "must be in 0..=15",
            });
        }
        if matches!(
            self.profile,
            Profile::Baseline | Profile::ConstrainedBaseline
        ) && self.b_frames > 0
        {
            return Err(Error::InvalidValue {
                field: "b_frames",
                value: i64::from(self.b_frames),
                reason: "Baseline and Constrained Baseline do not allow B-frames",
            });
        }
        if self.fps_num == 0 || self.fps_den == 0 {
            return Err(Error::InvalidValue {
                field: "fps",
                value: 0,
                reason: "fps_num and fps_den must be > 0",
            });
        }
        match self.rate_control {
            RateControl::Cqp(qp) if qp > 51 => {
                return Err(Error::InvalidValue {
                    field: "qp",
                    value: i64::from(qp),
                    reason: "must be in 0..=51",
                });
            }
            RateControl::Crf(crf) if !crf.is_finite() || !(0.0..=51.0).contains(&crf) => {
                return Err(Error::InvalidValue {
                    field: "crf",
                    value: crf as i64,
                    reason: "must be in 0.0..=51.0",
                });
            }
            RateControl::Abr { bitrate_kbps: 0 } => {
                return Err(Error::InvalidValue {
                    field: "bitrate_kbps",
                    value: 0,
                    reason: "must be > 0",
                });
            }
            _ => {}
        }
        Ok(())
    }

    /// Derive a compliant H.264 `level_idc` from resolution.
    #[must_use]
    pub const fn level_idc(&self) -> u8 {
        let mbs = self
            .width
            .div_ceil(16)
            .saturating_mul(self.height.div_ceil(16));
        if mbs <= 396 {
            20
        } else if mbs <= 1620 {
            30
        } else if mbs <= 3600 {
            31
        } else if mbs <= 8192 {
            40
        } else if mbs <= 22080 {
            50
        } else {
            51
        }
    }
}

/// One encoded H.264 access unit emitted by [`crate::Encoder::receive`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    /// Encoded bitstream bytes (Annex B or length-prefixed per `EncoderConfig::annexb`).
    pub data: Vec<u8>,
    /// Presentation timestamp.
    pub pts: i64,
    /// Decoding timestamp.
    pub dts: i64,
    /// `true` if this packet is an IDR keyframe.
    pub is_keyframe: bool,
    /// Quantizer parameter used for this picture.
    pub qp: u8,
}
