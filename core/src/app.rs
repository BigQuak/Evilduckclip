//! The application core: settings, ffmpeg orchestration, replay ring, recording, clips.
use crate::appname::{app_folder_name, sanitize_folder, win_base, DESKTOP};
use crate::clip;
use crate::hk::*;
use crate::plat::*;
use crate::way::{give_fd3, open_wayland, raw_fd, way_input, WaySrc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime};

pub const LISTEN: &str = "127.0.0.1:47831";
pub const VERSION: &str = "5.2.3";
pub const SEG_SECONDS: i64 = 2;
#[cfg(unix)]
const CAPTURE_MISSING: &str = "this ffmpeg cannot capture the screen (x11grab is missing)";
#[cfg(windows)]
const CAPTURE_MISSING: &str = "this ffmpeg is too old (needs 6.1 or newer)";

#[cfg(unix)]
#[path = "cap_unix.rs"]
mod cap;
#[cfg(windows)]
#[path = "cap_win.rs"]
mod cap;

// ---------------------------------------------------------------- settings

fn nul<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Serialize, Deserialize, Clone, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub fps: i64,
    pub codec: String,
    pub quality: String,
    /// Target video bitrate in Mbps (1080p60 reference) used when quality is "custom".
    pub bitrate: i64,
    /// Output height cap: "native", "720", "1080", "1440" or "2160". Never scales up.
    pub resolution: String,
    pub encoder: String,
    pub replay_seconds: i64,
    pub monitor: i64,
    pub audio_device: String,
    pub cursor: bool,
    pub sounds: bool,
    pub no_indicator: bool,
    pub output_dir: String,
    pub hotkeys: String,
    #[serde(deserialize_with = "nul")]
    pub hotkey_custom: [String; HK_COUNT],
    pub capture: String,
    pub app_folders: bool,
    #[serde(deserialize_with = "nul")]
    pub aliases: HashMap<String, String>,
    #[serde(deserialize_with = "nul")]
    pub blacklist: Vec<String>,
    /// Start with the computer (tray, no window).
    pub run_at_startup: bool,
    /// Linux/Wayland: convert frames in the capture helper (less data for ffmpeg, less CPU).
    pub light_capture: bool,
    /// Experimental: capture and encode inside EvilDuckClip (no ffmpeg), keep the replay buffer in RAM. Windows only for now.
    pub native_engine: bool,
    /// Turn Instant Replay on whenever the app starts, unless it was last turned off by hand.
    pub replay_auto: bool,
}

pub fn default_settings() -> Settings {
    Settings {
        fps: 60, codec: "h264".into(), quality: "very_high".into(), bitrate: 33, resolution: "native".into(), encoder: "auto".into(), replay_seconds: 60,
        monitor: 0, cursor: true, sounds: true, replay_auto: true, hotkeys: "auto".into(), app_folders: true, capture: "screen".into(),
        output_dir: home().join("Videos").join("EvilDuckClip").to_string_lossy().to_string(),
        ..Default::default()
    }
}

fn one_of(v: &str, l: &[&str]) -> bool {
    l.contains(&v)
}

pub fn clean_blacklist(inp: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = vec![];
    for b in inp {
        let b: String = b.trim().chars().take(80).collect();
        let k = b.to_lowercase();
        if b.is_empty() || seen.contains(&k) || out.len() >= 40 {
            continue;
        }
        seen.insert(k);
        out.push(b);
    }
    out
}

pub fn sanitize(mut s: Settings, monitors: usize) -> Settings {
    let d = default_settings();
    if s.fps < 15 || s.fps > 240 { s.fps = d.fps; }
    if !one_of(&s.codec, &["h264", "hevc", "av1"]) { s.codec = d.codec.clone(); }
    if !one_of(&s.quality, &["medium", "high", "very_high", "ultra", "custom"]) { s.quality = d.quality.clone(); }
    if !one_of(&s.resolution, &["native", "720", "1080", "1440", "2160"]) { s.resolution = d.resolution.clone(); }
    if s.bitrate < 2 || s.bitrate > 300 { s.bitrate = d.bitrate; }
    if !one_of(&s.encoder, &["auto", "nvenc", "amf", "qsv", "vaapi", "cpu"]) { s.encoder = d.encoder.clone(); }
    if s.replay_seconds < 10 || s.replay_seconds > 3600 { s.replay_seconds = d.replay_seconds; }
    if s.monitor < 0 || s.monitor as usize >= monitors { s.monitor = 0; }
    if !one_of(&s.capture, &["screen", "game"]) { s.capture = d.capture.clone(); }
    if !one_of(&s.hotkeys, &["auto", "shadowplay", "ctrlshift", "quak", "murphycuteboy", "custom"]) { s.hotkeys = d.hotkeys.clone(); }
    for h in s.hotkey_custom.iter_mut() {
        *h = normalize_combo(h);
    }
    if s.hotkey_custom[0].is_empty() {
        s.hotkey_custom[0] = "Ctrl+Shift+F8".into(); // the overlay key is the way back to this window
    }
    let mut clean = HashMap::new();
    for (k, v) in &s.aliases {
        let (k, v) = (k.trim().to_lowercase(), sanitize_folder(v));
        if !k.is_empty() && !v.is_empty() && clean.len() < 200 {
            clean.insert(k, v);
        }
    }
    s.aliases = clean;
    s.blacklist = clean_blacklist(&s.blacklist);
    if s.output_dir.trim().is_empty() { s.output_dir = d.output_dir; }
    s
}

pub fn encoder_names(kind: &str, codec: &str) -> &'static str {
    match (kind, codec) {
        ("nvenc", "h264") => "h264_nvenc", ("nvenc", "hevc") => "hevc_nvenc", ("nvenc", "av1") => "av1_nvenc",
        ("amf", "h264") => "h264_amf", ("amf", "hevc") => "hevc_amf", ("amf", "av1") => "av1_amf",
        ("qsv", "h264") => "h264_qsv", ("qsv", "hevc") => "hevc_qsv", ("qsv", "av1") => "av1_qsv",
        ("vaapi", "h264") => "h264_vaapi", ("vaapi", "hevc") => "hevc_vaapi", ("vaapi", "av1") => "av1_vaapi",
        ("cpu", "h264") => "libx264", ("cpu", "hevc") => "libx265", ("cpu", "av1") => "libsvtav1",
        _ => "",
    }
}

#[cfg(unix)]
pub fn encoder_order() -> &'static [&'static str] {
    &["nvenc", "vaapi", "cpu"]
}
#[cfg(windows)]
pub fn encoder_order() -> &'static [&'static str] {
    &["nvenc", "amf", "qsv", "cpu"]
}

/// Reference bitrates (Mbps) for 1080p at 60 fps with H.264. "Very high" is 33 Mbps, the same as NVIDIA ShadowPlay's usual maximum.
fn preset_mbps(q: &str, custom: i64) -> f64 {
    match q {
        "medium" => 12.0,
        "high" => 20.0,
        "ultra" => 50.0,
        "custom" => custom as f64,
        _ => 33.0,
    }
}

/// Height in pixels of the selected display.
fn screen_height(s: &Settings) -> i32 {
    let mons = monitor_rects();
    mons.get(s.monitor.max(0) as usize).or_else(|| mons.first()).map(|r| r[3]).unwrap_or(1080)
}

pub fn res_height(s: &Settings) -> Option<i64> {
    s.resolution.parse::<i64>().ok().filter(|h| *h >= 240)
}

/// ffmpeg `scale` filter that shrinks to the chosen height (keeping the aspect ratio, even sizes) and never enlarges.
pub fn scale_filter(s: &Settings) -> Option<String> {
    let h = res_height(s)?;
    Some(format!("scale=w='trunc(min(1,{h}/ih)*iw/2)*2':h='trunc(min(ih,{h})/2)*2':flags=lanczos", h = h))
}

/// Same for scale_vaapi (GPU scaling).
pub fn scale_vaapi_args(s: &Settings) -> String {
    match res_height(s) {
        Some(h) => format!("w='trunc(min(1,{h}/ih)*iw/2)*2':h='trunc(min(ih,{h})/2)*2':", h = h),
        None => String::new(),
    }
}

/// Target bitrate in Mbps, scaled for the actual screen size, frame rate and codec.
pub fn target_mbps(s: &Settings) -> f64 {
    let base = preset_mbps(&s.quality, s.bitrate);
    let mons = monitor_rects();
    let r = mons.get(s.monitor.max(0) as usize).or_else(|| mons.first()).copied().unwrap_or([0, 0, 1920, 1080]);
    let (mut ow, mut oh) = (r[2].max(320) as f64, r[3].max(240) as f64);
    if let Some(cap) = res_height(s) {
        if oh > cap as f64 {
            ow = ow * cap as f64 / oh;
            oh = cap as f64;
        }
    }
    let px = ow * oh;
    let size = (px / (1920.0 * 1080.0)).powf(0.85).clamp(0.4, 4.0);
    let fps = (s.fps.max(15) as f64 / 60.0).powf(0.7);
    let codec = match s.codec.as_str() { "hevc" => 0.7, "av1" => 0.6, _ => 1.0 };
    let scale = if s.quality == "custom" { 1.0 } else { size * fps * codec };
    // a custom bitrate is used as typed (only the codec saving is not applied: the person chose the number)
    (base * scale).clamp(2.0, 400.0)
}

/// Quantiser for encoders that are driven by quality rather than bitrate (VAAPI, software), from the bitrate target.
fn quality_qp(s: &Settings) -> &'static str {
    let m = target_mbps(s) / (preset_mbps("very_high", 0) * 1.0).max(1.0);
    match m {
        x if x < 0.45 => "30",
        x if x < 0.7 => "26",
        x if x < 1.2 => "21",
        x if x < 1.8 => "18",
        _ => "16",
    }
}

fn cpu_preset(recording: bool) -> &'static str {
    if recording { "veryfast" } else { "superfast" }
}

pub fn enc_args(kind: &str, name: &str, s: &Settings, mp4: bool) -> Vec<String> {
    let q = quality_qp(s);
    let mbps = target_mbps(s);
    let b = format!("{}k", (mbps * 1000.0).round() as i64);
    let peak = format!("{}k", (mbps * 1500.0).round() as i64);
    let buf = format!("{}k", (mbps * 2000.0).round() as i64);
    let hq = s.quality == "ultra" || s.quality == "custom";
    let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let mut a = match kind {
        // bitrate-driven like ShadowPlay: a steady, generous bitrate that holds up in fast motion
        "nvenc" => v(&["-c:v", name, "-preset", if hq { "p5" } else { "p4" }, "-tune", "hq", "-rc", "vbr", "-b:v", &b, "-maxrate", &peak, "-bufsize", &buf,
            "-spatial-aq", "1", "-aq-strength", "8", "-forced-idr", "1"]),
        "amf" => v(&["-c:v", name, "-quality", "quality", "-rc", "vbr_peak", "-b:v", &b, "-maxrate", &peak, "-bufsize", &buf]),
        "qsv" => v(&["-c:v", name, "-preset", if hq { "slow" } else { "medium" }, "-b:v", &b, "-maxrate", &peak, "-bufsize", &buf]),
        "vaapi" => v(&["-c:v", name, "-rc_mode", "CQP", "-qp", q]),
        _ => {
            if s.codec == "av1" {
                v(&["-c:v", name, "-preset", "8", "-b:v", &b, "-maxrate", &peak, "-bufsize", &buf])
            } else {
                v(&["-c:v", name, "-preset", cpu_preset(mp4), "-tune", "zerolatency", "-threads", "4", "-b:v", &b, "-maxrate", &peak, "-bufsize", &buf])
            }
        }
    };
    a.push("-g".into());
    a.push((s.fps * 2).to_string());
    if s.codec == "hevc" && mp4 {
        a.push("-tag:v".into());
        a.push("hvc1".into());
    }
    a
}

pub fn spoken_duration(sec: i64) -> String {
    if sec >= 60 && sec % 60 == 0 {
        let m = sec / 60;
        return if m == 1 { "1 minute".into() } else { format!("{} minutes", m) };
    }
    if sec == 1 { "1 second".into() } else { format!("{} seconds", sec) }
}

// ---------------------------------------------------------------- running ffmpeg

/// Runs a program to completion and returns (combined stdout+stderr, success).
impl Inner {
    /// A restart is under way and the capture is not failing over and over (then it is honestly shown as off).
    pub fn replay_pending(&self) -> bool {
        self.native.is_some() || self.replay_quiet && self.restarts.iter().filter(|t| t.elapsed() < Duration::from_secs(120)).count() <= 4
    }
}

impl Inner {
    pub fn native_buffered(&self) -> i64 {
        self.native.as_ref().map(|n| n.buffered_secs() as i64).unwrap_or(0)
    }
}

pub fn run_capture(prog: &str, args: &[String], timeout: Duration, fd3: Option<i32>) -> (String, bool) {
    let (r, w) = match std::io::pipe() {
        Ok(p) => p,
        Err(_) => return ("pipe failed".into(), false),
    };
    let w2 = w.try_clone().unwrap();
    let mut cmd = Command::new(prog);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::from(w)).stderr(Stdio::from(w2));
    hide_window(&mut cmd);
    if let Some(fd) = fd3 {
        give_fd3(&mut cmd, fd);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (e.to_string(), false),
    };
    drop(cmd);
    let reader = std::thread::Builder::new().stack_size(128 * 1024).spawn(move || {
        use std::io::Read;
        let mut f = r;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 8192];
        loop {
            match f.read(&mut tmp) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf.len() < 2_000_000 {
                        buf.extend_from_slice(&tmp[..n]);
                    }
                }
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }).unwrap();
    let t0 = Instant::now();
    let mut ok = false;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                ok = st.success();
                break;
            }
            Ok(None) => {
                if t0.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(_) => break,
        }
    }
    (reader.join().unwrap_or_default(), ok)
}

type Done = Arc<(Mutex<bool>, Condvar)>;

pub struct Proc {
    pid: i32,
    stdin: Mutex<Option<ChildStdin>>,
    done: Done,
    pub log: String,
    closed: AtomicBool,
    pub bo: bool,
    aux_pid: i32, // the Wayland frame source, killed with ffmpeg (0 = none)
}

impl Proc {
    pub fn exited(&self) -> bool {
        *self.done.0.lock().unwrap()
    }
    pub fn wait_done(&self, t: Duration) -> bool {
        let g = self.done.0.lock().unwrap();
        let (g, _) = self.done.1.wait_timeout_while(g, t, |d| !*d).unwrap();
        *g
    }
    pub fn kill(&self) {
        if !self.exited() {
            kill_pid(self.pid);
        }
    }
    fn quit(&self) {
        let mut g = self.stdin.lock().unwrap();
        if let Some(s) = g.as_mut() {
            let _ = s.write_all(b"q");
            let _ = s.flush();
        }
        *g = None; // closes the pipe
        self.closed.store(true, Ordering::SeqCst);
    }
    /// Talks to a running ffmpeg (its interactive command line).
    pub fn send_cmd(&self, line: &str) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        if let Some(s) = self.stdin.lock().unwrap().as_mut() {
            let _ = s.write_all(format!("{}\n", line).as_bytes());
            let _ = s.flush();
        }
    }
}

pub fn stop_proc(p: &Proc) {
    p.quit();
    if !p.wait_done(Duration::from_secs(20)) {
        p.kill();
        p.wait_done(Duration::from_secs(5));
    }
}

/// Ends a process whose output is thrown away (the replay buffer): ask politely, then do not wait long.
pub fn stop_proc_fast(p: &Proc) {
    p.quit();
    if p.aux_pid > 0 {
        kill_pid(p.aux_pid); // ffmpeg sees the end of its input at once
    }
    if !p.wait_done(Duration::from_millis(1500)) {
        p.kill();
        p.wait_done(Duration::from_secs(5));
    }
}

pub struct Session {
    pub p: Arc<Proc>,
    pub started: Instant,
    pub stopping: AtomicBool,
    pub stalled: AtomicBool,
    pub out_path: String,
    pub perf: Mutex<Perf>,
}

/// Rolling check of ffmpeg's own progress lines: are frames being dropped or is the encoder behind real time?
pub struct Perf {
    pub last: Instant,
    pub prev: Option<(i64, i64, i64)>, // frame, dup, drop
    pub hits: u32,
}

impl Perf {
    pub fn new() -> Mutex<Perf> {
        Mutex::new(Perf { last: Instant::now(), prev: None, hits: 0 })
    }
}

/// (frame, dup, drop, speed) from the last progress line in the tail of ffmpeg's log.
fn parse_stats(path: &str) -> Option<(i64, i64, i64, f64)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(4096))).ok()?;
    let mut b = Vec::new();
    f.read_to_end(&mut b).ok()?;
    let txt = String::from_utf8_lossy(&b).to_string();
    let line = txt.split(|c| c == '\r' || c == '\n').filter(|l| l.contains("frame=") && l.contains("speed=")).last()?.to_string();
    let num = |key: &str| -> Option<f64> {
        let i = line.find(key)? + key.len();
        let rest = line[i..].trim_start();
        let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
        rest[..end].parse().ok()
    };
    Some((num("frame=")? as i64, num("dup=").unwrap_or(0.0) as i64, num("drop=").unwrap_or(0.0) as i64, num("speed=").unwrap_or(1.0)))
}

#[derive(Serialize, Clone, Default)]
pub struct Toast {
    pub id: i64,
    pub text: String,
    pub kind: String,
}

pub struct Inner {
    pub hk_last: String,
    pub hk_last_at: Option<Instant>,
    pub replay_stop: Option<Done>,
    pub conv_cpu: bool,
    /// Windows middle step: still Desktop Duplication, but frames are copied to system memory before encoding.
    pub dd_sys: bool,
    pub dd_adapter: i32,
    pub dd_out: i32,
    pub dd_probe: bool,
    pub replay_quiet: bool,
    pub fg_change: Instant,
    pub last_fg: u32,
    /// Automatic safety net: lowered frame rate / output height for this run when the PC could not keep up.
    pub perf_fps: i64,
    pub perf_h: i64,
    pub perf_note: String,
    pub perf_at: Option<Instant>,
    /// When the fallback flags were set; they expire so one hiccup does not leave the app on slow capture for good.
    pub conv_at: Option<Instant>,
    pub cap_mode: String,
    pub restarts: Vec<Instant>,
    pub ffmpeg: String,
    pub has_dd: bool,
    pub blackout: bool,
    pub settings: Settings,
    pub replay: Option<Arc<Session>>,
    pub native: Option<Arc<crate::engine::win::Engine>>,
    pub native_rec: Option<NativeRec>,
    pub record: Option<Arc<Session>>,
    pub probe_cache: HashMap<String, bool>,
    pub detecting: bool,
    pub installing: bool,
    pub toast: Toast,
    pub last_err: String,
    pub ui: bool,
    pub ui_started: Instant,
    pub hiding: bool,
    pub hotkey_bad: Vec<String>,
    pub hotkey_labs: [String; HK_COUNT],
    pub cur_hwnd: u32,
    pub cur_path: String,
    pub cur_pid: u32,
    pub info_cache: HashMap<String, (String, String)>,
    pub audio_cache: Option<Vec<String>>,
    pub audio_at: Instant,
}

pub struct App {
    pub m: Mutex<Inner>,
    pub data_dir: PathBuf,
    pub seg_dir: PathBuf,
    pub token: String,
    pub trim_mu: Mutex<()>,
    pub gal_mu: Mutex<()>,
    pub thumb_mu: Mutex<()>,
}

static APP: OnceLock<App> = OnceLock::new();

pub fn app() -> &'static App {
    APP.get().expect("app not initialised")
}

pub fn init_app() -> &'static App {
    let data_dir = data_root().join(DATA_DIR_NAME);
    let _ = fs::create_dir_all(&data_dir);
    let token = {
        use std::hash::{BuildHasher, Hasher};
        let mut t = String::new();
        for _ in 0..2 {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher(); // seeded by the OS
            h.write_u64(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0));
            t += &format!("{:016x}", h.finish());
        }
        t
    };
    let inner = Inner {
        hk_last: String::new(), hk_last_at: None, replay_stop: None, conv_cpu: false, dd_sys: false, dd_adapter: 0, dd_out: -1, dd_probe: false, replay_quiet: false, fg_change: Instant::now(), last_fg: 0, perf_fps: 0, perf_h: 0, perf_note: String::new(), perf_at: None, conv_at: None, cap_mode: String::new(), restarts: vec![],
        ffmpeg: String::new(), has_dd: false, blackout: false, settings: default_settings(), replay: None, native: None, native_rec: None, record: None,
        probe_cache: HashMap::new(), detecting: false, installing: false, toast: Toast::default(), last_err: String::new(),
        ui: false, ui_started: Instant::now(), hiding: false, hotkey_bad: vec![], hotkey_labs: Default::default(),
        cur_hwnd: 0, cur_path: String::new(), cur_pid: 0, info_cache: HashMap::new(), audio_cache: None, audio_at: Instant::now(),
    };
    let a = App { m: Mutex::new(inner), seg_dir: data_dir.join("segments"), data_dir, token, trim_mu: Mutex::new(()), gal_mu: Mutex::new(()), thumb_mu: Mutex::new(()) };
    let _ = APP.set(a);
    let a = app();
    a.load_settings();
    a.m.lock().unwrap().ffmpeg = find_ffmpeg();
    a.check_ffmpeg();
    a
}

type G<'a> = MutexGuard<'a, Inner>;

#[derive(Serialize)]
pub struct EncKind {
    pub kind: String,
    pub label: String,
}

#[derive(Serialize)]
pub struct RecentItem {
    pub name: String,
    pub path: String,
    pub folder: String,
    pub kind: String,
    #[serde(rename = "sizeMB")]
    pub size_mb: f64,
    pub when: String,
    pub fav: bool,
}

/// Gallery extras kept next to the settings: favourites and the kind of renamed replays.
#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Gal {
    #[serde(default)]
    pub favs: Vec<String>,
    #[serde(default)]
    pub kinds: std::collections::HashMap<String, String>,
}

fn gpu_for(vendor: &str) -> String {
    hardware().gpus.iter().find(|g| g.to_lowercase().contains(vendor)).cloned().unwrap_or_default()
}

fn encoder_label(kind: &str) -> String {
    let with = |base: &str, gpu: String| if gpu.is_empty() { base.to_string() } else { format!("{} ({})", base, gpu) };
    match kind {
        "nvenc" => with("NVIDIA NVENC", gpu_for("nvidia")),
        "amf" => with("AMD AMF", gpu_for("amd")),
        "qsv" => with("Intel Quick Sync", gpu_for("intel")),
        "vaapi" => {
            let mut g = gpu_for("amd");
            if g.is_empty() { g = gpu_for("intel"); }
            if g.is_empty() { g = gpu_for("nvidia"); }
            with("Hardware (VAAPI)", g)
        }
        _ => {
            let c = &hardware().cpu;
            if c.is_empty() { "CPU software".into() } else { format!("CPU software ({})", c) }
        }
    }
}

fn norm_app(s: &str) -> String {
    let s = s.trim().to_lowercase();
    s.strip_suffix(".exe").unwrap_or(&s).to_string()
}

impl App {
    fn start_native(&self, s: &Settings) -> Result<(), String> {
        if self.m.lock().unwrap().native.is_some() {
            return Err("Instant Replay is already on".into());
        }
        let mbps = target_mbps(s).clamp(2.0, 150.0);
        let e = crate::engine::win::Engine::start(crate::engine::win::Settings {
            monitor: s.monitor.max(0) as usize,
            fps: s.fps.clamp(15, 120) as u32,
            bitrate_bps: (mbps * 1e6) as u32,
            seconds: s.replay_seconds as f64,
            audio: native_audio_mode(&s.audio_device),
            cursor: s.cursor,
            hevc: s.codec == "hevc",
            region: self.native_region(s),
            record: None,
            #[cfg(not(windows))]
            data_dir: self.data_dir.clone(),
            #[cfg(not(windows))]
            allow_cpu: self.ffmpeg().is_empty(),
            #[cfg(not(windows))]
            mic: native_mic_name(&s.audio_device),
        });
        match e {
            Ok(e) => {
                let info = e.info.lock().unwrap().clone();
                self.log_line(&format!("native engine started: {}x{} {}", e.w, e.h, info));
                let e = Arc::new(e);
                self.m.lock().unwrap().native = Some(e.clone());
                self.notify("rec", "Instant Replay is on");
                // if the engine dies later (driver error, display change), say so instead of sitting there looking "on"
                if let Some(app) = APP.get() {
                    std::thread::spawn(move || loop {
                        std::thread::sleep(Duration::from_secs(2));
                        if e.running() { continue; }
                        let same = app.m.lock().unwrap().native.as_ref().map(|n| Arc::ptr_eq(n, &e)).unwrap_or(false);
                        if same {
                            let m = e.error.lock().unwrap().clone();
                            if !m.is_empty() {
                                app.log_line(&format!("built-in engine stopped: {}", m));
                                app.m.lock().unwrap().native = None;
                                app.set_err(&format!("The built-in engine stopped: {}", m));
                                app.notify("err", "Instant Replay stopped - see the message");
                            }
                        }
                        break;
                    });
                }
                Ok(())
            }
            Err(m) => {
                #[cfg(windows)]
                self.set_err(&format!("The built-in engine could not start: {}. Turn off \"Built-in engine\" in settings to use ffmpeg instead.", m));
                Err(m)
            }
        }
    }

    fn save_native(&self, n: &Arc<crate::engine::win::Engine>) -> Result<(), String> {
        let s = self.m.lock().unwrap().settings.clone();
        if !n.running() {
            let m = n.error.lock().unwrap().clone();
            self.m.lock().unwrap().native = None;
            self.set_err(&format!("The built-in engine stopped: {}", m));
            self.notify("err", "Instant Replay stopped - turn it on again");
            return Err(m);
        }
        let pk = n.snapshot(s.replay_seconds as f64);
        if pk.is_empty() {
            self.notify("err", "Instant Replay only just started - try again in a few seconds");
            return Err("nothing buffered yet".into());
        }
        let dir = self.out_dir(&s)?;
        let out = dir.join(format!("{}.mp4", local_fmt(SystemTime::now(), "Replay_%Y-%m-%d_%H-%M-%S")));
        if let Err(e) = crate::engine::mp4::write_av(&out, n.codec(), n.w, n.h, &pk, n.audio_track().as_ref()) {
            self.set_err(&format!("save replay: {}", e));
            self.notify("err", "Could not save the replay");
            return Err(e);
        }
        let folder = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        self.notify("ok", &format!("Saved a {} replay of this monitor to \"{}\"", spoken_duration(s.replay_seconds), folder));
        Ok(())
    }

    fn settings_path(&self) -> PathBuf {
        self.data_dir.join("settings.json")
    }

    fn load_settings(&self) {
        let Ok(b) = fs::read(self.settings_path()) else { return };
        let Ok(serde_json::Value::Object(over)) = serde_json::from_slice::<serde_json::Value>(&b) else { return };
        let mut g = self.m.lock().unwrap();
        let mut base = serde_json::to_value(&g.settings).unwrap();
        if let Some(o) = base.as_object_mut() {
            for (k, v) in over {
                o.insert(k, v);
            }
        }
        if let Ok(s) = serde_json::from_value::<Settings>(base) {
            g.settings = sanitize(s, monitor_count());
        }
    }

    pub fn save_settings_locked(&self, g: &G) {
        if let Ok(b) = serde_json::to_vec_pretty(&g.settings) {
            let _ = fs::write(self.settings_path(), b);
        }
    }

    pub fn ffmpeg(&self) -> String {
        self.m.lock().unwrap().ffmpeg.clone()
    }

    pub fn check_ffmpeg(&self) {
        let ff = self.ffmpeg();
        {
            self.m.lock().unwrap().has_dd = false;
        }
        if ff.is_empty() {
            return;
        }
        // the built-in engine needs none of this: do not start ffmpeg just to look around (it is probed when the setting is turned off)
        if cfg!(any(windows, target_os = "linux")) && self.m.lock().unwrap().settings.native_engine {
            return;
        }
        let dd = self.capture_supported();
        self.m.lock().unwrap().has_dd = dd;
        std::thread::Builder::new().stack_size(256 * 1024).spawn(|| app().detect_encoders()).ok();
    }

    /// The built-in engine skips the ffmpeg capture check at startup; do it now that ffmpeg is needed after all.
    #[allow(dead_code)]
    fn prepare_ffmpeg_fallback(&self) {
        if !self.m.lock().unwrap().has_dd && !self.ffmpeg().is_empty() {
            let dd = self.capture_supported();
            self.m.lock().unwrap().has_dd = dd;
        }
    }

    pub fn run_ff(&self, timeout: Duration, args: &[String]) -> (String, bool) {
        run_capture(&self.ffmpeg(), args, timeout, None)
    }


    pub fn probe(&self, name: &str) -> bool {
        if let Some(v) = self.m.lock().unwrap().probe_cache.get(name) {
            return *v;
        }
        let Some(args) = self.probe_args(name) else { return false };
        let (_, ok) = self.run_ff(Duration::from_secs(25), &args);
        self.m.lock().unwrap().probe_cache.insert(name.to_string(), ok);
        ok
    }

    fn detect_encoders(&self) {
        self.m.lock().unwrap().detecting = true;
        for &k in encoder_order() {
            for c in ["h264", "hevc", "av1"] {
                self.probe(encoder_names(k, c));
            }
        }
        self.m.lock().unwrap().detecting = false;
    }

    pub fn resolve_encoder(&self, s: &Settings) -> Result<(String, String), String> {
        let order: Vec<&str> = if s.encoder != "auto" { vec![s.encoder.as_str()] } else { encoder_order().to_vec() };
        for k in order {
            let n = encoder_names(k, &s.codec);
            if !n.is_empty() && self.probe(n) {
                return Ok((k.to_string(), n.to_string()));
            }
        }
        Err(format!("no working {} encoder found for this setting - try another codec or encoder", s.codec.to_uppercase()))
    }

    pub fn enc_kinds(&self) -> Vec<EncKind> {
        let cache = self.m.lock().unwrap().probe_cache.clone();
        let mut out = vec![];
        for &k in encoder_order() {
            for c in ["h264", "hevc", "av1"] {
                if cache.get(encoder_names(k, c)).copied().unwrap_or(false) {
                    out.push(EncKind { kind: k.into(), label: encoder_label(k) });
                    break;
                }
            }
        }
        out
    }

    pub fn hardware_line(&self) -> String {
        let h = hardware();
        let mut parts = vec![];
        if !h.gpus.is_empty() {
            parts.push(format!("GPU: {}", h.gpus.join(", ")));
        }
        if !h.cpu.is_empty() {
            parts.push(format!("CPU: {}", h.cpu));
        }
        parts.join("   |   ")
    }

    // ------------------------------------------------------------ foreground program / blacklist

    pub fn current_app(&self) -> (u32, String, u32, bool) {
        let f = foreground();
        let mut g = self.m.lock().unwrap();
        if !f.is_self && !f.path.is_empty() {
            g.cur_hwnd = f.hwnd;
            g.cur_path = f.path.clone();
            g.cur_pid = f.pid;
            return (f.hwnd, f.path, f.pid, true);
        }
        (g.cur_hwnd, g.cur_path.clone(), g.cur_pid, false)
    }

    pub fn resolve_app(&self, path: &str) -> (String, String) {
        let (cached, aliases) = {
            let g = self.m.lock().unwrap();
            (g.info_cache.get(path).cloned(), g.settings.aliases.clone())
        };
        let info = match cached {
            Some(i) => i,
            None => {
                let i = version_strings(path);
                self.m.lock().unwrap().info_cache.insert(path.to_string(), i.clone());
                i
            }
        };
        (app_folder_name(path, &info.0, &info.1, &aliases), win_base(path).to_lowercase())
    }

    pub fn matches_blacklist(&self, path: &str) -> bool {
        let list = self.m.lock().unwrap().settings.blacklist.clone();
        if list.is_empty() || path.is_empty() {
            return false;
        }
        let (name, exe) = self.resolve_app(path);
        let (n, e) = (norm_app(&name), norm_app(&exe));
        list.iter().any(|b| {
            let nb = norm_app(b);
            !nb.is_empty() && (nb == n || nb == e)
        })
    }

    pub fn set_blackout(&self, v: bool) {
        let procs: Vec<Arc<Proc>> = {
            let mut g = self.m.lock().unwrap();
            if g.blackout == v {
                return;
            }
            g.blackout = v;
            [&g.replay, &g.record].iter().filter_map(|s| s.as_ref()).filter(|s| s.p.bo).map(|s| s.p.clone()).collect()
        };
        for p in procs {
            p.send_cmd(&format!("cdrawbox@bo -1 enable {}", v as i32));
        }
    }

    pub fn track_foreground(&self) {
        loop {
            std::thread::sleep(Duration::from_millis(700));
            let f = foreground();
            {
                let mut g = self.m.lock().unwrap();
                if !f.is_self && !f.path.is_empty() {
                    g.cur_hwnd = f.hwnd;
                    g.cur_path = f.path.clone();
                    g.cur_pid = f.pid;
                }
            }
            {
                let mut g = self.m.lock().unwrap();
                if g.last_fg != f.hwnd {
                    g.last_fg = f.hwnd;
                    g.fg_change = Instant::now();
                }
            }
            self.set_blackout(!f.is_self && !f.path.is_empty() && self.matches_blacklist(&f.path));
        }
    }

    fn game_region(&self) -> Option<(i32, i32, i32, i32)> {
        let (hwnd, path, pid, live) = self.current_app();
        if hwnd == 0 || path.is_empty() || (!live && !process_alive(pid)) {
            return None;
        }
        if self.resolve_app(&path).0 == DESKTOP {
            return None;
        }
        window_region(hwnd)
    }

    pub fn target_folder(&self) -> String {
        let (_, path, pid, live) = self.current_app();
        if path.is_empty() || (!live && !process_alive(pid)) {
            return DESKTOP.into();
        }
        self.resolve_app(&path).0
    }

    pub fn out_dir(&self, s: &Settings) -> Result<PathBuf, String> {
        let mut dir = PathBuf::from(&s.output_dir);
        if s.app_folders {
            dir = dir.join(self.target_folder());
        }
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(dir)
    }

    // ------------------------------------------------------------ capture arguments


    fn blackout_link(&self, s: &Settings) -> String {
        if s.blacklist.is_empty() {
            return String::new();
        }
        let on = self.m.lock().unwrap().blackout as i32;
        format!("drawbox@bo=x=0:y=0:w=iw:h=ih:color=black:t=fill:enable={}", on)
    }


    // ------------------------------------------------------------ sessions

    fn start_ff(&self, tag: &str, args: &[String], dir: &Path, ws: Option<WaySrc>) -> Result<Arc<Proc>, String> {
        let ff = self.ffmpeg();
        let log_path = self.data_dir.join(format!("ffmpeg-{}.log", tag));
        let lf = fs::File::create(&log_path).map_err(|e| e.to_string())?;
        let lf2 = lf.try_clone().map_err(|e| e.to_string())?;
        let mut cmd = Command::new(&ff);
        cmd.args(args).current_dir(dir).stdin(Stdio::piped()).stdout(Stdio::from(lf)).stderr(Stdio::from(lf2));
        nice_child(&mut cmd);
        let mut ws = ws;
        if let Some(w) = &ws {
            if let Some(f) = &w.frames {
                give_fd3(&mut cmd, raw_fd(f));
            }
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                if let Some(w) = ws.as_mut() {
                    w.kill();
                }
                return Err(e.to_string());
            }
        };
        let aux_pid = ws.as_mut().map(|w| {
            w.frames = None; // ffmpeg has its own copy now
            w.pid
        }).unwrap_or(0);
        after_start(child.id());
        let stdin = child.stdin.take();
        let done: Done = Arc::new((Mutex::new(false), Condvar::new()));
        let p = Arc::new(Proc {
            pid: child.id() as i32,
            stdin: Mutex::new(stdin),
            done: done.clone(),
            log: log_path.to_string_lossy().to_string(),
            closed: AtomicBool::new(false),
            bo: args.iter().any(|a| a.contains("drawbox@bo")),
            aux_pid,
        });
        std::thread::Builder::new().stack_size(128 * 1024).spawn(move || {
            let _ = child.wait();
            if aux_pid > 0 {
                kill_pid(aux_pid);
            }
            *done.0.lock().unwrap() = true;
            done.1.notify_all();
        }).ok();
        Ok(p)
    }

    pub fn set_err(&self, msg: &str) {
        self.m.lock().unwrap().last_err = msg.to_string();
    }

    pub fn notify(&self, kind: &str, text: &str) {
        let (sounds, indicator) = {
            let mut g = self.m.lock().unwrap();
            g.toast = Toast { id: g.toast.id + 1, text: text.into(), kind: kind.into() };
            (g.settings.sounds, !g.settings.no_indicator)
        };
        if indicator && (kind == "ok" || kind == "err") {
            show_indicator(text, kind);
        }
        if !sounds {
            return;
        }
        match kind {
            "ok" => beep(988),
            "rec" => beep(784),
            "err" => beep(330),
            _ => {}
        }
    }

    fn ready(&self, g: &G) -> Result<(), String> {
        if g.ffmpeg.is_empty() {
            return Err("ffmpeg is not installed".into());
        }
        if !g.has_dd {
            return Err(CAPTURE_MISSING.into());
        }
        Ok(())
    }

    fn snapshot(&self) -> Result<Settings, String> {
        let g = self.m.lock().unwrap();
        if !(cfg!(any(windows, target_os = "linux")) && g.settings.native_engine) {
            self.ready(&g)?;
        }
        let mut s = g.settings.clone();
        if g.perf_fps > 0 && s.fps > g.perf_fps {
            s.fps = g.perf_fps;
        }
        if g.perf_h > 0 && res_height(&s).map_or(true, |h| h > g.perf_h) {
            s.resolution = g.perf_h.to_string();
        }
        Ok(s)
    }

    /// Seconds of footage currently in the buffer, counted from the segments on disk (survives capture restarts).
    pub fn buffered_seconds(&self, limit: i64) -> i64 {
        let n = fs::read_dir(&self.seg_dir).map(|r| {
            r.flatten().filter(|e| {
                e.file_name().to_string_lossy().ends_with(".ts")
                    && e.metadata().map(|m| m.is_file() && m.len() > 0
                        && m.modified().ok().and_then(|t| t.elapsed().ok()).map_or(false, |d| d.as_secs() as i64 <= limit + 2 * SEG_SECONDS)).unwrap_or(false)
            }).count() as i64
        }).unwrap_or(0);
        (n * SEG_SECONDS).min(limit)
    }

    fn segments_ready(&self) -> bool {
        fs::read_dir(&self.seg_dir).map(|r| {
            r.flatten().any(|e| {
                e.file_name().to_string_lossy().ends_with(".ts") && e.metadata().map(|m| m.is_file() && m.len() > 0
                    && m.modified().ok().and_then(|t| t.elapsed().ok()).map_or(false, |d| d < Duration::from_secs(25))).unwrap_or(false)
            })
        }).unwrap_or(false)
    }

    /// Drops sessions whose ffmpeg died on its own and records why.
    /// A tiny rolling diagnostic log next to the settings (capture.log), for "why did it switch / stop".
    pub fn log_line(&self, line: &str) {
        use std::io::Write;
        let p = self.data_dir.join("capture.log");
        if fs::metadata(&p).map(|m| m.len() > 200_000).unwrap_or(false) {
            let _ = fs::remove_file(&p);
        }
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&p) {
            let t = local_fmt(SystemTime::now(), "%Y-%m-%d %H:%M:%S");
            let _ = writeln!(f, "[{}] {}", t, line.replace('\n', " | "));
        }
    }

    pub fn reap_locked(&self, g: &mut G) {
        for tag in ["replay", "record"] {
            let s = if tag == "replay" { g.replay.clone() } else { g.record.clone() };
            let Some(s) = s else { continue };
            // watchdog: running a while without a single video segment on disk means the capture is stuck
            if tag == "replay" && !s.stopping.load(Ordering::SeqCst) && !s.stalled.load(Ordering::SeqCst) && !s.p.exited()
                && s.started.elapsed() > Duration::from_secs(12) && !self.segments_ready()
            {
                s.stalled.store(true, Ordering::SeqCst);
                s.p.kill();
                s.p.wait_done(Duration::from_millis(300));
            }
            // performance watchdog: dropped frames or an encoder that is behind real time -> lower the load automatically
            if !s.stopping.load(Ordering::SeqCst) && !s.p.exited() && s.started.elapsed() > Duration::from_secs(6) {
                let degrade = {
                    let mut pf = s.perf.lock().unwrap();
                    let mut d = false;
                    if pf.last.elapsed() >= Duration::from_secs(4) && g.fg_change.elapsed() < Duration::from_secs(20) {
                        // tabbing in/out of a game makes the capture stutter for a moment: that is not overload
                        pf.last = Instant::now();
                        pf.hits = 0;
                        pf.prev = None;
                    } else if pf.last.elapsed() >= Duration::from_secs(4) && g.perf_at.map_or(true, |t| t.elapsed() > Duration::from_secs(120)) {
                        pf.last = Instant::now();
                        if let Some((fr, dup, drop, speed)) = parse_stats(&s.p.log) {
                            let behind = match pf.prev {
                                Some((pfr, pdup, pdrop)) if fr > pfr => {
                                    let df = (fr - pfr) as f64;
                                    let bad = (drop - pdrop) as f64 + if g.conv_cpu { (dup - pdup) as f64 } else { 0.0 };
                                    speed < 0.93 || bad / df > 0.08
                                }
                                _ => false, // the first sample after a (re)start is noisy
                            };
                            pf.prev = Some((fr, dup, drop));
                            pf.hits = if behind { pf.hits + 1 } else { 0 };
                            // only a problem that lasts (about 40 s) counts; short stutters are normal
                            if pf.hits >= 8 {
                                pf.hits = 0;
                                d = true;
                            }
                        }
                    }
                    d
                };
                if degrade {
                    let mut eff_fps = if g.perf_fps > 0 { g.perf_fps } else { g.settings.fps };
                    if g.conv_cpu && cfg!(windows) {
                        eff_fps = eff_fps.min(30); // the compatibility capture is already limited to 30 fps
                    }
                    let note = if eff_fps > 30 {
                        g.perf_fps = 30;
                        Some("frame rate lowered to 30 fps".to_string())
                    } else if (g.perf_h == 0 || g.perf_h > 1080) && screen_height(&g.settings) > 1100 {
                        g.perf_h = 1080;
                        Some("resolution lowered to 1080p".to_string())
                    } else if g.perf_h == 0 || g.perf_h > 720 {
                        g.perf_h = 720;
                        Some("resolution lowered to 720p".to_string())
                    } else {
                        None
                    };
                    match note {
                        Some(n) => {
                            g.perf_at = Some(Instant::now());
                            g.perf_note = format!("Auto-lowered: {}", n);
                            self.log_line(&format!("{} could not keep up (dropped frames / encoder behind), {}", tag, n));
                            g.toast = Toast { id: g.toast.id + 1, text: format!("Your PC could not keep up, {}", n), kind: "err".into() };
                            if tag == "replay" {
                                s.p.kill();
                                g.replay = None;
                                g.replay_quiet = true; // keep the buffer and keep showing "on"
                                std::thread::spawn(|| {
                                    std::thread::sleep(Duration::from_millis(500));
                                    if !app().m.lock().unwrap().replay_quiet {
                                        return;
                                    }
                                    let r = app().start_replay();
                                    app().m.lock().unwrap().replay_quiet = false;
                                    if let Err(e) = r {
                                        app().set_err(&e);
                                    }
                                });
                                continue;
                            }
                        }
                        None => {
                            if g.perf_note != "Dropping frames even at 720p: lower the quality or close other programs" {
                                g.perf_note = "Dropping frames even at 720p: lower the quality or close other programs".into();
                                self.log_line(&format!("{} still dropping frames at the lowest automatic setting", tag));
                            }
                        }
                    }
                }
            }
            if s.p.exited() && !s.stopping.load(Ordering::SeqCst) {
                let mut msg = tail_log(&s.p.log);
                if msg.is_empty() {
                    msg = if s.stalled.load(Ordering::SeqCst) { "the screen capture produced no video".into() } else { "ffmpeg stopped unexpectedly".into() };
                }
                let failed_fast = s.started.elapsed() < Duration::from_secs(15) || s.stalled.load(Ordering::SeqCst);
                // Only a capture problem justifies the slower, safer path. An encoder or microphone error must not
                // push everyone onto it (on Windows that path grabs every display and is much heavier).
                let lower = msg.to_lowercase();
                let capture_issue = cfg!(unix)
                    || s.stalled.load(Ordering::SeqCst)
                    || ["ddagrab", "d3d11", "duplicat", "acquirenextframe", "887a", "dxgi", "output_idx", "external library", "hwdownload", "openencodesession", "no encode device", "error while opening encoder", "could not open encoder"]
                        .iter()
                        .any(|k| lower.contains(k));
                if failed_fast && !g.conv_cpu && capture_issue {
                    // Windows: first try the same fast capture with frames copied to system memory (works when the
                    // encoder cannot read GPU frames directly); only then drop to slow GDI capture.
                    if cfg!(windows) && lower.contains("failed to enumerate dxgi output") && g.dd_out < 0 {
                        // the display numbering of the capture API differs from Windows' list: look up the right pair
                        g.dd_probe = true;
                        g.conv_at = Some(Instant::now());
                        self.log_line(&format!("{} capture failed (display number not found), probing graphics adapters: {}", tag, msg));
                    } else if cfg!(windows) && !g.dd_sys && !lower.contains("device creation") {
                        // the encoder cannot take the GPU frames directly (the display and the encoder sit on different
                        // graphics adapters, e.g. a laptop): copy the frames to system memory instead
                        g.dd_sys = true;
                        g.conv_at = Some(Instant::now());
                        self.log_line(&format!("{} capture failed, retrying with frames copied to system memory: {}", tag, msg));
                    } else if cfg!(windows) && g.dd_adapter == 0 && g.dd_out < 0 && g.dd_sys && !lower.contains("device creation") {
                        // still failing with copied frames: the display may hang off the second graphics adapter
                        g.dd_adapter = 1;
                        g.dd_sys = false;
                        g.conv_at = Some(Instant::now());
                        self.log_line(&format!("{} capture failed, trying graphics adapter 1: {}", tag, msg));
                    } else {
                        g.conv_at = Some(Instant::now());
                        g.conv_cpu = true; // switch to the safer (slower) capture path after a quick failure
                        self.log_line(&format!("{} capture failed, switching to the compatibility path: {}", tag, msg));
                    }
                } else if failed_fast {
                    self.log_line(&format!("{} stopped quickly (not a capture problem): {}", tag, msg));
                }
                if tag == "replay" {
                    // Instant Replay stays on until the user turns it off: if the capture dies (tabbing out of a
                    // fullscreen game, a display change, a driver hiccup) bring it back, quietly and without wiping the buffer.
                    let now = Instant::now();
                    g.restarts.retain(|t| now.duration_since(*t) < Duration::from_secs(120));
                    g.restarts.push(now);
                    let delay = if g.restarts.len() <= 4 { if failed_fast { 1500 } else { 300 } } else { 15000 };
                    if g.restarts.len() > 4 {
                        let short: String = msg.chars().take(400).collect();
                        g.last_err = format!("Instant Replay keeps stopping and is being retried: {}", short);
                    }
                    if !failed_fast {
                        self.log_line(&format!("replay stopped unexpectedly, restarting: {}", msg));
                    }
                    g.replay = None;
                    g.replay_quiet = true;
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(delay));
                        if !app().m.lock().unwrap().replay_quiet {
                            return; // the user turned it off in the meantime
                        }
                        let r = app().start_replay();
                        app().m.lock().unwrap().replay_quiet = false;
                        if let Err(e) = r {
                            if !e.contains("already on") {
                                app().set_err(&e);
                            }
                        }
                    });
                    continue;
                }
                g.last_err = format!("{} stopped: {}", tag, msg);
                g.toast = Toast { id: g.toast.id + 1, text: "Capture stopped - see the message in the app".into(), kind: "err".into() };
                if tag == "replay" { g.replay = None } else { g.record = None }
            }
        }
    }

    /// "Game window only": the area of the window in front, cut to the monitor it is on (None = whole monitor).
    fn native_region(&self, s: &Settings) -> Option<(i32, i32, i32, i32)> {
        #[cfg(windows)]
        {
            if s.capture != "game" {
                return None;
            }
            let (gx, gy, gw, gh) = self.game_region()?;
            let mons = monitor_rects();
            let m = mons.get(crate::plat::monitor_index_at(gx + gw / 2, gy + gh / 2))?;
            let x0 = gx.max(m[0]);
            let y0 = gy.max(m[1]);
            let x1 = (gx + gw).min(m[0] + m[2]);
            let y1 = (gy + gh).min(m[1] + m[3]);
            let (w, h) = ((x1 - x0) & !1, (y1 - y0) & !1);
            if w >= 64 && h >= 64 { Some((x0, y0, w, h)) } else { None }
        }
        #[cfg(not(windows))]
        {
            // Linux: only whether to ask the desktop for a single window (the portal shows its own picker)
            if s.capture == "game" { Some((0, 0, 0, 0)) } else { None }
        }
    }

    fn start_native_record(&self, s: &Settings) -> Result<(), String> {
        if self.m.lock().unwrap().native_rec.is_some() {
            return Err("already recording".into());
        }
        let dir = self.out_dir(s)?;
        let out = dir.join(format!("{}.mp4", local_fmt(SystemTime::now(), "Video_%Y-%m-%d_%H-%M-%S")));
        let mbps = target_mbps(s);
        #[cfg(windows)]
        let rec = {
            let probe = crate::engine::win::display_size(s.monitor.max(0) as usize).ok_or("no display found")?;
            Arc::new(Mutex::new(Some(crate::engine::rec::Recorder::create(&out, crate::engine::Codec::H264, probe.0, probe.1)?)))
        };
        // on Linux the screen size is only known once the capture is running, so the recorder is attached right after
        #[cfg(not(windows))]
        let rec: Arc<Mutex<Option<crate::engine::rec::Recorder>>> = Arc::new(Mutex::new(None));
        let e = crate::engine::win::Engine::start(crate::engine::win::Settings {
            monitor: s.monitor.max(0) as usize,
            fps: s.fps.clamp(15, 120) as u32,
            bitrate_bps: (mbps * 1e6) as u32,
            seconds: 4.0,
            audio: native_audio_mode(&s.audio_device),
            cursor: s.cursor,
            hevc: s.codec == "hevc",
            region: self.native_region(s),
            record: Some(rec.clone()),
            #[cfg(not(windows))]
            data_dir: self.data_dir.clone(),
            #[cfg(not(windows))]
            allow_cpu: self.ffmpeg().is_empty(),
            #[cfg(not(windows))]
            mic: native_mic_name(&s.audio_device),
        });
        match e {
            Ok(e) => {
                #[cfg(not(windows))]
                {
                    match crate::engine::rec::Recorder::create(&out, e.codec(), e.w, e.h) {
                        Ok(r) => { *rec.lock().unwrap() = Some(r); e.force_keyframe(); }
                        Err(m) => { e.stop_and_wait(); return Err(m); }
                    }
                }
                self.log_line(&format!("native recording started: {}x{} {}", e.w, e.h, e.info.lock().unwrap()));
                let mut g = self.m.lock().unwrap();
                g.native_rec = Some(NativeRec { eng: Arc::new(e), rec, started: Instant::now(), out });
                g.last_err.clear();
                drop(g);
                self.notify("rec", "Recording started");
                Ok(())
            }
            Err(m) => {
                let _ = fs::remove_file(out.with_extension("mp4.part"));
                #[cfg(windows)]
                self.set_err(&format!("The built-in engine could not start recording: {}", m));
                Err(m)
            }
        }
    }

    fn stop_native_record(&self) -> Result<(), String> {
        let nr = self.m.lock().unwrap().native_rec.take().ok_or("not recording")?;
        nr.eng.stop_and_wait();
        let eng_err = nr.eng.error.lock().unwrap().clone();
        let rec = nr.rec.lock().unwrap().take().ok_or("the recording was already closed")?;
        let res = rec.finish(&nr.out);
        match res {
            Ok(()) => {
                let folder = nr.out.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                self.notify("ok", &format!("Saved a recording to \"{}\"", folder));
                Ok(())
            }
            Err(e) => {
                self.notify("err", "Recording failed - see the message in the app");
                self.set_err(&format!("record: {} {}", e, eng_err));
                Err(e)
            }
        }
    }

    pub fn start_record(&self) -> Result<(), String> {
        let s = self.snapshot()?;
        if s.native_engine && cfg!(windows) {
            return self.start_native_record(&s);
        }
        #[cfg(target_os = "linux")]
        if s.native_engine && (s.codec == "h264" || s.codec == "hevc" || self.ffmpeg().is_empty()) {
            match self.start_native_record(&s) {
                Ok(()) => return Ok(()),
                Err(m) => {
                    self.log_line(&format!("built-in recording could not start, using ffmpeg instead: {}", m));
                    self.prepare_ffmpeg_fallback();
                    let g = self.m.lock().unwrap();
                    self.ready(&g)?;
                }
            }
        }
        {
            let mut g = self.m.lock().unwrap();
            self.reap_locked(&mut g);
            if g.record.is_some() {
                return Err("already recording".into());
            }
        }
        let (kind, name) = self.resolve_encoder(&s)?;
        let dir = self.out_dir(&s)?;
        let out = dir.join(format!("{}.mp4", local_fmt(SystemTime::now(), "Video_%Y-%m-%d_%H-%M-%S"))).to_string_lossy().to_string();
        let ws = if is_wayland() { Some(self.open_way(&s, s.fps, 0)?) } else { None };
        let (inp, outs, note) = match self.capture_args(&s, &kind, ws.as_ref()) {
            Ok(x) => x,
            Err(e) => {
                if let Some(mut w) = ws {
                    w.kill();
                }
                return Err(e);
            }
        };
        let mut args = sv(&["-hide_banner", "-loglevel", "error", "-stats", "-stats_period", "5", "-y"]);
        args.extend(inp);
        args.extend(outs);
        args.extend(enc_args(&kind, &name, &s, true));
        args.extend(sv(&["-movflags", "+faststart", &out]));
        let p = self.start_ff("record", &args, &dir, ws)?;
        {
            let mut g = self.m.lock().unwrap();
            g.record = Some(Arc::new(Session { p, started: Instant::now(), stopping: AtomicBool::new(false), stalled: AtomicBool::new(false), out_path: out, perf: Perf::new() }));
            g.last_err.clear();
        }
        self.notify("rec", &with_note("Recording started", &note));
        Ok(())
    }

    pub fn stop_record(&self) -> Result<(), String> {
        if self.m.lock().unwrap().native_rec.is_some() {
            return self.stop_native_record();
        }
        let s = {
            let g = self.m.lock().unwrap();
            let Some(s) = g.record.clone() else { return Err("not recording".into()) };
            s.stopping.store(true, Ordering::SeqCst);
            s
        };
        stop_proc(&s.p);
        self.m.lock().unwrap().record = None;
        let ok = fs::metadata(&s.out_path).map(|m| m.len() > 0).unwrap_or(false);
        if ok {
            let folder = Path::new(&s.out_path).parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            self.notify("ok", &format!("Saved a recording to \"{}\"", folder));
        } else {
            self.notify("err", "Recording failed - see the message in the app");
            self.set_err(&format!("record: {}", tail_log(&s.p.log)));
        }
        Ok(())
    }

    pub fn start_replay(&self) -> Result<(), String> {
        let s = self.snapshot()?;
        if s.native_engine && (cfg!(windows) || s.codec == "h264" || s.codec == "hevc" || self.ffmpeg().is_empty()) {
            #[cfg(windows)]
            return self.start_native(&s);
            #[cfg(not(windows))]
            {
                match self.start_native(&s) {
                    Ok(()) => return Ok(()),
                    Err(m) => {
                        self.log_line(&format!("built-in engine could not start, using ffmpeg instead: {}", m));
                        self.prepare_ffmpeg_fallback();
                        let g = self.m.lock().unwrap();
                        self.ready(&g)?;
                    }
                }
            }
        }
        let prev = {
            let mut g = self.m.lock().unwrap();
            self.reap_locked(&mut g);
            if g.replay.is_some() {
                return Err("Instant Replay is already on".into());
            }
            g.replay_stop.clone()
        };
        if let Some(d) = prev {
            let g = d.0.lock().unwrap();
            let _ = d.1.wait_timeout_while(g, Duration::from_secs(6), |x| !*x);
        }
        let (kind, name) = self.resolve_encoder(&s)?;
        let quiet = self.m.lock().unwrap().replay_quiet;
        if !quiet {
            let _ = fs::remove_dir_all(&self.seg_dir);
        }
        fs::create_dir_all(&self.seg_dir).map_err(|e| e.to_string())?;
        let wrap = (s.replay_seconds + SEG_SECONDS - 1) / SEG_SECONDS + 3;
        let ws = if is_wayland() { Some(self.open_way(&s, s.fps, 0)?) } else { None };
        let (inp, outs, note) = match self.capture_args(&s, &kind, ws.as_ref()) {
            Ok(x) => x,
            Err(e) => {
                if let Some(mut w) = ws {
                    w.kill();
                }
                return Err(e);
            }
        };
        let mut args = sv(&["-hide_banner", "-loglevel", "error", "-stats", "-stats_period", "5", "-y"]);
        args.extend(inp);
        args.extend(outs);
        args.extend(enc_args(&kind, &name, &s, false));
        args.extend(sv(&["-force_key_frames", &format!("expr:gte(t,n_forced*{})", SEG_SECONDS), "-f", "segment",
            "-segment_time", &SEG_SECONDS.to_string(), "-segment_wrap", &wrap.to_string(), "-segment_format", "mpegts", "seg%04d.ts"]));
        let p = self.start_ff("replay", &args, &self.seg_dir, ws)?;
        {
            let mut g = self.m.lock().unwrap();
            g.replay = Some(Arc::new(Session { p, started: Instant::now(), stopping: AtomicBool::new(false), stalled: AtomicBool::new(false), out_path: String::new(), perf: Perf::new() }));
            g.replay_quiet = false;
            g.last_err.clear();
        }
        if !quiet {
            self.notify("rec", &with_note("Instant Replay is on", &note));
        }
        Ok(())
    }

    fn replay_off_flag(&self) -> PathBuf {
        self.data_dir.join("replay_off")
    }

    /// Start/stop Instant Replay because the user asked: remembered, so "always on" can resume after a restart.
    pub fn replay_user(&self, on: bool) -> Result<(), String> {
        if on {
            let _ = fs::remove_file(self.replay_off_flag());
            self.start_replay()
        } else {
            let _ = fs::write(self.replay_off_flag(), b"1");
            self.stop_replay()
        }
    }

    /// At launch: bring Instant Replay back if that is wanted and it was not turned off by hand.
    pub fn auto_start_replay(&self) {
        let want = self.m.lock().unwrap().settings.replay_auto && !self.replay_off_flag().exists();
        if !want {
            return;
        }
        std::thread::spawn(|| {
            let a = app();
            for i in 0..6 {
                // ffmpeg may still be getting installed / detected, or the desktop not ready yet after logging in
                if a.replay_running() {
                    return;
                }
                match a.start_replay() {
                    Ok(()) => return,
                    Err(e) if e.contains("already on") => return,
                    Err(e) => {
                        if i == 5 {
                            a.set_err(&e);
                        }
                    }
                }
                std::thread::sleep(Duration::from_secs(5));
            }
        });
    }

    /// Adds or removes the "start with the computer" entry for the current user.
    pub fn apply_startup(&self, on: bool) {
        #[cfg(windows)]
        {
            let Ok(exe) = std::env::current_exe() else { return };
            let mut cmd = Command::new("reg");
            if on {
                cmd.args(["add", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "EvilDuckClip", "/t", "REG_SZ", "/d",
                    &format!("\"{}\" --startup", exe.display()), "/f"]);
            } else {
                cmd.args(["delete", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "EvilDuckClip", "/f"]);
            }
            hide_window(&mut cmd);
            cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            let _ = cmd.status();
        }
        #[cfg(unix)]
        {
            let dir = home().join(".config").join("autostart");
            let file = dir.join("evilduckclip.desktop");
            if on {
                let exe = std::env::var("APPIMAGE").ok().filter(|s| !s.is_empty())
                    .or_else(|| std::env::current_exe().ok().map(|p| p.to_string_lossy().to_string()));
                let Some(exe) = exe else { return };
                if exe.contains('"') || exe.contains('\n') {
                    return;
                }
                let _ = fs::create_dir_all(&dir);
                let _ = fs::write(&file, format!("[Desktop Entry]\nType=Application\nName=EvilDuckClip\nExec=\"{}\" --startup\nTerminal=false\nX-GNOME-Autostart-enabled=true\n", exe));
            } else {
                let _ = fs::remove_file(&file);
            }
        }
    }

    pub fn stop_replay(&self) -> Result<(), String> {
        let nat = self.m.lock().unwrap().native.take();
        if let Some(n) = nat {
            n.stop();
            self.notify("info", "Instant Replay is off");
            return Ok(());
        }
        let (s, done) = {
            let mut g = self.m.lock().unwrap();
            let Some(s) = g.replay.take() else {
                if g.replay_quiet {
                    g.replay_quiet = false; // cancels a pending automatic restart
                    return Ok(());
                }
                return Err("Instant Replay is off".into());
            };
            s.stopping.store(true, Ordering::SeqCst);
            let done: Done = Arc::new((Mutex::new(false), Condvar::new()));
            g.replay_stop = Some(done.clone());
            (s, done)
        };
        std::thread::spawn(move || {
            stop_proc_fast(&s.p);
            *done.0.lock().unwrap() = true;
            done.1.notify_all();
        });
        self.notify("info", "Instant Replay is off");
        Ok(())
    }

    pub fn save_replay(&self) -> Result<(), String> {
        let nat = self.m.lock().unwrap().native.clone();
        if let Some(n) = nat {
            return self.save_native(&n);
        }
        let (r, s) = {
            let mut g = self.m.lock().unwrap();
            self.reap_locked(&mut g);
            (g.replay.clone(), g.settings.clone())
        };
        if r.is_none() && !self.m.lock().unwrap().replay_quiet {
            self.notify("err", "Instant Replay is off - turn it on first");
            return Err("Instant Replay is off".into());
        }
        // (while the capture restarts itself, the footage buffered so far can still be saved)
        let mut segs: Vec<(String, SystemTime)> = vec![];
        for e in fs::read_dir(&self.seg_dir).map_err(|e| e.to_string())?.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if !n.starts_with("seg") || !n.ends_with(".ts") {
                continue;
            }
            if let Ok(m) = e.metadata() {
                if m.is_file() && m.len() > 0 {
                    segs.push((n, m.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
                }
            }
        }
        if segs.is_empty() {
            let mut why = "Nothing buffered yet".to_string();
            let mut detail = "nothing buffered yet".to_string();
            if r.as_ref().map_or(true, |r| r.started.elapsed() < Duration::from_secs(15)) {
                why = "Instant Replay only just started - try again in a few seconds".into();
            } else if let Some(r) = &r {
                let t = tail_log(&r.p.log);
                if !t.is_empty() {
                    detail += &format!(": {}", t);
                }
            }
            self.notify("err", &why);
            return Err(detail);
        }
        segs.sort_by_key(|x| x.1);
        let need = ((s.replay_seconds + SEG_SECONDS - 1) / SEG_SECONDS + 1) as usize;
        if segs.len() > need {
            segs.drain(..segs.len() - need);
        }
        let snap = self.data_dir.join(format!("snap_{}_{}", std::process::id(), local_fmt(SystemTime::now(), "%H%M%S")));
        fs::create_dir_all(&snap).map_err(|e| e.to_string())?;
        let _guard = RmDir(snap.clone());
        let mut lines = vec![];
        for (n, _) in &segs {
            let dst = snap.join(n);
            if fs::copy(self.seg_dir.join(n), &dst).is_ok() {
                lines.push(format!("file '{}'", dst.to_string_lossy().replace('\'', "'\\''")));
            }
        }
        if lines.is_empty() {
            return Err("could not read the buffer".into());
        }
        let list = snap.join("list.txt");
        fs::write(&list, lines.join("\n") + "\n").map_err(|e| e.to_string())?;
        let dir = self.out_dir(&s)?;
        let out = dir.join(format!("{}.mp4", local_fmt(SystemTime::now(), "Replay_%Y-%m-%d_%H-%M-%S"))).to_string_lossy().to_string();
        let mut args = sv(&["-hide_banner", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0", "-i", &list.to_string_lossy(), "-c", "copy"]);
        if s.codec == "hevc" {
            args.extend(sv(&["-tag:v", "hvc1"]));
        }
        args.extend(sv(&["-movflags", "+faststart", &out]));
        let (msg, ok) = self.run_ff(Duration::from_secs(120), &args);
        if !ok {
            self.set_err(&format!("save replay: {}", msg.trim()));
            self.notify("err", "Could not save the replay");
            return Err(msg.trim().to_string());
        }
        let folder = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        self.notify("ok", &format!("Saved a {} replay of this monitor to \"{}\"", spoken_duration(s.replay_seconds), folder));
        Ok(())
    }

    pub fn screenshot(&self) -> Result<(), String> {
        let s = self.snapshot()?;
        let dir = self.out_dir(&s)?;
        let out = dir.join(format!("{}.png", local_fmt(SystemTime::now(), "Screenshot_%Y-%m-%d_%H-%M-%S"))).to_string_lossy().to_string();
        #[cfg(windows)]
        let (msg, ok) = if s.native_engine {
            match crate::engine::win::screenshot_png(s.monitor.max(0) as usize, s.cursor, Path::new(&out)) { Ok(()) => (String::new(), true), Err(e) => (e, false) }
        } else {
            self.grab_screenshot(&s, &out)
        };
        #[cfg(not(windows))]
        let (msg, ok) = {
            #[cfg(target_os = "linux")]
            let native = if s.native_engine {
                match crate::engine::linux::screenshot_png(s.monitor.max(0) as usize, s.cursor, &self.data_dir, Path::new(&out)) {
                    Ok(()) => Some((String::new(), true)),
                    Err(e) => { self.log_line(&format!("built-in screenshot failed, using ffmpeg: {}", e)); None }
                }
            } else { None };
            #[cfg(not(target_os = "linux"))]
            let native: Option<(String, bool)> = None;
            native.unwrap_or_else(|| self.grab_screenshot(&s, &out))
        };
        if !ok {
            self.set_err(&format!("screenshot: {}", msg.trim()));
            self.notify("err", "Screenshot failed");
            return Err(msg.trim().to_string());
        }
        let folder = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        self.notify("ok", &format!("Saved a screenshot to \"{}\"", folder));
        Ok(())
    }

    pub fn stop_all(&self) {
        let _ = self.stop_record();
        let _ = self.stop_replay();
        let d = self.m.lock().unwrap().replay_stop.clone();
        if let Some(d) = d {
            let g = d.0.lock().unwrap();
            let _ = d.1.wait_timeout_while(g, Duration::from_secs(5), |x| !*x);
        }
    }

    pub fn install_ffmpeg(&self) {
        {
            let mut g = self.m.lock().unwrap();
            if g.installing {
                return;
            }
            g.installing = true;
            g.last_err.clear();
        }
        std::thread::spawn(|| {
            let a = app();
            let res = install_ffmpeg();
            let p = find_ffmpeg();
            {
                let mut g = a.m.lock().unwrap();
                g.installing = false;
                if !p.is_empty() {
                    g.ffmpeg = p.clone();
                } else {
                    let mut msg = "ffmpeg could not be installed automatically".to_string();
                    if let Err(e) = res {
                        msg += &format!(": {}", e);
                    }
                    g.last_err = msg;
                }
            }
            if !p.is_empty() {
                a.check_ffmpeg();
                a.notify("ok", "ffmpeg installed");
            }
        });
    }

    pub fn audio_devices(&self, refresh: bool) -> Vec<String> {
        {
            let g = self.m.lock().unwrap();
            if !refresh {
                if let Some(c) = &g.audio_cache {
                    if g.audio_at.elapsed() < Duration::from_secs(300) {
                        return c.clone();
                    }
                }
            }
        }
        #[cfg(any(windows, target_os = "linux"))]
        let native = self.m.lock().unwrap().settings.native_engine;
        #[cfg(not(any(windows, target_os = "linux")))]
        let native = false;
        let list = if native { native_audio_list() } else if self.ffmpeg().is_empty() { vec![] } else { pulse_sources() };
        let mut g = self.m.lock().unwrap();
        g.audio_cache = Some(list.clone());
        g.audio_at = Instant::now();
        list
    }

    // ------------------------------------------------------------ gallery

    fn gal_load(&self) -> Gal {
        fs::read(self.data_dir.join("gallery.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    fn gal_save(&self, g: &Gal) {
        if let Ok(b) = serde_json::to_vec(g) {
            let tmp = self.data_dir.join("gallery.json.tmp");
            if fs::write(&tmp, b).is_ok() {
                let _ = fs::rename(&tmp, self.data_dir.join("gallery.json"));
            }
        }
    }

    pub fn recent(&self) -> Vec<RecentItem> {
        let root = PathBuf::from(self.m.lock().unwrap().settings.output_dir.clone());
        let gal = { let _g = self.gal_mu.lock().unwrap(); self.gal_load() };
        let mut files: Vec<(RecentItem, SystemTime)> = vec![];
        let mut visit = |dir: &Path, folder: &str| {
            for e in fs::read_dir(dir).into_iter().flatten().flatten() {
                let Ok(ft) = e.file_type() else { continue };
                if !ft.is_file() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().to_string();
                let lower = name.to_lowercase();
                let path = if folder.is_empty() { name.clone() } else { format!("{}/{}", folder, name) };
                let kind = if lower.ends_with(".mp4") {
                    if name.starts_with("Replay_") || gal.kinds.get(&path).map_or(false, |k| k == "replay") { "replay" } else { "video" }
                } else if lower.ends_with(".png") {
                    "image"
                } else {
                    continue;
                };
                let Ok(m) = e.metadata() else { continue };
                let mod_t = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                let fav = gal.favs.iter().any(|f| f == &path);
                files.push((RecentItem {
                    name, path, folder: folder.to_string(), kind: kind.into(),
                    size_mb: ((m.len() as f64 / 1048576.0 * 10.0 + 0.5) as i64) as f64 / 10.0,
                    when: local_fmt(mod_t, "%-d %b %H:%M"), fav,
                }, mod_t));
            }
        };
        visit(&root, "");
        for e in fs::read_dir(&root).into_iter().flatten().flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                let n = e.file_name().to_string_lossy().to_string();
                visit(&e.path(), &n);
            }
        }
        files.sort_by(|a, b| b.1.cmp(&a.1));
        // favourites always come first (newest first), then the newest others
        let (favs, rest): (Vec<_>, Vec<_>) = files.into_iter().partition(|x| x.0.fav);
        favs.into_iter().chain(rest.into_iter().take(80)).map(|x| x.0).collect()
    }

    pub fn is_fav(&self, rel: &str) -> bool {
        let _g = self.gal_mu.lock().unwrap();
        self.gal_load().favs.iter().any(|f| f == rel)
    }

    pub fn set_favorite(&self, rel: &str, on: bool) -> Result<(), String> {
        self.media_path(rel).filter(|p| p.is_file()).ok_or("that clip could not be found")?;
        let _g = self.gal_mu.lock().unwrap();
        let mut gal = self.gal_load();
        gal.favs.retain(|f| f != rel);
        if on {
            gal.favs.push(rel.to_string());
        }
        self.gal_save(&gal);
        Ok(())
    }

    /// Renames a clip (keeps its folder and extension). Returns the new relative path.
    pub fn rename_clip(&self, rel: &str, new_name: &str) -> Result<String, String> {
        let full = self.media_path(rel).filter(|p| p.is_file()).ok_or("that clip could not be found")?;
        let ext = full.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default();
        let mut stem: String = new_name.trim().chars().filter(|c| !c.is_control() && !"/\\:*?\"<>|".contains(*c)).collect();
        let dot = format!(".{}", ext.to_lowercase());
        if stem.to_lowercase().ends_with(&dot) {
            stem.truncate(stem.len() - dot.len());
        }
        let stem = stem.trim().trim_end_matches('.').trim().to_string();
        if stem.is_empty() {
            return Err("type a name first".into());
        }
        if stem.chars().count() > 100 {
            return Err("that name is too long (100 characters at most)".into());
        }
        let up = stem.to_uppercase();
        let base = up.split('.').next().unwrap_or("");
        if ["CON", "PRN", "AUX", "NUL"].contains(&base) || ((base.starts_with("COM") || base.starts_with("LPT")) && base.len() == 4 && base.as_bytes()[3].is_ascii_digit()) {
            return Err("Windows does not allow that name".into());
        }
        let dir = full.parent().ok_or("bad path")?.to_path_buf();
        let target = dir.join(format!("{}.{}", stem, ext));
        if target == full {
            return Ok(rel.to_string());
        }
        if target.exists() {
            return Err("a clip with that name already exists".into());
        }
        let new_rel = match rel.rsplit_once('/') {
            Some((d, _)) => format!("{}/{}.{}", d, stem, ext),
            None => format!("{}.{}", stem, ext),
        };
        let _g = self.gal_mu.lock().unwrap();
        let mut gal = self.gal_load();
        let was_replay = gal.kinds.get(rel).map_or(false, |k| k == "replay") || full.file_name().map_or(false, |n| n.to_string_lossy().starts_with("Replay_"));
        fs::rename(&full, &target).map_err(|e| format!("could not rename (is the clip open in another program?): {}", e))?;
        for f in gal.favs.iter_mut() {
            if f == rel {
                *f = new_rel.clone();
            }
        }
        gal.kinds.remove(rel);
        if was_replay {
            gal.kinds.insert(new_rel.clone(), "replay".into());
        }
        self.gal_save(&gal);
        Ok(new_rel)
    }

    /// One decoded picture of a clip as a JPEG: Windows' own decoders first, ffmpeg (if installed) as the fallback.
    pub fn frame_jpeg(&self, full: &Path, at: f64, w: u32, allow_ffmpeg: bool) -> Option<Vec<u8>> {
        #[cfg(windows)]
        {
            match crate::engine::decode_win::frame_jpeg(full, at, w) {
                Ok(b) => return Some(b),
                Err(e) => {
                    // some files (other muxers, extra tracks) are not accepted as they are: give the decoder a clean video-only copy
                    let tmp = self.data_dir.join("decode-copy.mp4");
                    if let Ok((rs, _)) = crate::engine::mp4r::trim_ex(full, &tmp, (at - 3.0).max(0.0), at + 2.0, true) {
                        let r = crate::engine::decode_win::frame_jpeg(&tmp, (at - rs).max(0.0), w);
                        let _ = fs::remove_file(&tmp);
                        if let Ok(b) = r {
                            return Some(b);
                        }
                    }
                    self.log_line(&format!("built-in decoder failed on {}: {}", win_base(&full.to_string_lossy()), e));
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            // the pure-Rust decoder: used when the built-in engine is on, or when there is no ffmpeg to ask
            if self.m.lock().unwrap().settings.native_engine || self.ffmpeg().is_empty() || !allow_ffmpeg {
                match crate::engine::sw::frame_jpeg(full, at, w) {
                    Ok(b) => return Some(b),
                    Err(e) => self.log_line(&format!("built-in decoder failed on {}: {}", win_base(&full.to_string_lossy()), e)),
                }
            }
        }
        let ff = if allow_ffmpeg { self.ffmpeg() } else { String::new() };
        if ff.is_empty() {
            return None;
        }
        let mut cmd = Command::new(&ff);
        cmd.args(["-v", "error", "-ss", &format!("{:.3}", at.max(0.0)), "-i", &full.to_string_lossy(), "-frames:v", "1", "-vf", &format!("scale={}:-2", w), "-q:v", "5", "-f", "image2pipe", "-vcodec", "mjpeg", "-"])
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        nice_child(&mut cmd);
        let out = cmd.output().ok()?;
        if out.stdout.len() > 100 { Some(out.stdout) } else { None }
    }

    /// A small JPEG preview of a clip or screenshot, made on first use and cached.
    pub fn thumb_path(&self, rel: &str) -> Option<PathBuf> {
        let full = self.media_path(rel).filter(|p| p.is_file())?;
        let m = fs::metadata(&full).ok()?;
        let mt = m.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let mut h: u64 = 0xcbf29ce484222325;
        for b in format!("{}|{}|{}", rel, m.len(), mt).bytes() {
            h = (h ^ b as u64).wrapping_mul(0x100000001b3);
        }
        let dir = self.data_dir.join("thumbs");
        let out = dir.join(format!("{:016x}.jpg", h));
        if out.is_file() {
            return Some(out);
        }
        let _g = self.thumb_mu.lock().unwrap();
        if out.is_file() {
            return Some(out);
        }
        let _ = fs::create_dir_all(&dir);
        let is_img0 = full.extension().map_or(false, |e| e.to_string_lossy().eq_ignore_ascii_case("png"));
        if !is_img0 {
            // our own decoding path (no ffmpeg needed on Windows)
            let dur = self.clip_duration(&full).unwrap_or(0.0);
            let at = if dur > 2.0 { 1.0 } else { 0.0 };
            if let Some(b) = self.frame_jpeg(&full, at, 360, true) {
                if fs::write(&out, b).is_ok() {
                    return Some(out);
                }
            }
        }
        if self.ffmpeg().is_empty() {
            return None;
        }
        let is_img = full.extension().map_or(false, |e| e.to_string_lossy().eq_ignore_ascii_case("png"));
        let (inp, outs) = (full.to_string_lossy().to_string(), out.to_string_lossy().to_string());
        let try_at = |ss: Option<&str>| -> bool {
            let mut a = sv(&["-hide_banner", "-loglevel", "error", "-y"]);
            if let Some(t) = ss {
                a.extend(sv(&["-ss", t]));
            }
            a.extend(sv(&["-i", &inp, "-frames:v", "1", "-vf", "scale=360:-2", "-q:v", "5", &outs]));
            let (_, ok) = self.run_ff(Duration::from_secs(20), &a);
            ok && fs::metadata(&outs).map(|m| m.len() > 0).unwrap_or(false)
        };
        let ok = if is_img { try_at(None) } else { try_at(Some("1")) || try_at(None) };
        if ok { Some(out) } else { None }
    }

    fn within_root(&self, rel: &str) -> Option<PathBuf> {
        let root = PathBuf::from(self.m.lock().unwrap().settings.output_dir.clone());
        let mut full = root.clone();
        for part in rel.split('/') {
            match part {
                "" | "." => {}
                ".." => return None,
                p => full.push(p),
            }
        }
        if full == root || !full.starts_with(&root) {
            return None;
        }
        Some(full)
    }

    pub fn media_path(&self, rel: &str) -> Option<PathBuf> {
        let full = self.within_root(rel)?;
        let ext = full.extension()?.to_string_lossy().to_lowercase();
        if ext == "mp4" || ext == "png" { Some(full) } else { None }
    }

    pub fn clip_path(&self, rel: &str) -> Option<PathBuf> {
        let full = self.within_root(rel)?;
        let ok = full.extension().map(|e| e.to_string_lossy().eq_ignore_ascii_case("mp4")).unwrap_or(false) && full.is_file();
        if ok { Some(full) } else { None }
    }

    pub fn open_in_root(&self, rel: &str) -> Option<PathBuf> {
        let full = self.within_root(rel)?;
        if full.is_file() { Some(full) } else { None }
    }

    pub fn delete_clips(&self, paths: &[String]) -> (usize, Vec<String>, usize) {
        let root = PathBuf::from(self.m.lock().unwrap().settings.output_dir.clone());
        let favs = { let _g = self.gal_mu.lock().unwrap(); self.gal_load().favs };
        let mut done = 0;
        let mut kept = 0;
        let mut failed = vec![];
        for rel in paths {
            if favs.iter().any(|f| f == rel) {
                kept += 1; // favourites cannot be deleted until they are un-favourited
                continue;
            }
            let Some(full) = self.media_path(rel) else {
                failed.push(rel.clone());
                continue;
            };
            match fs::remove_file(&full) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    failed.push(rel.clone());
                    continue;
                }
            }
            done += 1;
            if let Some(dir) = full.parent() {
                if dir != root {
                    let _ = fs::remove_dir(dir); // only succeeds when empty
                }
            }
        }
        (done, failed, kept)
    }

    pub fn clip_duration(&self, full: &Path) -> Result<f64, String> {
        // our own MP4 reader first: instant, and needs no ffmpeg
        if full.extension().map_or(false, |e| e.to_string_lossy().eq_ignore_ascii_case("mp4")) {
            if let Ok(m) = crate::engine::mp4r::open(full) {
                if m.secs() > 0.0 {
                    return Ok(m.secs());
                }
            }
        }
        if self.ffmpeg().is_empty() {
            return Err("ffmpeg is not installed".into());
        }
        let (out, _) = self.run_ff(Duration::from_secs(30), &sv(&["-hide_banner", "-i", &full.to_string_lossy()]));
        clip::parse_duration(&out).ok_or_else(|| "could not read the clip length".to_string())
    }

    pub fn trim_clip(&self, req: &TrimReq) -> Result<String, String> {
        let full = self.clip_path(&req.path).ok_or("that clip could not be found")?;
        if req.replace && self.is_fav(&req.path) {
            return Err("This clip is a favourite. Un-favourite it first to replace the original, or save the trim as a new clip.".into());
        }
        let dur = self.clip_duration(&full)?;
        let (start, end) = clip::validate_trim(req.start, req.end, dur)?;
        let _g = self.trim_mu.lock().unwrap();
        let s = self.m.lock().unwrap().settings.clone();
        if !req.precise {
            // lossless cut with our own MP4 code (no ffmpeg); falls through to ffmpeg for files it cannot read
            let full_s = full.to_string_lossy().to_string();
            let final_s = if req.replace { full_s.clone() } else { clip::trim_name(&full_s, &|p| Path::new(p).is_file()) };
            let tmp = format!("{}.part.mp4", final_s.trim_end_matches(".mp4"));
            let _rm = RmFile(tmp.clone());
            if crate::engine::mp4r::trim(&full, Path::new(&tmp), start, end).is_ok() && fs::metadata(&tmp).map(|m| m.len() > 0).unwrap_or(false) {
                fs::rename(&tmp, &final_s).map_err(|e| format!("could not save the trimmed clip (is it open in another program?): {}", e))?;
                let rel = Path::new(&final_s).strip_prefix(&s.output_dir).map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| win_base(&final_s).to_string());
                self.notify("ok", &format!("Trimmed clip saved: {}", rel));
                return Ok(rel);
            }
        }
        #[cfg(windows)]
        if req.precise && s.native_engine {
            // frame-exact cut with Windows' own decoder and encoder (no ffmpeg)
            let full_s = full.to_string_lossy().to_string();
            let final_s = if req.replace { full_s.clone() } else { clip::trim_name(&full_s, &|p| Path::new(p).is_file()) };
            let tmp = format!("{}.part.mp4", final_s.trim_end_matches(".mp4"));
            let _rm = RmFile(tmp.clone());
            let bps = (target_mbps(&s).clamp(2.0, 150.0) * 1e6) as u32;
            match crate::engine::decode_win::trim_precise(&full, Path::new(&tmp), start, end, bps, s.codec == "hevc") {
                Ok(()) if fs::metadata(&tmp).map(|m| m.len() > 0).unwrap_or(false) => {
                    fs::rename(&tmp, &final_s).map_err(|e| format!("could not save the trimmed clip (is it open in another program?): {}", e))?;
                    let rel = Path::new(&final_s).strip_prefix(&s.output_dir).map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|_| win_base(&final_s).to_string());
                    self.notify("ok", &format!("Trimmed clip saved: {}", rel));
                    return Ok(rel);
                }
                Ok(()) => {}
                Err(e) => {
                    self.log_line(&format!("built-in precise trim failed: {}", e));
                    if self.ffmpeg().is_empty() {
                        return Err(format!("precise trim failed: {}", e));
                    }
                }
            }
        }
        #[cfg(target_os = "linux")]
        if req.precise && (s.native_engine || self.ffmpeg().is_empty()) {
            // frame-exact cut with the built-in decoder and encoder (no ffmpeg)
            let full_s = full.to_string_lossy().to_string();
            let final_s = if req.replace { full_s.clone() } else { clip::trim_name(&full_s, &|p| Path::new(p).is_file()) };
            let tmp = format!("{}.part.mp4", final_s.trim_end_matches(".mp4"));
            let _rm = RmFile(tmp.clone());
            let bps = (target_mbps(&s).clamp(2.0, 150.0) * 1e6) as u32;
            match crate::engine::sw::trim_precise(&full, Path::new(&tmp), start, end, bps) {
                Ok(()) if fs::metadata(&tmp).map(|m| m.len() > 0).unwrap_or(false) => {
                    fs::rename(&tmp, &final_s).map_err(|e| format!("could not save the trimmed clip (is it open in another program?): {}", e))?;
                    let rel = Path::new(&final_s).strip_prefix(&s.output_dir).map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|_| win_base(&final_s).to_string());
                    self.notify("ok", &format!("Trimmed clip saved: {}", rel));
                    return Ok(rel);
                }
                Ok(()) => {}
                Err(e) => {
                    self.log_line(&format!("built-in precise trim failed: {}", e));
                    if self.ffmpeg().is_empty() {
                        return Err(format!("precise trim failed: {}", e));
                    }
                }
            }
        }
        let mut venc = vec![];
        if req.precise {
            let mut ts = s.clone();
            if ts.encoder == "vaapi" {
                ts.encoder = "cpu".into(); // hardware frames need extra setup, software is fine for a trim
            }
            let (mut kind, mut name) = self.resolve_encoder(&ts)?;
            if kind == "vaapi" {
                ts.encoder = "cpu".into();
                (kind, name) = self.resolve_encoder(&ts)?;
            }
            venc = enc_args(&kind, &name, &ts, true);
        }
        let full_s = full.to_string_lossy().to_string();
        let final_s = if req.replace { full_s.clone() } else { clip::trim_name(&full_s, &|p| Path::new(p).is_file()) };
        let stem = final_s.strip_suffix(".mp4").or_else(|| final_s.strip_suffix(".MP4")).unwrap_or(&final_s).to_string();
        let tmp = format!("{}.part.mp4", stem);
        let _rm = RmFile(tmp.clone());
        let (msg, ok) = self.run_ff(Duration::from_secs(1800), &clip::trim_args(&full_s, &tmp, start, end, req.precise, &venc));
        if !ok {
            return Err(format!("trim failed: {}", msg.trim()));
        }
        if fs::metadata(&tmp).map(|m| m.len() == 0).unwrap_or(true) {
            return Err("trim produced an empty file".into());
        }
        fs::rename(&tmp, &final_s).map_err(|e| format!("could not save the trimmed clip (is it open in another program?): {}", e))?;
        let rel = Path::new(&final_s).strip_prefix(&s.output_dir).map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| win_base(&final_s).to_string());
        self.notify("ok", &format!("Trimmed clip saved: {}", rel));
        Ok(rel)
    }

    // ------------------------------------------------------------ window

    pub fn show_ui(&self) {
        {
            let mut g = self.m.lock().unwrap();
            if g.ui {
                return;
            }
            g.ui = true;
            g.ui_started = Instant::now();
        }
        ui_open(&format!("http://{}/", LISTEN), 1280, 840, || app().on_ui_closed());
    }

    pub fn on_ui_closed(&self) {
        self.reapply_hotkeys();
        let (hiding, lived, idle) = {
            let mut g = self.m.lock().unwrap();
            let hiding = g.hiding;
            g.hiding = false;
            g.ui = false;
            (hiding, g.ui_started.elapsed(), g.replay.is_none() && g.native.is_none() && g.record.is_none() && g.native_rec.is_none())
        };
        if !hiding && lived > Duration::from_secs(2) && idle {
            tray_remove();
            std::process::exit(0);
        }
    }

    pub fn hide_ui(&self) {
        let open = {
            let mut g = self.m.lock().unwrap();
            if g.ui {
                g.hiding = true;
            }
            g.ui
        };
        if open {
            ui_send("close");
        }
    }

    pub fn ui_open_now(&self) -> bool {
        self.m.lock().unwrap().ui
    }

    pub fn toggle_ui(&self) {
        if self.ui_open_now() { self.hide_ui() } else { self.show_ui() }
    }

    pub fn minimize(&self) {
        // With a tray icon the window simply goes to the tray (the app keeps running there).
        if tray_available() {
            self.hide_ui();
            return;
        }
        let busy = {
            let g = self.m.lock().unwrap();
            g.replay.is_some() || g.native.is_some() || g.record.is_some() || g.native_rec.is_some()
        };
        if !busy {
            ui_send("min");
            return;
        }
        self.hide_ui();
        show_indicator("Still running in the background - press your show/hide key to open EvilDuckClip", "ok");
    }

    /// Opens the window, or brings it to the front when it is already open.
    pub fn raise_ui(&self) {
        if self.ui_open_now() {
            ui_send("show");
        } else {
            self.show_ui();
        }
    }

    pub fn replay_running(&self) -> bool {
        let g = self.m.lock().unwrap();
        g.replay.is_some() || g.native.is_some() || g.replay_pending()
    }

    pub fn record_running(&self) -> bool {
        let g = self.m.lock().unwrap();
        g.record.is_some() || g.native_rec.is_some()
    }

    /// Tray menu: 1 open, 2 replay on/off, 3 save replay, 4 screenshot, 5 record start/stop, 6 quit.
    pub fn tray_action(&self, id: u32) {
        std::thread::spawn(move || {
            let a = app();
            let r = match id {
                1 => {
                    a.raise_ui();
                    Ok(())
                }
                2 => {
                    a.replay_user(!a.replay_running())
                }
                3 => a.save_replay(),
                4 => a.screenshot(),
                5 => {
                    if a.record_running() { a.stop_record() } else { a.start_record() }
                }
                6 => {
                    a.stop_all();
                    tray_remove();
                    std::thread::sleep(Duration::from_millis(200));
                    std::process::exit(0);
                }
                _ => Ok(()),
            };
            if let Err(e) = r {
                a.hk_fail(&e);
            }
        });
    }

    pub fn window_action(&self, action: &str, edge: &str) {
        match action {
            "min" => self.minimize(),
            "max" => ui_send("max"),
            "close" => ui_send("close"),
            "drag" => ui_send("drag"),
            "resize" => ui_resize(edge),
            _ => {}
        }
    }

    // ------------------------------------------------------------ hotkeys

    pub fn reapply_hotkeys(&self) {
        let (mode, custom) = {
            let g = self.m.lock().unwrap();
            (g.settings.hotkeys.clone(), g.settings.hotkey_custom.clone())
        };
        let r = crate::keys::set_mode(&mode, &custom);
        let mut g = self.m.lock().unwrap();
        g.hotkey_bad = r.bad;
        g.hotkey_labs = r.labels;
    }

    fn hk_fail(&self, e: &str) {
        self.set_err(e);
        self.notify("err", e);
        self.show_ui(); // the window is usually hidden when a hotkey is pressed, so bring up the message
    }

    pub fn on_hotkey(&self, id: usize) {
        let name = match id {
            HK_OVERLAY => "show/hide",
            HK_RECORD => "record",
            HK_SAVE => "save replay",
            HK_SHOT => "screenshot",
            HK_REPLAY => "replay on/off",
            _ => return,
        };
        {
            let mut g = self.m.lock().unwrap();
            g.hk_last = name.into();
            g.hk_last_at = Some(Instant::now());
        }
        match id {
            HK_OVERLAY => self.toggle_ui(),
            HK_RECORD => {
                let rec = self.record_running();
                std::thread::spawn(move || {
                    let a = app();
                    if rec {
                        let _ = a.stop_record();
                    } else if let Err(e) = a.start_record() {
                        a.hk_fail(&e);
                    }
                });
            }
            HK_SAVE => {
                std::thread::spawn(|| {
                    if let Err(e) = app().save_replay() {
                        app().hk_fail(&e);
                    }
                });
            }
            HK_SHOT => {
                std::thread::spawn(|| {
                    if let Err(e) = app().screenshot() {
                        app().hk_fail(&e);
                    }
                });
            }
            HK_REPLAY => {
                std::thread::spawn(|| {
                    let a = app();
                    let on = a.replay_running();
                    let r = a.replay_user(!on);
                    if let Err(e) = r {
                        a.hk_fail(&e);
                    }
                });
            }
            _ => {}
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct TrimReq {
    pub path: String,
    pub start: f64,
    pub end: f64,
    pub precise: bool,
    pub replace: bool,
}

struct RmDir(PathBuf);
impl Drop for RmDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
/// The sound choices of the built-in engine. On Linux every real microphone is listed by name.
fn native_audio_list() -> Vec<String> {
    let mut v = vec!["Desktop sound (what you hear)".to_string(), "Microphone".to_string(), "Desktop sound + microphone".to_string()];
    #[cfg(target_os = "linux")]
    {
        let mics: Vec<String> = crate::plat::pulse_sources().into_iter().filter(|n| n != "default" && !n.ends_with(".monitor")).collect();
        for m in &mics { v.push(format!("Microphone: {}", m)); }
        for m in &mics { v.push(format!("Desktop sound + microphone: {}", m)); }
    }
    v
}
/// The microphone named in a choice like "Microphone: alsa_input.usb-..." (None = the default one).
#[allow(dead_code)]
fn native_mic_name(name: &str) -> Option<String> {
    let i = name.find(": ")?;
    let n = name[i + 2..].trim();
    if n.is_empty() { None } else { Some(n.to_string()) }
}
/// 0 = no sound, 1 = desktop sound, 2 = microphone, 3 = both (from the audio device name chosen in the settings)
fn native_audio_mode(name: &str) -> u8 {
    let n = name.to_lowercase();
    if n.is_empty() { 0 } else if n.contains('+') || n.contains("both") { 3 } else if n.contains("micro") { 2 } else { 1 }
}

pub struct NativeRec {
    pub eng: Arc<crate::engine::win::Engine>,
    pub rec: Arc<Mutex<Option<crate::engine::rec::Recorder>>>,
    pub started: Instant,
    pub out: PathBuf,
}

struct RmFile(String);
impl Drop for RmFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub fn sv(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn with_note(msg: &str, note: &str) -> String {
    if note.is_empty() { msg.to_string() } else { format!("{} ({})", msg, note) }
}

fn even(n: i32) -> i32 {
    (n & !1).max(2)
}

pub fn tail_log(path: &str) -> String {
    let Ok(b) = fs::read(path) else { return String::new() };
    let raw = String::from_utf8_lossy(&b).to_string();
    // progress lines are not error messages
    let s = raw.split(|c| c == '\r' || c == '\n').filter(|l| !(l.contains("frame=") && l.contains("speed="))).collect::<Vec<_>>().join("\n").trim().to_string();
    if s.len() > 2400 {
        let mut i = s.len() - 1800;
        while !s.is_char_boundary(i) {
            i += 1;
        }
        let mut j = 600;
        while !s.is_char_boundary(j) {
            j -= 1;
        }
        return format!("{} ... {}", &s[..j], &s[i..]);
    }
    s
}
