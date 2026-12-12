//! Linux platform bits: paths, hardware, window helper process, toast, foreground program, audio sources.
use crate::appname::win_base;
use crate::x11::Query;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DATA_DIR_NAME: &str = "evilduckclip";

pub fn file_exists(p: &str) -> bool {
    std::fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

pub fn data_root() -> PathBuf {
    match std::env::var_os("XDG_DATA_HOME") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => home().join(".local").join("share"),
    }
}

pub fn is_wayland() -> bool {
    std::env::var("XDG_SESSION_TYPE").map(|v| v == "wayland").unwrap_or(false) || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

pub fn read_trim(p: &str) -> String {
    std::fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default()
}

/// Clean environment for helper programs (drops the AppImage's own variables).
pub fn clean_env(cmd: &mut Command) {
    for k in ["APPDIR", "APPIMAGE", "ARGV0", "OWD"] {
        cmd.env_remove(k);
    }
}

pub fn local_fmt(t: SystemTime, fmt: &str) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as libc::time_t).unwrap_or(0);
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        let mut buf = [0u8; 128];
        let c = std::ffi::CString::new(fmt).unwrap();
        let n = libc::strftime(buf.as_mut_ptr() as *mut libc::c_char, buf.len(), c.as_ptr(), &tm);
        String::from_utf8_lossy(&buf[..n]).to_string()
    }
}

pub fn which(name: &str) -> Option<String> {
    for d in std::env::var("PATH").unwrap_or_default().split(':') {
        let p = Path::new(d).join(name);
        if p.is_file() {
            return Some(p.to_string_lossy().to_string());
        }
    }
    None
}

// ---------------------------------------------------------------- ffmpeg lookup

pub fn own_ffmpeg_dir() -> PathBuf {
    data_root().join(DATA_DIR_NAME).join("bin")
}

pub fn find_ffmpeg() -> String {
    if let Ok(d) = std::env::var("APPDIR") {
        let c = format!("{}/usr/bin/ffmpeg", d);
        if file_exists(&c) {
            return c;
        }
    }
    if let Ok(ai) = std::env::var("APPIMAGE") {
        if let Some(d) = Path::new(&ai).parent() {
            let c = d.join("ffmpeg").to_string_lossy().to_string();
            if file_exists(&c) {
                return c;
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            let c = d.join("ffmpeg").to_string_lossy().to_string();
            if file_exists(&c) {
                return c;
            }
        }
    }
    if let Some(p) = which("ffmpeg") {
        return p;
    }
    let c = own_ffmpeg_dir().join("ffmpeg").to_string_lossy().to_string();
    if file_exists(&c) { c } else { String::new() }
}

/// Downloads a static ffmpeg build into the app's own folder (no root needed). Uses curl or wget (no TLS stack in this binary).
pub fn install_ffmpeg() -> Result<(), String> {
    let dir = own_ffmpeg_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let tmp = dir.join("ffmpeg.tar.xz");
    let url = "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-linux64-gpl.tar.xz";
    let st = if let Some(c) = which("curl") {
        Command::new(c).args(["-fsSL", "--retry", "2", "-o"]).arg(&tmp).arg(url).status()
    } else if let Some(w) = which("wget") {
        Command::new(w).args(["-q", "-O"]).arg(&tmp).arg(url).status()
    } else {
        return Err("neither curl nor wget is installed to download ffmpeg".into());
    };
    let ok = st.map(|s| s.success()).unwrap_or(false);
    if !ok {
        let _ = std::fs::remove_file(&tmp);
        return Err("download failed".into());
    }
    if which("tar").is_none() {
        return Err("the tar program is missing".into());
    }
    let out = Command::new("tar").args(["-xJf"]).arg(&tmp).arg("-C").arg(&dir)
        .args(["--wildcards", "--strip-components=2", "*/bin/ffmpeg"]).output();
    let _ = std::fs::remove_file(&tmp);
    match out {
        Ok(o) if o.status.success() => {}
        Ok(o) => return Err(format!("could not unpack: {}", String::from_utf8_lossy(&o.stderr))),
        Err(e) => return Err(e.to_string()),
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir.join("ffmpeg"), std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- hardware

pub struct Hw {
    pub gpus: Vec<String>,
    pub cpu: String,
}

fn short_vendor(v: &str) -> String {
    let l = v.to_lowercase();
    if l.contains("nvidia") {
        "NVIDIA".into()
    } else if l.contains("advanced micro") || l.contains("amd") || l.contains("ati") {
        "AMD".into()
    } else if l.contains("intel") {
        "Intel".into()
    } else {
        v.trim().to_string()
    }
}

fn glob_dir(dir: &str, f: impl Fn(&str) -> bool) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|r| r.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| f(n)).collect())
        .unwrap_or_default();
    v.sort();
    v
}

pub fn hardware() -> &'static Hw {
    static HW: OnceLock<Hw> = OnceLock::new();
    HW.get_or_init(|| {
        let mut gpus = vec![];
        let mut seen = std::collections::HashSet::new();
        for card in glob_dir("/sys/class/drm", |n| n.starts_with("card") && n[4..].chars().all(|c| c.is_ascii_digit()) && n.len() > 4) {
            let d = format!("/sys/class/drm/{}/device", card);
            let slot = std::fs::read_link(&d).ok().and_then(|p| p.file_name().map(|s| s.to_string_lossy().to_string())).unwrap_or(d.clone());
            if !seen.insert(slot.clone()) {
                continue;
            }
            let vendor = match read_trim(&format!("{}/vendor", d)).as_str() {
                "0x10de" => "NVIDIA",
                "0x1002" => "AMD",
                "0x8086" => "Intel",
                _ => "",
            };
            let mut name = String::new();
            if let Some(p) = which("lspci") {
                if let Ok(o) = Command::new(p).args(["-s", &slot, "-mm"]).output() {
                    let s = String::from_utf8_lossy(&o.stdout).to_string();
                    let f: Vec<&str> = s.split('"').collect();
                    if f.len() >= 6 {
                        let mut dev = f[5].to_string();
                        if let (Some(i), Some(j)) = (dev.find('['), dev.rfind(']')) {
                            if j > i {
                                dev = dev[i + 1..j].to_string();
                            }
                        }
                        let mut v = short_vendor(f[3]);
                        if v.is_empty() {
                            v = vendor.to_string();
                        }
                        name = format!("{} {}", v, dev).trim().to_string();
                    }
                }
            }
            if name.is_empty() {
                name = vendor.to_string();
            }
            if name.is_empty() {
                name = "Graphics card".into();
            }
            gpus.push(name);
        }
        let mut cpu = String::new();
        for line in read_trim("/proc/cpuinfo").lines() {
            if line.starts_with("model name") {
                if let Some(i) = line.find(':') {
                    cpu = line[i + 1..].split_whitespace().collect::<Vec<_>>().join(" ");
                }
                break;
            }
        }
        Hw { gpus, cpu }
    })
}

fn edid_names() -> HashMap<String, String> {
    let mut m = HashMap::new();
    for d in glob_dir("/sys/class/drm", |n| n.starts_with("card") && n.contains('-')) {
        let Ok(b) = std::fs::read(format!("/sys/class/drm/{}/edid", d)) else { continue };
        if b.len() < 128 {
            continue;
        }
        let mut model = String::new();
        for off in [54usize, 72, 90, 108] {
            if b[off] == 0 && b[off + 1] == 0 && b[off + 2] == 0 && b[off + 3] == 0xFC {
                let s = String::from_utf8_lossy(&b[off + 5..off + 18]).to_string();
                model = s.split('\n').next().unwrap_or("").trim().to_string();
                break;
            }
        }
        let conn = d.splitn(2, '-').nth(1).unwrap_or("").to_string();
        if !model.is_empty() {
            m.insert(conn, model);
        }
    }
    m
}

fn edid_model_for(m: &HashMap<String, String>, conn: &str) -> String {
    if let Some(v) = m.get(conn) {
        return v.clone();
    }
    for (k, v) in m {
        if k.replace("-A-", "-") == conn {
            return v.clone();
        }
    }
    String::new()
}

// ---------------------------------------------------------------- X11 queries

pub fn xq() -> Option<&'static Query> {
    static Q: OnceLock<Option<Query>> = OnceLock::new();
    Q.get_or_init(|| if is_wayland() { None } else { Query::open() }).as_ref()
}

type MonCache = (Option<Instant>, Vec<[i32; 4]>, Vec<String>);
fn mon_cache() -> &'static Mutex<MonCache> {
    static M: OnceLock<Mutex<MonCache>> = OnceLock::new();
    M.get_or_init(|| Mutex::new((None, vec![], vec![])))
}

fn refresh_monitors() {
    let mut c = mon_cache().lock().unwrap();
    if let Some(t) = c.0 {
        if t.elapsed() < Duration::from_secs(4) && !c.1.is_empty() {
            return;
        }
    }
    c.0 = Some(Instant::now());
    let Some(q) = xq() else {
        c.1 = vec![[0, 0, 1920, 1080]];
        c.2 = vec!["Screen".into()];
        return;
    };
    let mons = q.monitors();
    let edid = edid_names();
    let mut rects = vec![];
    let mut names = vec![];
    for (i, (x, y, w, h, conn)) in mons.iter().enumerate() {
        rects.push([*x, *y, *w, *h]);
        let model = edid_model_for(&edid, conn);
        let label = if !model.is_empty() && !conn.is_empty() {
            format!("{} ({})", model, conn)
        } else if conn.is_empty() {
            format!("Display {}", i + 1)
        } else {
            conn.clone()
        };
        names.push(format!("{} - {}x{}", label, w, h));
    }
    c.1 = rects;
    c.2 = names;
}

pub fn monitor_rects() -> Vec<[i32; 4]> {
    refresh_monitors();
    mon_cache().lock().unwrap().1.clone()
}

pub fn monitor_names() -> Vec<String> {
    if is_wayland() {
        return vec!["Chosen in your desktop's share window".into()];
    }
    refresh_monitors();
    mon_cache().lock().unwrap().2.clone()
}

pub fn monitor_count() -> usize {
    if is_wayland() {
        return 1;
    }
    monitor_rects().len().max(1)
}

pub fn process_alive(pid: u32) -> bool {
    pid != 0 && Path::new(&format!("/proc/{}", pid)).exists()
}

fn program_path(pid: i32) -> String {
    let exe = std::fs::read_link(format!("/proc/{}/exe", pid)).map(|p| p.to_string_lossy().trim_end_matches(" (deleted)").to_string()).unwrap_or_default();
    if exe.is_empty() {
        return exe;
    }
    let base = win_base(&exe).to_lowercase();
    if base.starts_with("wine") || base.contains("proton") || base == "pressure-vessel-wrap" {
        if let Ok(b) = std::fs::read(format!("/proc/{}/cmdline", pid)) {
            for arg in b.split(|c| *c == 0) {
                let a = String::from_utf8_lossy(arg).to_string();
                if a.to_lowercase().ends_with(".exe") {
                    return a;
                }
            }
        }
    }
    exe
}

pub struct Fg {
    pub hwnd: u32,
    pub path: String,
    pub pid: u32,
    pub is_self: bool,
}

pub fn foreground() -> Fg {
    let none = Fg { hwnd: 0, path: String::new(), pid: 0, is_self: false };
    if is_wayland() {
        let (p, id) = wayland_game();
        if !p.is_empty() {
            return Fg { hwnd: 1, path: p, pid: id, is_self: false };
        }
        return none;
    }
    let Some(q) = xq() else { return none };
    let Some(a) = q.active() else { return none };
    let me = std::process::id() as i32;
    if a.pid == me || (a.pid > 0 && (a.pid == UI_PID.load(Ordering::Relaxed) || a.pid == TOAST_PID.load(Ordering::Relaxed))) {
        return Fg { hwnd: a.win, path: String::new(), pid: a.pid as u32, is_self: true };
    }
    let mut path = if a.pid > 0 { program_path(a.pid) } else { String::new() };
    if path.is_empty() && !a.class.is_empty() {
        path = format!("/{}", a.class.to_lowercase());
    }
    Fg { hwnd: a.win, path, pid: a.pid.max(0) as u32, is_self: false }
}

pub fn window_region(hwnd: u32) -> Option<(i32, i32, i32, i32)> {
    let (x, y, w, h) = xq()?.region(hwnd)?;
    if w < 64 || h < 64 {
        return None;
    }
    Some((x, y, w, h))
}

// ---------------------------------------------------------------- Steam (game names, Wayland game detection)

fn steam_libraries() -> Vec<PathBuf> {
    let h = home();
    let roots = [h.join(".local/share/Steam"), h.join(".steam/steam"), h.join(".var/app/com.valvesoftware.Steam/.local/share/Steam")];
    let mut libs = vec![];
    for r in roots {
        libs.push(r.join("steamapps"));
        if let Ok(b) = std::fs::read_to_string(r.join("steamapps/libraryfolders.vdf")) {
            for line in b.lines() {
                let f: Vec<&str> = line.trim().split('"').collect();
                if f.len() >= 4 && f[1] == "path" {
                    libs.push(Path::new(f[3]).join("steamapps"));
                }
            }
        }
    }
    libs
}

fn steam_names() -> &'static Mutex<HashMap<String, String>> {
    static M: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn steam_game_name(id: &str) -> String {
    if let Some(n) = steam_names().lock().unwrap().get(id) {
        return n.clone();
    }
    let mut name = String::new();
    for lib in steam_libraries() {
        let Ok(b) = std::fs::read_to_string(lib.join(format!("appmanifest_{}.acf", id))) else { continue };
        for line in b.lines() {
            let f: Vec<&str> = line.trim().split('"').collect();
            if f.len() >= 4 && f[1] == "name" {
                name = f[3].to_string();
                break;
            }
        }
        if !name.is_empty() {
            break;
        }
    }
    steam_names().lock().unwrap().insert(id.to_string(), name.clone());
    name
}

fn steam_cache() -> &'static Mutex<(Option<Instant>, String, u32)> {
    static M: OnceLock<Mutex<(Option<Instant>, String, u32)>> = OnceLock::new();
    M.get_or_init(|| Mutex::new((None, String::new(), 0)))
}

pub fn wayland_game() -> (String, u32) {
    {
        let c = steam_cache().lock().unwrap();
        if let Some(t) = c.0 {
            if t.elapsed() < Duration::from_secs(4) {
                return if c.1.is_empty() { (String::new(), 0) } else { (format!("/steam/{}", c.1), c.2) };
            }
        }
    }
    let (mut fid, mut fpid) = (String::new(), 0u32);
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(p) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let Ok(b) = std::fs::read(format!("/proc/{}/cmdline", p)) else { continue };
        if !b.windows(6).any(|w| w == b"reaper") {
            continue;
        }
        for kv in b.split(|c| *c == 0) {
            if let Some(id) = kv.strip_prefix(b"AppId=") {
                let id = String::from_utf8_lossy(id).to_string();
                if !id.is_empty() && id != "0" {
                    fid = id;
                    fpid = p;
                }
                break;
            }
        }
        if !fid.is_empty() {
            break;
        }
    }
    *steam_cache().lock().unwrap() = (Some(Instant::now()), fid.clone(), fpid);
    if fid.is_empty() { (String::new(), 0) } else { (format!("/steam/{}", fid), fpid) }
}

// ---------------------------------------------------------------- desktop entries (friendly program names)

fn desktop_names() -> &'static HashMap<String, String> {
    static M: OnceLock<HashMap<String, String>> = OnceLock::new();
    M.get_or_init(|| {
        let mut names = HashMap::new();
        let h = home();
        let dirs = [
            "/usr/share/applications".to_string(), "/usr/local/share/applications".to_string(),
            "/var/lib/snapd/desktop/applications".to_string(), "/var/lib/flatpak/exports/share/applications".to_string(),
            h.join(".local/share/applications").to_string_lossy().to_string(),
            h.join(".local/share/flatpak/exports/share/applications").to_string_lossy().to_string(),
        ];
        for d in dirs {
            for f in glob_dir(&d, |n| n.ends_with(".desktop")) {
                let Ok(b) = std::fs::read_to_string(format!("{}/{}", d, f)) else { continue };
                let (mut name, mut execl, mut in_entry) = (String::new(), String::new(), false);
                for line in b.lines() {
                    let line = line.trim();
                    if line.starts_with('[') {
                        in_entry = line == "[Desktop Entry]";
                        continue;
                    }
                    if !in_entry {
                        continue;
                    }
                    if let Some(v) = line.strip_prefix("Name=") {
                        if name.is_empty() {
                            name = v.to_string();
                        }
                    } else if let Some(v) = line.strip_prefix("Exec=") {
                        if execl.is_empty() {
                            execl = v.to_string();
                        }
                    }
                }
                if name.is_empty() || execl.is_empty() {
                    continue;
                }
                for tok in execl.split_whitespace() {
                    if tok == "env" || tok.contains('=') || tok.starts_with('%') || tok == "flatpak" || tok == "run" || tok.starts_with("--") {
                        continue;
                    }
                    let key = win_base(tok.trim_matches('"')).to_lowercase();
                    names.entry(key).or_insert(name.clone());
                    break;
                }
            }
        }
        names
    })
}

pub fn version_strings(path: &str) -> (String, String) {
    if let Some(id) = path.strip_prefix("/steam/") {
        return (steam_game_name(id), String::new());
    }
    (desktop_names().get(&win_base(path).to_lowercase()).cloned().unwrap_or_default(), String::new())
}

// ---------------------------------------------------------------- window helper process

pub static UI_PID: AtomicI32 = AtomicI32::new(0);
pub static TOAST_PID: AtomicI32 = AtomicI32::new(0);
static UI_MAX: AtomicBool = AtomicBool::new(false);

struct UiProc {
    pid: i32,
    stdin: std::process::ChildStdin,
}

fn ui_slot() -> &'static Mutex<Option<UiProc>> {
    static M: OnceLock<Mutex<Option<UiProc>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(None))
}

pub fn ui_binary() -> String {
    if let Ok(d) = std::env::var("APPDIR") {
        let c = format!("{}/usr/bin/evilduckclip-ui", d);
        if file_exists(&c) {
            return c;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            let c = d.join("evilduckclip-ui").to_string_lossy().to_string();
            if file_exists(&c) {
                return c;
            }
        }
    }
    which("evilduckclip-ui").unwrap_or_default()
}

/// The window program: the native one (evilduckclip-gui) when present, else the older web-view helper.
pub fn gui_binary() -> String {
    let mut dirs: Vec<std::path::PathBuf> = vec![];
    if let Ok(d) = std::env::var("APPDIR") {
        dirs.push(std::path::PathBuf::from(d).join("usr/bin"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            dirs.push(d.to_path_buf());
        }
    }
    for d in dirs {
        let c = d.join("evilduckclip-gui").to_string_lossy().to_string();
        if file_exists(&c) {
            return c;
        }
    }
    which("evilduckclip-gui").unwrap_or_else(ui_binary)
}

pub fn ui_open(url: &str, w: u32, h: u32, on_closed: impl Fn() + Send + Sync + 'static + Clone) {
    let bin = gui_binary();
    if bin.is_empty() {
        crate::app::app().set_err("the window helper (evilduckclip-ui) was not found next to the program");
        std::thread::spawn(on_closed);
        return;
    }
    let mut cmd = Command::new(&bin);
    cmd.args(["--ui", url, &w.to_string(), &h.to_string()]).stdin(Stdio::piped()).stdout(Stdio::piped());
    clean_env(&mut cmd);
    let mut child: Child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            crate::app::app().set_err(&format!("could not start the window: {}", e));
            std::thread::spawn(on_closed);
            return;
        }
    };
    let pid = child.id() as i32;
    let stdin = child.stdin.take().unwrap();
    let out = child.stdout.take().unwrap();
    UI_PID.store(pid, Ordering::Relaxed);
    *ui_slot().lock().unwrap() = Some(UiProc { pid, stdin });
    std::thread::Builder::new().stack_size(128 * 1024).spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            match line.trim() {
                "maxed 1" => UI_MAX.store(true, Ordering::Relaxed),
                "maxed 0" => UI_MAX.store(false, Ordering::Relaxed),
                _ => {}
            }
        }
    }).ok();
    std::thread::Builder::new().stack_size(128 * 1024).spawn(move || {
        let _ = child.wait();
        {
            let mut s = ui_slot().lock().unwrap();
            if s.as_ref().map(|u| u.pid) == Some(pid) {
                *s = None;
            }
        }
        if UI_PID.load(Ordering::Relaxed) == pid {
            UI_PID.store(0, Ordering::Relaxed);
        }
        UI_MAX.store(false, Ordering::Relaxed);
        on_closed();
    }).ok();
}

pub fn ui_send(line: &str) {
    if let Some(u) = ui_slot().lock().unwrap().as_mut() {
        let _ = writeln!(u.stdin, "{}", line);
        let _ = u.stdin.flush();
    }
}

pub fn ui_maximized() -> bool {
    UI_MAX.load(Ordering::Relaxed)
}

pub fn ui_resize(edge: &str) {
    if ["n", "s", "e", "w", "ne", "nw", "se", "sw"].contains(&edge) {
        ui_send(&format!("resize {}", edge));
    }
}

// ---------------------------------------------------------------- toast, sounds, opening files

pub fn show_indicator(text: &str, kind: &str) {
    let bin = ui_binary();
    if bin.is_empty() {
        return;
    }
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap();
    let old = TOAST_PID.swap(0, Ordering::Relaxed);
    if old > 0 {
        unsafe { libc::kill(old, libc::SIGKILL) };
    }
    let mut cmd = Command::new(&bin);
    cmd.args(["--toast", kind, text]).env("GDK_BACKEND", "x11");
    let Ok(mut child) = cmd.spawn() else { return };
    let pid = child.id() as i32;
    TOAST_PID.store(pid, Ordering::Relaxed);
    let text = text.to_string();
    std::thread::Builder::new().stack_size(128 * 1024).spawn(move || {
        let st = child.wait();
        let _ = TOAST_PID.compare_exchange(pid, 0, Ordering::Relaxed, Ordering::Relaxed);
        if let Ok(s) = st {
            if !s.success() && s.signal().is_none() {
                // no X display to draw on: use the desktop's own notification
                if let Some(p) = which("notify-send") {
                    let _ = Command::new(p).args(["-a", "EvilDuckClip", "EvilDuckClip", &text]).status();
                }
            }
        }
    }).ok();
}

pub fn open_path(p: &str) {
    let mut c = Command::new("xdg-open");
    c.arg(p).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    clean_env(&mut c);
    if let Ok(mut ch) = c.spawn() {
        std::thread::spawn(move || {
            let _ = ch.wait();
        });
    }
}

pub fn open_folder(dir: &str) {
    let _ = std::fs::create_dir_all(dir);
    open_path(dir);
}

pub fn beep(freq: u32) {
    let id = if freq > 900 { "complete" } else if freq < 400 { "dialog-error" } else { "message" };
    std::thread::spawn(move || {
        if let Some(p) = which("canberra-gtk-play") {
            let _ = Command::new(p).args(["-i", id]).status();
            return;
        }
        if let Some(p) = which("paplay") {
            for f in [format!("/usr/share/sounds/freedesktop/stereo/{}.oga", id), "/usr/share/sounds/freedesktop/stereo/bell.oga".to_string()] {
                if Path::new(&f).exists() {
                    let _ = Command::new(p).arg(f).status();
                    return;
                }
            }
        }
    });
}

pub fn pulse_sources() -> Vec<String> {
    let mut list = vec![];
    if let Some(p) = which("pactl") {
        let mut c = Command::new(p);
        c.args(["list", "short", "sources"]);
        clean_env(&mut c);
        if let Ok(o) = c.output() {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                let f: Vec<&str> = line.split('\t').collect();
                if f.len() >= 2 && !f[1].trim().is_empty() {
                    list.push(f[1].trim().to_string());
                }
            }
        }
    }
    if list.is_empty() {
        list.push("default".into());
    }
    list
}

pub fn vaapi_device() -> String {
    if let Ok(d) = std::env::var("EVILDUCKCLIP_VAAPI_DEVICE") {
        if !d.is_empty() {
            return d;
        }
    }
    glob_dir("/dev/dri", |n| n.starts_with("renderD")).first().map(|n| format!("/dev/dri/{}", n)).unwrap_or_default()
}

/// Stops ffmpeg processes left behind by an earlier run that crashed.
pub fn reap_strays(seg_dir: &str) {
    let me = std::process::id();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        if pid == me {
            continue;
        }
        let Ok(b) = std::fs::read(format!("/proc/{}/cmdline", pid)) else { continue };
        if !b.windows(6).any(|w| w == b"ffmpeg") {
            continue;
        }
        if let Ok(cwd) = std::fs::read_link(format!("/proc/{}/cwd", pid)) {
            if cwd.to_string_lossy() == seg_dir {
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            }
        }
    }
}

/// Lower the priority of a freshly spawned ffmpeg so the game keeps its frames.
pub fn nice_child(cmd: &mut Command) {
    unsafe {
        cmd.pre_exec(|| {
            libc::setpriority(libc::PRIO_PROCESS, 0, 10);
            Ok(())
        });
    }
}

pub fn kill_pid(pid: i32) {
    if pid > 0 {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}

/// Windows only needs this to keep a console window from flashing; nothing to do here.
pub fn hide_window(_cmd: &mut Command) {}

/// Windows puts ffmpeg in a job that dies with this program; nothing to do here.
pub fn after_start(_pid: u32) {}

extern "C" {
    fn gs_loop_start();
    fn gs_tray_start(a32: *const u8, a64: *const u8);
    fn gs_tray_stop();
    fn gs_tray_ok() -> std::os::raw::c_int;
}

/// A StatusNotifierItem (KDE Plasma's tray, and most others). Without a tray host nothing is shown and
/// `tray_available()` stays false, so minimise keeps behaving the old way.
pub fn tray_start() {
    static A32: &[u8] = include_bytes!("../assets/tray32.argb");
    static A64: &[u8] = include_bytes!("../assets/tray64.argb");
    unsafe {
        gs_loop_start();
        gs_tray_start(A32.as_ptr(), A64.as_ptr());
    }
}

pub fn tray_available() -> bool {
    unsafe { gs_tray_ok() != 0 }
}

pub fn tray_remove() {
    unsafe { gs_tray_stop() }
}

/// Called by the tray code when the icon is clicked or a menu entry is chosen.
#[no_mangle]
pub extern "C" fn goTray(id: std::os::raw::c_int) {
    crate::app::app().tray_action(id as u32);
}
