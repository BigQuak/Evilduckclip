//! The ffmpeg-free engine (work in progress): encoded-packet ring buffer in RAM + our own MP4 writer.
//! Platform capture/encode backends (Windows: Graphics Capture/DXGI + Media Foundation; Linux: PipeWire/KMS + VA-API/NVENC)
//! feed `Packet`s into a `Ring`; saving a clip is `Ring::snapshot` + `mp4::write`, no re-encode and no child process.
#![allow(dead_code)]
pub mod mp4;
pub mod ring;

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
