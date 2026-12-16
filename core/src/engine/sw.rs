//! Pure-Rust video helpers for Linux (no ffmpeg): decode frames of an MP4 for thumbnails/preview and cut clips
//! frame-exactly by decoding and re-encoding on the CPU.
use super::{mp4, mp4r, Codec, Packet};
use h264r::{Config, Decoder, Encoder, Frame as FrameBuf, FrameView, RateControl};
use std::io::{Read, Seek, SeekFrom};

/// One decoded picture (planar 4:2:0, 8-bit); the planes may have padding after each row.
pub struct Pic<'a> {
    pub w: usize,
    pub h: usize,
    pub y: &'a [u8],
    pub ys: usize,
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub cs: usize,
}

fn box_payload<'a>(entry: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    let p = entry.windows(4).position(|w| w == kind)?;
    if p < 4 { return None; }
    let size = u32::from_be_bytes(entry[p - 4..p].try_into().ok()?) as usize;
    entry.get(p + 4..p - 4 + size)
}

/// The sample's length-prefixed NAL units as Annex B.
fn to_annexb(sample: &[u8], len_size: usize, out: &mut Vec<u8>) {
    let mut i = 0;
    while i + len_size <= sample.len() {
        let n = sample[i..i + len_size].iter().fold(0usize, |a, &b| (a << 8) | b as usize);
        i += len_size;
        if n == 0 || i + n > sample.len() { break; }
        out.extend([0, 0, 0, 1]);
        out.extend(&sample[i..i + n]);
        i += n;
    }
}

enum Dec {
    H264(Decoder),
    Hevc(rust_h265::Decoder, usize),
}

impl Dec {
    fn open(entry: &[u8]) -> Result<Dec, String> {
        if let Some(c) = box_payload(entry, b"avcC") {
            return Ok(Dec::H264(Decoder::from_avcc(c).map_err(|e| format!("decoder: {}", e))?));
        }
        if let Some(c) = box_payload(entry, b"hvcC") {
            if c.len() < 23 { return Err("bad hvcC".into()); }
            let ls = (c[21] & 3) as usize + 1;
            let mut d = rust_h265::Decoder::new().with_display_order();
            let mut ps = vec![];
            let mut i = 23;
            for _ in 0..c[22] {
                if i + 3 > c.len() { break; }
                let n = u16::from_be_bytes([c[i + 1], c[i + 2]]) as usize;
                i += 3;
                for _ in 0..n {
                    if i + 2 > c.len() { break; }
                    let l = u16::from_be_bytes([c[i], c[i + 1]]) as usize;
                    i += 2;
                    if i + l > c.len() { break; }
                    ps.extend([0, 0, 0, 1]);
                    ps.extend(&c[i..i + l]);
                    i += l;
                }
            }
            for nal in rust_h265::parse_annex_b(&ps) { let _ = d.decode_nal(&nal); }
            return Ok(Dec::Hevc(d, ls));
        }
        Err("the built-in decoder reads H.264 and HEVC clips only (this one is AV1 or something else)".into())
    }
    /// Feeds one sample and passes every picture that comes out to `cb`; false from `cb` stops.
    fn send(&mut self, sample: &[u8], cb: &mut dyn FnMut(&Pic) -> bool) -> Result<bool, String> {
        match self {
            Dec::H264(d) => {
                d.send(sample).map_err(|e| format!("decoder: {}", e))?;
                while let Some(fr) = d.receive() {
                    if !cb(&h264_pic(&fr)) { return Ok(false); }
                }
            }
            Dec::Hevc(d, ls) => {
                let mut ab = vec![];
                to_annexb(sample, *ls, &mut ab);
                for nal in rust_h265::parse_annex_b(&ab) {
                    let _ = d.decode_nal(&nal).map_err(|e| format!("decoder: {:?}", e))?;
                    while let Some(fr) = d.next_output() {
                        if !hevc_cb(&fr, cb)? { return Ok(false); }
                    }
                }
            }
        }
        Ok(true)
    }
    fn finish(&mut self, cb: &mut dyn FnMut(&Pic) -> bool) -> Result<(), String> {
        match self {
            Dec::H264(d) => {
                d.flush();
                while let Some(fr) = d.receive() { if !cb(&h264_pic(&fr)) { return Ok(()); } }
            }
            Dec::Hevc(d, _) => {
                if let Some(fr) = d.flush() { if !hevc_cb(&fr, cb)? { return Ok(()); } }
                while let Some(fr) = d.next_output() { if !hevc_cb(&fr, cb)? { return Ok(()); } }
            }
        }
        Ok(())
    }
}

fn h264_pic(fr: &FrameBuf) -> Pic<'_> {
    Pic { w: fr.width as usize, h: fr.height as usize, y: &fr.y, ys: fr.coded_width, u: &fr.u, v: &fr.v, cs: fr.coded_width / 2 }
}

fn hevc_cb(fr: &rust_h265::Frame, cb: &mut dyn FnMut(&Pic) -> bool) -> Result<bool, String> {
    let (Some(y), Some(u), Some(v)) = (fr.y.as_u8(), fr.u.as_u8(), fr.v.as_u8()) else { return Err("only 8-bit HEVC clips can be read".into()) };
    if fr.chroma_format_idc != 1 { return Err("only 4:2:0 HEVC clips can be read".into()) }
    let w = fr.width as usize;
    Ok(cb(&Pic { w, h: fr.height as usize, y, ys: w, u, v, cs: w / 2 }))
}

/// Decodes the video from the keyframe at or before `from` up to (not including) `until`, calling `cb(time_secs, picture)`
/// for each picture in display order until it returns false.
pub fn decode_span(path: &std::path::Path, from: f64, until: f64, mut cb: impl FnMut(f64, &Pic) -> bool) -> Result<(), String> {
    let mp = mp4r::open(path)?;
    let t = mp.video().ok_or("the clip has no video track")?;
    let ts = t.timescale.max(1) as f64;
    let mut dec = Dec::open(&t.entry)?;
    let want = (from * ts) as u64;
    let k = (0..t.dts.len()).rev().find(|&i| t.key[i] && t.dts[i] <= want).unwrap_or(0);
    let mut last = t.dts.iter().rposition(|&d| (d as f64) < until * ts).unwrap_or(t.dts.len() - 1).max(k);
    last = (last + 4).min(t.dts.len() - 1); // a few more so frames held back for reordering come out
    let mut pts: Vec<i64> = (k..=last).map(|i| t.dts[i] as i64 + t.cts[i] as i64).collect();
    pts.sort_unstable();
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut buf = vec![];
    let mut j = 0usize;
    let mut stopped = false;
    let mut cb2 = |p: &Pic| -> bool {
        let tm = pts.get(j).copied().unwrap_or(*pts.last().unwrap_or(&0)) as f64 / ts;
        j += 1;
        let go = cb(tm, p);
        if !go { stopped = true; }
        go
    };
    for i in k..=last {
        buf.resize(t.size[i] as usize, 0);
        f.seek(SeekFrom::Start(t.off[i])).and_then(|_| f.read_exact(&mut buf)).map_err(|e| e.to_string())?;
        if !dec.send(&buf, &mut cb2)? { return Ok(()); }
    }
    dec.finish(&mut cb2)?;
    let _ = stopped;
    Ok(())
}

fn to_rgb_scaled(fr: &Pic, tw: usize) -> (Vec<u8>, usize, usize) {
    let (w, h) = (fr.w, fr.h);
    let tw = tw.clamp(2, w) & !1;
    let th = ((h * tw / w).max(2)) & !1;
    let (cw, cs) = (fr.ys, fr.cs);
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
        let (cw, cs) = (fr.ys, fr.cs);
        let view = FrameView::I420 { width: w, height: h, y: fr.y, y_stride: cw, u: fr.u, u_stride: cs, v: fr.v, v_stride: cs };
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
