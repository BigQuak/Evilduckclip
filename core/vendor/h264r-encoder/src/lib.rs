//! Pure-Rust deterministic H.264/AVC encoder.
//!
//! Supports High profile (default) and Constrained Baseline, sharing
//! reconstruction and deblocking with `h264r-decoder` through `h264r-common`.

#![forbid(unsafe_code)]

pub mod b_frame;
pub mod cabac_mb;
pub mod cabac_write;
pub mod cavlc_write;
pub mod config;
pub mod cost;
pub mod encoder;
pub mod intra4x4;
pub mod intra8x8;
mod mb;
pub mod me;
pub mod rate_control;

pub use config::{EncoderConfig, Packet, Preset, RateControl};
pub use encoder::Encoder;
