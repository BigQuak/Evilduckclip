//! Long recordings without ffmpeg: encoded packets are appended to the file as they arrive (so memory stays flat for
//! hours) and the index (`moov`) is written at the end. Sound is a second track of raw AAC frames.
use super::mp4::{avcc, bx, esds, find_params, fullbox, grid, hvcc, be32, AudioTrack};
use super::{Codec, Packet};
use std::io::{Seek, SeekFrom, Write};

struct Smp { off: u64, size: u32, pts_us: i64, key: bool }

pub struct Recorder {
    f: std::io::BufWriter<std::fs::File>,
    tmp: std::path::PathBuf,
    codec: Codec,
    w: u32,
    h: u32,
    pos: u64,
    vid: Vec<Smp>,
    aud: Vec<Smp>,
    first_key: Option<Packet>, // kept for the stream headers
    params_src: Vec<Packet>,
    a_cfg: Option<AudioTrack>,
    started: bool,
    mdat_hdr: u64,
    pub error: Option<String>,
}

impl Recorder {
    pub fn create(path: &std::path::Path, codec: Codec, w: u32, h: u32) -> Result<Recorder, String> {
        let tmp = path.with_extension("mp4.part");
        let mut f = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&tmp).map_err(|e| e.to_string())?);
        let mut ftyp = vec![]; ftyp.extend(b"isom"); ftyp.extend(be32(512)); ftyp.extend(b"isomiso2mp41");
        let ftyp = bx(b"ftyp", &ftyp);
        f.write_all(&ftyp).map_err(|e| e.to_string())?;
        // mdat with a 64-bit size, patched when the recording ends
        let mdat_hdr = ftyp.len() as u64;
        f.write_all(&be32(1)).and_then(|_| f.write_all(b"mdat")).and_then(|_| f.write_all(&0u64.to_be_bytes())).map_err(|e| e.to_string())?;
        let pos = mdat_hdr + 16;
        Ok(Recorder { f, tmp, codec, w, h, pos, vid: vec![], aud: vec![], first_key: None, params_src: vec![], a_cfg: None, started: false, mdat_hdr, error: None })
    }

    pub fn set_audio(&mut self, rate: u32, channels: u16, asc: Vec<u8>) {
        self.a_cfg = Some(AudioTrack { rate, channels, asc, frames: vec![] });
    }

    pub fn push_video(&mut self, p: &Packet) {
        if self.error.is_some() { return; }
        if !self.started {
            if !p.key { return; }
            self.started = true;
        }
        if self.params_src.len() < 3 && (self.params_src.is_empty() || p.key) { self.params_src.push(p.clone()); }
        let mut s = Vec::with_capacity(p.data.len() + 8);
        for n in super::mp4::nals(&p.data) {
            if n.is_empty() { continue; }
            let t = if self.codec == Codec::H264 { n[0] & 0x1f } else { (n[0] >> 1) & 0x3f };
            if (self.codec == Codec::H264 && t == 9) || (self.codec == Codec::Hevc && t == 35) { continue; }
            s.extend(be32(n.len() as u32));
            s.extend(n);
        }
        if let Err(e) = self.f.write_all(&s) { self.error = Some(e.to_string()); return; }
        self.vid.push(Smp { off: self.pos, size: s.len() as u32, pts_us: p.pts_us, key: p.key });
        self.pos += s.len() as u64;
    }

    pub fn push_audio(&mut self, pts_us: i64, data: &[u8]) {
        if self.error.is_some() || !self.started || self.a_cfg.is_none() { return; }
        if self.vid.first().map(|v| pts_us < v.pts_us).unwrap_or(true) { return; }
        if let Err(e) = self.f.write_all(data) { self.error = Some(e.to_string()); return; }
        self.aud.push(Smp { off: self.pos, size: data.len() as u32, pts_us, key: true });
        self.pos += data.len() as u64;
    }

    pub fn secs(&self) -> f64 {
        match (self.vid.first(), self.vid.last()) { (Some(a), Some(b)) => (b.pts_us - a.pts_us) as f64 / 1e6, _ => 0.0 }
    }

    /// Writes the index and closes the file. Returns Err when nothing usable was recorded.
    pub fn finish(mut self, path: &std::path::Path) -> Result<(), String> {
        if let Some(e) = self.error.take() { let _ = std::fs::remove_file(&self.tmp); return Err(e); }
        if self.vid.is_empty() { let _ = std::fs::remove_file(&self.tmp); return Err("nothing was recorded".into()); }
        let params = find_params(self.codec, &self.params_src).ok_or("the encoder did not provide stream headers")?;
        let t0 = self.vid[0].pts_us;
        let (ts, slots) = grid(&self.vid.iter().map(|s| s.pts_us - t0).collect::<Vec<_>>());
        let n = self.vid.len();
        let vdur: u64 = slots[n - 1] * 1000 + 1000;
        // video sample tables
        let mut runs: Vec<(u32, u32)> = vec![];
        for i in 0..n {
            let d = if i + 1 < n { ((slots[i + 1] - slots[i]) * 1000) as u32 } else { 1000 };
            match runs.last_mut() { Some(r) if r.1 == d => r.0 += 1, _ => runs.push((1, d)) }
        }
        let mut stts = vec![]; stts.extend(be32(runs.len() as u32)); for (c, d) in &runs { stts.extend(be32(*c)); stts.extend(be32(*d)); }
        let keys: Vec<u32> = self.vid.iter().enumerate().filter(|(_, s)| s.key).map(|(i, _)| i as u32 + 1).collect();
        let mut stss = vec![]; stss.extend(be32(keys.len() as u32)); for k in &keys { stss.extend(be32(*k)); }
        let mut stsz = vec![]; stsz.extend(be32(0)); stsz.extend(be32(n as u32)); for s in &self.vid { stsz.extend(be32(s.size)); }
        let stsc = [&be32(1)[..], &be32(1)[..], &be32(1)[..], &be32(1)[..]].concat(); // one sample per chunk
        let mut co64 = vec![]; co64.extend(be32(n as u32)); for s in &self.vid { co64.extend(s.off.to_be_bytes()); }

        let mut entry = vec![0u8; 6];
        entry.extend(1u16.to_be_bytes()); entry.extend([0u8; 16]);
        entry.extend((self.w as u16).to_be_bytes()); entry.extend((self.h as u16).to_be_bytes());
        entry.extend(0x00480000u32.to_be_bytes()); entry.extend(0x00480000u32.to_be_bytes());
        entry.extend(be32(0)); entry.extend(1u16.to_be_bytes()); entry.extend([0u8; 32]);
        entry.extend(0x0018u16.to_be_bytes()); entry.extend(0xffffu16.to_be_bytes());
        entry.extend(match self.codec { Codec::H264 => avcc(&params), Codec::Hevc => hvcc(&params) });
        let stsd = fullbox(b"stsd", 0, 0, &[&be32(1)[..], &bx(match self.codec { Codec::H264 => b"avc1", Codec::Hevc => b"hvc1" }, &entry)[..]].concat());
        let stbl = bx(b"stbl", &[stsd, fullbox(b"stts", 0, 0, &stts), fullbox(b"stss", 0, 0, &stss), fullbox(b"stsc", 0, 0, &stsc), fullbox(b"stsz", 0, 0, &stsz), fullbox(b"co64", 0, 0, &co64)].concat());
        let dinf = bx(b"dinf", &fullbox(b"dref", 0, 0, &[&be32(1)[..], &fullbox(b"url ", 0, 1, &[])[..]].concat()));
        let minf = bx(b"minf", &[fullbox(b"vmhd", 0, 1, &[0u8; 8]), dinf.clone(), stbl].concat());
        let mut mdhd = vec![]; mdhd.extend(be32(0)); mdhd.extend(be32(0)); mdhd.extend(be32(ts)); mdhd.extend(be32(vdur as u32)); mdhd.extend(0x55c4u16.to_be_bytes()); mdhd.extend(0u16.to_be_bytes());
        let mut hdlr = vec![]; hdlr.extend(be32(0)); hdlr.extend(b"vide"); hdlr.extend([0u8; 12]); hdlr.extend(b"VideoHandler\0");
        let mdia = bx(b"mdia", &[fullbox(b"mdhd", 0, 0, &mdhd), fullbox(b"hdlr", 0, 0, &hdlr), minf].concat());
        let matrix = |t: &mut Vec<u8>| { for v in [0x10000u32, 0, 0, 0, 0x10000, 0, 0, 0, 0x40000000] { t.extend(be32(v)); } };
        let mut tkhd = vec![]; tkhd.extend(be32(0)); tkhd.extend(be32(0)); tkhd.extend(be32(1)); tkhd.extend(be32(0)); tkhd.extend(be32((vdur * 1000 / ts as u64) as u32));
        tkhd.extend([0u8; 8]); tkhd.extend([0u8; 8]); matrix(&mut tkhd); tkhd.extend((self.w << 16).to_be_bytes()); tkhd.extend((self.h << 16).to_be_bytes());
        let mut traks = vec![bx(b"trak", &[fullbox(b"tkhd", 0, 3, &tkhd), mdia].concat())];
        let mut movie_ms = vdur * 1000 / ts as u64;

        if let (Some(cfg), false) = (self.a_cfg.as_ref(), self.aud.is_empty()) {
            let an = self.aud.len() as u32;
            let mut e = vec![0u8; 6]; e.extend(1u16.to_be_bytes()); e.extend([0u8; 8]);
            e.extend(cfg.channels.to_be_bytes()); e.extend(16u16.to_be_bytes()); e.extend([0u8; 4]); e.extend((cfg.rate << 16).to_be_bytes());
            e.extend(esds(cfg, self.aud.iter().map(|s| s.size as usize).max().unwrap_or(0)));
            let stsd = fullbox(b"stsd", 0, 0, &[&be32(1)[..], &bx(b"mp4a", &e)[..]].concat());
            let stts = fullbox(b"stts", 0, 0, &[&be32(1)[..], &be32(an)[..], &be32(1024)[..]].concat());
            let mut sz = vec![]; sz.extend(be32(0)); sz.extend(be32(an)); for s in &self.aud { sz.extend(be32(s.size)); }
            let mut co = vec![]; co.extend(be32(an)); for s in &self.aud { co.extend(s.off.to_be_bytes()); }
            let stbl = bx(b"stbl", &[stsd, stts, fullbox(b"stsc", 0, 0, &stsc), fullbox(b"stsz", 0, 0, &sz), fullbox(b"co64", 0, 0, &co)].concat());
            let minf = bx(b"minf", &[fullbox(b"smhd", 0, 0, &[0u8; 4]), dinf, stbl].concat());
            let adur = an as u64 * 1024;
            let mut mdhd = vec![]; mdhd.extend(be32(0)); mdhd.extend(be32(0)); mdhd.extend(be32(cfg.rate)); mdhd.extend(be32(adur as u32)); mdhd.extend(0x55c4u16.to_be_bytes()); mdhd.extend(0u16.to_be_bytes());
            let mut hdlr = vec![]; hdlr.extend(be32(0)); hdlr.extend(b"soun"); hdlr.extend([0u8; 12]); hdlr.extend(b"SoundHandler\0");
            let mdia = bx(b"mdia", &[fullbox(b"mdhd", 0, 0, &mdhd), fullbox(b"hdlr", 0, 0, &hdlr), minf].concat());
            let mut tkhd = vec![]; tkhd.extend(be32(0)); tkhd.extend(be32(0)); tkhd.extend(be32(2)); tkhd.extend(be32(0)); tkhd.extend(be32((adur * 1000 / cfg.rate as u64) as u32));
            tkhd.extend([0u8; 8]); tkhd.extend(0u16.to_be_bytes()); tkhd.extend(0u16.to_be_bytes()); tkhd.extend(0x0100u16.to_be_bytes()); tkhd.extend(0u16.to_be_bytes()); matrix(&mut tkhd); tkhd.extend(be32(0)); tkhd.extend(be32(0));
            traks.push(bx(b"trak", &[fullbox(b"tkhd", 0, 3, &tkhd), mdia].concat()));
            movie_ms = movie_ms.max(adur * 1000 / cfg.rate as u64);
        }
        let mut mvhd = vec![]; mvhd.extend(be32(0)); mvhd.extend(be32(0)); mvhd.extend(be32(1000)); mvhd.extend(be32(movie_ms as u32));
        mvhd.extend(0x00010000u32.to_be_bytes()); mvhd.extend(0x0100u16.to_be_bytes()); mvhd.extend([0u8; 10]); matrix(&mut mvhd); mvhd.extend([0u8; 24]); mvhd.extend(be32(traks.len() as u32 + 1));
        let moov = bx(b"moov", &[fullbox(b"mvhd", 0, 0, &mvhd), traks.concat()].concat());

        self.f.write_all(&moov).map_err(|e| e.to_string())?;
        self.f.flush().map_err(|e| e.to_string())?;
        let mdat_size = self.pos - self.mdat_hdr;
        let file = self.f.get_mut();
        file.seek(SeekFrom::Start(self.mdat_hdr + 8)).and_then(|_| file.write_all(&mdat_size.to_be_bytes())).map_err(|e| e.to_string())?;
        file.flush().map_err(|e| e.to_string())?;
        drop(self.f);
        std::fs::rename(&self.tmp, path).map_err(|e| e.to_string())
    }
}
