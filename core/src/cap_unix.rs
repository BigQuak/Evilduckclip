//! Screen capture arguments for Linux (x11grab / Wayland frames).
use super::*;

impl App {
    pub(super) fn capture_supported(&self) -> bool {
        let (dev, _) = self.run_ff(Duration::from_secs(15), &sv(&["-hide_banner", "-devices"]));
        dev.contains("x11grab")
    }

    pub(super) fn probe_args(&self, name: &str) -> Option<Vec<String>> {
        let mut a = sv(&["-hide_banner", "-loglevel", "error"]);
        let vaapi = name.ends_with("_vaapi");
        if vaapi {
            let dev = vaapi_device();
            if dev.is_empty() {
                return None;
            }
            a.extend(sv(&["-vaapi_device", &dev]));
        }
        a.extend(sv(&["-f", "lavfi", "-i", "color=c=black:s=640x360:r=30", "-frames:v", "10"]));
        if vaapi {
            a.extend(sv(&["-vf", "format=nv12,hwupload"]));
        } else {
            a.extend(sv(&["-pix_fmt", "yuv420p"]));
        }
        a.extend(sv(&["-c:v", name, "-f", "null", "-"]));
        Some(a)
    }

    pub(super) fn grab_region(&self, s: &Settings) -> (i32, i32, i32, i32, String) {
        let mons = monitor_rects();
        let mut m = mons[0];
        if s.monitor >= 0 && (s.monitor as usize) < mons.len() {
            m = mons[s.monitor as usize];
        }
        let (mut x, mut y, mut w, mut h) = (m[0], m[1], m[2], m[3]);
        let mut note = String::new();
        if s.capture == "game" {
            match self.game_region() {
                Some((mut gx, mut gy, mut gw, mut gh)) => {
                    let min_x = mons.iter().map(|r| r[0]).min().unwrap_or(0);
                    let min_y = mons.iter().map(|r| r[1]).min().unwrap_or(0);
                    let max_x = mons.iter().map(|r| r[0] + r[2]).max().unwrap_or(0);
                    let max_y = mons.iter().map(|r| r[1] + r[3]).max().unwrap_or(0);
                    if gx < min_x { gw -= min_x - gx; gx = min_x; }
                    if gy < min_y { gh -= min_y - gy; gy = min_y; }
                    if gx + gw > max_x { gw = max_x - gx; }
                    if gy + gh > max_y { gh = max_y - gy; }
                    if gw >= 64 && gh >= 64 {
                        (x, y, w, h) = (gx, gy, gw, gh);
                    } else {
                        note = "no game window in front, capturing the whole display".into();
                    }
                }
                None => note = "no game window in front, capturing the whole display".into(),
            }
        }
        (x, y, even(w), even(h), note)
    }

    pub(super) fn grab_input(&self, s: &Settings, fps: i64) -> (Vec<String>, String) {
        let (x, y, w, h, note) = self.grab_region(s);
        let disp = std::env::var("DISPLAY").ok().filter(|d| !d.is_empty()).unwrap_or_else(|| ":0".into());
        (sv(&["-f", "x11grab", "-framerate", &fps.to_string(), "-draw_mouse", if s.cursor { "1" } else { "0" },
            "-video_size", &format!("{}x{}", w, h), "-i", &format!("{}+{},{}", disp, x, y)]), note)
    }

    /// (inputs, outputs, note)
    pub(super) fn capture_args(&self, s: &Settings, kind: &str, ws: Option<&WaySrc>) -> Result<(Vec<String>, Vec<String>, String), String> {
        let mut inputs = vec![];
        if kind == "vaapi" {
            inputs = sv(&["-vaapi_device", &vaapi_device()]);
        }
        let mut pre = String::new();
        let mut note = String::new();
        if let Some(w) = ws {
            inputs.extend(way_input(w, s.fps));
            pre = "crop=trunc(iw/2)*2:trunc(ih/2)*2,".into();
        } else {
            let (vin, n) = self.grab_input(s, s.fps);
            inputs.extend(vin);
            note = n;
        }
        let mut outputs = sv(&["-map", "0:v"]);
        if ws.map_or(false, |w| w.pix == "nv12") {
            // frames were converted by the capture helper as BT.709 limited range: say so in the video
            outputs.extend(sv(&["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709", "-color_range", "tv"]));
        }
        let bo = self.blackout_link(s);
        if !bo.is_empty() {
            pre += &format!("{},", bo);
        }
        let sc = scale_filter(s);
        if let Some(f) = &sc {
            if kind != "vaapi" || self.m.lock().unwrap().conv_cpu {
                pre += &format!("{},", f);
            }
        }
        match kind {
            "vaapi" => {
                let conv = self.m.lock().unwrap().conv_cpu;
                if conv {
                    outputs.extend(sv(&["-vf", &format!("{}format=nv12,hwupload", pre)]));
                } else {
                    outputs.extend(sv(&["-vf", &format!("{}hwupload,scale_vaapi={}format=nv12", pre, scale_vaapi_args(s))]));
                }
            }
            "cpu" => {
                // RGB -> YUV with the HD (BT.709) standard, and say so in the file, so players show the right colours
                let from_nv12 = ws.map_or(false, |w| w.pix == "nv12");
                let conv = if from_nv12 { "format=yuv420p" } else { "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p" };
                outputs.extend(sv(&["-vf", &format!("{}{}", pre, conv)]));
                if !from_nv12 {
                    outputs.extend(sv(&["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709", "-color_range", "tv"]));
                }
            }
            _ => {
                if !pre.is_empty() {
                    outputs.extend(sv(&["-vf", pre.trim_end_matches(',')]));
                }
            }
        }
        if !s.audio_device.is_empty() {
            inputs.extend(sv(&["-thread_queue_size", "1024", "-f", "pulse", "-i", &s.audio_device]));
            outputs.extend(sv(&["-map", "1:a", "-c:a", "aac", "-b:a", "160k", "-af", "aresample=async=1:first_pts=0"]));
        }
        Ok((inputs, outputs, note))
    }

    pub(super) fn open_way(&self, s: &Settings, fps: i64, frames: i32) -> Result<WaySrc, String> {
        open_wayland(&self.data_dir, s.capture == "game", s.cursor, fps, frames, s.light_capture && frames == 0)
    }

    pub(super) fn grab_screenshot(&self, s: &Settings, out: &str) -> (String, bool) {
        if is_wayland() {
            let mut ws = match self.open_way(s, 30, 3) {
                Ok(w) => w,
                Err(e) => return (e, false),
            };
            let mut args = sv(&["-hide_banner", "-loglevel", "error", "-y"]);
            args.extend(way_input(&ws, 30));
            args.extend(sv(&["-frames:v", "1", out]));
            let fd = ws.frames.as_ref().map(raw_fd);
            let r = run_capture(&self.ffmpeg(), &args, Duration::from_secs(30), fd);
            ws.kill();
            return r;
        }
        let (vin, _) = self.grab_input(s, 30);
        let mut args = sv(&["-hide_banner", "-loglevel", "error", "-y"]);
        args.extend(vin);
        args.extend(sv(&["-frames:v", "1", out]));
        self.run_ff(Duration::from_secs(30), &args)
    }
}
