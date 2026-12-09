//! Windows platform layer: same public surface as plat.rs (Linux).
//! NOTE: written without being able to compile for Windows in the authoring sandbox. See WINDOWS_NOTES.md.
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HWND, LPARAM, POINT, RECT, SYSTEMTIME};
use windows_sys::Win32::Graphics::Gdi::{
    ClientToScreen, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    DISPLAY_DEVICEW,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileTimeToLocalFileTime, GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA,
    PROCESS_TERMINATE,
};
use windows_sys::Win32::System::Time::FileTimeToSystemTime;
use windows_sys::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, IsIconic, IsWindow, SM_CMONITORS,
};

pub const DATA_DIR_NAME: &str = "EvilDuckClip";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MONITORINFOF_PRIMARY: u32 = 1;
const MONITOR_DEFAULTTONEAREST: u32 = 2;

pub fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_w(a: &[u16]) -> String {
    let n = a.iter().position(|&c| c == 0).unwrap_or(a.len());
    String::from_utf16_lossy(&a[..n])
}

pub fn file_exists(p: &str) -> bool {
    std::fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

pub fn home() -> PathBuf {
    std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

pub fn data_root() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => std::env::temp_dir(),
    }
}

pub fn is_wayland() -> bool {
    false
}

pub fn read_trim(p: &str) -> String {
    std::fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default()
}

pub fn clean_env(_cmd: &mut Command) {}

/// Child programs run without a console window.
pub fn hide_window(cmd: &mut Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
    // Make child programs DPI-aware. Without this gdigrab on a scaled display (125%, 150%...) captures a
    // shrunken, stretched desktop: blurry, low-resolution clips.
    cmd.env("__COMPAT_LAYER", "HighDpiAware");
}

pub fn kill_pid(pid: i32) {
    if pid <= 0 {
        return;
    }
    // taskkill also ends anything the process started
    let mut c = Command::new("taskkill");
    c.args(["/PID", &pid.to_string(), "/T", "/F"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    hide_window(&mut c);
    let _ = c.status();
}

// ---------------------------------------------------------------- time

fn systemtime_to_local(t: SystemTime) -> SYSTEMTIME {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let ticks = (secs + 11_644_473_600) * 10_000_000;
    let ft = FILETIME { dwLowDateTime: (ticks & 0xFFFF_FFFF) as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut local = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe {
        if FileTimeToLocalFileTime(&ft, &mut local) == 0 || FileTimeToSystemTime(&local, &mut st) == 0 {
            GetLocalTime(&mut st);
        }
    }
    st
}

/// A small strftime: %Y %m %d %H %M %S %b and %-d.
pub fn local_fmt(t: SystemTime, fmt: &str) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let st = systemtime_to_local(t);
    let mut out = String::new();
    let mut it = fmt.chars().peekable();
    while let Some(c) = it.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('Y') => out += &format!("{:04}", st.wYear),
            Some('m') => out += &format!("{:02}", st.wMonth),
            Some('d') => out += &format!("{:02}", st.wDay),
            Some('H') => out += &format!("{:02}", st.wHour),
            Some('M') => out += &format!("{:02}", st.wMinute),
            Some('S') => out += &format!("{:02}", st.wSecond),
            Some('b') => out += MONTHS[(st.wMonth as usize).clamp(1, 12) - 1],
            Some('-') => {
                if it.next() == Some('d') {
                    out += &st.wDay.to_string();
                }
            }
            Some('%') => out.push('%'),
            Some(o) => {
                out.push('%');
                out.push(o);
            }
            None => out.push('%'),
        }
    }
    out
}

pub fn which(name: &str) -> Option<String> {
    let exts: Vec<String> = if Path::new(name).extension().is_some() {
        vec![String::new()]
    } else {
        vec![".exe".into(), ".cmd".into(), ".bat".into()]
    };
    for d in std::env::var("PATH").unwrap_or_default().split(';') {
        if d.is_empty() {
            continue;
        }
        for e in &exts {
            let p = Path::new(d).join(format!("{}{}", name, e));
            if p.is_file() {
                return Some(p.to_string_lossy().to_string());
            }
        }
    }
    None
}

// ---------------------------------------------------------------- ffmpeg lookup / install

pub fn own_ffmpeg_dir() -> PathBuf {
    data_root().join(DATA_DIR_NAME).join("bin")
}

pub fn find_ffmpeg() -> String {
    if let Some(p) = which("ffmpeg") {
        return p;
    }
    let c = own_ffmpeg_dir().join("ffmpeg.exe").to_string_lossy().to_string();
    if file_exists(&c) {
        return c;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            let c = d.join("ffmpeg.exe").to_string_lossy().to_string();
            if file_exists(&c) {
                return c;
            }
        }
    }
    let local = data_root();
    let link = local.join("Microsoft").join("WinGet").join("Links").join("ffmpeg.exe");
    if link.is_file() {
        return link.to_string_lossy().to_string();
    }
    // winget keeps packages in per-package folders
    fn walk(dir: &Path, depth: u32) -> Option<PathBuf> {
        if depth > 6 {
            return None;
        }
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                if let Some(f) = walk(&p, depth + 1) {
                    return Some(f);
                }
            } else if e.file_name().to_string_lossy().eq_ignore_ascii_case("ffmpeg.exe") {
                return Some(p);
            }
        }
        None
    }
    walk(&local.join("Microsoft").join("WinGet").join("Packages"), 0).map(|p| p.to_string_lossy().to_string()).unwrap_or_default()
}

fn powershell(script: &str) -> (String, bool) {
    let mut c = Command::new("powershell");
    c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script]).stdin(Stdio::null());
    hide_window(&mut c);
    match c.output() {
        Ok(o) => (format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)), o.status.success()),
        Err(e) => (e.to_string(), false),
    }
}

/// winget first, then a direct download into the app's own folder (PowerShell does the TLS and the unzip).
pub fn install_ffmpeg() -> Result<(), String> {
    if which("winget").is_some() {
        let mut c = Command::new("winget");
        c.args(["install", "--id", "Gyan.FFmpeg", "-e", "--accept-source-agreements", "--accept-package-agreements"])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        hide_window(&mut c);
        let _ = c.status();
        if !find_ffmpeg().is_empty() {
            return Ok(());
        }
    }
    let dir = own_ffmpeg_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let d = dir.to_string_lossy().to_string().replace('\'', "''");
    let script = format!(
        "$ErrorActionPreference='Stop'; [Net.ServicePointManager]::SecurityProtocol=[Net.SecurityProtocolType]::Tls12; \
         $z=Join-Path '{d}' 'ffmpeg.zip'; \
         Invoke-WebRequest -UseBasicParsing -Uri 'https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip' -OutFile $z; \
         Add-Type -AssemblyName System.IO.Compression.FileSystem; \
         $a=[IO.Compression.ZipFile]::OpenRead($z); \
         try {{ $e=$a.Entries | Where-Object {{ $_.FullName -like '*/bin/ffmpeg.exe' }} | Select-Object -First 1; \
         if (-not $e) {{ throw 'ffmpeg.exe was not found in the download' }}; \
         [IO.Compression.ZipFileExtensions]::ExtractToFile($e, (Join-Path '{d}' 'ffmpeg.exe'), $true) }} finally {{ $a.Dispose() }}; \
         Remove-Item $z -Force"
    );
    let (out, ok) = powershell(&script);
    if ok && file_exists(&dir.join("ffmpeg.exe").to_string_lossy()) {
        Ok(())
    } else {
        Err(format!("download failed: {}", out.trim()))
    }
}

// ---------------------------------------------------------------- hardware

pub struct Hw {
    pub gpus: Vec<String>,
    pub cpu: String,
}

fn ps_lines(script: &str) -> Vec<String> {
    let (o, ok) = powershell(script);
    if !ok {
        return vec![];
    }
    o.replace('\r', "").lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()
}

pub fn hardware() -> &'static Hw {
    static HW: OnceLock<Hw> = OnceLock::new();
    HW.get_or_init(|| {
        let gpus = ps_lines("Get-CimInstance Win32_VideoController | ForEach-Object { $_.Name }");
        let cpu = ps_lines("Get-CimInstance Win32_Processor | ForEach-Object { $_.Name }")
            .first()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        Hw { gpus, cpu }
    })
}

// ---------------------------------------------------------------- DPI, monitors

/// Per-monitor DPI awareness: every coordinate below is a real pixel, like the screen grabber sees.
pub fn enable_dpi_aware() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

unsafe extern "system" fn enum_cb(hm: HMONITOR, _hdc: HDC, _rc: *mut RECT, lp: LPARAM) -> i32 {
    let v = &mut *(lp as *mut Vec<HMONITOR>);
    v.push(hm);
    1
}

fn monitors() -> Vec<HMONITOR> {
    let mut v: Vec<HMONITOR> = vec![];
    unsafe {
        EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(enum_cb), &mut v as *mut Vec<HMONITOR> as LPARAM);
    }
    v
}

fn mon_info(hm: HMONITOR) -> Option<MONITORINFOEXW> {
    let mut mi: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let ok = unsafe { GetMonitorInfoW(hm, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO) };
    if ok == 0 { None } else { Some(mi) }
}

pub fn monitor_rects() -> Vec<[i32; 4]> {
    let mut out = vec![];
    for hm in monitors() {
        if let Some(mi) = mon_info(hm) {
            let r = mi.monitorInfo.rcMonitor;
            out.push([r.left, r.top, r.right - r.left, r.bottom - r.top]);
        }
    }
    if out.is_empty() {
        out.push([0, 0, 1920, 1080]);
    }
    out
}

pub fn monitor_names() -> Vec<String> {
    static CACHE: Mutex<Option<(Instant, Vec<String>)>> = Mutex::new(None);
    if let Some((t, v)) = CACHE.lock().unwrap().as_ref() {
        if t.elapsed() < Duration::from_secs(5) {
            return v.clone();
        }
    }
    let mut names = vec![];
    for (i, hm) in monitors().into_iter().enumerate() {
        let Some(mi) = mon_info(hm) else { continue };
        let mut dd: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
        dd.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
        let mut model = String::new();
        if unsafe { EnumDisplayDevicesW(mi.szDevice.as_ptr(), 0, &mut dd, 0) } != 0 {
            model = from_w(&dd.DeviceString).trim().to_string();
        }
        if model.is_empty() || model.eq_ignore_ascii_case("Generic PnP Monitor") || model.eq_ignore_ascii_case("Generic Monitor") {
            model = format!("Display {}", i + 1);
        }
        let r = mi.monitorInfo.rcMonitor;
        let mut label = format!("{} - {}x{}", model, r.right - r.left, r.bottom - r.top);
        if mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0 {
            label += " (main)";
        }
        names.push(label);
    }
    if names.is_empty() {
        names.push("Display 1".into());
    }
    *CACHE.lock().unwrap() = Some((Instant::now(), names.clone()));
    names
}

pub fn monitor_count() -> usize {
    let n = unsafe { GetSystemMetrics(SM_CMONITORS) };
    if n < 1 { 1 } else { n as usize }
}

// ---------------------------------------------------------------- foreground program

pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code);
        CloseHandle(h);
        ok != 0 && code == 259 // STILL_ACTIVE
    }
}

pub struct Fg {
    pub hwnd: u32,
    pub path: String,
    pub pid: u32,
    pub is_self: bool,
}

pub fn foreground() -> Fg {
    let none = Fg { hwnd: 0, path: String::new(), pid: 0, is_self: false };
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return none;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return none;
        }
        let id = hwnd as usize as u32;
        let me = std::process::id();
        if pid == me || pid as i32 == UI_PID.load(Ordering::Relaxed) || pid as i32 == TOAST_PID.load(Ordering::Relaxed) {
            return Fg { hwnd: id, path: String::new(), pid, is_self: true };
        }
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return Fg { hwnd: id, path: String::new(), pid, is_self: false };
        }
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n);
        CloseHandle(h);
        if ok == 0 {
            return Fg { hwnd: id, path: String::new(), pid, is_self: false };
        }
        Fg { hwnd: id, path: String::from_utf16_lossy(&buf[..n as usize]), pid, is_self: false }
    }
}

/// The drawing area of a window in virtual-screen pixels (x, y, width, height).
pub fn window_region(hwnd: u32) -> Option<(i32, i32, i32, i32)> {
    let h = hwnd as usize as HWND;
    unsafe {
        if h.is_null() || IsWindow(h) == 0 || IsIconic(h) != 0 {
            return None;
        }
        let mut cr: RECT = std::mem::zeroed();
        if GetClientRect(h, &mut cr) == 0 {
            return None;
        }
        let mut pt = POINT { x: 0, y: 0 };
        if ClientToScreen(h, &mut pt) == 0 {
            return None;
        }
        let (ww, hh) = ((cr.right - cr.left) & !1, (cr.bottom - cr.top) & !1);
        if ww < 64 || hh < 64 {
            return None;
        }
        Some((pt.x, pt.y, ww, hh))
    }
}

/// Index of the monitor (in enumeration order) that contains the point.
pub fn monitor_index_at(x: i32, y: i32) -> usize {
    for (i, r) in monitor_rects().iter().enumerate() {
        if x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3] {
            return i;
        }
    }
    0
}

pub fn steam_game_name(_id: &str) -> String {
    String::new()
}

/// ProductName and FileDescription from the program's version resource.
pub fn version_strings(path: &str) -> (String, String) {
    let p = w(path);
    unsafe {
        let mut handle = 0u32;
        let size = GetFileVersionInfoSizeW(p.as_ptr(), &mut handle);
        if size == 0 {
            return Default::default();
        }
        let mut data = vec![0u8; size as usize];
        if GetFileVersionInfoW(p.as_ptr(), 0, size, data.as_mut_ptr() as *mut _) == 0 {
            return Default::default();
        }
        let query = |sub: &str| -> Option<(*mut std::ffi::c_void, u32)> {
            let q = w(sub);
            let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
            let mut len = 0u32;
            if VerQueryValueW(data.as_ptr() as *const _, q.as_ptr(), &mut ptr, &mut len) == 0 || ptr.is_null() || len == 0 {
                None
            } else {
                Some((ptr, len))
            }
        };
        let text = |block: &str, field: &str| -> String {
            match query(&format!("\\StringFileInfo\\{}\\{}", block, field)) {
                Some((ptr, len)) => {
                    let s = std::slice::from_raw_parts(ptr as *const u16, len as usize);
                    from_w(s).trim().to_string()
                }
                None => String::new(),
            }
        };
        let mut blocks: Vec<String> = vec!["040904b0".into(), "040904e4".into(), "000004b0".into()];
        if let Some((ptr, len)) = query("\\VarFileInfo\\Translation") {
            if len >= 4 {
                let t = std::slice::from_raw_parts(ptr as *const u16, 2);
                blocks.insert(0, format!("{:04x}{:04x}", t[0], t[1]));
            }
        }
        let (mut product, mut desc) = (String::new(), String::new());
        for b in &blocks {
            if product.is_empty() {
                product = text(b, "ProductName");
            }
            if desc.is_empty() {
                desc = text(b, "FileDescription");
            }
        }
        (product, desc)
    }
}

pub fn wayland_game() -> (String, u32) {
    (String::new(), 0)
}

// ---------------------------------------------------------------- window helper process (this same exe, run with --ui / --toast)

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
    std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_default()
}

pub fn ui_open(url: &str, wd: u32, ht: u32, on_closed: impl Fn() + Send + Sync + 'static + Clone) {
    let bin = ui_binary();
    let mut cmd = Command::new(&bin);
    cmd.args(["--ui", url, &wd.to_string(), &ht.to_string()]).stdin(Stdio::piped()).stdout(Stdio::piped());
    hide_window(&mut cmd);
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

pub fn show_indicator(text: &str, kind: &str) {
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap();
    let old = TOAST_PID.swap(0, Ordering::Relaxed);
    if old > 0 {
        kill_pid(old);
    }
    let mut cmd = Command::new(ui_binary());
    cmd.args(["--toast", kind, text]);
    hide_window(&mut cmd);
    let Ok(mut child) = cmd.spawn() else { return };
    let pid = child.id() as i32;
    TOAST_PID.store(pid, Ordering::Relaxed);
    std::thread::Builder::new().stack_size(128 * 1024).spawn(move || {
        let _ = child.wait();
        let _ = TOAST_PID.compare_exchange(pid, 0, Ordering::Relaxed, Ordering::Relaxed);
    }).ok();
}

pub fn open_path(p: &str) {
    let mut c = Command::new("rundll32.exe");
    c.args(["url.dll,FileProtocolHandler", p]);
    hide_window(&mut c);
    let _ = c.spawn();
}

pub fn open_folder(dir: &str) {
    let _ = std::fs::create_dir_all(dir);
    let _ = Command::new("explorer.exe").arg(dir).spawn();
}

pub fn beep(freq: u32) {
    let (f, ms) = (freq, if freq > 900 { 90 } else if freq < 400 { 220 } else { 110 });
    std::thread::spawn(move || unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::Beep(f, ms);
    });
}

/// DirectShow audio capture devices, as ffmpeg lists them.
pub fn pulse_sources() -> Vec<String> {
    let ff = find_ffmpeg();
    if ff.is_empty() {
        return vec![];
    }
    let mut c = Command::new(ff);
    c.args(["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"]).stdin(Stdio::null());
    hide_window(&mut c);
    let Ok(o) = c.output() else { return vec![] };
    let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    let mut list = vec![];
    for line in text.lines() {
        if !line.contains("(audio)") {
            continue;
        }
        let parts: Vec<&str> = line.split('"').collect();
        if parts.len() >= 3 && !parts[1].is_empty() {
            list.push(parts[1].to_string());
        }
    }
    list
}

pub fn vaapi_device() -> String {
    String::new()
}

pub fn reap_strays(_seg_dir: &str) {}

// ---------------------------------------------------------------- child priority and the kill-on-close job

pub fn nice_child(cmd: &mut Command) {
    // normal priority: below-normal let a busy game starve the capture, which showed up as stuttering clips
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.env("__COMPAT_LAYER", "HighDpiAware");
}

struct JobHandle(usize);

/// Children assigned to this job die with this program, so no ffmpeg is ever left behind.
pub fn after_start(pid: u32) {
    static JOB: OnceLock<JobHandle> = OnceLock::new();
    let job = JOB.get_or_init(|| unsafe {
        let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if h.is_null() {
            return JobHandle(0);
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            h,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        JobHandle(h as usize)
    });
    if job.0 == 0 {
        return;
    }
    unsafe {
        let ph = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
        if !ph.is_null() {
            AssignProcessToJobObject(job.0 as *mut std::ffi::c_void, ph);
            CloseHandle(ph);
        }
    }
}

// ---------------------------------------------------------------- system tray (see tray_win.rs)

pub fn tray_start() {
    crate::tray_win::start();
}

pub fn tray_available() -> bool {
    crate::tray_win::available()
}

pub fn tray_remove() {
    crate::tray_win::remove();
}
