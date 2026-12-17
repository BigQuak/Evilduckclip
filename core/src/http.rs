//! A tiny HTTP/1.1 server for the local UI (loopback only, one short-lived thread per connection).
use crate::app::*;
use crate::appname::{sanitize_folder, win_base, DESKTOP};
use crate::hk::*;
use crate::plat::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

const INDEX: &str = include_str!("../ui/index.html");
const DUCK: &[u8] = include_bytes!("../ui/duck.png");

pub struct Req {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn read_req(s: &mut TcpStream) -> Option<Req> {
    s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 4096];
    let head_end;
    loop {
        let n = s.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            head_end = p + 4;
            break;
        }
        if buf.len() > 32 * 1024 {
            return None;
        }
    }
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let target = first.next()?.to_string();
    let mut headers = HashMap::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    let (path, qs) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.clone(), String::new()),
    };
    let mut query = HashMap::new();
    for kv in qs.split('&') {
        if let Some((k, v)) = kv.split_once('=') {
            query.insert(pct_decode(k), pct_decode(v));
        }
    }
    let clen: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if clen > 1 << 20 {
        return None;
    }
    let mut body = buf[head_end..].to_vec();
    while body.len() < clen {
        let n = s.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(clen);
    Some(Req { method, path: pct_decode(&path), query, headers, body })
}

fn status_text(c: u16) -> &'static str {
    match c {
        200 => "OK",
        206 => "Partial Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        _ => "OK",
    }
}

fn send(s: &mut TcpStream, code: u16, ctype: &str, extra: &[(&str, String)], body: &[u8]) {
    let mut h = format!("HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n", code, status_text(code), ctype, body.len());
    for (k, v) in extra {
        h += &format!("{}: {}\r\n", k, v);
    }
    h += "\r\n";
    let _ = s.write_all(h.as_bytes());
    let _ = s.write_all(body);
}

fn json_resp(s: &mut TcpStream, v: &Value) {
    send(s, 200, "application/json", &[("Cache-Control", "no-store".into())], v.to_string().as_bytes());
}

fn text_resp(s: &mut TcpStream, code: u16, msg: &str) {
    send(s, code, "text/plain; charset=utf-8", &[], format!("{}\n", msg).as_bytes());
}

// ---------------------------------------------------------------- state

pub fn state() -> Value {
    let a = app();
    let (mut st, settings, detecting, cur) = {
        let mut g = a.m.lock().unwrap();
        a.reap_locked(&mut g);
        let (lk, lk_ago) = if g.hk_last.is_empty() {
            (String::new(), -1)
        } else {
            (g.hk_last.clone(), g.hk_last_at.map(|t| t.elapsed().as_secs() as i64).unwrap_or(-1))
        };
        let mut avail: Vec<String> = g.probe_cache.iter().filter(|(_, v)| **v).map(|(k, _)| k.clone()).collect();
        avail.sort();
        let (rr, rs, rw) = match &g.replay {
            None if g.native.is_some() => (true, g.settings.replay_seconds, g.native_buffered().min(g.settings.replay_seconds)),
            Some(_) => (true, g.settings.replay_seconds, a.buffered_seconds(g.settings.replay_seconds)),
            None => (g.replay_pending(), g.settings.replay_seconds, if g.replay_pending() { a.buffered_seconds(g.settings.replay_seconds) } else { 0 }), // a quiet restart is not shown as "off"
        };
        let (cr, ce) = match (&g.record, &g.native_rec) {
            (Some(r), _) => (true, r.started.elapsed().as_secs() as i64),
            (None, Some(n)) => (true, n.started.elapsed().as_secs() as i64),
            _ => (false, 0),
        };
        let v = json!({
            "ffmpeg": !g.ffmpeg.is_empty(), "ffmpegPath": g.ffmpeg, "noDdagrab": !g.ffmpeg.is_empty() && !g.has_dd,
            "installing": g.installing, "detecting": g.detecting, "encoder": "", "available": avail,
            "replay": {"running": rr, "seconds": rs}, "record": {"running": cr, "elapsed": ce},
            "settings": g.settings, "blackout": g.blackout, "shortcuts": crate::keys::status(),
            "captureMode": g.cap_mode, "perfNote": g.perf_note, "lastKey": lk, "lastKeyAgo": lk_ago, "toast": g.toast, "error": g.last_err, "hotkeyBad": g.hotkey_bad,
            "hotkeyLabels": {"overlay": g.hotkey_labs[0], "record": g.hotkey_labs[1], "save": g.hotkey_labs[2], "shot": g.hotkey_labs[3], "replay": g.hotkey_labs[4]},
            "version": VERSION, "replayWarm": rw,
        });
        (v, g.settings.clone(), g.detecting, g.cur_path.clone())
    };
    let o = st.as_object_mut().unwrap();
    o.insert("monitors".into(), json!(monitor_count()));
    o.insert("monitorNames".into(), json!(monitor_names()));
    o.insert("encKinds".into(), serde_json::to_value(a.enc_kinds()).unwrap());
    o.insert("hardware".into(), json!(a.hardware_line()));
    o.insert("window".into(), json!({"maximized": ui_maximized()}));
    let wl = is_wayland();
    o.insert("wayland".into(), json!(wl));
    o.insert("windows".into(), json!(cfg!(windows)));
    o.insert("cmdHint".into(), json!(if wl { crate::keys::cmd_hint() } else { String::new() }));
    let (mut name, mut exe) = (DESKTOP.to_string(), String::new());
    if !cur.is_empty() {
        (name, exe) = a.resolve_app(&cur);
    }
    o.insert("target".into(), json!({"name": name, "exe": exe}));
    if !detecting && o["ffmpeg"] == json!(true) && !(settings.native_engine && cfg!(any(windows, target_os = "linux"))) {
        if let Ok((_, n)) = a.resolve_encoder(&settings) {
            o.insert("encoder".into(), json!(n));
        }
    }
    st
}

// ---------------------------------------------------------------- routing

fn action(s: &mut TcpStream, r: Result<(), String>) {
    if let Err(e) = r {
        let a = app();
        a.set_err(&e);
        a.notify("err", &e);
    }
    json_resp(s, &state());
}

fn handle(mut s: TcpStream) {
    let Some(req) = read_req(&mut s) else { return };
    let a = app();
    let host = req.headers.get("host").map(|s| s.as_str()).unwrap_or("");
    if host != LISTEN && host != "localhost:47831" {
        return text_resp(&mut s, 403, "forbidden");
    }
    let post = req.method == "POST";
    if post && req.headers.get("x-gsr").map(|v| v.as_str()) != Some("1") {
        return text_resp(&mut s, 403, "forbidden");
    }
    let q = |k: &str| req.query.get(k).cloned().unwrap_or_default();
    let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
    match req.path.as_str() {
        "/" => {
            let html = INDEX.replacen("__TOKEN__", &a.token, 1);
            send(&mut s, 200, "text/html; charset=utf-8", &[("Cache-Control", "no-store".into())], html.as_bytes());
        }
        "/api/boot" => {
            if req.headers.get("x-gsr").map(|v| v.as_str()) != Some("1") {
                return text_resp(&mut s, 403, "forbidden");
            }
            json_resp(&mut s, &json!({"token": a.token}))
        }
        "/api/state" => json_resp(&mut s, &state()),
        "/api/devices" => json_resp(&mut s, &json!({"audio": a.audio_devices(q("refresh") == "1")})),
        "/api/delete" => {
            let paths: Vec<String> = body["paths"].as_array().map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            if paths.is_empty() || paths.len() > 500 {
                return text_resp(&mut s, 400, "bad request");
            }
            let (done, failed, kept) = a.delete_clips(&paths);
            let mut msg = format!("Deleted {} item", done);
            if done != 1 {
                msg.push('s');
            }
            if kept > 0 {
                msg += &format!(", kept {} favourite{} (un-favourite to delete)", kept, if kept == 1 { "" } else { "s" });
            }
            let mut kind = "ok";
            if !failed.is_empty() {
                msg += &format!(", {} could not be deleted", failed.len());
                kind = "err";
            }
            a.notify(kind, &msg);
            json_resp(&mut s, &json!({"deleted": done, "failed": failed, "kept": kept}));
        }
        "/api/favorite" => match a.set_favorite(body["path"].as_str().unwrap_or(""), body["on"].as_bool().unwrap_or(false)) {
            Ok(()) => json_resp(&mut s, &json!({"ok": true})),
            Err(e) => json_resp(&mut s, &json!({"ok": false, "error": e})),
        },
        "/api/rename" => match a.rename_clip(body["path"].as_str().unwrap_or(""), body["name"].as_str().unwrap_or("")) {
            Ok(p) => {
                a.notify("ok", "Renamed");
                json_resp(&mut s, &json!({"ok": true, "path": p}))
            }
            Err(e) => json_resp(&mut s, &json!({"ok": false, "error": e})),
        },
        "/thumb" => match a.thumb_path(&q("path")) {
            Some(f) if q("t") == a.token => serve_file(&mut s, &req, &f),
            _ => text_resp(&mut s, 404, "404 page not found"),
        },
        "/api/frame" => {
            let w = q("w").parse::<u32>().unwrap_or(960).clamp(64, 1920);
            let at = q("at").parse::<f64>().unwrap_or(0.0);
            match a.clip_path(&q("path")).filter(|_| q("t") == a.token).and_then(|f| a.frame_jpeg(&f, at, w, q("nof") != "1")) {
                Some(b) => send(&mut s, 200, "image/jpeg", &[("Cache-Control", "no-store".into())], &b),
                None => text_resp(&mut s, 404, "404 page not found"),
            }
        }
        "/api/recent" => json_resp(&mut s, &serde_json::to_value(a.recent()).unwrap()),
        "/api/settings" => {
            let Ok(ns) = serde_json::from_slice::<Settings>(&req.body) else { return text_resp(&mut s, 400, "bad request") };
            let changed = {
                let mut g = a.m.lock().unwrap();
                let (om, oc, os) = (g.settings.hotkeys.clone(), g.settings.hotkey_custom.clone(), g.settings.run_at_startup);
                let was_native = g.settings.native_engine;
                g.settings = sanitize(ns, monitor_count());
                if was_native && !g.settings.native_engine {
                    std::thread::spawn(|| app().check_ffmpeg());
                }
                a.save_settings_locked(&g);
                if g.settings.run_at_startup != os {
                    let on = g.settings.run_at_startup;
                    std::thread::spawn(move || app().apply_startup(on));
                }
                g.settings.hotkeys != om || g.settings.hotkey_custom != oc
            };
            if changed {
                a.reapply_hotkeys();
            }
            json_resp(&mut s, &state());
        }
        "/api/replay/start" => action(&mut s, a.replay_user(true)),
        "/api/replay/stop" => action(&mut s, a.replay_user(false)),
        "/api/replay/save" => action(&mut s, a.save_replay()),
        "/api/record/start" => action(&mut s, a.start_record()),
        "/api/record/stop" => action(&mut s, a.stop_record()),
        "/api/screenshot" => action(&mut s, a.screenshot()),
        "/api/clear-error" => {
            a.set_err("");
            json_resp(&mut s, &state());
        }
        "/api/update" => json_resp(&mut s, &crate::update::status()),
        "/api/update/check" => {
            crate::update::check();
            json_resp(&mut s, &crate::update::status());
        }
        "/api/update/apply" => {
            crate::update::apply();
            json_resp(&mut s, &crate::update::status());
        }
        "/api/install-ffmpeg" => {
            a.install_ffmpeg();
            json_resp(&mut s, &state());
        }
        "/api/hotkeys/pause" => {
            crate::keys::set_mode("none", &Default::default());
            json_resp(&mut s, &state());
        }
        "/api/hotkeys/resume" => {
            a.reapply_hotkeys();
            json_resp(&mut s, &state());
        }
        "/api/show" => {
            a.show_ui();
            json_resp(&mut s, &state());
        }
        "/api/do" => {
            let id = match q("a").as_str() {
                "overlay" => HK_OVERLAY,
                "record" => HK_RECORD,
                "save" => HK_SAVE,
                "shot" => HK_SHOT,
                "replay" => HK_REPLAY,
                _ => 0,
            };
            if id != 0 {
                a.on_hotkey(id);
            }
            json_resp(&mut s, &json!({"ok": true}));
        }
        "/api/open-folder" => {
            let d = a.m.lock().unwrap().settings.output_dir.clone();
            open_folder(&d);
            json_resp(&mut s, &state());
        }
        "/api/open" => {
            if let Some(full) = body["path"].as_str().and_then(|p| a.open_in_root(p)) {
                open_path(&full.to_string_lossy());
            }
            json_resp(&mut s, &state());
        }
        "/api/alias" => {
            let exe = win_base(body["exe"].as_str().unwrap_or("").trim()).to_lowercase();
            if !exe.is_empty() {
                let mut g = a.m.lock().unwrap();
                let name = sanitize_folder(body["name"].as_str().unwrap_or(""));
                if name.is_empty() {
                    g.settings.aliases.remove(&exe);
                } else {
                    g.settings.aliases.insert(exe, name);
                }
                a.save_settings_locked(&g);
            }
            json_resp(&mut s, &state());
        }
        "/clip" => {
            let full = a.clip_path(&q("path"));
            match full {
                Some(f) if q("t") == a.token => serve_file(&mut s, &req, &f),
                _ => text_resp(&mut s, 404, "404 page not found"),
            }
        }
        "/api/clipinfo" => match a.clip_path(&q("path")) {
            Some(f) if q("t") == a.token => {
                let name = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                match a.clip_duration(&f) {
                    Ok(d) => json_resp(&mut s, &json!({"duration": d, "name": name})),
                    Err(e) => json_resp(&mut s, &json!({"duration": 0, "name": name, "error": e})),
                }
            }
            _ => text_resp(&mut s, 404, "404 page not found"),
        },
        "/api/trim" => {
            let Ok(tr) = serde_json::from_slice::<TrimReq>(&req.body) else { return text_resp(&mut s, 400, "bad request") };
            match a.trim_clip(&tr) {
                Ok(rel) => json_resp(&mut s, &json!({"ok": true, "path": rel})),
                Err(e) => {
                    a.notify("err", "Trim failed");
                    json_resp(&mut s, &json!({"ok": false, "error": e}));
                }
            }
        }
        "/api/window" => {
            a.window_action(body["action"].as_str().unwrap_or(""), body["edge"].as_str().unwrap_or(""));
            json_resp(&mut s, &state());
        }
        "/duck.png" => send(&mut s, 200, "image/png", &[("Cache-Control", "max-age=3600".into())], DUCK),
        "/api/quit" => {
            json_resp(&mut s, &json!({"ok": true}));
            std::thread::spawn(|| {
                app().stop_all();
                crate::plat::tray_remove();
                std::thread::sleep(Duration::from_millis(200));
                std::process::exit(0);
            });
        }
        _ => text_resp(&mut s, 404, "404 page not found"),
    }
}

/// Serves a file with Range support (the video element seeks with it).
fn serve_file(s: &mut TcpStream, req: &Req, path: &std::path::Path) {
    let Ok(mut f) = fs::File::open(path) else { return text_resp(s, 404, "404 page not found") };
    let Ok(len) = f.metadata().map(|m| m.len()) else { return text_resp(s, 404, "404 page not found") };
    let (mut start, mut end, mut code) = (0u64, len.saturating_sub(1), 200u16);
    if let Some(r) = req.headers.get("range").and_then(|r| r.strip_prefix("bytes=")) {
        let first = r.split(',').next().unwrap_or("");
        if let Some((a, b)) = first.split_once('-') {
            let (a, b) = (a.trim(), b.trim());
            if a.is_empty() {
                if let Ok(n) = b.parse::<u64>() {
                    start = len.saturating_sub(n);
                }
            } else if let Ok(x) = a.parse::<u64>() {
                start = x;
                if let Ok(y) = b.parse::<u64>() {
                    end = y.min(len.saturating_sub(1));
                }
            }
            code = 206;
            if start >= len || start > end {
                return send(s, 416, "text/plain", &[("Content-Range", format!("bytes */{}", len))], b"");
            }
        }
    }
    let n = if len == 0 { 0 } else { end - start + 1 };
    let jpg = path.extension().map_or(false, |e| e.to_string_lossy().eq_ignore_ascii_case("jpg"));
    let (ctype, cache) = if jpg { ("image/jpeg", "private, max-age=86400") } else { ("video/mp4", "no-store") };
    let mut h = format!("HTTP/1.1 {} {}\r\nContent-Type: {}\r\nCache-Control: {}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n", code, status_text(code), ctype, cache, n);
    if code == 206 {
        h += &format!("Content-Range: bytes {}-{}/{}\r\n", start, end, len);
    }
    h += "\r\n";
    if s.write_all(h.as_bytes()).is_err() || req.method == "HEAD" {
        return;
    }
    let _ = f.seek(SeekFrom::Start(start));
    let mut left = n;
    let mut buf = vec![0u8; 64 * 1024];
    let _ = s.set_write_timeout(Some(Duration::from_secs(30)));
    while left > 0 {
        let want = (buf.len() as u64).min(left) as usize;
        match f.read(&mut buf[..want]) {
            Ok(0) | Err(_) => break,
            Ok(k) => {
                if s.write_all(&buf[..k]).is_err() {
                    break;
                }
                left -= k as u64;
            }
        }
    }
}

pub fn serve(ln: TcpListener) {
    for conn in ln.incoming().flatten() {
        let _ = std::thread::Builder::new().stack_size(512 * 1024).spawn(move || handle(conn));
    }
}

// ---------------------------------------------------------------- tiny client (single-instance takeover, --do)

pub fn client(method: &str, path: &str, timeout: Duration) -> Option<String> {
    let mut s = TcpStream::connect_timeout(&LISTEN.parse().ok()?, timeout).ok()?;
    s.set_read_timeout(Some(timeout)).ok()?;
    s.set_write_timeout(Some(timeout)).ok()?;
    let req = format!("{} {} HTTP/1.1\r\nHost: {}\r\nX-GSR: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", method, path, LISTEN);
    s.write_all(req.as_bytes()).ok()?;
    let mut out = Vec::new();
    let t0 = Instant::now();
    let mut tmp = [0u8; 4096];
    while t0.elapsed() < timeout {
        match s.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => out.extend_from_slice(&tmp[..n]),
        }
        if out.len() > 4 << 20 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&out).to_string();
    text.split_once("\r\n\r\n").map(|(_, b)| b.to_string())
}

/// Replaces an older copy of the app that still owns the port. True when the port should now be free.
pub fn take_over() -> bool {
    let Some(b) = client("GET", "/api/state", Duration::from_secs(3)) else { return false };
    let v: Value = serde_json::from_str(&b).unwrap_or(Value::Null);
    match v["version"].as_str() {
        Some(ver) if ver != VERSION => {
            let _ = client("POST", "/api/quit", Duration::from_secs(3));
            true
        }
        _ => false,
    }
}
