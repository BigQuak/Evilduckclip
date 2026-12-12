//! Screen capture arguments for Windows: ddagrab (Desktop Duplication, GPU frames) with GDI as the safe fallback.
//! The `conv_cpu` flag means "use GDI" here; reap_locked sets it after a quick failure or a stall.
use super::*;

impl App {
    pub(super) fn capture_supported(&self) -> bool {
        let (out, _) = self.run_ff(Duration::from_secs(15), &sv(&["-hide_banner", "-filters"]));
        out.contains("ddagrab")
    }

    pub(super) fn probe_args(&self, name: &str) -> Option<Vec<String>> {
        Some(sv(&["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "color=c=black:s=640x360:r=30", "-frames:v", "10",
            "-pix_fmt", "yuv420p", "-c:v", name, "-f", "null", "-"]))
    }

    pub(super) fn open_way(&self, _s: &Settings, _fps: i64, _frames: i32) -> Result<WaySrc, String> {
        Err("Wayland capture is not available on Windows".into())
    }

    /// The ddagrab source: the whole display, or only the game window's area.
    fn grab_source(&self, s: &Settings, fps: i64) -> (String, String) {
        let mons = monitor_rects();
        let mut idx = if s.monitor >= 0 && (s.monitor as usize) < mons.len() { s.monitor as usize } else { 0 };
        let dd_out = self.m.lock().unwrap().dd_out;
        let mut extra = String::new();
        let mut note = String::new();
        if s.capture == "game" {
            match self.game_region() {
                Some((gx, gy, gw, gh)) => {
                    idx = monitor_index_at(gx + gw / 2, gy + gh / 2);
                    let m = mons[idx.min(mons.len() - 1)];
                    let x0 = (gx - m[0]).max(0);
                    let y0 = (gy - m[1]).max(0);
                    let x1 = (gx - m[0] + gw).min(m[2]);
                    let y1 = (gy - m[1] + gh).min(m[3]);
                    let (w, h) = ((x1 - x0) & !1, (y1 - y0) & !1);
                    if w >= 64 && h >= 64 {
                        extra = format!(":video_size={}x{}:offset_x={}:offset_y={}", w, h, x0, y0);
                    } else {
                        note = "no game window in front, capturing the whole display".into();
                    }
                }
                None => note = "no game window in front, capturing the whole display".into(),
            }
        }
        if dd_out >= 0 {
            idx = dd_out as usize;
        }
        (format!("ddagrab=output_idx={}:framerate={}:draw_mouse={}{}", idx, fps, if s.cursor { 1 } else { 0 }, extra), note)
    }

    /// Which monitor (index, width, height) the capture is meant to show.
    fn want_monitor(&self, s: &Settings) -> (usize, i32, i32) {
        let mons = monitor_rects();
        let mut i = if s.monitor >= 0 && (s.monitor as usize) < mons.len() { s.monitor as usize } else { 0 };
        if s.capture == "game" {
            if let Some((gx, gy, gw, gh)) = self.game_region() {
                i = monitor_index_at(gx + gw / 2, gy + gh / 2).min(mons.len() - 1);
            }
        }
        (i, mons[i][2], mons[i][3])
    }

    /// Try every (graphics adapter, output) pair the capture API offers, for about a second each so that "access lost"
    /// errors show up, and pick the one that belongs to the wanted monitor.
    fn probe_outputs(&self, s: &Settings) {
        let (widx, ww, wh) = self.want_monitor(s);
        let mons = monitor_rects();
        let mut found: Vec<(i32, i32, i32, i32)> = vec![];
        'ad: for a in 0..3 {
            for o in 0..4 {
                let src = format!("ddagrab=output_idx={}:framerate=30,hwdownload,format=bgra[v]", o);
                let dev = if a == 0 { "d3d11va".to_string() } else { format!("d3d11va=dx:{}", a) };
                let (out, ok) = self.run_ff(Duration::from_secs(12), &sv(&["-hide_banner", "-init_hw_device", &dev,
                    "-filter_complex", &src, "-map", "[v]", "-frames:v", "20", "-f", "null", "-"]));
                let low = out.to_lowercase();
                if ok && !low.contains("887a") && !low.contains("acquirenextframe failed") {
                    let mut size = (0, 0);
                    for line in out.lines().filter(|l| l.contains("Video:")) {
                        for tok in line.split(|c: char| c == ' ' || c == ',' || c == '[') {
                            if let Some((x, y)) = tok.split_once('x') {
                                if let (Ok(x), Ok(y)) = (x.parse::<i32>(), y.parse::<i32>()) {
                                    if x >= 200 && y >= 200 {
                                        size = (x, y);
                                    }
                                }
                            }
                        }
                    }
                    found.push((a, o, size.0, size.1));
                } else if low.contains("device creation") {
                    break 'ad;
                } else if low.contains("failed to enumerate dxgi output") {
                    break;
                }
            }
        }
        // candidates of the right size; with several identical monitors, take the one at the same rank
        let cands: Vec<(i32, i32, i32, i32)> = found.iter().filter(|f| f.2 == ww && f.3 == wh).copied().collect();
        let rank = mons.iter().take(widx).filter(|m| m[2] == ww && m[3] == wh).count();
        let pick = if cands.is_empty() { found.first().copied() } else { Some(cands[rank.min(cands.len() - 1)]) };
        self.log_line(&format!("capture probe: wanted monitor {} ({}x{}), found {:?}, using {:?}", widx, ww, wh, found, pick));
        let mut g = self.m.lock().unwrap();
        if let Some((a, o, _, _)) = pick {
            g.dd_adapter = a;
            g.dd_out = o;
            g.dd_sys = true; // two graphics adapters: the encoder usually cannot read the capture adapter's frames directly
        } else {
            g.conv_cpu = true; // nothing works through the fast API: use the slower path
            g.conv_at = Some(Instant::now());
        }
    }

    /// GDI capture of one display (or just the game window): slower than Desktop Duplication, but it never "loses access".
    fn gdi_args(&self, s: &Settings, kind: &str) -> (Vec<String>, Vec<String>, String) {
        let mons = monitor_rects();
        let mut r = mons[if s.monitor >= 0 && (s.monitor as usize) < mons.len() { s.monitor as usize } else { 0 }];
        if s.capture == "game" {
            if let Some((gx, gy, gw, gh)) = self.game_region() {
                r = [gx, gy, gw, gh];
            }
        }
        let (w, h) = (r[2] & !1, r[3] & !1);
        let fps = s.fps.min(30); // GDI cannot keep up with more, and trying makes the game stutter
        let mut inputs = sv(&["-f", "gdigrab", "-framerate", &fps.to_string(), "-draw_mouse", if s.cursor { "1" } else { "0" },
            "-rtbufsize", "64M", "-offset_x", &r[0].to_string(), "-offset_y", &r[1].to_string(),
            "-video_size", &format!("{}x{}", w, h), "-i", "desktop"]);
        let mut chain = String::from("[0:v]");
        let bo = self.blackout_link(s);
        if !bo.is_empty() {
            chain += &format!("format=bgra,{},", bo);
        }
        if let Some(sc) = scale_filter(s) {
            chain += &format!("{},", sc);
        }
        chain += if kind == "cpu" { "format=yuv420p" } else { "format=nv12" };
        let mut outputs = sv(&["-filter_complex", &format!("{}[v]", chain), "-map", "[v]", "-fps_mode:v", "cfr"]);
        if !s.audio_device.is_empty() {
            inputs.extend(sv(&["-rtbufsize", "256M", "-f", "dshow", "-i", &format!("audio={}", s.audio_device)]));
            outputs.extend(sv(&["-map", "1:a", "-c:a", "aac", "-b:a", "160k", "-af", "aresample=async=1:first_pts=0"]));
        }
        (inputs, outputs, "using compatibility screen capture".into())
    }

    pub(super) fn capture_args(&self, s: &Settings, kind: &str, _ws: Option<&WaySrc>) -> Result<(Vec<String>, Vec<String>, String), String> {
        {
            let mut g = self.m.lock().unwrap();
            if g.conv_cpu && g.conv_at.map_or(false, |t| t.elapsed() > Duration::from_secs(180)) {
                g.conv_cpu = false; // try the fast capture again: the earlier failure may have been a one-off
                g.dd_sys = false;
                g.dd_adapter = 0;
                g.dd_out = -1;
                g.conv_at = None;
            }
            g.cap_mode = (if g.conv_cpu { "slow (GDI)" } else if g.dd_sys { "GPU (copy)" } else { "GPU" }).to_string();
        }
        let need_probe = std::mem::replace(&mut self.m.lock().unwrap().dd_probe, false);
        if need_probe {
            self.probe_outputs(s);
        }
        if self.m.lock().unwrap().conv_cpu {
            return Ok(self.gdi_args(s, kind));
        }
        let (mut chain, note) = self.grab_source(s, s.fps);
        let adapter = self.m.lock().unwrap().dd_adapter;
        let mut inputs = if adapter > 0 { sv(&["-init_hw_device", &format!("d3d11va=dx:{}", adapter)]) } else { sv(&["-init_hw_device", "d3d11va"]) };
        let bo = self.blackout_link(s);
        let scaled = scale_filter(s);
        let sys = self.m.lock().unwrap().dd_sys || scaled.is_some();
        if scaled.is_some() {
            let mut g = self.m.lock().unwrap();
            if g.cap_mode == "GPU" {
                g.cap_mode = "GPU (scaled)".into();
            }
        }
        if !bo.is_empty() || sys {
            // the frames have to come off the GPU so a black box can be drawn when a hidden app is in front
            // (or because the encoder could not take GPU frames directly)
            chain += ",hwdownload,format=bgra";
            if !bo.is_empty() {
                chain += &format!(",{}", bo);
            }
            if let Some(sc) = &scaled {
                chain += &format!(",{}", sc);
            }
            match kind {
                "qsv" => {
                    chain += ",format=nv12,hwupload=extra_hw_frames=64,format=qsv";
                    inputs.extend(sv(&["-init_hw_device", "qsv=qs", "-filter_hw_device", "qs"]));
                }
                "cpu" => chain += ",format=yuv420p",
                // efficient capture: hand NVENC the BGRA frames as they are and let the GPU convert them,
                // instead of converting every frame on the CPU first (the expensive part of the copy path)
                "nvenc" if s.light_capture => {}
                _ => chain += ",format=nv12",
            }
        } else {
            match kind {
                "qsv" => chain += ",hwmap=derive_device=qsv,format=qsv",
                "cpu" => chain += ",hwdownload,format=bgra,format=yuv420p",
                _ => {}
            }
        }
        let mut outputs = sv(&["-filter_complex", &format!("{}[v]", chain), "-map", "[v]", "-fps_mode:v", "cfr"]);
        if !s.audio_device.is_empty() {
            inputs.extend(sv(&["-rtbufsize", "256M", "-f", "dshow", "-i", &format!("audio={}", s.audio_device)]));
            outputs.extend(sv(&["-map", "0:a", "-c:a", "aac", "-b:a", "160k", "-af", "aresample=async=1:first_pts=0"]));
        }
        Ok((inputs, outputs, note))
    }

    pub(super) fn grab_screenshot(&self, s: &Settings, out: &str) -> (String, bool) {
        if self.m.lock().unwrap().conv_cpu {
            let mons = monitor_rects();
            let r = mons[if s.monitor >= 0 && (s.monitor as usize) < mons.len() { s.monitor as usize } else { 0 }];
            return self.run_ff(Duration::from_secs(30), &sv(&["-hide_banner", "-loglevel", "error", "-y", "-f", "gdigrab",
                "-offset_x", &r[0].to_string(), "-offset_y", &r[1].to_string(), "-video_size", &format!("{}x{}", r[2], r[3]),
                "-i", "desktop", "-frames:v", "1", out]));
        }
        let (src, _) = self.grab_source(s, 30);
        let chain = format!("{},hwdownload,format=bgra[v]", src);
        let ad = self.m.lock().unwrap().dd_adapter;
        let dev = if ad > 0 { format!("d3d11va=dx:{}", ad) } else { "d3d11va".to_string() };
        self.run_ff(Duration::from_secs(30), &sv(&["-hide_banner", "-loglevel", "error", "-y", "-init_hw_device", &dev,
            "-filter_complex", &chain, "-map", "[v]", "-frames:v", "1", out]))
    }
}
