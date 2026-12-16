//! Pure-Rust video helpers for Linux (no ffmpeg): decode frames of an MP4 for thumbnails/preview and cut clips
//! frame-exactly by decoding and re-encoding on the CPU.
use super::{mp4, mp4r, Codec, Packet};
use h264r::{Config, Decoder, Encoder, Frame as FrameBuf, FrameView, RateControl};
use std::io::{Read, Seek, SeekFrom};

fn avcc_of(entry: &[u8]) -> Option<&[u8]> {
    let p = entry.windows(4).position(|w| w == b"avcC")?;
    if p < 4 { return None; }
    let size = u32::from_be_bytes(entry[p - 4..p].try_into().ok()?) as usize;
    entry.get(p + 4..p - 4 + size)
}

/// Decodes the video from the keyframe at or before `from` up to (not including) `until`, calling `cb(time_secs, frame)`
/// for each picture in display order until it returns false.
pub fn decode_span(path: &std::path::Path, from: f64, until: f64, mut cb: impl FnMut(f64, &FrameBuf) -> bool) -> Result<(), String> {
    let mp = mp4r::open(path)?;
    let t = mp.video().ok_or("the clip has no video track")?;
    let ts = t.timescale.max(1) as f64;
    let avcc = avcc_of(&t.entry).ok_or("this is not an H.264 clip (the built-in decoder only reads H.264)")?;
    let mut dec = Decoder::from_avcc(avcc).map_err(|e| format!("decoder: {}", e))?;
    let want = (from * ts) as u64;
    let k = (0..t.dts.len()).rev().find(|&i| t.key[i] && t.dts[i] <= want).unwrap_or(0);
    let mut last = t.dts.iter().rposition(|&d| (d as f64) < until * ts).unwrap_or(t.dts.len() - 1).max(k);
    last = (last + 4).min(t.dts.len() - 1); // a few more so frames held back for reordering come out
    let mut pts: Vec<i64> = (k..=last).map(|i| t.dts[i] as i64 + t.cts[i] as i64).collect();
    pts.sort_unstable();
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut buf = vec![];
    let mut j = 0usize;
    let mut stop = false;
    let mut drain = |dec: &mut Decoder, j: &mut usize, stop: &mut bool| {
        while let Some(fr) = dec.receive() {
            let tm = pts.get(*j).copied().unwrap_or(*pts.last().unwrap_or(&0)) as f64 / ts;
            *j += 1;
            if !cb(tm, &fr) { *stop = true; return; }
        }
    };
    for i in k..=last {
        buf.resize(t.size[i] as usize, 0);
        f.seek(SeekFrom::Start(t.off[i])).and_then(|_| f.read_exact(&mut buf)).map_err(|e| e.to_string())?;
        dec.send(&buf).map_err(|e| format!("decoder: {}", e))?;
        drain(&mut dec, &mut j, &mut stop);
        if stop { return Ok(()); }
    }
    dec.flush();
    drain(&mut dec, &mut j, &mut stop);
    Ok(())
}

fn to_rgb_scaled(fr: &FrameBuf, tw: usize) -> (Vec<u8>, usize, usize) {
    let (w, h) = (fr.width as usize, fr.height as usize);
    let tw = tw.clamp(2, w) & !1;
    let th = ((h * tw / w).max(2)) & !1;
    let (cw, cs) = (fr.coded_width, fr.coded_width / 2);
    let mut out = Vec::with_capacity(tw * th * 3);
    let (sx, sy) = ((w as f32 / tw as f32).max(1.0), (h as f32 / th as f32).max(1.0));
    let (nx, ny) = ((sx.ceil() as usize).min(4), (sy.ceil() as usize).min(4));
    for oy in 0..th {
        for ox in 0..tw {
            let (mut ys, mut us, mut vs, mut n) = (0u32, 0u32, 0u32, 0u32);
            for dy in 0..ny {
                for dx in 0..nx {
                    let x = (((ox as f32 + (dx as f32 + 0.5) / nx as f32) * sx) as usize).min(w - 1);
                    let y = (((oy as f32 + (dy as f32 + 0.5) / ny as f32) * sy) as usize).min(h - 1);
                    ys += fr.y[y * cw + x] as u32;
                    us += fr.u[(y / 2) * cs + x / 2] as u32;
                    vs += fr.v[(y / 2) * cs + x / 2] as u32;
                    n += 1;
                }
            }
            let (yy, u, v) = ((ys / n) as f32 - 16.0, (us / n) as f32 - 128.0, (vs / n) as f32 - 128.0);
            let y = 1.164 * yy;
            out.push((y + 1.793 * v).clamp(0.0, 255.0) as u8);
            out.push((y - 0.213 * u - 0.533 * v).clamp(0.0, 255.0) as u8);
            out.push((y + 2.112 * u).clamp(0.0, 255.0) as u8);
        }
    }
    (out, tw, th)
}

/// A JPEG of the picture shown at `at` seconds, `width` pixels wide.
pub fn frame_jpeg(path: &std::path::Path, at: f64, width: u32) -> Result<Vec<u8>, String> {
    let mut best: Option<Vec<u8>> = None;
    let mut err = None;
    decode_span(path, at, at + 0.001, |t, fr| {
        let (rgb, w, h) = to_rgb_scaled(fr, width as usize);
        let mut out = vec![];
        match jpeg_encoder::Encoder::new(&mut out, 82).encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb) {
            Ok(()) => best = Some(out),
            Err(e) => err = Some(e.to_string()),
        }
        t + 1e-6 < at // keep going until we reach the wanted picture
    })?;
    best.ok_or_else(|| err.unwrap_or_else(|| "no picture could be decoded".into()))
}

/// Frame-exact cut: decodes from the previous keyframe, re-encodes [start, end) on the CPU and keeps the sound.
pub fn trim_precise(src: &std::path::Path, dst: &std::path::Path, start: f64, end: f64, bitrate_bps: u32) -> Result<(), String> {
    let mp = mp4r::open(src)?;
    let vt = mp.video().ok_or("the clip has no video track")?;
    let (w, h) = (vt.width & !1, vt.height & !1);
    let n = vt.dts.len().max(2);
    let fps = ((n as f64 - 1.0) / ((vt.dts[n - 1] - vt.dts[0]).max(1) as f64 / vt.timescale.max(1) as f64)).round().clamp(5.0, 120.0) as u32;
    let audio = mp.tracks.iter().find(|t| !t.video).and_then(|a| mp4r::aac_slice(src, a, start, end).ok());
    let mut cfg = Config::new(w, h);
    cfg.fps_num = fps;
    cfg.gop_length = std::env::var("EDC_GOP").ok().and_then(|v| v.parse().ok()).unwrap_or(fps * 2);
    cfg.rate_control = RateControl::Abr { bitrate_kbps: (bitrate_bps / 1000).max(500) };
    cfg.preset = h264r::Preset::FastScreen;
    cfg.threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).min(8);
    let mut enc = Encoder::new(cfg).map_err(|e| format!("encoder: {}", e))?;
    let mut pk: Vec<Packet> = vec![];
    let mut idx = 0i64;
    let mut err: Option<String> = None;
    let us = |i: i64| i * 1_000_000 / fps as i64;
    let take = |enc: &mut Encoder, pk: &mut Vec<Packet>| {
        while let Some(p) = enc.receive() {
            pk.push(Packet { data: p.data.to_vec(), pts_us: us(p.pts.max(0)), key: p.is_keyframe });
        }
    };
    decode_span(src, start, end, |t, fr| {
        if t + 0.5 / (fps as f64) < start { return true; }
        if t >= end { return false; }
        let (cw, cs) = (fr.coded_width, fr.coded_width / 2);
        let view = FrameView::I420 { width: w, height: h, y: &fr.y, y_stride: cw, u: &fr.u, u_stride: cs, v: &fr.v, v_stride: cs };
        if let Err(e) = enc.send(view, idx) { err = Some(format!("encoder: {}", e)); return false; }
        idx += 1;
        take(&mut enc, &mut pk);
        true
    })?;
    if let Some(e) = err { return Err(e); }
    enc.flush().map_err(|e| format!("encoder: {}", e))?;
    take(&mut enc, &mut pk);
    if pk.is_empty() { return Err("nothing was decoded".into()); }
    mp4::write_av(dst, Codec::H264, w, h, &pk, audio.as_ref())
}
