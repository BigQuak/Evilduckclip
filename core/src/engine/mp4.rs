//! Minimal MP4 writer for H.264 / HEVC video (no B-frames). Output is "faststart" (moov before mdat) and plays everywhere.
use super::{Codec, Packet};
use std::io::Write;

fn be32(v: u32) -> [u8; 4] { v.to_be_bytes() }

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

/// Splits Annex B data into NAL units (without start codes).
pub fn nals(d: &[u8]) -> Vec<&[u8]> {
    let mut starts = vec![];
    let mut i = 0;
    while i + 3 <= d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = vec![];
    for (n, &(_, s)) in starts.iter().enumerate() {
        let mut e = if n + 1 < starts.len() { starts[n + 1].0 } else { d.len() };
        while e > s && d[e - 1] == 0 && (n + 1 < starts.len() || false) {
            e -= 1;
        }
        // trailing_zero_8bits before the next start code
        out.push(&d[s..e]);
    }
    out
}

fn nal_type(c: Codec, n: &[u8]) -> u8 {
    match c {
        Codec::H264 => n[0] & 0x1f,
        Codec::Hevc => (n[0] >> 1) & 0x3f,
    }
}

struct Params { vps: Vec<u8>, sps: Vec<u8>, pps: Vec<u8> }

fn find_params(c: Codec, pk: &[Packet]) -> Option<Params> {
    let mut p = Params { vps: vec![], sps: vec![], pps: vec![] };
    for k in pk.iter().filter(|p| p.key) {
        for n in nals(&k.data) {
            if n.is_empty() { continue; }
            match (c, nal_type(c, n)) {
                (Codec::H264, 7) | (Codec::Hevc, 33) if p.sps.is_empty() => p.sps = n.to_vec(),
                (Codec::H264, 8) | (Codec::Hevc, 34) if p.pps.is_empty() => p.pps = n.to_vec(),
                (Codec::Hevc, 32) if p.vps.is_empty() => p.vps = n.to_vec(),
                _ => {}
            }
        }
        if !p.sps.is_empty() && !p.pps.is_empty() && (c == Codec::H264 || !p.vps.is_empty()) {
            return Some(p);
        }
    }
    None
}

fn avcc(p: &Params) -> Vec<u8> {
    let mut b = vec![1, p.sps[1], p.sps[2], p.sps[3], 0xff, 0xe1];
    b.extend((p.sps.len() as u16).to_be_bytes());
    b.extend(&p.sps);
    b.push(1);
    b.extend((p.pps.len() as u16).to_be_bytes());
    b.extend(&p.pps);
    bx(b"avcC", &b)
}

fn hvcc(p: &Params) -> Vec<u8> {
    // profile_tier_level starts at SPS byte 3 (after the 2-byte NAL header and sps_vps_id/max_sub_layers byte)
    let s = &p.sps;
    let ptl = if s.len() >= 15 { &s[3..15] } else { &[0u8; 12][..] };
    let mut b = vec![1];
    b.extend(&ptl[0..1]); // profile space/tier/idc
    b.extend(&ptl[1..5]); // compat flags
    b.extend(&ptl[5..11]); // constraint flags
    b.push(ptl[11]); // level
    b.extend([0xf0, 0x00]); // min spatial segmentation
    b.push(0xfc); // parallelism type
    b.push(0xfd); // chroma 4:2:0
    b.push(0xf8); // luma bit depth 8
    b.push(0xf8); // chroma bit depth 8
    b.extend([0, 0]); // avg frame rate
    b.push(0x0f); // length size 4, no temporal nesting info
    b.push(3);
    for (t, n) in [(32u8, &p.vps), (33, &p.sps), (34, &p.pps)] {
        b.push(0x80 | t);
        b.extend(1u16.to_be_bytes());
        b.extend((n.len() as u16).to_be_bytes());
        b.extend(n.iter());
    }
    bx(b"hvcC", &b)
}

/// Writes the packets (must start with a keyframe) as an MP4 file.
pub fn write(path: &std::path::Path, codec: Codec, w: u32, h: u32, pk: &[Packet]) -> Result<(), String> {
    if pk.is_empty() || !pk[0].key {
        return Err("nothing to save (no keyframe yet)".into());
    }
    let params = find_params(codec, pk).ok_or("the encoder did not provide stream headers")?;
    // samples
    let mut samples: Vec<Vec<u8>> = Vec::with_capacity(pk.len());
    for p in pk {
        let mut s = Vec::with_capacity(p.data.len() + 8);
        for n in nals(&p.data) {
            if n.is_empty() { continue; }
            let t = nal_type(codec, n);
            // access unit delimiters carry no picture data; parameter sets live in the sample entry
            if (codec == Codec::H264 && t == 9) || (codec == Codec::Hevc && t == 35) { continue; }
            s.extend(be32(n.len() as u32));
            s.extend(n);
        }
        samples.push(s);
    }
    let t0 = pk[0].pts_us;
    // jittery capture times make players and ffmpeg disagree about the frame rate, so snap every frame to a regular grid
    // of a whole number of frames per second (the typical spacing) and never let two frames share a slot
    let raw: Vec<i64> = pk.iter().map(|p| p.pts_us - t0).collect();
    let mut gaps: Vec<i64> = raw.windows(2).map(|w| w[1] - w[0]).filter(|&g| g > 0).collect();
    gaps.sort_unstable();
    let med = gaps.get(gaps.len() / 2).copied().unwrap_or(33_333).max(1) as f64;
    let fps_i = (1e6 / med).round().clamp(5.0, 240.0) as i64;
    let ts: u32 = (fps_i * 1000) as u32; // one frame slot = 1000 ticks
    let mut slots: Vec<u64> = Vec::with_capacity(raw.len());
    for (i, &t) in raw.iter().enumerate() {
        let mut k = ((t as f64 * fps_i as f64 / 1e6).round()).max(0.0) as u64;
        if i > 0 && k <= slots[i - 1] { k = slots[i - 1] + 1; }
        slots.push(k);
    }
    let pts90 = |i: usize| slots[i] * 1000;
    let mut deltas = Vec::with_capacity(pk.len());
    for i in 0..pk.len() {
        let d = if i + 1 < pk.len() { pts90(i + 1) - pts90(i) } else { 1000 };
        deltas.push(d.max(1) as u32);
    }
    let dur: u64 = deltas.iter().map(|&d| d as u64).sum();

    // stts (run-length)
    let mut stts = vec![];
    let mut runs: Vec<(u32, u32)> = vec![];
    for &d in &deltas {
        match runs.last_mut() { Some(r) if r.1 == d => r.0 += 1, _ => runs.push((1, d)) }
    }
    stts.extend(be32(runs.len() as u32));
    for (c, d) in &runs { stts.extend(be32(*c)); stts.extend(be32(*d)); }
    let mut stss = vec![];
    let keys: Vec<u32> = pk.iter().enumerate().filter(|(_, p)| p.key).map(|(i, _)| i as u32 + 1).collect();
    stss.extend(be32(keys.len() as u32));
    for k in &keys { stss.extend(be32(*k)); }
    let mut stsz = vec![];
    stsz.extend(be32(0));
    stsz.extend(be32(samples.len() as u32));
    for s in &samples { stsz.extend(be32(s.len() as u32)); }
    let mut stsc = vec![];
    stsc.extend(be32(1));
    stsc.extend(be32(1)); stsc.extend(be32(samples.len() as u32)); stsc.extend(be32(1)); // one chunk holds everything

    let build_moov = |chunk_off: u64| -> Vec<u8> {
        let mut entry = vec![0u8; 6];
        entry.extend(1u16.to_be_bytes()); // data ref index
        entry.extend([0u8; 16]);
        entry.extend((w as u16).to_be_bytes());
        entry.extend((h as u16).to_be_bytes());
        entry.extend(0x00480000u32.to_be_bytes()); entry.extend(0x00480000u32.to_be_bytes());
        entry.extend(be32(0));
        entry.extend(1u16.to_be_bytes()); // frame count
        entry.extend([0u8; 32]); // compressor name
        entry.extend(0x0018u16.to_be_bytes());
        entry.extend(0xffffu16.to_be_bytes());
        entry.extend(match codec { Codec::H264 => avcc(&params), Codec::Hevc => hvcc(&params) });
        let stsd = fullbox(b"stsd", 0, 0, &[&be32(1)[..], &bx(match codec { Codec::H264 => b"avc1", Codec::Hevc => b"hvc1" }, &entry)].concat());
        let stco = fullbox(b"stco", 0, 0, &[&be32(1)[..], &be32(chunk_off as u32)[..]].concat());
        let stbl = bx(b"stbl", &[stsd, fullbox(b"stts", 0, 0, &stts), fullbox(b"stss", 0, 0, &stss), fullbox(b"stsc", 0, 0, &stsc), fullbox(b"stsz", 0, 0, &stsz), stco].concat());
        let dinf = bx(b"dinf", &fullbox(b"dref", 0, 0, &[&be32(1)[..], &fullbox(b"url ", 0, 1, &[])[..]].concat()));
        let vmhd = fullbox(b"vmhd", 0, 1, &[0u8; 8]);
        let minf = bx(b"minf", &[vmhd, dinf, stbl].concat());
        let mut mdhd = vec![]; mdhd.extend(be32(0)); mdhd.extend(be32(0)); mdhd.extend(be32(ts)); mdhd.extend(be32(dur as u32)); mdhd.extend(0x55c4u16.to_be_bytes()); mdhd.extend(0u16.to_be_bytes());
        let mut hdlr = vec![]; hdlr.extend(be32(0)); hdlr.extend(b"vide"); hdlr.extend([0u8; 12]); hdlr.extend(b"VideoHandler\0");
        let mdia = bx(b"mdia", &[fullbox(b"mdhd", 0, 0, &mdhd), fullbox(b"hdlr", 0, 0, &hdlr), minf].concat());
        let mut tkhd = vec![]; tkhd.extend(be32(0)); tkhd.extend(be32(0)); tkhd.extend(be32(1)); tkhd.extend(be32(0)); tkhd.extend(be32((dur * 1000 / ts as u64) as u32));
        tkhd.extend([0u8; 8]); tkhd.extend(0u16.to_be_bytes()); tkhd.extend(0u16.to_be_bytes()); tkhd.extend(0u16.to_be_bytes()); tkhd.extend(0u16.to_be_bytes());
        for v in [0x10000u32, 0, 0, 0, 0x10000, 0, 0, 0, 0x40000000] { tkhd.extend(be32(v)); }
        tkhd.extend((w << 16).to_be_bytes()); tkhd.extend((h << 16).to_be_bytes());
        let trak = bx(b"trak", &[fullbox(b"tkhd", 0, 3, &tkhd), mdia].concat());
        let mut mvhd = vec![]; mvhd.extend(be32(0)); mvhd.extend(be32(0)); mvhd.extend(be32(1000)); mvhd.extend(be32((dur * 1000 / ts as u64) as u32));
        mvhd.extend(0x00010000u32.to_be_bytes()); mvhd.extend(0x0100u16.to_be_bytes()); mvhd.extend([0u8; 10]);
        for v in [0x10000u32, 0, 0, 0, 0x10000, 0, 0, 0, 0x40000000] { mvhd.extend(be32(v)); }
        mvhd.extend([0u8; 24]); mvhd.extend(be32(2));
        bx(b"moov", &[fullbox(b"mvhd", 0, 0, &mvhd), trak].concat())
    };
    let mut ftyp = vec![];
    ftyp.extend(b"isom"); ftyp.extend(be32(512)); ftyp.extend(b"isomiso2mp41");
    let ftyp = bx(b"ftyp", &ftyp);
    let moov_len = build_moov(0).len();
    let mdat_data: usize = samples.iter().map(|s| s.len()).sum();
    let off = (ftyp.len() + moov_len + 8) as u64;
    if off + mdat_data as u64 > u32::MAX as u64 { return Err("clip is too large for this writer".into()); }
    let moov = build_moov(off);
    let tmp = path.with_extension("mp4.part");
    let mut f = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    let mut w_ = std::io::BufWriter::new(&mut f);
    w_.write_all(&ftyp).and_then(|_| w_.write_all(&moov)).and_then(|_| w_.write_all(&be32(mdat_data as u32 + 8))).and_then(|_| w_.write_all(b"mdat")).map_err(|e| e.to_string())?;
    for s in &samples { w_.write_all(s).map_err(|e| e.to_string())?; }
    w_.flush().map_err(|e| e.to_string())?;
    drop(w_);
    drop(f);
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// Developer tool: `evilduckclip --mux-annexb IN.h264|hevc OUT.mp4 FPS W H [hevc]` (input needs access unit delimiters).
pub fn dev_main(a: &[String]) -> i32 {
    let codec = if a.get(5).map(|s| s == "hevc").unwrap_or(false) { Codec::Hevc } else { Codec::H264 };
    let Ok(d) = std::fs::read(&a[0]) else { return 2 };
    let fps: f64 = a[2].parse().unwrap_or(30.0);
    let (w, h): (u32, u32) = (a[3].parse().unwrap_or(0), a[4].parse().unwrap_or(0));
    // split into access units at each AUD
    let mut starts = vec![];
    let mut i = 0;
    while i + 4 < d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            let t = match codec { Codec::H264 => d[i + 3] & 0x1f, Codec::Hevc => (d[i + 3] >> 1) & 0x3f };
            if (codec == Codec::H264 && t == 9) || (codec == Codec::Hevc && t == 35) { starts.push(if i > 0 && d[i - 1] == 0 { i - 1 } else { i }); }
            i += 3;
        } else { i += 1; }
    }
    let mut pk = vec![];
    for (n, &s) in starts.iter().enumerate() {
        let e = if n + 1 < starts.len() { starts[n + 1] } else { d.len() };
        let data = d[s..e].to_vec();
        let key = nals(&data).iter().any(|x| !x.is_empty() && match codec { Codec::H264 => nal_type(codec, x) == 5, Codec::Hevc => (16..=21).contains(&nal_type(codec, x)) });
        pk.push(Packet { data, pts_us: (n as f64 * 1e6 / fps) as i64, key });
    }
    let mut ring = super::ring::Ring::new(a.get(6).and_then(|s| s.parse().ok()).unwrap_or(1e9));
    for p in pk { ring.push(p); }
    let snap = ring.snapshot(1e9);
    match write(std::path::Path::new(&a[1]), codec, w, h, &snap) { Ok(()) => 0, Err(e) => { eprintln!("{e}"); 1 } }
}
