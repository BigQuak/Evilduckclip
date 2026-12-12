//! Wayland: screen capture through the xdg-desktop-portal ScreenCast + PipeWire helper (C, same binary via `--pwcap`),
//! and global shortcuts (KDE kglobalaccel, GNOME custom keybindings, GlobalShortcuts portal) through the C helper in csrc/gs_linux.c.
use crate::hk::*;
use crate::keys::HkResult;
use crate::plat::{clean_env, is_wayland};
use std::ffi::CString;
use std::io::{BufRead, BufReader, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::raw::{c_char, c_int};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

extern "C" {
    fn pwcap_run(fps: c_int, cursor: c_int, types: c_int, hdr_fd: c_int, token_file: *const c_char, frames: c_int, nv12: c_int) -> c_int;
    fn gs_set(t: *const *const c_char, qt: *const c_int, try_kde: c_int, try_portal: c_int);
    fn gs_status() -> *const c_char;
    fn gs_loop_start();
}

/// Called by the C code when a shortcut fires (the C side already de-duplicates the two routes).
#[no_mangle]
pub extern "C" fn goShortcut(id: c_int) {
    std::thread::spawn(move || crate::app::app().on_hotkey(id as usize));
}

pub fn test_hk() -> bool {
    std::env::var_os("EDC_TEST_WAYLAND_HK").is_some()
}

pub fn wants_wayland_keys() -> bool {
    is_wayland() || test_hk()
}

pub fn loop_start() {
    unsafe { gs_loop_start() }
}

/// `evilduckclip --pwcap --fps N --cursor N --types N --hdr N --frames N --nv12 N --token FILE` (the capture helper process).
pub fn pwcap_main(args: &[String]) -> ! {
    let (mut fps, mut cursor, mut types, mut hdr, mut frames, mut nv12) = (60, 1, 1, 3, 0, 0);
    let mut token = String::new();
    let mut i = 0;
    while i + 1 < args.len() {
        let v = &args[i + 1];
        let n: i32 = v.parse().unwrap_or(0);
        match args[i].as_str() {
            "--fps" => fps = n,
            "--cursor" => cursor = n,
            "--types" => types = n,
            "--hdr" => hdr = n,
            "--frames" => frames = n,
            "--nv12" => nv12 = n,
            "--token" => token = v.clone(),
            _ => {}
        }
        i += 2;
    }
    let ct = CString::new(token).unwrap_or_default();
    let rc = unsafe { pwcap_run(fps, cursor, types, hdr, ct.as_ptr(), frames, nv12) };
    std::process::exit(rc);
}

pub struct WaySrc {
    pub pid: i32,
    pub frames: Option<OwnedFd>, // read end of the raw frame pipe
    pub w: i32,
    pub h: i32,
    pub pix: String,
}

impl WaySrc {
    pub fn kill(&mut self) {
        self.frames = None;
        if self.pid > 0 {
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
        }
    }
}

/// Asks the desktop for a screen (or window) to share and starts feeding frames.
pub fn open_wayland(data_dir: &std::path::Path, game: bool, cursor: bool, fps: i64, frames: i32, nv12: bool) -> Result<WaySrc, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut f1 = [0i32; 2];
    let mut f2 = [0i32; 2];
    unsafe {
        if libc::pipe2(f1.as_mut_ptr(), libc::O_CLOEXEC) != 0 || libc::pipe2(f2.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return Err("pipe failed".into());
        }
        // a roomy pipe (a few frames) keeps the capture helper from stalling while ffmpeg encodes
        libc::fcntl(f1[1], 1031, 64 << 20);
    }
    let (fr, fw, hr, hw) = unsafe { (OwnedFd::from_raw_fd(f1[0]), OwnedFd::from_raw_fd(f1[1]), OwnedFd::from_raw_fd(f2[0]), OwnedFd::from_raw_fd(f2[1])) };
    let hwfd = hw.as_raw_fd();
    let mut cmd = Command::new(exe);
    cmd.args(["--pwcap", "--fps", &fps.to_string(), "--cursor", if cursor { "1" } else { "0" }, "--types", if game { "2" } else { "1" },
        "--hdr", "3", "--frames", &frames.to_string(), "--nv12", if nv12 { "1" } else { "0" }, "--token", &data_dir.join("portal-token").to_string_lossy()]);
    clean_env(&mut cmd);
    cmd.stdout(Stdio::from(fw)).stderr(Stdio::piped()).stdin(Stdio::null());
    unsafe {
        cmd.pre_exec(move || {
            if hwfd == 3 {
                let fl = libc::fcntl(3, libc::F_GETFD);
                libc::fcntl(3, libc::F_SETFD, fl & !libc::FD_CLOEXEC);
            } else if libc::dup2(hwfd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    drop(cmd);
    drop(hw);
    let pid = child.id() as i32;
    let errb = Arc::new(Mutex::new(String::new()));
    if let Some(mut se) = child.stderr.take() {
        let eb = errb.clone();
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = se.by_ref().take(64 * 1024).read_to_string(&mut s);
            *eb.lock().unwrap() = s;
        });
    }
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut l = String::new();
        let _ = BufReader::new(std::fs::File::from(hr)).read_line(&mut l);
        let _ = tx.send(l);
    });
    let mut src = WaySrc { pid, frames: Some(fr), w: 0, h: 0, pix: String::new() };
    let fail = |src: &mut WaySrc, mut msg: String| -> Result<WaySrc, String> {
        src.kill();
        std::thread::sleep(Duration::from_millis(100));
        let m = errb.lock().unwrap().trim().to_string();
        if !m.is_empty() {
            msg = m.rsplit('\n').next().unwrap_or("").to_string();
        }
        Err(format!("screen capture: {}", msg))
    };
    match rx.recv_timeout(Duration::from_secs(320)) {
        Ok(l) => {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() != 3 {
                std::thread::sleep(Duration::from_millis(200));
                return fail(&mut src, "the desktop did not share a screen".into());
            }
            src.w = f[0].parse().unwrap_or(0);
            src.h = f[1].parse().unwrap_or(0);
            src.pix = f[2].to_string();
            if src.w < 2 || src.h < 2 {
                return fail(&mut src, "the shared screen has no size".into());
            }
            Ok(src)
        }
        Err(_) => fail(&mut src, "timed out waiting for the screen-share dialog".into()),
    }
}

pub fn way_input(w: &WaySrc, fps: i64) -> Vec<String> {
    ["-f", "rawvideo", "-pix_fmt", &w.pix, "-video_size", &format!("{}x{}", w.w, w.h), "-thread_queue_size", "16", "-framerate", &fps.to_string(), "-i", "pipe:3"]
        .iter().map(|s| s.to_string()).collect()
}

/// Arrange for `fd` to appear as file descriptor 3 in the child.
pub fn give_fd3(cmd: &mut Command, fd: i32) {
    unsafe {
        cmd.pre_exec(move || {
            if fd == 3 {
                let fl = libc::fcntl(3, libc::F_GETFD);
                libc::fcntl(3, libc::F_SETFD, fl & !libc::FD_CLOEXEC);
            } else if libc::dup2(fd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

// ---------------------------------------------------------------- shortcuts

fn xdg_key(p: &str) -> Option<&'static str> {
    Some(match p {
        "Backspace" => "BackSpace", "Tab" => "Tab", "Enter" => "Return", "Pause" => "Pause", "CapsLock" => "Caps_Lock",
        "Space" => "space", "PageUp" => "Prior", "PageDown" => "Next", "End" => "End", "Home" => "Home", "Left" => "Left",
        "Up" => "Up", "Right" => "Right", "Down" => "Down", "PrintScreen" => "Print", "Insert" => "Insert", "Delete" => "Delete",
        "Menu" => "Menu", "NumMul" => "KP_Multiply", "NumPlus" => "KP_Add", "NumMinus" => "KP_Subtract", "NumDot" => "KP_Decimal",
        "NumDiv" => "KP_Divide", "NumLock" => "Num_Lock", "ScrollLock" => "Scroll_Lock", "Semicolon" => "semicolon",
        "Equals" => "equal", "Comma" => "comma", "Minus" => "minus", "Period" => "period", "Slash" => "slash",
        "Backtick" => "grave", "LeftBracket" => "bracketleft", "Backslash" => "backslash", "RightBracket" => "bracketright",
        "Quote" => "apostrophe",
        _ => return None,
    })
}

pub fn xdg_trigger(label: &str) -> String {
    let mut out: Vec<String> = vec![];
    for p in label.split('+') {
        out.push(match p {
            "Ctrl" => "CTRL".into(),
            "Alt" => "ALT".into(),
            "Shift" => "SHIFT".into(),
            "Win" => "LOGO".into(),
            _ => {
                if let Some(k) = xdg_key(p) {
                    k.into()
                } else if p.len() == 1 {
                    p.to_lowercase()
                } else if p.starts_with("Num") && p.len() == 4 {
                    format!("KP_{}", &p[3..])
                } else {
                    p.into() // F1..F24
                }
            }
        });
    }
    out.join("+")
}

/// Windows key code plus modifiers -> the integer KDE's shortcut service uses.
pub fn qt_key(vk: u32, m: u32) -> i32 {
    let mut k: i32 = match vk {
        0x41..=0x5A | 0x30..=0x39 => vk as i32,
        0x70..=0x87 => 0x01000030 + (vk - 0x70) as i32,
        0x08 => 0x01000003, 0x09 => 0x01000001, 0x0D => 0x01000004, 0x13 => 0x01000008, 0x20 => 0x20, 0x21 => 0x01000016,
        0x22 => 0x01000017, 0x23 => 0x01000011, 0x24 => 0x01000010, 0x25 => 0x01000012, 0x26 => 0x01000013, 0x27 => 0x01000014,
        0x28 => 0x01000015, 0x2C => 0x01000009, 0x2D => 0x01000006, 0x2E => 0x01000007, 0xBA => 0x3b, 0xBB => 0x3d, 0xBC => 0x2c,
        0xBD => 0x2d, 0xBE => 0x2e, 0xBF => 0x2f, 0xC0 => 0x60, 0xDB => 0x5b, 0xDC => 0x5c, 0xDD => 0x5d, 0xDE => 0x27,
        _ => 0,
    };
    if k == 0 {
        return 0;
    }
    if m & MOD_SHIFT != 0 { k |= 0x02000000; }
    if m & MOD_CTRL != 0 { k |= 0x04000000; }
    if m & MOD_ALT != 0 { k |= 0x08000000; }
    if m & MOD_WIN != 0 { k |= 0x10000000; }
    k
}

fn gtk_accel(label: &str) -> String {
    let mut out = String::new();
    for p in label.split('+') {
        match p {
            "Ctrl" => out += "<Control>",
            "Alt" => out += "<Alt>",
            "Shift" => out += "<Shift>",
            "Win" => out += "<Super>",
            _ => {
                let t = xdg_trigger(p);
                out += &if t.len() == 1 { t.to_lowercase() } else { t };
            }
        }
    }
    out
}

/// Adds GNOME "custom shortcuts" that run this program with --do <action>.
fn gnome_shortcuts(binds: &[Bind; HK_COUNT], on: &[bool; HK_COUNT]) {
    let Some(gs) = crate::plat::which("gsettings") else { return };
    const SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys";
    const BASE: &str = "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/";
    let Ok(o) = Command::new(&gs).args(["get", SCHEMA, "custom-keybindings"]).output() else { return };
    if !o.status.success() {
        return;
    }
    let text = String::from_utf8_lossy(&o.stdout).to_string();
    let mut keep: Vec<String> = text.split('\'').enumerate().filter(|(i, _)| i % 2 == 1).map(|(_, s)| s.to_string()).filter(|s| !s.contains("/edc-")).collect();
    let exe = std::env::var("APPIMAGE").ok().filter(|s| !s.is_empty())
        .unwrap_or_else(|| std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_default());
    let actions = ["overlay", "record", "save", "shot", "replay"];
    let names = ["Show or hide", "Start or stop recording", "Save instant replay", "Screenshot", "Instant replay on/off"];
    for i in 0..HK_COUNT {
        if !on[i] {
            continue;
        }
        let path = format!("{}edc-{}/", BASE, actions[i]);
        keep.push(path.clone());
        let sch = format!("{}.custom-keybinding:{}", SCHEMA, path);
        let set = |k: &str, v: &str| {
            let _ = Command::new(&gs).args(["set", &sch, k, v]).status();
        };
        set("name", &format!("EvilDuckClip: {}", names[i]));
        set("command", &format!("'{}' --do {}", exe.replace('\'', "'\\''"), actions[i]));
        set("binding", &gtk_accel(&binds[i].label));
    }
    let list = format!("[{}]", keep.iter().map(|p| format!("'{}'", p)).collect::<Vec<_>>().join(", "));
    let _ = Command::new(&gs).args(["set", SCHEMA, "custom-keybindings", &list]).status();
}

static ROUTE: Mutex<String> = Mutex::new(String::new());

/// Asks the desktop for these keys. The desktop has the final say and may show a dialog.
pub fn wayland_hotkeys(mode: &str, custom: &[String; HK_COUNT]) -> HkResult {
    let mut binds: [Bind; HK_COUNT] = Default::default();
    let mut on = [false; HK_COUNT];
    match mode {
        "none" => return HkResult::default(),
        "custom" => {
            for i in 0..HK_COUNT {
                if let Some(b) = parse_combo(&custom[i]) {
                    binds[i] = b;
                    on[i] = true;
                }
            }
        }
        "quak" | "murphycuteboy" => {
            binds = preset(mode).unwrap();
            on = [true; HK_COUNT];
        }
        m => {
            binds = preset(if m == "ctrlshift" { "ctrlshift" } else { "shadowplay" }).unwrap();
            on = [true; HK_COUNT];
        }
    }
    let cs: Vec<CString> = (0..HK_COUNT).map(|i| CString::new(if on[i] { xdg_trigger(&binds[i].label) } else { String::new() }).unwrap()).collect();
    let ptrs: Vec<*const c_char> = cs.iter().map(|c| c.as_ptr()).collect();
    let qt: Vec<c_int> = (0..HK_COUNT).map(|i| if on[i] { qt_key(binds[i].vk, binds[i].m) } else { 0 }).collect();
    let gnome = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_uppercase().contains("GNOME");
    if gnome {
        gnome_shortcuts(&binds, &on);
    }
    unsafe { gs_set(ptrs.as_ptr(), qt.as_ptr(), (!gnome) as c_int, (!gnome) as c_int) };
    if gnome {
        *ROUTE.lock().unwrap() = "gnome".into();
    }
    HkResult { labels: std::array::from_fn(|i| if on[i] { binds[i].label.clone() } else { String::new() }), bad: vec![] }
}

/// How global shortcuts are set up ("" on X11): kde, gnome, portal, portal-pending, portal-refused ...
pub fn shortcut_status() -> String {
    if !wants_wayland_keys() {
        return String::new();
    }
    if *ROUTE.lock().unwrap() == "gnome" {
        return "gnome".into();
    }
    unsafe { std::ffi::CStr::from_ptr(gs_status()).to_string_lossy().to_string() }
}

pub fn raw_fd(f: &OwnedFd) -> i32 {
    std::os::fd::AsRawFd::as_raw_fd(f)
}
