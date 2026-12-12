//! Windows has no Wayland: stand-ins so the shared code compiles unchanged.
use std::process::Command;

pub struct FdStub;

pub struct WaySrc {
    pub pid: i32,
    pub frames: Option<FdStub>,
    pub w: i32,
    pub h: i32,
    pub pix: String,
}

impl WaySrc {
    pub fn kill(&mut self) {}
}

pub fn open_wayland(_data_dir: &std::path::Path, _game: bool, _cursor: bool, _fps: i64, _frames: i32, _nv12: bool) -> Result<WaySrc, String> {
    Err("Wayland capture is not available on Windows".into())
}

pub fn way_input(_w: &WaySrc, _fps: i64) -> Vec<String> {
    vec![]
}

pub fn give_fd3(_cmd: &mut Command, _fd: i32) {}

pub fn raw_fd(_f: &FdStub) -> i32 {
    -1
}

pub fn wants_wayland_keys() -> bool {
    false
}

pub fn loop_start() {}

pub fn pwcap_main(_args: &[String]) -> ! {
    std::process::exit(1)
}
