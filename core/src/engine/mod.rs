//! The ffmpeg-free engine (work in progress): encoded-packet ring buffer in RAM + our own MP4 writer.
//! Platform capture/encode backends (Windows: Graphics Capture/DXGI + Media Foundation; Linux: PipeWire/KMS + VA-API/NVENC)
//! feed `Packet`s into a `Ring`; saving a clip is `Ring::snapshot` + `mp4::write`, no re-encode and no child process.
#![allow(dead_code)]
pub mod mp4;
pub mod mp4r;
pub mod rec;
pub mod ring;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod sw;
#[cfg(target_os = "linux")]
pub mod audio_lin;
#[cfg(windows)]
pub mod audio_win;
#[cfg(windows)]
pub mod cursor_win;
#[cfg(windows)]
pub mod decode_win;
#[cfg(windows)]
pub mod gpu;
#[cfg(windows)]
pub mod win;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    H264,
    Hevc,
}

/// One encoded video access unit in Annex B form (start codes). Encoders must not use B-frames, so dts == pts.
#[derive(Clone)]
pub struct Packet {
    pub data: Vec<u8>,
    pub pts_us: i64,
    pub key: bool,
}

/// Non-Windows builds have no built-in engine yet; this stub keeps the app code identical on every platform.
#[cfg(target_os = "linux")]
pub use linux as win;

#[cfg(not(any(windows, target_os = "linux")))]
pub mod win {
    use super::{Codec, Packet};
    use std::sync::{Arc, Mutex};
    pub struct Settings { pub monitor: usize, pub fps: u32, pub bitrate_bps: u32, pub seconds: f64, pub audio: u8, pub cursor: bool, pub hevc: bool, pub region: Option<(i32, i32, i32, i32)>, pub record: Option<std::sync::Arc<Mutex<Option<crate::engine::rec::Recorder>>>>, pub data_dir: std::path::PathBuf, pub allow_cpu: bool, pub mic: Option<String> }
    pub struct Engine { pub w: u32, pub h: u32, pub info: Arc<Mutex<String>>, pub error: Arc<Mutex<String>> }
    pub fn display_size(_m: usize) -> Option<(u32, u32)> { None }
    impl Engine {
        pub fn start(_s: Settings) -> Result<Engine, String> { Err("the built-in engine is not available on this system yet".into()) }
        pub fn stop(&self) {}
        pub fn stop_and_wait(&self) {}
        pub fn force_keyframe(&self) {}
        pub fn running(&self) -> bool { false }
        pub fn buffered_secs(&self) -> f64 { 0.0 }
        pub fn snapshot(&self, _secs: f64) -> Vec<Packet> { vec![] }
        pub fn codec(&self) -> Codec { Codec::H264 }
        pub fn audio_track(&self) -> Option<crate::engine::mp4::AudioTrack> { None }
    }
}
