//! MP4 reader and lossless trimmer (no ffmpeg): reads the sample tables of any MP4/MOV with H.264/HEVC video and
//! AAC audio, reports its length, and cuts a time range out by copying samples (the start snaps back to a keyframe).
use std::io::{Read, Seek, SeekFrom, Write};

fn u32at(d: &[u8], i: usize) -> u32 { u32::from_be_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]) }
fn u64at(d: &[u8], i: usize) -> u64 { ((u32at(d, i) as u64) << 32) | u32at(d, i + 4) as u64 }
fn be32(v: u32) -> [u8; 4] { v.to_be_bytes() }

/// (kind, body range) of every box in `d[from..to]`
fn boxes(d: &[u8], from: usize, to: usize) -> Vec<([u8; 4], usize, usize)> {
    let mut v = vec![];
    let mut i = from;
    while i + 8 <= to {
        let mut sz = u32at(d, i) as u64;
        let kind = [d[i + 4], d[i + 5], d[i + 6], d[i + 7]];
        let mut hdr = 8;
        if sz == 1 && i + 16 <= to { sz = u64at(d, i + 8); hdr = 16; }
        if sz == 0 { sz = (to - i) as u64; }
        if sz < hdr as u64 || i as u64 + sz > to as u64 { break; }
        v.push((kind, i + hdr, i + sz as usize));
        i += sz as usize;
    }
    v
}
fn find(d: &[u8], from: usize, to: usize, k: &[u8; 4]) -> Option<(usize, usize)> {
    boxes(d, from, to).into_iter().find(|b| &b.0 == k).map(|b| (b.1, b.2))
}

pub struct Track {
    pub video: bool,
    pub timescale: u32,
    pub duration: u64,
    pub width: u32,
    pub height: u32,
    pub entry: Vec<u8>, // the whole sample entry box (avc1/hvc1/mp4a/...)
    pub off: Vec<u64>,
    pub size: Vec<u32>,
    pub dts: Vec<u64>,
    pub cts: Vec<i32>, // composition offsets (all zero without B-frames)
    pub key: Vec<bool>,
}

pub struct Mp4 {
    pub tracks: Vec<Track>,
}

impl Mp4 {
    pub fn secs(&self) -> f64 {
        self.tracks.iter().filter(|t| t.video).chain(self.tracks.iter()).next().map(|t| t.duration as f64 / t.timescale.max(1) as f64).unwrap_or(0.0)
    }
    pub fn video(&self) -> Option<&Track> { self.tracks.iter().find(|t| t.video) }
}

/// Reads only the `moov` box (seeking past `mdat`), so it works on multi-GB files.
pub fn open(path: &std::path::Path) -> Result<Mp4, String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut pos = 0u64;
    let mut moov: Option<Vec<u8>> = None;
    while pos + 8 <= len {
        f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
        let mut h = [0u8; 16];
        let n = f.read(&mut h).map_err(|e| e.to_string())?;
        if n < 8 { break; }
        let mut sz = u32at(&h, 0) as u64;
        if sz == 1 && n >= 16 { sz = u64at(&h, 8); }
        if sz == 0 { sz = len - pos; }
        if sz < 8 { break; }
        if &h[4..8] == b"moov" {
            if sz > 512 << 20 { return Err("unreasonable moov".into()); }
            let mut b = vec![0u8; sz as usize];
            f.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
            f.read_exact(&mut b).map_err(|e| e.to_string())?;
            moov = Some(b);
            break;
        }
        pos += sz;
    }
    let m = moov.ok_or("not an MP4 file (no moov box)")?;
    parse_moov(&m)
}

fn parse_moov(m: &[u8]) -> Result<Mp4, String> {
    let mut tracks = vec![];
    for (k, a, b) in boxes(m, 8, m.len()) {
        if &k != b"trak" { continue; }
        let Some((ma, mb)) = find(m, a, b, b"mdia") else { continue };
        let (Some((ha, _hb)), Some((da, db)), Some((na, nb))) = (find(m, ma, mb, b"hdlr"), find(m, ma, mb, b"mdhd"), find(m, ma, mb, b"minf")) else { continue };
        let video = &m[ha + 8..ha + 12] == b"vide";
        if !video && &m[ha + 8..ha + 12] != b"soun" { continue; }
        let ver = m[da];
        let (timescale, duration) = if ver == 1 { (u32at(m, da + 20), u64at(m, da + 24)) } else { (u32at(m, da + 12), u32at(m, da + 16) as u64) };
        let _ = db;
        let Some((sa, sb)) = find(m, na, nb, b"stbl") else { continue };
        let get = |k: &[u8; 4]| find(m, sa, sb, k);
        let (Some((stsd, stsd_e)), Some((stts, _)), Some((stsz, _)), Some((stsc, _))) = (get(b"stsd"), get(b"stts"), get(b"stsz"), get(b"stsc")) else { continue };
        // first sample entry (whole box)
        let (ea, eb) = (stsd + 8, stsd_e);
        let esz = u32at(m, ea) as usize;
        if ea + esz > eb { continue; }
        let entry = m[ea..ea + esz].to_vec();
        let (mut width, mut height) = (0, 0);
        if video && entry.len() >= 36 { width = u16::from_be_bytes([entry[32], entry[33]]) as u32; height = u16::from_be_bytes([entry[34], entry[35]]) as u32; }
        // sizes
        let fixed = u32at(m, stsz + 4);
        let n = u32at(m, stsz + 8) as usize;
        let size: Vec<u32> = (0..n).map(|i| if fixed != 0 { fixed } else { u32at(m, stsz + 12 + 4 * i) }).collect();
        // chunk offsets
        let (off_box, wide) = match (get(b"stco"), get(b"co64")) { (Some(x), _) => (x.0, false), (None, Some(x)) => (x.0, true), _ => continue };
        let nco = u32at(m, off_box + 4) as usize;
        let chunk_off: Vec<u64> = (0..nco).map(|i| if wide { u64at(m, off_box + 8 + 8 * i) } else { u32at(m, off_box + 8 + 4 * i) as u64 }).collect();
        // samples per chunk
        let nsc = u32at(m, stsc + 4) as usize;
        let sc: Vec<(u32, u32)> = (0..nsc).map(|i| (u32at(m, stsc + 8 + 12 * i), u32at(m, stsc + 12 + 12 * i))).collect();
        let mut off = Vec::with_capacity(n);
        'c: for (ci, &co) in chunk_off.iter().enumerate() {
            let chunk_no = ci as u32 + 1;
            let per = sc.iter().rev().find(|e| e.0 <= chunk_no).map(|e| e.1).unwrap_or(1);
            let mut o = co;
            for _ in 0..per {
                if off.len() >= n { break 'c; }
                off.push(o);
                o += size[off.len() - 1] as u64;
            }
        }
        if off.len() != n { continue; }
        // timing
        let nst = u32at(m, stts + 4) as usize;
        let mut dts = Vec::with_capacity(n);
        let mut t = 0u64;
        for i in 0..nst {
            let (c, d) = (u32at(m, stts + 8 + 8 * i), u32at(m, stts + 12 + 8 * i));
            for _ in 0..c { if dts.len() < n { dts.push(t); t += d as u64; } }
        }
        while dts.len() < n { dts.push(t); }
        let mut cts = vec![0i32; n];
        if let Some((cb, _)) = get(b"ctts") {
            let nc = u32at(m, cb + 4) as usize;
            let mut i = 0;
            for e in 0..nc {
                let (c, o) = (u32at(m, cb + 8 + 8 * e), u32at(m, cb + 12 + 8 * e) as i32);
                for _ in 0..c { if i < n { cts[i] = o; i += 1; } }
            }
        }
        let key = match get(b"stss") {
            Some((sb2, _)) if video => {
                let ns = u32at(m, sb2 + 4) as usize;
                let mut k = vec![false; n];
                for i in 0..ns { let s = u32at(m, sb2 + 8 + 4 * i) as usize; if s >= 1 && s <= n { k[s - 1] = true; } }
                k
            }
            _ => vec![true; n],
        };
        tracks.push(Track { video, timescale, duration, width, height, entry, off, size, dts, cts, key });
    }
    if tracks.is_empty() { return Err("no playable tracks".into()); }
    Ok(Mp4 { tracks })
}

fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut o = Vec::with_capacity(body.len() + 8);
    o.extend(be32(body.len() as u32 + 8));
    o.extend(kind);
    o.extend(body);
    o
}
fn fullbox(kind: &[u8; 4], ver: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = vec![ver, (flags >> 16) as u8, (flags >> 8) as u8, flags as u8];
    b.extend(body);
    bx(kind, &b)
}

/// Copies [start, end) seconds of `src` into `dst`. The video start snaps back to the previous keyframe; audio is cut to
/// match. Returns the real (start, end) in seconds.
pub fn trim(src: &std::path::Path, dst: &std::path::Path, start: f64, end: f64) -> Result<(f64, f64), String> {
    trim_ex(src, dst, start, end, false)
}

/// Like `trim`; `video_only` drops every other track (used to give picky decoders a clean copy to read).
pub fn trim_ex(src: &std::path::Path, dst: &std::path::Path, start: f64, end: f64, video_only: bool) -> Result<(f64, f64), String> {
    let mp4 = open(src)?;
    let v = mp4.video().ok_or("the clip has no video track")?;
    let vts = v.timescale as f64;
    // first video sample: last keyframe at or before `start`
    let want = (start * vts) as u64;
    let first = (0..v.dts.len()).rev().find(|&i| v.key[i] && v.dts[i] <= want).unwrap_or(0);
    let last = v.dts.iter().rposition(|&d| (d as f64) < end * vts).unwrap_or(v.dts.len() - 1).max(first);
    let real_start = v.dts[first] as f64 / vts;
    let real_end = (end).min(v.duration as f64 / vts).max(real_start + 0.01);
    struct Out { video: bool, timescale: u32, entry: Vec<u8>, width: u32, height: u32, samples: Vec<(u64, u32)>, delta: Vec<u32>, cts: Vec<i32>, key: Vec<bool> }
    let mut outs: Vec<Out> = vec![];
    for t in &mp4.tracks {
        if video_only && !t.video { continue; }
        let ts = t.timescale as f64;
        let (a, b) = if t.video { (first, last) } else {
            let a = t.dts.iter().position(|&d| d as f64 / ts >= real_start).unwrap_or(t.dts.len());
            let b = t.dts.iter().rposition(|&d| (d as f64 / ts) < real_end).map(|x| x + 1).unwrap_or(0);
            (a, b.saturating_sub(1))
        };
        if t.dts.is_empty() || a > b || a >= t.dts.len() { continue; }
        let mut delta = vec![];
        for i in a..=b {
            let nxt = if i + 1 < t.dts.len() { t.dts[i + 1] } else { t.duration.max(t.dts[i] + 1) };
            delta.push(nxt.saturating_sub(t.dts[i]).max(1).min(u32::MAX as u64) as u32);
        }
        outs.push(Out { video: t.video, timescale: t.timescale, entry: t.entry.clone(), width: t.width, height: t.height,
            samples: (a..=b).map(|i| (t.off[i], t.size[i])).collect(), delta, cts: t.cts[a..=b].to_vec(), key: t.key[a..=b].to_vec() });
    }
    if outs.is_empty() { return Err("nothing left after trimming".into()); }
    let build = |chunk_offs: &[u64]| -> Vec<u8> {
        let mut traks = vec![];
        let mut movie_dur = 0u64;
        for (ti, o) in outs.iter().enumerate() {
            let n = o.samples.len() as u32;
            let dur: u64 = o.delta.iter().map(|&d| d as u64).sum();
            movie_dur = movie_dur.max(dur * 1000 / o.timescale as u64);
            let mut stts = vec![]; let mut runs: Vec<(u32, u32)> = vec![];
            for &d in &o.delta { match runs.last_mut() { Some(r) if r.1 == d => r.0 += 1, _ => runs.push((1, d)) } }
            stts.extend(be32(runs.len() as u32)); for (c, d) in &runs { stts.extend(be32(*c)); stts.extend(be32(*d)); }
            let mut stbl = vec![fullbox(b"stsd", 0, 0, &[&be32(1)[..], &o.entry[..]].concat()), fullbox(b"stts", 0, 0, &stts)];
            if o.video {
                let keys: Vec<u32> = o.key.iter().enumerate().filter(|(_, k)| **k).map(|(i, _)| i as u32 + 1).collect();
                let mut ss = vec![]; ss.extend(be32(keys.len() as u32)); for k in &keys { ss.extend(be32(*k)); }
                stbl.push(fullbox(b"stss", 0, 0, &ss));
                if o.cts.iter().any(|&c| c != 0) {
                    let mut ct = vec![]; let mut r: Vec<(u32, i32)> = vec![];
                    for &c in &o.cts { match r.last_mut() { Some(e) if e.1 == c => e.0 += 1, _ => r.push((1, c)) } }
                    ct.extend(be32(r.len() as u32)); for (c, v) in &r { ct.extend(be32(*c)); ct.extend((*v as u32).to_be_bytes()); }
                    // version 0 (unsigned) when possible: it is the only kind some readers, like Media Foundation, accept
                    stbl.push(fullbox(b"ctts", if o.cts.iter().any(|&c| c < 0) { 1 } else { 0 }, 0, &ct));
                }
            }
            stbl.push(fullbox(b"stsc", 0, 0, &[&be32(1)[..], &be32(1)[..], &be32(n)[..], &be32(1)[..]].concat()));
            let mut sz = vec![]; sz.extend(be32(0)); sz.extend(be32(n)); for s in &o.samples { sz.extend(be32(s.1)); }
            stbl.push(fullbox(b"stsz", 0, 0, &sz));
            stbl.push(fullbox(b"stco", 0, 0, &[&be32(1)[..], &be32(chunk_offs[ti] as u32)[..]].concat()));
            let stbl = bx(b"stbl", &stbl.concat());
            let dinf = bx(b"dinf", &fullbox(b"dref", 0, 0, &[&be32(1)[..], &fullbox(b"url ", 0, 1, &[])[..]].concat()));
            let hdr = if o.video { fullbox(b"vmhd", 0, 1, &[0u8; 8]) } else { fullbox(b"smhd", 0, 0, &[0u8; 4]) };
            let minf = bx(b"minf", &[hdr, dinf, stbl].concat());
            let mut mdhd = vec![]; mdhd.extend(be32(0)); mdhd.extend(be32(0)); mdhd.extend(be32(o.timescale)); mdhd.extend(be32(dur as u32)); mdhd.extend(0x55c4u16.to_be_bytes()); mdhd.extend(0u16.to_be_bytes());
            let mut hdlr = vec![]; hdlr.extend(be32(0)); hdlr.extend(if o.video { b"vide" } else { b"soun" }); hdlr.extend([0u8; 12]); hdlr.extend(b"Handler\0");
            let mdia = bx(b"mdia", &[fullbox(b"mdhd", 0, 0, &mdhd), fullbox(b"hdlr", 0, 0, &hdlr), minf].concat());
            let mut tkhd = vec![]; tkhd.extend(be32(0)); tkhd.extend(be32(0)); tkhd.extend(be32(ti as u32 + 1)); tkhd.extend(be32(0)); tkhd.extend(be32((dur * 1000 / o.timescale as u64) as u32));
            tkhd.extend([0u8; 8]); tkhd.extend(0u16.to_be_bytes()); tkhd.extend(0u16.to_be_bytes()); tkhd.extend((if o.video { 0u16 } else { 0x0100 }).to_be_bytes()); tkhd.extend(0u16.to_be_bytes());
            for v in [0x10000u32, 0, 0, 0, 0x10000, 0, 0, 0, 0x40000000] { tkhd.extend(be32(v)); }
            tkhd.extend((o.width << 16).to_be_bytes()); tkhd.extend((o.height << 16).to_be_bytes());
            traks.push(bx(b"trak", &[fullbox(b"tkhd", 0, 3, &tkhd), mdia].concat()));
        }
        let mut mvhd = vec![]; mvhd.extend(be32(0)); mvhd.extend(be32(0)); mvhd.extend(be32(1000)); mvhd.extend(be32(movie_dur as u32));
        mvhd.extend(0x00010000u32.to_be_bytes()); mvhd.extend(0x0100u16.to_be_bytes()); mvhd.extend([0u8; 10]);
        for v in [0x10000u32, 0, 0, 0, 0x10000, 0, 0, 0, 0x40000000] { mvhd.extend(be32(v)); }
        mvhd.extend([0u8; 24]); mvhd.extend(be32(outs.len() as u32 + 1));
        bx(b"moov", &[fullbox(b"mvhd", 0, 0, &mvhd), traks.concat()].concat())
    };
    let mut ftyp = vec![]; ftyp.extend(b"isom"); ftyp.extend(be32(512)); ftyp.extend(b"isomiso2mp41");
    let ftyp = bx(b"ftyp", &ftyp);
    let moov_len = build(&vec![0; outs.len()]).len();
    let total: u64 = outs.iter().map(|o| o.samples.iter().map(|s| s.1 as u64).sum::<u64>()).sum();
    let mut cur = (ftyp.len() + moov_len + 8) as u64;
    if cur + total > u32::MAX as u64 { return Err("the trimmed clip is too large for this writer".into()); }
    let mut offs = vec![];
    for o in &outs { offs.push(cur); cur += o.samples.iter().map(|s| s.1 as u64).sum::<u64>(); }
    let moov = build(&offs);
    let tmp = dst.with_extension("mp4.part");
    let mut input = std::fs::File::open(src).map_err(|e| e.to_string())?;
    let mut w = std::io::BufWriter::new(std::fs::File::create(&tmp).map_err(|e| e.to_string())?);
    w.write_all(&ftyp).and_then(|_| w.write_all(&moov)).and_then(|_| w.write_all(&be32((total + 8) as u32))).and_then(|_| w.write_all(b"mdat")).map_err(|e| e.to_string())?;
    let mut buf = vec![];
    for o in &outs {
        for &(off, sz) in &o.samples {
            buf.resize(sz as usize, 0);
            input.seek(SeekFrom::Start(off)).and_then(|_| input.read_exact(&mut buf)).map_err(|e| e.to_string())?;
            w.write_all(&buf).map_err(|e| e.to_string())?;
        }
    }
    w.flush().map_err(|e| e.to_string())?;
    drop(w);
    std::fs::rename(&tmp, dst).map_err(|e| e.to_string())?;
    Ok((real_start, real_end))
}

/// `evilduckclip --mp4 info FILE` / `--mp4 trim IN OUT START END` (developer tool)
pub fn dev_main(a: &[String]) -> i32 {
    match a.first().map(|s| s.as_str()) {
        Some("info") => match open(std::path::Path::new(&a[1])) { Ok(m) => { println!("{:.3} s, {} tracks, video {}x{}", m.secs(), m.tracks.len(), m.video().map(|v| v.width).unwrap_or(0), m.video().map(|v| v.height).unwrap_or(0)); 0 } Err(e) => { eprintln!("{e}"); 1 } },
        Some("trim") => match trim(std::path::Path::new(&a[1]), std::path::Path::new(&a[2]), a[3].parse().unwrap_or(0.0), a[4].parse().unwrap_or(1.0)) { Ok(r) => { println!("{:.3} {:.3}", r.0, r.1); 0 } Err(e) => { eprintln!("{e}"); 1 } },
        _ => 2,
    }
}

/// The AAC frames of `track` that fall into [start, end) seconds, ready for `mp4::write_av` (times re-based to 0).
pub fn aac_slice(src: &std::path::Path, t: &Track, start: f64, end: f64) -> Result<super::mp4::AudioTrack, String> {
    let e = &t.entry;
    if e.len() < 36 || &e[4..8] != b"mp4a" { return Err("not AAC".into()); }
    let channels = u16::from_be_bytes([e[24], e[25]]);
    let rate = u32::from_be_bytes([e[32], e[33], e[34], e[35]]) >> 16;
    // AudioSpecificConfig: the DecoderSpecificInfo (tag 0x05) inside esds
    let mut asc = vec![];
    if let Some(i) = e.windows(2).position(|w| w[0] == 0x05 && w[1] < 0x40) {
        let n = e[i + 1] as usize;
        if i + 2 + n <= e.len() { asc = e[i + 2..i + 2 + n].to_vec(); }
    }
    if asc.is_empty() { return Err("no AAC configuration".into()); }
    let ts = t.timescale as f64;
    let mut f = std::fs::File::open(src).map_err(|x| x.to_string())?;
    let mut frames = vec![];
    for i in 0..t.dts.len() {
        let at = t.dts[i] as f64 / ts;
        if at < start { continue; }
        if at >= end { break; }
        let mut b = vec![0u8; t.size[i] as usize];
        f.seek(SeekFrom::Start(t.off[i])).and_then(|_| f.read_exact(&mut b)).map_err(|x| x.to_string())?;
        frames.push((((at - start) * 1e6) as i64, b));
    }
    Ok(super::mp4::AudioTrack { rate, channels, asc, frames })
}
