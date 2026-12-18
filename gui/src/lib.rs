//! evilduckclip-gui: the native window. Talks to the daemon over its local HTTP API; no browser engine.
mod api;
use api::{enc, Api};
use serde_json::{json, Value};
use slint::{Model, ModelRc, SharedPixelBuffer, SharedString, VecModel, Rgba8Pixel};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::BufRead;
use std::rc::Rc;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

slint::include_modules!();

struct Ctx {
    api: Api,
    state: Value,
    items: Vec<Value>,
    sel: HashSet<String>,
    thumbs: HashMap<String, slint::Image>, // decoded pictures, only for the tiles on or near the screen
    thumb_jpg: HashMap<String, Vec<u8>>,   // every thumbnail stays as a small JPEG
    range: (usize, usize),                // clips (first, last) that are on or near the screen
    asked: HashSet<String>,
    toast_id: i64,
    toast_until: Option<std::time::Instant>,
    audio: Vec<String>,
    pending: Option<(String, String)>, // action kind, path
    upd: Value,
    tx_thumb: mpsc::Sender<(String, String)>,
    ed: Option<Ed>,
    tx_frame: mpsc::Sender<(String, String, String, f64)>,
}

struct Ed { path: String, url: String, dur: f64, start: f64, end: f64, pos: f64, precise: bool, busy: bool }

fn fmt_t1(x: f64) -> String { let x = x.max(0.0); let m = (x / 60.0).floor(); format!("{}:{:04.1}", m as i64, x - m * 60.0) }
fn parse_t(t: &str) -> Option<f64> {
    let t = t.trim();
    if let Some((a, b)) = t.split_once(':') { return Some(a.parse::<f64>().ok()? * 60.0 + b.parse::<f64>().ok()?); }
    t.parse::<f64>().ok()
}
fn ed_sync(ui: &App, e: &Ed) {
    ui.set_ed_dur(e.dur.max(0.1) as f32); ui.set_ed_start(e.start as f32); ui.set_ed_end(e.end as f32); ui.set_ed_pos(e.pos as f32);
    ui.set_ed_pos_text(ss(&fmt_t1(e.pos))); ui.set_ed_dur_text(ss(&fmt_t1(e.dur)));
    ui.set_ed_start_text(ss(&fmt_t1(e.start))); ui.set_ed_end_text(ss(&fmt_t1(e.end)));
    ui.set_ed_keep(ss(&if e.dur > 0.0 { fmt_t1(e.end - e.start) } else { String::new() }));
    ui.set_ed_of(ss(&if e.dur > 0.0 { format!("of {}", fmt_t1(e.dur)) } else { String::new() }));
    ui.set_ed_precise(e.precise); ui.set_ed_busy(e.busy);
}
fn ed_frame(c: &Ctx) {
    if let Some(e) = &c.ed {
        let ff = s_of(&c.state["ffmpegPath"]);
        let _ = c.tx_frame.send((if ff.is_empty() { "ffmpeg".into() } else { ff }, e.url.clone(), e.path.clone(), e.pos));
    }
}
fn grab_frame(ff: &str, url: &str, t: f64) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(ff);
    cmd.args(["-v", "error", "-ss", &format!("{:.3}", t), "-i", url, "-frames:v", "1", "-vf", "scale=960:-2", "-q:v", "5", "-f", "image2pipe", "-vcodec", "mjpeg", "-"])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    { use std::os::windows::process::CommandExt; cmd.creation_flags(0x08000000); }
    let out = cmd.output().ok()?;
    decode_jpeg(&out.stdout)
}

fn off(s: &str) -> String { if s.is_empty() { "Off".into() } else { s.into() } }
const HOTKEYS: [(&str, &str); 6] = [("auto","Automatic"),("quak","Quak (Ctrl+Z show/hide, Alt+Shift+S save replay, others default)"),("murphycuteboy","Murphycuteboy (= save replay, Ctrl+Z show/hide)"),("shadowplay","ShadowPlay style (Alt+Z, F9, F10, F1)"),("ctrlshift","Ctrl+Shift+F8 to F12"),("custom","Custom...")];
fn ss(s: &str) -> SharedString { SharedString::from(s) }
thread_local! { static LISTS: RefCell<HashMap<&'static str, Vec<String>>> = RefCell::new(HashMap::new()); }
thread_local! { static CLIPS: RefCell<Option<Rc<VecModel<Clip>>>> = RefCell::new(None); }
/// Only hands back a new model when the list really changed, so the UI is not rebuilt (and scroll positions and
/// half-finished clicks are not lost) on every poll.
fn strs_if(key: &'static str, v: Vec<String>) -> Option<ModelRc<SharedString>> {
    let same = LISTS.with(|l| l.borrow().get(key).map(|o| *o == v).unwrap_or(false));
    if same { return None; }
    LISTS.with(|l| l.borrow_mut().insert(key, v.clone()));
    Some(strs(v))
}
fn strs(v: Vec<String>) -> ModelRc<SharedString> { ModelRc::new(VecModel::from(v.into_iter().map(|s| SharedString::from(s)).collect::<Vec<_>>())) }
fn s_of(v: &Value) -> String { v.as_str().unwrap_or("").to_string() }

fn fmt_len(sec: i64) -> String {
    if sec % 60 == 0 { format!("{}m", sec / 60) } else { format!("{}s", sec) }
}
fn parse_len(t: &str) -> Option<i64> {
    let t = t.trim().to_lowercase();
    if t.is_empty() { return None; }
    if let Some((a, b)) = t.split_once(':') {
        let (a, b) = (a.parse::<i64>().ok()?, b.parse::<i64>().ok()?);
        return Some(a * 60 + b);
    }
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let unit = t[digits.len()..].trim();
    let n: f64 = digits.parse().ok()?;
    let m = match unit.chars().next() { None | Some('s') => 1.0, Some('m') => 60.0, Some('h') => 3600.0, _ => return None };
    Some((n * m).round() as i64)
}
fn fmt_t(sec: i64) -> String { format!("{:02}:{:02}", sec / 60, sec % 60) }

fn post(api: &Api, path: &str, body: Value) {
    let api = api.clone();
    let path = path.to_string();
    std::thread::spawn(move || { api.raw("POST", &path, Some(&body.to_string())); });
}

fn apply_state(ui: &App, c: &mut Ctx, s: Value) {
    let st = &s["settings"];
    ui.set_version(ss(&s_of(&s["version"])));
    let enc_raw = s_of(&s["encoder"]);
    let detecting = s["detecting"].as_bool().unwrap_or(false);
    let pretty = match enc_raw.as_str() {
        "h264_nvenc" => "NVIDIA NVENC H.264", "hevc_nvenc" => "NVIDIA NVENC HEVC", "av1_nvenc" => "NVIDIA NVENC AV1",
        "h264_vaapi" => "VAAPI H.264", "hevc_vaapi" => "VAAPI HEVC", "av1_vaapi" => "VAAPI AV1",
        "libx264" => "CPU x264", "libx265" => "CPU x265", "libsvtav1" => "CPU SVT-AV1", o => o,
    }.to_string();
    let pretty = if detecting { "Detecting encoders...".to_string() } else if !pretty.is_empty() { pretty }
        else if st["nativeEngine"].as_bool().unwrap_or(false) { "Built-in engine".to_string() } else if s["ffmpeg"].as_bool().unwrap_or(true) { "No working encoder for these settings".to_string() } else { "ffmpeg not found".to_string() };
    ui.set_enc_pretty(ss(&pretty));
    ui.set_detecting(detecting);
    let native_on = st["nativeEngine"].as_bool().unwrap_or(false);
    let have_ff = s["ffmpeg"].as_bool().unwrap_or(true) || native_on;
    let canc = have_ff && (native_on || !s["noDdagrab"].as_bool().unwrap_or(false));
    ui.set_can_capture(canc);
    let (bt, bb) = if !have_ff {
        if s["installing"].as_bool().unwrap_or(false) { ("Installing ffmpeg... this can take a few minutes (about 80 MB).".to_string(), String::new()) } else { ("ffmpeg is required for recording and was not found.".to_string(), "Install ffmpeg automatically".to_string()) }
    } else if s["noDdagrab"].as_bool().unwrap_or(false) && !native_on {
        ("Your ffmpeg is too old for screen capture (version 6.1 or newer is needed).".to_string(), if s["installing"].as_bool().unwrap_or(false) { String::new() } else { "Install a newer ffmpeg".to_string() })
    } else if !s_of(&s["notice"]).is_empty() { (s_of(&s["notice"]), String::new()) }
    else if s["hotkeyBad"].as_array().map(|a| !a.is_empty()).unwrap_or(false) {
        (format!("These hotkeys are used by another program and won't work: {}. Pick different ones under Settings > Hotkeys, or use the buttons.", s["hotkeyBad"].as_array().unwrap().iter().map(s_of).collect::<Vec<_>>().join(", ")), String::new())
    } else { (String::new(), String::new()) };
    ui.set_banner_text(ss(&bt)); ui.set_banner_btn(ss(&bb));
    ui.set_hardware(ss(&if s["hardware"].as_str().unwrap_or("").is_empty() { String::new() } else { format!("Detected: {}", s_of(&s["hardware"])) }));
    ui.set_replay_on(s["replay"]["running"].as_bool().unwrap_or(false));
    ui.set_replay_warm(s["replayWarm"].as_f64().unwrap_or(0.0) as f32);
    ui.set_replay_len(st["replaySeconds"].as_f64().unwrap_or(60.0) as f32);
    let rec = s["record"]["running"].as_bool().unwrap_or(false);
    ui.set_rec_on(rec);
    ui.set_rec_time(ss(&fmt_t(s["record"]["elapsed"].as_i64().unwrap_or(0))));
    ui.set_error(ss(&s_of(&s["error"])));
    ui.set_perf_note(ss(&s_of(&s["perfNote"])));
    let hl = &s["hotkeyLabels"];
    ui.set_hk_overlay(ss(&off(&s_of(&hl["overlay"]))));
    ui.set_hk_record(ss(&off(&s_of(&hl["record"]))));
    ui.set_hk_save(ss(&off(&s_of(&hl["save"]))));
    ui.set_hk_shot(ss(&off(&s_of(&hl["shot"]))));
    ui.set_hk_replay(ss(&off(&s_of(&hl["replay"]))));
    let lk = s_of(&s["lastKey"]);
    ui.set_last_key(ss(&lk));
    ui.set_cmd_hint(ss(&s_of(&s["cmdHint"])));
    let tn = s_of(&s["target"]["name"]);
    ui.set_has_target(!tn.is_empty() && !s_of(&s["target"]["exe"]).is_empty());
    ui.set_target_name(ss(&tn));
    // toast
    let id = s["toast"]["id"].as_i64().unwrap_or(0);
    if id != c.toast_id {
        c.toast_id = id;
        let t = s_of(&s["toast"]["text"]);
        if !t.is_empty() && c.toast_until.is_some() || (!t.is_empty() && id > 0 && c.state != Value::Null) {
            ui.set_toast(ss(&t)); ui.set_toast_kind(ss(&s_of(&s["toast"]["kind"])));
            c.toast_until = Some(std::time::Instant::now() + Duration::from_secs(4));
        }
    }
    if let Some(t) = c.toast_until { if t < std::time::Instant::now() { ui.set_toast(ss("")); c.toast_until = None; } }
    // settings (not while a hotkey is being captured)
    let mons: Vec<String> = match s["monitorNames"].as_array() {
        Some(a) if !a.is_empty() => a.iter().map(s_of).collect(),
        _ => (0..s["monitors"].as_i64().unwrap_or(1)).map(|i| format!("Display {}", i + 1)).collect(),
    };
    let wl = s["wayland"].as_bool().unwrap_or(false);
    let mcur = mons.get(st["monitor"].as_u64().unwrap_or(0) as usize).cloned().unwrap_or_default();
    if let Some(m) = strs_if("monitors", if wl { vec![] } else { mons }) { ui.set_monitors(m); }
    ui.set_monitor_cur(ss(&mcur));
    ui.set_capture(ss(&s_of(&st["capture"])));
    ui.set_quality(ss(&s_of(&st["quality"])));
    ui.set_bitrate(st["bitrate"].as_f64().unwrap_or(30.0) as f32);
    ui.set_resolution(ss(&s_of(&st["resolution"])));
    ui.set_fps(ss(&st["fps"].as_i64().unwrap_or(60).to_string()));
    let avail: Vec<String> = s["available"].as_array().map(|a| a.iter().map(s_of).collect()).unwrap_or_default();
    let mut cods = vec![]; let mut labs = vec![];
    for (k, l, enc) in [("h264", "H.264", "libx264"), ("hevc", "HEVC", "libx265"), ("av1", "AV1", "libsvtav1")] {
        let hw = s["encKinds"].as_array().map(|a| a.iter().any(|x| s_of(&x["kind"]) != "cpu")).unwrap_or(false);
        if avail.is_empty() || avail.iter().any(|a| a == enc) || hw || k == "h264" { cods.push(k.to_string()); labs.push(l.to_string()); }
    }
    if let Some(m) = strs_if("codecs", cods) { ui.set_codecs(m); } if let Some(m) = strs_if("codec_labels", labs) { ui.set_codec_labels(m); }
    ui.set_codec(ss(&s_of(&st["codec"])));
    let mut enc_labels = vec!["Automatic (best available)".to_string()];
    let mut ecur = enc_labels[0].clone();
    if let Some(k) = s["encKinds"].as_array() {
        for e in k {
            let l = s_of(&e["label"]);
            if s_of(&e["kind"]) == s_of(&st["encoder"]) { ecur = l.clone(); }
            enc_labels.push(l);
        }
    }
    if let Some(m) = strs_if("encoders", enc_labels) { ui.set_encoders(m); } ui.set_encoder_cur(ss(&ecur));
    ui.set_replay_secs(ss(&st["replaySeconds"].as_i64().unwrap_or(60).to_string()));
    let rs = st["replaySeconds"].as_i64().unwrap_or(60);
    ui.set_len_out(ss(&if rs < 60 { format!("{} sec", rs) } else { format!("{} min{}", rs / 60, if rs % 60 != 0 { format!(" {} s", rs % 60) } else { String::new() }) }));
    let mut aud = vec!["No audio".to_string()];
    aud.extend(c.audio.iter().cloned());
    let acur = s_of(&st["audioDevice"]);
    if !acur.is_empty() && !aud.contains(&acur) { aud.push(acur.clone()); }
    if let Some(m) = strs_if("audio_devs", aud) { ui.set_audio_devs(m); }
    ui.set_audio_cur(ss(if acur.is_empty() { "No audio" } else { &acur }));
    ui.set_cursor(st["cursor"].as_bool().unwrap_or(true));
    ui.set_show_light(s["wayland"].as_bool().unwrap_or(false) || s["windows"].as_bool().unwrap_or(false));
    ui.set_light(st["lightCapture"].as_bool().unwrap_or(false));
    ui.set_show_native(true);
    ui.set_native(st["nativeEngine"].as_bool().unwrap_or(false));
    ui.set_indicator(!st["noIndicator"].as_bool().unwrap_or(false));
    ui.set_startup(st["runAtStartup"].as_bool().unwrap_or(false));
    ui.set_auto_replay(st["replayAuto"].as_bool().unwrap_or(true));
    ui.set_sounds(st["sounds"].as_bool().unwrap_or(true));
    ui.set_folders(st["appFolders"].as_bool().unwrap_or(true));
    let exe = s_of(&s["target"]["exe"]);
    ui.set_alias(ss(st["aliases"][&exe].as_str().unwrap_or("")));
    if let Some(m) = strs_if("blacklist", st["blacklist"].as_array().map(|a| a.iter().map(s_of).collect()).unwrap_or_default()) { ui.set_blacklist(m); }
    ui.set_hotkeys(ss(&s_of(&st["hotkeys"])));
    {
        let rp = s["replay"]["running"].as_bool().unwrap_or(false);
        let rl = st["replaySeconds"].as_i64().unwrap_or(60);
        let fl = if rl < 60 { format!("{} sec", rl) } else { format!("{} min{}", rl / 60, if rl % 60 != 0 { format!(" {} s", rl % 60) } else { String::new() }) };
        ui.set_replay_sub(ss(&if rp { format!("Buffering the last {}. Press save any time to keep it.", fl) } else { format!("Keeps the last {} so you can save it after the moment happens.", fl) }));
        let game = s_of(&st["capture"]) == "game";
        ui.set_rec_sub(ss(&if s["record"]["running"].as_bool().unwrap_or(false) { if game { "Recording the game window. Press stop to save the video." } else { "Recording your screen. Press stop to save the video." } } else if game { "Record just the game window until you stop." } else { "Record your whole screen until you stop. Great for longer sessions." }));
        ui.set_cap_note(ss(&if wl { if game { "Your desktop will ask you to pick the game window each time recording starts." } else { "Your desktop asks which screen to share the first time, then remembers it." } }
            else if game { "Records only the window of the game in front when you start. Best with borderless or windowed games. If no game is found it records the whole display." } else { "Records everything on the selected display." }));
        let q = s_of(&st["quality"]);
        ui.set_q_note(ss(&if q == "custom" { "Bitrate is for 1080p at 60 fps. Higher means sharper clips and bigger files.".to_string() } else {
            let r = match q.as_str() { "medium" => 12, "high" => 20, "very_high" => 33, _ => 50 };
            format!("About {} Mbps at 1080p 60 fps (scaled up for bigger screens, down for lower frame rates). Very high matches ShadowPlay.", r) }));
        ui.set_next_folder(ss(&if st["appFolders"].as_bool().unwrap_or(true) { if tn.is_empty() { "Desktop".to_string() } else { tn.clone() } } else { String::new() }));
        ui.set_target_exe(ss(&s_of(&s["target"]["exe"])));
        let cm = s_of(&s["captureMode"]);
        ui.set_capture_slow(cm.starts_with("slow"));
        ui.set_capture_mode(ss(&cm));
        ui.set_black_out(ss(&if s["blackout"].as_bool().unwrap_or(false) { "- hiding now" } else { "" }));
        let names: Vec<String> = HOTKEYS.iter().map(|h| h.1.to_string()).collect();
        let cur = HOTKEYS.iter().find(|h| h.0 == s_of(&st["hotkeys"])).map(|h| h.1).unwrap_or("Automatic");
        if let Some(m) = strs_if("hotkey_names", names) { ui.set_hotkey_names(m); } ui.set_hotkeys_cur(ss(cur));
    }
    let mut ck: Vec<String> = st["hotkeyCustom"].as_array().map(|a| a.iter().map(s_of).collect()).unwrap_or_default();
    ck.resize(5, String::new());
    if let Some(m) = strs_if("custom_keys", ck) { ui.set_custom_keys(m); }
    ui.set_out_dir(ss(&s_of(&st["outputDir"])));
    // update button
    let u = &c.upd;
    let (txt, go) = match u["state"].as_str().unwrap_or("idle") {
        "checking" => ("Checking…".to_string(), false),
        "uptodate" => ("Up to date ✓".to_string(), false),
        "available" => (format!("Update to build {}", s_of(&u["latest"])), true),
        "downloading" => ("Downloading…".to_string(), false),
        "restarting" => ("Restarting…".to_string(), false),
        "error" => (format!("{} (retry)", u["msg"].as_str().unwrap_or("Update failed")), false),
        _ => ("Check for updates".to_string(), false),
    };
    ui.set_update_text(ss(&txt)); ui.set_update_go(go);
    c.state = s;
}

fn apply_recent(ui: &App, c: &mut Ctx, list: Vec<Value>) {
    c.sel.retain(|p| list.iter().any(|i| s_of(&i["path"]) == *p));
    c.items = list;
    refresh_model(ui, c);
    for it in &c.items {
        if s_of(&it["kind"]) == "image" && false { continue; }
        let key = thumb_key(it);
        if !c.asked.contains(&key) {
            c.asked.insert(key.clone());
            let _ = c.tx_thumb.send((key, s_of(&it["path"])));
        }
    }
}
fn thumb_key(it: &Value) -> String { format!("{}|{}|{}", s_of(&it["path"]), s_of(&it["when"]), it["sizeMB"]) }

fn refresh_model(ui: &App, c: &mut Ctx) {
    // keep decoded pictures only for tiles near the screen: a long gallery would otherwise hold hundreds of megabytes
    let (lo, hi) = c.range;
    let keys: Vec<String> = c.items.iter().map(thumb_key).collect();
    let want: HashSet<&String> = keys.iter().enumerate().filter(|(i, _)| *i >= lo.saturating_sub(12) && *i < hi + 12).map(|(_, k)| k).collect();
    c.thumbs.retain(|k, _| want.contains(k));
    for k in want {
        if !c.thumbs.contains_key(k) {
            if let Some(img) = c.thumb_jpg.get(k).and_then(|b| decode_thumb(b)) { c.thumbs.insert(k.clone(), img); }
        }
    }
    let v: Vec<Clip> = c.items.iter().map(|it| {
        let key = thumb_key(it);
        let th = c.thumbs.get(&key);
        let p = s_of(&it["path"]);
        Clip {
            path: ss(&p), name: ss(&s_of(&it["name"])),
            meta: ss(&format!("{}  -  {} MB", s_of(&it["when"]), it["sizeMB"])),
            folder: ss(&s_of(&it["folder"])), kind: ss(&s_of(&it["kind"])),
            fav: it["fav"].as_bool().unwrap_or(false),
            thumb: th.cloned().unwrap_or_default(), has_thumb: th.is_some() || c.thumb_jpg.contains_key(&key), sel: c.sel.contains(&p),
        }
    }).collect();
    let model = CLIPS.with(|m| m.borrow().clone());
    if let Some(model) = model {
        if model.row_count() != v.len() { model.set_vec(v); }
        else { for (i, row) in v.into_iter().enumerate() { if model.row_data(i).map(|o| o != row).unwrap_or(true) { model.set_row_data(i, row); } } }
    }
    ui.set_sel_count(c.sel.len() as i32);
}

/// Decodes a thumbnail, keeping only the wide middle band that the tiles show (they are about 2.7 times wider than tall).
fn decode_thumb(b: &[u8]) -> Option<slint::Image> {
    let mut d = jpeg_decoder::Decoder::new(b);
    let px = d.decode().ok()?;
    let i = d.info()?;
    let (w, h) = (i.width as usize, i.height as usize);
    let rgb: Vec<u8> = match i.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => px,
        jpeg_decoder::PixelFormat::L8 => px.iter().flat_map(|p| [*p, *p, *p]).collect(),
        _ => return None,
    };
    let nh = (w * 10 / 27).clamp(2, h);
    let y0 = (h - nh) / 2;
    let mut buf = SharedPixelBuffer::<slint::Rgb8Pixel>::new(w as u32, nh as u32);
    buf.make_mut_bytes().copy_from_slice(&rgb[y0 * w * 3..(y0 + nh) * w * 3]);
    Some(slint::Image::from_rgb8(buf))
}

#[allow(dead_code)]
fn decode_jpeg(b: &[u8]) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let mut d = jpeg_decoder::Decoder::new(b);
    let px = d.decode().ok()?;
    let i = d.info()?;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(i.width as u32, i.height as u32);
    let out = buf.make_mut_bytes();
    match i.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => for (n, p) in px.chunks_exact(3).enumerate() { out[n*4..n*4+4].copy_from_slice(&[p[0], p[1], p[2], 255]); },
        jpeg_decoder::PixelFormat::L8 => for (n, p) in px.iter().enumerate() { out[n*4..n*4+4].copy_from_slice(&[*p, *p, *p, 255]); },
        _ => return None,
    }
    Some(buf)
}

/// Key event -> combo string like "Ctrl+Alt+F9", as the daemon expects.
fn combo(text: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) -> Result<(String, bool), String> {
    use slint::platform::Key as K;
    let ch = text.chars().next().ok_or("That key can't be used as a hotkey")?;
    let fk = [K::F1,K::F2,K::F3,K::F4,K::F5,K::F6,K::F7,K::F8,K::F9,K::F10,K::F11,K::F12,K::F13,K::F14,K::F15,K::F16,K::F17,K::F18,K::F19,K::F20,K::F21,K::F22,K::F23,K::F24];
    let named: [(K, &str); 14] = [(K::Insert,"Insert"),(K::Delete,"Delete"),(K::Home,"Home"),(K::End,"End"),(K::PageUp,"PageUp"),(K::PageDown,"PageDown"),
        (K::LeftArrow,"Left"),(K::UpArrow,"Up"),(K::RightArrow,"Right"),(K::DownArrow,"Down"),(K::Tab,"Tab"),(K::Return,"Enter"),(K::CapsLock,"CapsLock"),(K::Pause,"Pause")];
    let mut key: Option<String> = None;
    for (i, k) in fk.iter().enumerate() { if ch == char::from(*k) { key = Some(format!("F{}", i + 1)); } }
    for (k, n) in named.iter() { if ch == char::from(*k) { key = Some(n.to_string()); } }
    if ch == ' ' { key = Some("Space".into()); }
    let cu = ch as u32;
    if key.is_none() && (1..=26).contains(&cu) && ctrl { key = Some(((b'A' + cu as u8 - 1) as char).to_string()); }
    if key.is_none() && ch.is_ascii_alphanumeric() { key = Some(ch.to_ascii_uppercase().to_string()); }
    let key = key.ok_or("That key can't be used as a hotkey")?;
    let mut m = vec![];
    if ctrl { m.push("Ctrl".to_string()); }
    if alt { m.push("Alt".into()); }
    if shift { m.push("Shift".into()); }
    if meta { m.push("Win".into()); }
    let bare = m.is_empty() && !key.starts_with('F') || (m.is_empty() && key.len() == 1);
    m.push(key);
    Ok((m.join("+"), bare && !m.last().map(|k| k.starts_with('F') && k.len() > 1).unwrap_or(false)))
}

pub fn run_ui(args: Vec<String>) {
    let mut addr = "127.0.0.1:47831".to_string();
    if args.len() >= 2 && args[0] == "--ui" {
        let u = args[1].trim_start_matches("http://");
        addr = u.split('/').next().unwrap_or(&addr).to_string();
    }
    let Some(api) = api::boot(&addr) else { eprintln!("cannot reach the EvilDuckClip service at {addr}"); std::process::exit(2) };

    let ui = App::new().unwrap();
    if args.len() >= 4 {
        if let (Ok(w), Ok(h)) = (args[2].parse::<f32>(), args[3].parse::<f32>()) { ui.window().set_size(slint::LogicalSize::new(w.max(900.0), h.max(600.0))); }
    }
    let clips_model = Rc::new(VecModel::<Clip>::default());
    ui.set_clips(ModelRc::from(clips_model.clone()));
    CLIPS.with(|m| *m.borrow_mut() = Some(clips_model));
    let (tx_thumb, rx_thumb) = mpsc::channel::<(String, String)>();
    let (tx_frame, rx_frame) = mpsc::channel::<(String, String, String, f64)>();
    {
        let weak = ui.as_weak();
        let api = api.clone();
        std::thread::spawn(move || {
            while let Ok(mut r) = rx_frame.recv() {
                while let Ok(n) = rx_frame.try_recv() { r = n; } // only the latest position matters
                // the daemon decodes (Windows: built-in decoders, no ffmpeg); only fall back to our own ffmpeg call if it cannot
                let via_daemon = api.raw("GET", &format!("/api/frame?path={}&at={:.3}&w=960&t={}", enc(&r.2), r.3, api.token), None).and_then(|b| decode_jpeg(&b));
                if let Some(buf) = via_daemon.or_else(|| grab_frame(&r.0, &r.1, r.3)) {
                    let _ = weak.upgrade_in_event_loop(move |ui| { ui.set_ed_frame(slint::Image::from_rgba8(buf)); ui.set_ed_has_frame(true); });
                }
            }
        });
    }
    let ctx = Rc::new(RefCell::new(Ctx {
        api: api.clone(), state: Value::Null, items: vec![], sel: HashSet::new(), thumbs: HashMap::new(), thumb_jpg: HashMap::new(), range: (0, 48), asked: HashSet::new(),
        toast_id: -1, toast_until: None, audio: vec![], pending: None, upd: json!({}), tx_thumb, ed: None, tx_frame,
    }));

    // thumbnail loader
    {
        let api = api.clone();
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            for (key, path) in rx_thumb {
                let url = format!("/thumb?path={}&t={}", enc(&path), api.token);
                if let Some(b) = api.raw("GET", &url, None) {
                    if b.len() > 100 {
                        let _ = weak.upgrade_in_event_loop(move |ui| { THUMBS.with(|t| { t.borrow_mut().push((key, b)); }); let _ = ui; });
                    }
                }
            }
        });
    }

    // poller
    let (tx_s, rx_s) = mpsc::channel::<(Option<Value>, Option<Vec<Value>>, Option<Value>, Option<Vec<String>>)>();
    {
        let api = api.clone();
        std::thread::spawn(move || {
            let mut n: u64 = 0;
            let mut upd_cd = 0u32;
            loop {
                let st = api.json("GET", "/api/state", None);
                let rec = if n % 3 == 0 { api.json("GET", "/api/recent", None).and_then(|v| v.as_array().cloned()) } else { None };
                let upd = if n == 0 { api.json("POST", "/api/update/check", Some("{}")) } else if upd_cd > 0 { upd_cd -= 1; api.json("GET", "/api/update", None) } else { None };
                if let Some(u) = &upd { if matches!(u["state"].as_str(), Some("checking" | "downloading" | "restarting")) { upd_cd = 1; } }
                let aud = if n == 0 { api.json("GET", "/api/devices", None).and_then(|v| v["audio"].as_array().map(|a| a.iter().map(s_of).collect())) } else { None };
                if tx_s.send((st, rec, upd, aud)).is_err() { break; }
                n += 1;
                std::thread::sleep(Duration::from_millis(1200));
            }
        });
    }
    // tick timer drains the poller + thumbnails on the UI thread
    let timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        let ctx = ctx.clone();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(300), move || {
            let Some(ui) = weak.upgrade() else { return };
            { let m = ui.window().is_maximized(); if m != ui.get_maxed() { ui.set_maxed(m); } }
            let mut c = ctx.borrow_mut();
            let mut dirty = false;
            while let Ok((st, rec, upd, aud)) = rx_s.try_recv() {
                if let Some(u) = upd { c.upd = u; }
                if let Some(a) = aud { c.audio = a; }
                if ui.get_capture_idx() < 0 { if let Some(s) = st { apply_state(&ui, &mut c, s); } }
                if let Some(r) = rec { apply_recent(&ui, &mut c, r); }
            }
            let infos: Vec<_> = INFO.with(|t| t.borrow_mut().drain(..).collect());
            for (p, r) in infos {
                let mut sync = false;
                if let Some(e) = c.ed.as_mut() { if e.path == p {
                    let d = r.as_ref().and_then(|v| v["duration"].as_f64()).unwrap_or(0.0);
                    if d > 0.0 { e.dur = d; e.end = d; } else { ui.set_ed_msg(ss(r.as_ref().and_then(|v| v["error"].as_str()).unwrap_or("Could not read this clip."))); }
                    sync = true;
                } }
                if sync { if let Some(e) = c.ed.as_ref() { ed_sync(&ui, e); } }
            }
            let done: Vec<_> = DONE.with(|t| t.borrow_mut().drain(..).collect());
            for r in done {
                let ok = r.as_ref().map(|v| v["ok"].as_bool().unwrap_or(false)).unwrap_or(false);
                if let Some(e) = c.ed.as_mut() { e.busy = false; }
                if ok { c.ed = None; ui.set_ed_visible(false); ui.set_ed_busy(false); }
                else {
                    ui.set_ed_msg(ss(r.as_ref().and_then(|v| v["error"].as_str()).unwrap_or("Trimming failed.")));
                    if let Some(e) = c.ed.as_ref() { ed_sync(&ui, e); }
                }
            }
            let new: Vec<_> = THUMBS.with(|t| t.borrow_mut().drain(..).collect());
            for (k, b) in new { c.thumb_jpg.insert(k, b); dirty = true; }
            if dirty { refresh_model(&ui, &mut c); }
        });
    }

    // ---- callbacks
    {
        let ctx2 = ctx.clone(); let weak = ui.as_weak();
        ui.on_act(move |name, arg| {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = ctx2.borrow_mut();
            let api = c.api.clone();
            let st = c.state.clone();
            match name.as_str() {
                "replay-toggle" => post(&api, if st["replay"]["running"].as_bool().unwrap_or(false) { "/api/replay/stop" } else { "/api/replay/start" }, json!({})),
                "replay-save" => post(&api, "/api/replay/save", json!({})),
                "rec-toggle" => post(&api, if st["record"]["running"].as_bool().unwrap_or(false) { "/api/record/stop" } else { "/api/record/start" }, json!({})),
                "shot" => post(&api, "/api/screenshot", json!({})),
                "folder" => post(&api, "/api/open-folder", json!({})),
                "clear-error" => post(&api, "/api/clear-error", json!({})),
                "install-ffmpeg" => post(&api, "/api/install-ffmpeg", json!({})),
                "quit" => { c.pending = Some(("quit".into(), String::new())); ui.set_confirm_text(ss("Quit EvilDuckClip? Recording and Instant Replay will stop.")); ui.set_confirm_ok(ss("Quit")); ui.set_confirm_visible(true); }
                "sel-toggle" => { let on = !ui.get_sel_mode(); ui.set_sel_mode(on); if !on { c.sel.clear(); } refresh_model(&ui, &mut c); }
                "sel-all" => { if c.sel.len() == c.items.len() { c.sel.clear(); } else { let all: Vec<String> = c.items.iter().map(|i| s_of(&i["path"])).collect(); c.sel.extend(all); } refresh_model(&ui, &mut c); }
                "delete-sel" => { c.pending = Some(("delete".into(), String::new())); ui.set_confirm_text(ss(&format!("Delete {} selected item(s)? Favourites are kept.", c.sel.len()))); ui.set_confirm_ok(ss("Delete")); ui.set_confirm_visible(true); }
                "audio-refresh" => { if let Some(v) = api.json("GET", "/api/devices?refresh=1", None) { c.audio = v["audio"].as_array().map(|a| a.iter().map(s_of).collect()).unwrap_or_default(); } }
                "alias" => { let exe = s_of(&st["target"]["exe"]); if !exe.is_empty() { post(&api, "/api/alias", json!({"exe": exe, "name": arg.trim()})); } }
                "update" => { let go = ui.get_update_go(); let p = if go { "/api/update/apply" } else { "/api/update/check" }; if let Some(u) = api.json("POST", p, Some("{}")) { c.upd = u; } }
                "black-add" | "black-del" | "black-cur" => {
                    let mut l: Vec<String> = st["settings"]["blacklist"].as_array().map(|a| a.iter().map(s_of).collect()).unwrap_or_default();
                    match name.as_str() {
                        "black-del" => l.retain(|x| *x != arg.as_str()),
                        _ => {
                            let v = if name == "black-cur" { s_of(&st["target"]["exe"]).trim_end_matches(".exe").to_string() } else { arg.trim().to_string() };
                            if !v.is_empty() && !l.iter().any(|x| x.eq_ignore_ascii_case(&v)) { l.push(v); }
                        }
                    }
                    save_setting(&api, &st, "blacklist", json!(l));
                }
                "cap" => {
                    let i: i32 = arg.parse().unwrap_or(-1);
                    if ui.get_capture_idx() == i { ui.set_capture_idx(-1); post(&api, "/api/hotkeys/resume", json!({})); }
                    else { if ui.get_capture_idx() < 0 { post(&api, "/api/hotkeys/pause", json!({})); } ui.set_capture_idx(i); ui.invoke_grab_keys(); }
                }
                _ => {}
            }
        });
    }
    {
        let ctx2 = ctx.clone();
        ui.on_setting(move |key, val| {
            let c = ctx2.borrow();
            let st = c.state.clone(); let api = c.api.clone();
            let v = val.to_string();
            let nv: Value = match key.as_str() {
                "fps" | "bitrate" | "replaySeconds" => json!(v.parse::<i64>().unwrap_or(60)),
                "lightCapture" | "nativeEngine" | "cursor" | "runAtStartup" | "replayAuto" | "sounds" | "appFolders" => json!(v == "1"),
                "indicator" => { save_setting(&api, &st, "noIndicator", json!(v != "1")); return; }
                "monitor" => {
                    let names = st["monitorNames"].as_array().cloned().unwrap_or_default();
                    json!(names.iter().position(|n| s_of(n) == v).unwrap_or(0))
                }
                "encoder" => {
                    let k = st["encKinds"].as_array().and_then(|a| a.iter().find(|e| s_of(&e["label"]) == v)).map(|e| s_of(&e["kind"])).unwrap_or_else(|| "auto".into());
                    return save_setting(&api, &st, "encoder", json!(k));
                }
                "audioDevice" => json!(if v == "No audio" { "" } else { v.as_str() }),
                "replayLen" => {
                    match parse_len(&v) { Some(n) if (10..=3600).contains(&n) => return save_setting(&api, &st, "replaySeconds", json!(n)), _ => return }
                }
                "hotkeys" => {
                    let v = HOTKEYS.iter().find(|h| h.1 == v).map(|h| h.0.to_string()).unwrap_or(v);
                    if v == "custom" {
                        let hl = &st["hotkeyLabels"];
                        let cur = json!([hl["overlay"], hl["record"], hl["save"], hl["shot"], hl["replay"]]);
                        let mut s2 = st.clone(); s2["settings"]["hotkeyCustom"] = cur;
                        return save_setting(&api, &s2, "hotkeys", json!(v));
                    }
                    json!(v)
                }
                _ => json!(v),
            };
            save_setting(&api, &st, &key, nv);
        });
    }
    {
        let ctx2 = ctx.clone(); let weak = ui.as_weak();
        ui.on_hotkey_key(move |text, ctrl, alt, shift, meta| {
            let Some(ui) = weak.upgrade() else { return };
            let t = text.to_string();
            use slint::platform::Key as K;
            let ch = t.chars().next();
            if matches!(ch, Some(c) if c == char::from(K::Control) || c == char::from(K::Alt) || c == char::from(K::Shift) || c == char::from(K::Meta) || c == char::from(K::AltGr) || c == char::from(K::ShiftR) || c == char::from(K::ControlR) || c == char::from(K::MetaR)) { return; }
            let c = ctx2.borrow(); let api = c.api.clone(); let st = c.state.clone(); drop(c);
            let i = ui.get_capture_idx() as usize;
            let mut cur: Vec<String> = st["settings"]["hotkeyCustom"].as_array().map(|a| a.iter().map(s_of).collect()).unwrap_or_default();
            cur.resize(5, String::new());
            let stop = |ui: &App| { ui.set_capture_idx(-1); post(&api, "/api/hotkeys/resume", json!({})); };
            if ch == Some(char::from(K::Escape)) { stop(&ui); return; }
            if ch == Some(char::from(K::Backspace)) && !ctrl && !alt && !shift && !meta {
                if i == 0 { ui.set_toast(ss("The overlay hotkey can't be turned off")); return; }
                cur[i] = String::new();
            } else {
                match combo(&t, ctrl, alt, shift, meta) {
                    Err(e) => { ui.set_toast(ss(&e)); return; }
                    Ok((cb, _)) => {
                        if cur.iter().enumerate().any(|(j, x)| j != i && *x == cb) { ui.set_toast(ss(&format!("{cb} is already used by another action"))); return; }
                        cur[i] = cb;
                    }
                }
            }
            save_setting(&api, &st, "hotkeyCustom", json!(cur));
            stop(&ui);
        });
    }
    {
        let ctx2 = ctx.clone(); let weak = ui.as_weak();
        { let ctx2 = ctx.clone(); let weak = ui.as_weak();
          ui.on_gal_range(move |a, b| { let Some(ui) = weak.upgrade() else { return }; let mut c = ctx2.borrow_mut(); let r = (a.max(0) as usize, b.max(0) as usize); if c.range != r { c.range = r; refresh_model(&ui, &mut c); } }); }
        ui.on_clip_open(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = ctx2.borrow_mut();
            let Some(it) = c.items.get(i as usize).cloned() else { return };
            let path = s_of(&it["path"]);
            if s_of(&it["kind"]) == "image" { post(&c.api, "/api/open", json!({"path": path})); return; }
            let url = format!("http://{}/clip?path={}&t={}", c.api.addr, enc(&path), c.api.token);
            c.ed = Some(Ed { path: path.clone(), url, dur: 0.0, start: 0.0, end: 0.0, pos: 0.0, precise: true, busy: false });
            ui.set_ed_name(ss(&s_of(&it["name"]))); ui.set_ed_folder(ss(&s_of(&it["folder"]))); ui.set_ed_msg(ss("")); ui.set_ed_has_frame(false); ui.set_ed_visible(true);
            ed_sync(&ui, c.ed.as_ref().unwrap());
            ui.invoke_grab_keys();
            ed_frame(&c);
            let api = c.api.clone(); let w2 = weak.clone();
            std::thread::spawn(move || {
                let r = api.json("GET", &format!("/api/clipinfo?path={}&t={}", enc(&path), api.token), None);
                let _ = w2.upgrade_in_event_loop(move |_ui| { INFO.with(|q| q.borrow_mut().push((path, r))); });
            });
        });
        let ctx3 = ctx.clone();
        ui.on_clip_star(move |i| { let c = ctx3.borrow(); if let Some(it) = c.items.get(i as usize) { post(&c.api, "/api/favorite", json!({"path": s_of(&it["path"]), "on": !it["fav"].as_bool().unwrap_or(false)})); } });
        let ctx4 = ctx.clone(); let weak = ui.as_weak();
        ui.on_clip_rename(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = ctx4.borrow_mut();
            if let Some(it) = c.items.get(i as usize).cloned() {
                let n = s_of(&it["name"]);
                let base = n.rsplit_once('.').map(|(a, _)| a.to_string()).unwrap_or(n);
                c.pending = Some(("rename".into(), s_of(&it["path"])));
                ui.set_rename_text(ss(&base)); ui.set_rename_visible(true);
            }
        });
        let ctx5 = ctx.clone(); let weak = ui.as_weak();
        ui.on_clip_pick(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = ctx5.borrow_mut();
            if let Some(it) = c.items.get(i as usize) { let p = s_of(&it["path"]); if !c.sel.remove(&p) { c.sel.insert(p); } }
            refresh_model(&ui, &mut c);
        });
        let ctx6 = ctx.clone(); let weak = ui.as_weak();
        ui.on_confirm_yes(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = ctx6.borrow_mut();
            let api = c.api.clone();
            match c.pending.take() {
                Some((k, _)) if k == "quit" => { post(&api, "/api/quit", json!({})); }
                Some((k, _)) if k == "delete" => {
                    let paths: Vec<String> = c.sel.iter().cloned().collect();
                    c.sel.clear(); ui.set_sel_mode(false); refresh_model(&ui, &mut c);
                    post(&api, "/api/delete", json!({"paths": paths}));
                }
                _ => {}
            }
        });
        let ctx7 = ctx.clone();
        ui.on_rename_ok(move |t| {
            let mut c = ctx7.borrow_mut();
            if let Some((k, p)) = c.pending.take() { if k == "rename" && !t.trim().is_empty() { post(&c.api, "/api/rename", json!({"path": p, "name": t.trim()})); } }
        });
    }


    // ---- editor callbacks
    {
        let ctx2 = ctx.clone(); let weak = ui.as_weak();
        ui.on_ed_close(move || { let Some(ui) = weak.upgrade() else { return }; let mut c = ctx2.borrow_mut(); if c.ed.as_ref().map(|e| e.busy).unwrap_or(false) { return; } c.ed = None; ui.set_ed_visible(false); });
        let ctx2 = ctx.clone(); let weak = ui.as_weak();
        ui.on_ed_seek(move |t| { let Some(ui) = weak.upgrade() else { return }; let mut c = ctx2.borrow_mut(); if let Some(e) = c.ed.as_mut() { e.pos = (t as f64).clamp(0.0, e.dur); ed_sync(&ui, e); } ed_frame(&c); });
        let ctx2 = ctx.clone(); let weak = ui.as_weak();
        ui.on_ed_step(move |d| { let Some(ui) = weak.upgrade() else { return }; let mut c = ctx2.borrow_mut(); if let Some(e) = c.ed.as_mut() { e.pos = (e.pos + d as f64).clamp(0.0, e.dur); ed_sync(&ui, e); } ed_frame(&c); });
        let ctx2 = ctx.clone(); let weak = ui.as_weak();
        ui.on_ed_set_start(move |t| { let Some(ui) = weak.upgrade() else { return }; let mut c = ctx2.borrow_mut(); if let Some(e) = c.ed.as_mut() { e.start = (t as f64).clamp(0.0, e.end - 0.2).max(0.0); e.pos = e.start; ed_sync(&ui, e); } ed_frame(&c); });
        let ctx2 = ctx.clone(); let weak = ui.as_weak();
        ui.on_ed_set_end(move |t| { let Some(ui) = weak.upgrade() else { return }; let mut c = ctx2.borrow_mut(); if let Some(e) = c.ed.as_mut() { e.end = (t as f64).clamp(e.start + 0.2, e.dur); e.pos = e.end; ed_sync(&ui, e); } ed_frame(&c); });
        let ctx2 = ctx.clone(); let weak = ui.as_weak();
        ui.on_ed_use_now(move |is_start| { let Some(ui) = weak.upgrade() else { return }; let mut c = ctx2.borrow_mut(); if let Some(e) = c.ed.as_mut() {
            if is_start { e.start = e.pos.clamp(0.0, (e.end - 0.2).max(0.0)); } else { e.end = e.pos.clamp(e.start + 0.2, e.dur); }
            ed_sync(&ui, e); } });
        let ctx2 = ctx.clone(); let weak = ui.as_weak();
        ui.on_ed_times(move |a, b| { let Some(ui) = weak.upgrade() else { return }; let mut c = ctx2.borrow_mut(); if let Some(e) = c.ed.as_mut() {
            if let Some(t) = parse_t(&a) { e.start = t.clamp(0.0, (e.end - 0.2).max(0.0)); }
            if let Some(t) = parse_t(&b) { e.end = t.clamp(e.start + 0.2, e.dur); }
            ed_sync(&ui, e); } });
        let ctx2 = ctx.clone(); let weak = ui.as_weak();
        ui.on_ed_mode(move |p| { let Some(ui) = weak.upgrade() else { return }; let mut c = ctx2.borrow_mut(); if let Some(e) = c.ed.as_mut() { e.precise = p; ed_sync(&ui, e); } });
        let ctx2 = ctx.clone();
        { let ctx2 = ctx.clone(); let weak = ui.as_weak();
          ui.on_ed_play(move || { let Some(ui) = weak.upgrade() else { return }; let _ = &ctx2; ui.set_ed_playing(!ui.get_ed_playing()); }); }
        { let ctx2 = ctx.clone(); let weak = ui.as_weak();
          let tm = slint::Timer::default();
          tm.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(250), move || {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_ed_playing() { return; }
            let mut c = ctx2.borrow_mut();
            let mut stop = true;
            if let Some(e) = c.ed.as_mut() {
                if e.pos + 0.25 < e.end { e.pos += 0.25; stop = false; } else { e.pos = e.start; }
                ed_sync(&ui, e);
            }
            ed_frame(&c);
            if stop { ui.set_ed_playing(false); }
          });
          std::mem::forget(tm); }
        ui.on_ed_open(move || { let c = ctx2.borrow(); if let Some(e) = &c.ed { post(&c.api, "/api/open", json!({"path": e.path})); } });
        let ctx2 = ctx.clone(); let weak = ui.as_weak();
        ui.on_ed_save(move |replace| {
            let Some(ui) = weak.upgrade() else { return };
            let mut c = ctx2.borrow_mut();
            let Some(e) = c.ed.as_mut() else { return };
            if e.busy { return; }
            if e.end - e.start < 0.2 { ui.set_ed_msg(ss("Pick a part that is at least a fraction of a second long.")); return; }
            if e.start <= 0.05 && e.end >= e.dur - 0.05 { ui.set_ed_msg(ss("The whole clip is selected. Move the handles or type a Start and End time first.")); return; }
            e.busy = true; ui.set_ed_msg(ss("")); ed_sync(&ui, e);
            let body = json!({"path": e.path, "start": e.start, "end": e.end, "precise": e.precise, "replace": replace});
            let api = c.api.clone(); let w2 = weak.clone();
            std::thread::spawn(move || {
                let r = api.json("POST", "/api/trim", Some(&body.to_string()));
                let _ = w2.upgrade_in_event_loop(move |ui| { DONE.with(|d| d.borrow_mut().push(r)); let _ = ui; });
            });
        });
    }

    // ---- window frame (we draw our own title buttons)
    {
        let weak = ui.as_weak();
        ui.on_win_act(move |a| {
            use slint::winit_030::{winit, WinitWindowAccessor};
            use winit::window::ResizeDirection as R;
            let Some(ui) = weak.upgrade() else { return };
            match a.as_str() {
                "min" => ui.window().set_minimized(true),
                "max" => { let m = ui.window().is_maximized(); ui.window().set_maximized(!m); ui.set_maxed(!m); }
                "close" => { let _ = ui.hide(); let _ = slint::quit_event_loop(); }
                "drag" => { ui.window().with_winit_window(|w| { let _ = w.drag_window(); }); }
                d if d.starts_with("resize-") => {
                    let r = match &d[7..] { "n" => R::North, "s" => R::South, "e" => R::East, "w" => R::West, "ne" => R::NorthEast, "nw" => R::NorthWest, "se" => R::SouthEast, _ => R::SouthWest };
                    ui.window().with_winit_window(|w| { let _ = w.drag_resize_window(r); });
                }
                _ => {}
            }
        });
    }

    // stdin commands from the daemon: show / close / min / max; EOF = daemon gone
    {
        let weak = ui.as_weak();
        std::thread::spawn(move || {
            let stdin = std::io::stdin();
            for l in stdin.lock().lines() {
                let Ok(l) = l else { break };
                let cmd = l.trim().split_whitespace().next().unwrap_or("").to_string();
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    use slint::ComponentHandle;
                    match cmd.as_str() {
                        "close" => { let _ = slint::quit_event_loop(); }
                        "min" => ui.window().set_minimized(true),
                        "max" => { let m = ui.window().is_maximized(); ui.window().set_maximized(!m); }
                        "show" => { ui.window().set_minimized(false); let _ = ui.show(); }
                        _ => {}
                    }
                });
            }
            std::process::exit(0);
        });
    }
    ui.window().on_close_requested(|| { slint::CloseRequestResponse::HideWindow });
    ui.run().unwrap();
    std::process::exit(0);
}

thread_local! { static DONE: RefCell<Vec<Option<Value>>> = RefCell::new(Vec::new()); }
thread_local! { static INFO: RefCell<Vec<(String, Option<Value>)>> = RefCell::new(Vec::new()); }
thread_local! { static THUMBS: RefCell<Vec<(String, Vec<u8>)>> = RefCell::new(Vec::new()); }

fn save_setting(api: &Api, st: &Value, key: &str, val: Value) {
    let mut s = st["settings"].clone();
    if s.is_null() { return; }
    s[key] = val;
    // hotkeyCustom is part of the same object; fine to send whole
    let _ = (Arc::new(Mutex::new(())),);
    post(api, "/api/settings", s);
}
