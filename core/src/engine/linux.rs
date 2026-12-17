//! The ffmpeg-free engine for Linux: frames come from the PipeWire capture helper (Wayland) or X11 GetImage, are encoded
//! as H.264 by the GPU through VA-API (libva loaded at run time, so nothing is linked), and the packets go into the
//! RAM ring. Experimental: it has not been run against every driver, so every failure is reported in plain words and
//! the app falls back to the ffmpeg path.
use super::{ring::Ring, Codec, Packet};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[path = "va_gen.rs"]
#[allow(warnings)]
mod va;
use va::*;

pub struct Settings {
    pub monitor: usize,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub seconds: f64,
    pub audio: u8,
    pub cursor: bool,
    pub hevc: bool,
    pub region: Option<(i32, i32, i32, i32)>,
    pub record: Option<Arc<Mutex<Option<super::rec::Recorder>>>>,
    pub data_dir: std::path::PathBuf,
    /// no ffmpeg to fall back on: use the CPU encoder when the GPU one is not available
    pub allow_cpu: bool,
    /// microphone to record (None = the default one)
    pub mic: Option<String>,
}

pub struct Engine {
    pub w: u32,
    pub h: u32,
    pub info: Arc<Mutex<String>>,
    pub error: Arc<Mutex<String>>,
    ring: Arc<Mutex<Ring>>,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    audio: Option<Arc<super::audio_lin::AudioRing>>,
    idr: Arc<AtomicBool>,
    codec: Codec,
}

pub fn display_size(_m: usize) -> Option<(u32, u32)> {
    None
}

impl Engine {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
    pub fn stop_and_wait(&self) {
        self.stop();
        for _ in 0..100 {
            if !self.alive.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    /// Makes the next picture a keyframe (used when a long recording attaches to the running capture).
    pub fn force_keyframe(&self) {
        self.idr.store(true, Ordering::SeqCst);
    }
    pub fn running(&self) -> bool {
        self.alive.load(Ordering::SeqCst) && !self.stop.load(Ordering::SeqCst)
    }
    pub fn buffered_secs(&self) -> f64 {
        self.ring.lock().unwrap().span_secs()
    }
    pub fn snapshot(&self, secs: f64) -> Vec<Packet> {
        self.ring.lock().unwrap().snapshot(secs)
    }
    pub fn codec(&self) -> Codec {
        self.codec
    }
    pub fn audio_track(&self) -> Option<super::mp4::AudioTrack> {
        self.audio.as_ref().and_then(|a| a.track())
    }

    pub fn start(s: Settings) -> Result<Engine, String> {
        // fail fast (before any screen-share dialog) when there is no usable GPU/VA-API at all
        let force_cpu = std::env::var_os("EDC_SW_ENCODE").is_some();
        let mut hevc = s.hevc && !force_cpu;
        let mut note = String::new();
        let mut use_cpu = force_cpu;
        if !force_cpu {
            let probe = |hevc: bool| VaEncoder::open(640, 360, s.fps.max(1), s.bitrate_bps.min(4_000_000), hevc).map(drop);
            if hevc {
                if let Err(m) = probe(true) {
                    if !s.allow_cpu { return Err(m); }
                    // no ffmpeg to fall back on: record H.264 instead and say so
                    note = format!("; HEVC is not available here ({}), recording H.264", m);
                    hevc = false;
                }
            }
            if !hevc {
                match probe(false) {
                    Ok(()) => {}
                    Err(m) if s.allow_cpu => { eprintln!("GPU encoder unavailable ({}); using the CPU encoder", m); use_cpu = true; }
                    Err(m) => return Err(m),
                }
            }
        }
        let wayland = crate::plat::is_wayland();
        let mut src: Box<dyn Source> = if wayland { Box::new(WaySource::open(&s)?) } else { Box::new(X11Source::open(&s)?) };
        let (w, h) = src.size();
        let (w, h) = (w & !1, h & !1);
        if w < 64 || h < 64 {
            return Err(format!("the screen is too small to capture ({}x{})", w, h));
        }
        let cap = if wayland { "Wayland (PipeWire)" } else { "X11" };
        let (enc, info) = if use_cpu {
            (Enc::Sw(SwEncoder::open(w, h, s.fps.max(1), s.bitrate_bps)?), format!("CPU H.264 encoder (no VA-API GPU found; slower, lower frame rate), {} capture{}", cap, note))
        } else {
            let e = VaEncoder::open(w, h, s.fps.max(1), s.bitrate_bps, hevc)?;
            let i = format!("VA-API {} ({}) on {}, {}, {} capture{}", if hevc { "HEVC" } else { "H.264" }, e.profile_name, e.device, e.vendor, cap, note);
            (Enc::Va(e), i)
        };
        let info = info;
        let ring = Arc::new(Mutex::new({
            let mut r = if s.record.is_some() { Ring::new(3.0) } else { Ring::on_disk(s.seconds, &s.data_dir.join("replaybuf")) };
            if let Some(rec) = s.record.clone() {
                r.sink = Some(Box::new(move |p| {
                    if let Some(x) = rec.lock().unwrap().as_mut() {
                        x.push_video(p);
                    }
                }));
            }
            r
        }));
        let e = Engine {
            w,
            h,
            info: Arc::new(Mutex::new(info)),
            error: Arc::new(Mutex::new(String::new())),
            ring: ring.clone(),
            stop: Arc::new(AtomicBool::new(false)),
            alive: Arc::new(AtomicBool::new(true)),
            idr: Arc::new(AtomicBool::new(false)),
            audio: if s.audio != 0 { Some(Arc::new(super::audio_lin::AudioRing::new(s.seconds))) } else { None },
            codec: if hevc { Codec::Hevc } else { Codec::H264 },
        };
        let t0 = Instant::now();
        if let Some(a) = &e.audio {
            if let Some(rec) = s.record.clone() {
                let (asc, mut set) = (a.asc(), false);
                *a.sink.lock().unwrap() = Some(Box::new(move |pts, d| {
                    if let Some(x) = rec.lock().unwrap().as_mut() {
                        if !set { x.set_audio(super::audio_lin::RATE, 2, asc.clone()); set = true; }
                        x.push_audio(pts, d);
                    }
                }));
            }
            super::audio_lin::start(a.clone(), e.stop.clone(), t0, e.info.clone(), s.audio, s.mic.clone());
        }
        let (stop, alive, err, idr_flag) = (e.stop.clone(), e.alive.clone(), e.error.clone(), e.idr.clone());
        std::thread::spawn(move || {
            let mut enc = enc;
            let mut last_pts = -1i64;
            let mut buf = vec![0u8; (w * h * 3 / 2) as usize];
            let mut n_frames = 0u64;
            let res: Result<(), String> = (|| {
                while !stop.load(Ordering::SeqCst) {
                    src.next_nv12(w, h, &mut buf, &stop)?;
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let mut pts = t0.elapsed().as_micros() as i64;
                    if pts <= last_pts {
                        pts = last_pts + 1;
                    }
                    last_pts = pts;
                    let (data, key) = enc.encode(&buf, idr_flag.swap(false, Ordering::SeqCst))?;
                    n_frames += 1;
                    ring.lock().unwrap().push(Packet { data, pts_us: pts, key });
                }
                Ok(())
            })();
            if let Err(m) = res {
                *err.lock().unwrap() = m;
            }
            src.close();
            stop.store(true, Ordering::SeqCst);
            drop(enc);
            alive.store(false, Ordering::SeqCst);
        });
        Ok(e)
    }
}

// ---------------------------------------------------------------- frame sources

trait Source: Send {
    fn size(&self) -> (u32, u32);
    /// Blocks until the next frame and writes it as w*h NV12 (cropping to the even size).
    fn next_nv12(&mut self, w: u32, h: u32, out: &mut [u8], stop: &AtomicBool) -> Result<(), String>;
    fn close(&mut self) {}
}

struct WaySource {
    src: crate::way::WaySrc,
    file: std::fs::File,
    raw: Vec<u8>,
    sw: usize,
    sh: usize,
    bpp: usize, // 0 = nv12
    swap: bool,
}

impl WaySource {
    fn open(s: &Settings) -> Result<WaySource, String> {
        let mut src = crate::way::open_wayland(&s.data_dir, s.region.is_some(), s.cursor, s.fps as i64, 0, true)?;
        let (sw, sh) = (src.w as usize, src.h as usize);
        let pix = src.pix.clone();
        let (bpp, swap) = match pix.as_str() {
            "nv12" => (0, false),
            "bgr0" | "bgra" => (4, false),
            "rgb0" | "rgba" => (4, true),
            p => {
                src.kill();
                return Err(format!("the screen share uses an unsupported pixel format ({})", p));
            }
        };
        let fd = src.frames.take().ok_or("no frame pipe")?;
        let file = std::fs::File::from(fd);
        let size = if bpp == 0 { sw * sh * 3 / 2 } else { sw * sh * 4 };
        Ok(WaySource { src, file, raw: vec![0; size], sw, sh, bpp, swap })
    }
}

impl Source for WaySource {
    fn size(&self) -> (u32, u32) {
        (self.sw as u32, self.sh as u32)
    }
    fn next_nv12(&mut self, w: u32, h: u32, out: &mut [u8], _stop: &AtomicBool) -> Result<(), String> {
        use std::io::Read;
        self.file.read_exact(&mut self.raw).map_err(|e| format!("the screen share ended ({})", e))?;
        let (w, h) = (w as usize, h as usize);
        if self.bpp == 0 {
            // crop rows/cols to w x h
            for y in 0..h {
                out[y * w..(y + 1) * w].copy_from_slice(&self.raw[y * self.sw..y * self.sw + w]);
            }
            let uv0 = self.sw * self.sh;
            for y in 0..h / 2 {
                out[w * h + y * w..w * h + (y + 1) * w].copy_from_slice(&self.raw[uv0 + y * self.sw..uv0 + y * self.sw + w]);
            }
        } else {
            bgra_to_nv12(&self.raw, self.sw * 4, w, h, self.swap, out);
        }
        Ok(())
    }
    fn close(&mut self) {
        self.src.kill();
    }
}

struct X11Source {
    conn: x11rb::rust_connection::RustConnection,
    root: u32,
    x: i16,
    y: i16,
    w: u16,
    h: u16,
    next: Instant,
    step: std::time::Duration,
}

impl X11Source {
    fn open(s: &Settings) -> Result<X11Source, String> {
        use x11rb::connection::Connection;
        use x11rb::protocol::randr::ConnectionExt as _;
        let (conn, n) = x11rb::rust_connection::RustConnection::connect(None).map_err(|e| format!("cannot reach the X server: {}", e))?;
        let scr = &conn.setup().roots[n];
        let root = scr.root;
        let (mut x, mut y, mut w, mut h) = (0i16, 0i16, scr.width_in_pixels, scr.height_in_pixels);
        if let Ok(c) = conn.randr_get_monitors(root, true) {
            if let Ok(r) = c.reply() {
                let mut mons: Vec<_> = r.monitors.iter().collect();
                mons.sort_by_key(|m| (m.x, m.y));
                if let Some(m) = mons.get(s.monitor).or(mons.first()) {
                    x = m.x;
                    y = m.y;
                    w = m.width;
                    h = m.height;
                }
            }
        }
        if let Some((rx, ry, rw, rh)) = s.region.filter(|r| r.2 > 0 && r.3 > 0) {
            x = rx as i16;
            y = ry as i16;
            w = rw as u16;
            h = rh as u16;
        }
        Ok(X11Source { conn, root, x, y, w, h, next: Instant::now(), step: std::time::Duration::from_micros(1_000_000 / s.fps.max(1) as u64) })
    }
}

impl Source for X11Source {
    fn size(&self) -> (u32, u32) {
        (self.w as u32, self.h as u32)
    }
    fn next_nv12(&mut self, w: u32, h: u32, out: &mut [u8], stop: &AtomicBool) -> Result<(), String> {
        use x11rb::protocol::xproto::*;
        let now = Instant::now();
        if self.next > now {
            std::thread::sleep(self.next - now);
        }
        self.next = (self.next + self.step).max(Instant::now() - self.step);
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let r = get_image(&self.conn, ImageFormat::Z_PIXMAP, self.root, self.x, self.y, self.w, self.h, !0)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| format!("screen grab failed: {}", e))?;
        let stride = self.w as usize * 4;
        if r.data.len() < stride * h as usize {
            return Err("the X server returned an unexpected pixel format (need 32-bit)".into());
        }
        bgra_to_nv12(&r.data, stride, w as usize, h as usize, false, out);
        Ok(())
    }
}

/// BT.709 limited-range conversion; chroma is the average of each 2x2 block.
fn bgra_to_nv12(src: &[u8], stride: usize, w: usize, h: usize, swap_rb: bool, out: &mut [u8]) {
    let (ro, bo) = if swap_rb { (0, 2) } else { (2, 0) };
    let (yp, uv) = out.split_at_mut(w * h);
    for by in 0..h / 2 {
        for bx in 0..w / 2 {
            let (mut su, mut sv) = (0i32, 0i32);
            for dy in 0..2 {
                for dx in 0..2 {
                    let (x, y) = (bx * 2 + dx, by * 2 + dy);
                    let p = &src[y * stride + x * 4..];
                    let (r, g, b) = (p[ro] as i32, p[1] as i32, p[bo] as i32);
                    yp[y * w + x] = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8;
                    su += -26 * r - 87 * g + 112 * b;
                    sv += 112 * r - 102 * g - 10 * b;
                }
            }
            uv[by * w + bx * 2] = (((su / 4 + 128) >> 8) + 128).clamp(16, 240) as u8;
            uv[by * w + bx * 2 + 1] = (((sv / 4 + 128) >> 8) + 128).clamp(16, 240) as u8;
        }
    }
}

// ---------------------------------------------------------------- bit writer + H.264 headers

struct Bits {
    v: Vec<u8>,
    cur: u32,
    n: u32,
}
impl Bits {
    fn new() -> Bits {
        Bits { v: vec![], cur: 0, n: 0 }
    }
    fn bit(&mut self, b: u32) {
        self.cur = (self.cur << 1) | (b & 1);
        self.n += 1;
        if self.n == 8 {
            self.v.push(self.cur as u8);
            self.cur = 0;
            self.n = 0;
        }
    }
    fn u(&mut self, bits: u32, val: u32) {
        for i in (0..bits).rev() {
            self.bit((val >> i) & 1);
        }
    }
    fn ue(&mut self, val: u32) {
        let x = val as u64 + 1;
        let len = 64 - x.leading_zeros();
        for _ in 0..len - 1 {
            self.bit(0);
        }
        for i in (0..len).rev() {
            self.bit(((x >> i) & 1) as u32);
        }
    }
    fn se(&mut self, val: i32) {
        self.ue(if val > 0 { (val * 2 - 1) as u32 } else { (-val * 2) as u32 });
    }
    fn bit_len(&self) -> u32 {
        self.v.len() as u32 * 8 + self.n
    }
    fn trailing(&mut self) {
        self.bit(1);
        while self.n != 0 {
            self.bit(0);
        }
    }
    /// Pads with zeros to a byte boundary but returns the length in bits before padding.
    fn finish_unaligned(mut self) -> (Vec<u8>, u32) {
        let bits = self.bit_len();
        while self.n != 0 {
            self.bit(0);
        }
        (self.v, bits)
    }
}

fn with_start(nal_hdr: u8, mut b: Vec<u8>) -> Vec<u8> {
    let mut o = vec![0, 0, 0, 1, nal_hdr];
    o.append(&mut b);
    o
}

const LOG2_FRAME_NUM: u32 = 4; // frame_num is 4 bits
const LOG2_POC_LSB: u32 = 8;

fn make_sps(profile_idc: u8, level: u8, wm: u32, hm: u32, crop_r: u32, crop_b: u32) -> (Vec<u8>, u32) {
    let mut b = Bits::new();
    b.u(8, profile_idc as u32);
    b.u(8, if profile_idc == 66 { 0x40 } else { 0 });
    b.u(8, level as u32);
    b.ue(0);
    if profile_idc >= 100 {
        b.ue(1);
        b.ue(0);
        b.ue(0);
        b.bit(0);
        b.bit(0);
    }
    b.ue(LOG2_FRAME_NUM - 4);
    b.ue(0); // poc type
    b.ue(LOG2_POC_LSB - 4);
    b.ue(1); // max ref frames
    b.bit(0);
    b.ue(wm - 1);
    b.ue(hm - 1);
    b.bit(1); // frame_mbs_only
    b.bit(1); // direct_8x8_inference
    if crop_r > 0 || crop_b > 0 {
        b.bit(1);
        b.ue(0);
        b.ue(crop_r);
        b.ue(0);
        b.ue(crop_b);
    } else {
        b.bit(0);
    }
    b.bit(0); // vui
    b.trailing();
    let bits = b.bit_len();
    (with_start(0x67, b.v), bits + 8)
}

fn make_pps() -> (Vec<u8>, u32) {
    let mut b = Bits::new();
    b.ue(0);
    b.ue(0);
    b.bit(0); // CAVLC
    b.bit(0);
    b.ue(0);
    b.ue(0);
    b.ue(0);
    b.bit(0);
    b.u(2, 0);
    b.se(0);
    b.se(0);
    b.se(0);
    b.bit(1); // deblocking_filter_control_present
    b.bit(0);
    b.bit(0);
    b.trailing();
    let bits = b.bit_len();
    (with_start(0x68, b.v), bits + 8)
}

fn make_slice_header(idr: bool, frame_num: u32, idr_id: u32, poc_lsb: u32, qp_delta: i32) -> (Vec<u8>, u32) {
    let mut b = Bits::new();
    b.ue(0); // first_mb
    b.ue(if idr { 2 } else { 0 }); // I or P
    b.ue(0); // pps id
    b.u(LOG2_FRAME_NUM, frame_num);
    if idr {
        b.ue(idr_id);
    }
    b.u(LOG2_POC_LSB, poc_lsb);
    if !idr {
        b.bit(0); // num_ref_idx_active_override
        b.bit(0); // ref_pic_list_modification_flag_l0
    }
    if idr {
        b.bit(0);
        b.bit(0);
    } else {
        b.bit(0); // adaptive_ref_pic_marking_mode
    }
    b.se(qp_delta);
    b.ue(0); // disable_deblocking_filter_idc = 0
    b.se(0);
    b.se(0);
    let (v, bits) = b.finish_unaligned();
    let nal = if idr { 0x65 } else { 0x41 };
    (with_start(nal, v), bits + 8)
}


// ---------------------------------------------------------------- HEVC headers (Main profile, 8-bit 4:2:0, one slice, no B-frames)

const HEVC_LOG2_POC: u32 = 8;
const HEVC_CTB: u32 = 32;

fn hevc_nal(ty: u32, body: Vec<u8>) -> Vec<u8> {
    let mut o = vec![0, 0, 0, 1, (ty << 1) as u8, 1];
    o.extend(body);
    o
}

fn hevc_ptl(b: &mut Bits, level: u8) {
    b.u(2, 0); // profile space
    b.bit(0); // tier
    b.u(5, 1); // Main
    b.u(32, 0x6000_0000); // compatible with Main and Main 10
    b.bit(1); // progressive
    b.bit(0); // interlaced
    b.bit(0); // non-packed
    b.bit(1); // frame only
    b.u(32, 0);
    b.u(12, 0); // 44 reserved bits
    b.u(8, level as u32);
}

fn hevc_vps(level: u8) -> (Vec<u8>, u32) {
    let mut b = Bits::new();
    b.u(4, 0);
    b.bit(1);
    b.bit(1);
    b.u(6, 0);
    b.u(3, 0);
    b.bit(1); // temporal id nesting
    b.u(16, 0xffff);
    hevc_ptl(&mut b, level);
    b.bit(1); // sub_layer_ordering_info_present
    b.ue(1); // max_dec_pic_buffering_minus1
    b.ue(0); // num_reorder
    b.ue(0); // max_latency_increase_plus1
    b.u(6, 0);
    b.ue(0); // num_layer_sets_minus1
    b.bit(0); // timing info
    b.bit(0); // extension
    b.trailing();
    let bits = b.bit_len();
    (hevc_nal(32, b.v), bits + 16)
}

fn hevc_sps(level: u8, aw: u32, ah: u32, crop_r: u32, crop_b: u32) -> (Vec<u8>, u32) {
    let mut b = Bits::new();
    b.u(4, 0);
    b.u(3, 0);
    b.bit(1);
    hevc_ptl(&mut b, level);
    b.ue(0); // sps id
    b.ue(1); // 4:2:0
    b.ue(aw);
    b.ue(ah);
    if crop_r > 0 || crop_b > 0 {
        b.bit(1);
        b.ue(0);
        b.ue(crop_r / 2);
        b.ue(0);
        b.ue(crop_b / 2);
    } else {
        b.bit(0);
    }
    b.ue(0); // luma depth 8
    b.ue(0);
    b.ue(HEVC_LOG2_POC - 4);
    b.bit(1); // sub_layer_ordering_info_present
    b.ue(1);
    b.ue(0);
    b.ue(0);
    b.ue(0); // log2_min_luma_coding_block_size_minus3 (8x8)
    b.ue(2); // diff -> 32x32 CTB
    b.ue(0); // log2_min_transform_block_size_minus2 (4x4)
    b.ue(3); // diff -> 32x32
    b.ue(2); // max_transform_hierarchy_depth_inter
    b.ue(2); // intra
    b.bit(0); // scaling lists
    b.bit(0); // amp
    b.bit(0); // sao
    b.bit(0); // pcm
    b.ue(1); // one short-term reference picture set in the SPS
    b.ue(1); // num_negative_pics
    b.ue(0); // num_positive_pics
    b.ue(0); // delta_poc_s0_minus1: the previous picture
    b.bit(1); // used by current picture
    b.bit(0); // long term
    b.bit(0); // temporal mvp
    b.bit(1); // strong intra smoothing
    b.bit(0); // vui
    b.bit(0); // extension
    b.trailing();
    let bits = b.bit_len();
    (hevc_nal(33, b.v), bits + 16)
}

fn hevc_pps(cu_qp_delta: bool) -> (Vec<u8>, u32) {
    let mut b = Bits::new();
    b.ue(0);
    b.ue(0);
    b.bit(0); // dependent slices
    b.bit(0); // output flag present
    b.u(3, 0);
    b.bit(0); // sign data hiding
    b.bit(0); // cabac_init_present
    b.ue(0);
    b.ue(0);
    b.se(0); // init_qp_minus26
    b.bit(0); // constrained intra
    b.bit(0); // transform skip
    if cu_qp_delta {
        b.bit(1);
        b.ue(0); // diff_cu_qp_delta_depth
    } else {
        b.bit(0);
    }
    b.se(0);
    b.se(0);
    b.bit(0); // slice chroma qp offsets
    b.bit(0); // weighted pred
    b.bit(0); // weighted bipred
    b.bit(0); // transquant bypass
    b.bit(0); // tiles
    b.bit(0); // entropy coding sync
    b.bit(1); // loop filter across slices
    b.bit(0); // deblocking control present
    b.bit(0); // scaling list data
    b.bit(0); // lists modification
    b.ue(0); // log2_parallel_merge_level_minus2
    b.bit(0); // slice header extension
    b.bit(0); // extension
    b.trailing();
    let bits = b.bit_len();
    (hevc_nal(34, b.v), bits + 16)
}

/// Slice segment header ending with byte_alignment(); the bit count includes the NAL header.
fn hevc_slice_header(idr: bool, poc_lsb: u32, qp_delta: i32) -> (Vec<u8>, u32) {
    let mut b = Bits::new();
    b.bit(1); // first_slice_segment_in_pic
    if idr { b.bit(0); } // no_output_of_prior_pics
    b.ue(0); // pps id
    b.ue(if idr { 2 } else { 1 });
    if !idr {
        b.u(HEVC_LOG2_POC, poc_lsb);
        b.bit(1); // short_term_ref_pic_set_sps_flag (index takes 0 bits)
    }
    if !idr {
        b.bit(0); // num_ref_idx_active_override
        b.ue(0); // five_minus_max_num_merge_cand
    }
    b.se(qp_delta);
    b.bit(1); // slice_loop_filter_across_slices_enabled
    b.bit(1); // byte_alignment
    while b.n != 0 { b.bit(0); }
    let bits = b.bit_len();
    (hevc_nal(if idr { 19 } else { 1 }, b.v), bits + 16)
}

// ---------------------------------------------------------------- self-test

/// A synthetic picture: smooth gradient plus a moving box, so a lossy encode still compares well.
fn test_frame(w: usize, h: usize, f: usize) -> Vec<u8> {
    let mut v = vec![128u8; w * h * 3 / 2];
    for y in 0..h {
        for x in 0..w {
            let mut p = 40 + (x * 150 / w) + (y * 40 / h);
            let (bx, by) = (20 + f * 24, h / 3);
            if x >= bx && x < bx + w / 6 && y >= by && y < by + h / 4 { p = 220; }
            v[y * w + x] = p.min(235) as u8;
        }
    }
    for y in 0..h / 2 {
        for x in 0..w / 2 {
            v[w * h + y * w + x * 2] = (96 + x * 64 / w.max(1) * 2) as u8;
            v[w * h + y * w + x * 2 + 1] = (160 - y * 64 / h.max(1) * 2) as u8;
        }
    }
    v
}

pub(crate) fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let mse = a.iter().zip(b).map(|(x, y)| { let d = *x as f64 - *y as f64; d * d }).sum::<f64>() / a.len().max(1) as f64;
    if mse < 1e-9 { 99.0 } else { 10.0 * (255.0f64 * 255.0 / mse).log10() }
}

/// Encodes a short test clip (one keyframe, two predicted frames), decodes it with an independent pure-Rust decoder and
/// compares it with the input. A driver that returns garbage is rejected here instead of producing unplayable clips.
fn verify_encoder(w: u32, h: u32, hevc: bool, mut enc: impl FnMut(&[u8], bool) -> Result<(Vec<u8>, bool), String>) -> Result<f64, String> {
    let (wu, hu) = (w as usize, h as usize);
    let mut stream = vec![];
    let mut sizes = vec![];
    let mut last_src = vec![];
    for f in 0..3 {
        let src = test_frame(wu, hu, f);
        let (data, key) = enc(&src, f == 0)?;
        if f == 0 && !key { return Err("the first picture is not a keyframe".into()); }
        sizes.push(data.len());
        stream.extend(data);
        last_src = src;
    }
    // (width, height, luma rows) of the last decoded picture and how many came out
    let (n, dw, dh, y): (usize, usize, usize, Vec<u8>) = if hevc {
        let mut d = rust_h265::Decoder::new().with_display_order();
        let mut frames: Vec<rust_h265::Frame> = vec![];
        for nal in rust_h265::parse_annex_b(&stream) {
            match d.decode_nal(&nal) { Ok(Some(f)) => frames.push(f), Ok(None) => {}, Err(e) => return Err(format!("the encoder's stream is invalid ({:?})", e)) }
            while let Some(f) = d.next_output() { frames.push(f); }
        }
        if let Some(f) = d.flush() { frames.push(f); }
        while let Some(f) = d.next_output() { frames.push(f); }
        // decode_nal may also hand a picture back directly: keep one copy of each picture order count
        frames.sort_by_key(|f| f.pic_order_cnt);
        frames.dedup_by_key(|f| f.pic_order_cnt);
        let f = frames.last().ok_or("nothing could be decoded from the encoder's stream")?;
        (frames.len(), f.width as usize, f.height as usize, f.y.as_u8().ok_or("not 8-bit")?.to_vec())
    } else {
        let mut dec = h264r::Decoder::new();
        dec.send(&stream).map_err(|e| format!("the encoder's stream is invalid ({})", e))?;
        dec.flush();
        let mut last = None;
        let mut n = 0;
        while let Some(fr) = dec.receive() { last = Some(fr); n += 1; }
        let fr = last.ok_or("nothing could be decoded from the encoder's stream")?;
        let mut y = Vec::with_capacity(wu * hu);
        for r in 0..hu.min(fr.height as usize) { y.extend_from_slice(&fr.y[r * fr.coded_width..r * fr.coded_width + wu.min(fr.width as usize)]); }
        (n, fr.width as usize, fr.height as usize, y)
    };
    if n != 3 { return Err(format!("expected 3 pictures, decoded {}", n)); }
    if dw != wu || dh != hu { return Err(format!("the stream is {}x{} instead of {}x{}", dw, dh, w, h)); }
    let p = psnr(&y, &last_src[..wu * hu]);
    if p < 24.0 { return Err(format!("the decoded picture does not match (PSNR {:.1} dB)", p)); }
    Ok(p)
}

// ---------------------------------------------------------------- encoders

enum Enc {
    Va(VaEncoder),
    Sw(SwEncoder),
}
impl Enc {
    fn encode(&mut self, nv12: &[u8], force_idr: bool) -> Result<(Vec<u8>, bool), String> {
        match self {
            Enc::Va(v) => v.encode(nv12, force_idr),
            Enc::Sw(v) => v.encode(nv12, force_idr),
        }
    }
}

/// Last-resort encoder (pure Rust, on the CPU) for machines without a VA-API GPU and without ffmpeg.
struct SwEncoder {
    enc: h264r::Encoder,
    w: usize,
    h: usize,
    n: i64,
    u: Vec<u8>,
    v: Vec<u8>,
}
impl SwEncoder {
    fn open(w: u32, h: u32, fps: u32, bps: u32) -> Result<SwEncoder, String> {
        let mut cfg = h264r::Config::new(w, h);
        cfg.fps_num = fps;
        cfg.gop_length = (fps * 2).max(30);
        cfg.rate_control = h264r::RateControl::Abr { bitrate_kbps: (bps / 1000).max(500) };
        cfg.preset = h264r::Preset::FastScreen;
        cfg.threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).min(8);
        let enc = h264r::Encoder::new(cfg).map_err(|e| format!("CPU encoder: {}", e))?;
        Ok(SwEncoder { enc, w: w as usize, h: h as usize, n: 0, u: vec![0; (w * h / 4) as usize], v: vec![0; (w * h / 4) as usize] })
    }
    fn encode(&mut self, nv12: &[u8], force_idr: bool) -> Result<(Vec<u8>, bool), String> {
        let (w, h) = (self.w, self.h);
        for (i, c) in nv12[w * h..].chunks_exact(2).enumerate() {
            self.u[i] = c[0];
            self.v[i] = c[1];
        }
        if force_idr { self.enc.request_keyframe(); }
        let view = h264r::FrameView::I420 { width: w as u32, height: h as u32, y: &nv12[..w * h], y_stride: w, u: &self.u, u_stride: w / 2, v: &self.v, v_stride: w / 2 };
        self.enc.send(view, self.n).map_err(|e| format!("CPU encoder: {}", e))?;
        self.n += 1;
        let p = self.enc.receive().ok_or("the CPU encoder produced no data")?;
        Ok((p.data.to_vec(), p.is_keyframe))
    }
}

// ---------------------------------------------------------------- VA-API encoder

macro_rules! vacall {
    ($self:expr, $f:ident($($a:expr),*)) => {{
        let f = $self.lib.$f.as_ref().map_err(|e| format!("libva: {}", e))?;
        unsafe { f($($a),*) }
    }};
}

struct VaEncoder {
    lib: VaLib,
    _drm: libloading::Library,
    dpy: VADisplay,
    cfg: u32,
    ctx: u32,
    surfaces: Vec<u32>, // [0] = input, [1], [2] = reconstructed
    coded: u32,
    w: u32,
    h: u32,
    aw: u32,
    ah: u32,
    wm: u32,
    hm: u32,
    fps: u32,
    bps: u32,
    idr_period: u32,
    n: u32, // frames since the last IDR
    idr_id: u32,
    rc: u32,
    qp: i32,
    profile_idc: u8,
    level: u8,
    crop_r: u32,
    crop_b: u32,
    drv_fd: std::fs::File,
    use_put: bool,
    pub profile_name: &'static str,
    pub device: String,
    pub vendor: String,
    sent_misc: bool,
    hevc: bool,
}

impl Drop for VaEncoder {
    fn drop(&mut self) {
        unsafe {
            if let Ok(f) = self.lib.vaDestroyBuffer.as_ref() { f(self.dpy, self.coded); }
            if let Ok(f) = self.lib.vaDestroyContext.as_ref() { f(self.dpy, self.ctx); }
            if let Ok(f) = self.lib.vaDestroySurfaces.as_ref() { f(self.dpy, self.surfaces.as_mut_ptr(), self.surfaces.len() as i32); }
            if let Ok(f) = self.lib.vaDestroyConfig.as_ref() { f(self.dpy, self.cfg); }
            if let Ok(f) = self.lib.vaTerminate.as_ref() { f(self.dpy); }
        }
    }
}

fn ck(lib: &VaLib, st: i32, what: &str) -> Result<(), String> {
    if st == 0 {
        return Ok(());
    }
    let m = lib.vaErrorStr.as_ref().ok().map(|f| unsafe { std::ffi::CStr::from_ptr(f(st)).to_string_lossy().to_string() }).unwrap_or_default();
    Err(format!("{} failed ({})", what, m))
}

unsafe impl Send for VaEncoder {}

impl VaEncoder {
    fn open(w: u32, h: u32, fps: u32, bitrate: u32, hevc: bool) -> Result<VaEncoder, String> {
        let mut nodes: Vec<String> = std::fs::read_dir("/dev/dri").map_err(|_| "no GPU device (/dev/dri) is available".to_string())?
            .filter_map(|e| e.ok()).map(|e| e.path().to_string_lossy().to_string()).filter(|p| p.contains("renderD")).collect();
        nodes.sort();
        if nodes.is_empty() {
            return Err("no GPU render device (/dev/dri/renderD*) found".into());
        }
        let mut errs = vec![];
        for node in nodes {
            let lib = unsafe { VaLib::new("libva.so.2") }.map_err(|_| "VA-API is not installed (libva.so.2 not found)".to_string())?;
            let drm = unsafe { libloading::Library::new("libva-drm.so.2") }.map_err(|_| "VA-API is not installed (libva-drm.so.2 not found)".to_string())?;
            let f = match std::fs::OpenOptions::new().read(true).write(true).open(&node) {
                Ok(f) => f,
                Err(e) => { errs.push(format!("{}: {}", node, e)); continue; }
            };
            let dpy = {
                let get_dpy: libloading::Symbol<unsafe extern "C" fn(i32) -> VADisplay> = unsafe { drm.get(b"vaGetDisplayDRM\0") }.map_err(|e| e.to_string())?;
                unsafe { get_dpy(f.as_raw_fd()) }
            };
            if dpy.is_null() {
                errs.push(format!("{}: no display", node));
                continue;
            }
            match Self::try_node(lib, drm, dpy, f, &node, w, h, fps, bitrate, hevc) {
                Ok(e) => return Ok(e),
                Err(m) => errs.push(format!("{}: {}", node, m)),
            }
        }
        Err(errs.join("; "))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_node(lib: VaLib, drm: libloading::Library, dpy: VADisplay, f: std::fs::File, node: &str, w: u32, h: u32, fps: u32, bitrate: u32, hevc: bool) -> Result<VaEncoder, String> {
        let (mut major, mut minor) = (0i32, 0i32);
        let st = unsafe { (lib.vaInitialize.as_ref().map_err(|e| e.to_string())?)(dpy, &mut major, &mut minor) };
        ck(&lib, st, "vaInitialize")?;
        let vendor = lib.vaQueryVendorString.as_ref().ok().map(|f| unsafe { std::ffi::CStr::from_ptr(f(dpy)).to_string_lossy().to_string() }).unwrap_or_default();
        let term = |lib: &VaLib| unsafe { if let Ok(f) = lib.vaTerminate.as_ref() { f(dpy); } };
        // pick profile + entrypoint
        let mut chosen = None;
        let profiles: Vec<(i32, u8, &'static str)> = if hevc {
            vec![(VAProfile_VAProfileHEVCMain, 1u8, "Main")]
        } else {
            vec![(VAProfile_VAProfileH264High, 100u8, "High"), (VAProfile_VAProfileH264Main, 77, "Main"), (VAProfile_VAProfileH264ConstrainedBaseline, 66, "Constrained Baseline")]
        };
        for (prof, idc, name) in profiles {
            for ep in [VAEntrypoint_VAEntrypointEncSliceLP, VAEntrypoint_VAEntrypointEncSlice] {
                let mut at = [VAConfigAttrib { type_: VAConfigAttribType_VAConfigAttribRateControl, value: 0 }, VAConfigAttrib { type_: VAConfigAttribType_VAConfigAttribEncPackedHeaders, value: 0 }, VAConfigAttrib { type_: VAConfigAttribType_VAConfigAttribRTFormat, value: 0 }];
                let st = unsafe { (lib.vaGetConfigAttributes.as_ref().map_err(|e| e.to_string())?)(dpy, prof, ep, at.as_mut_ptr(), 3) };
                if st != 0 { continue; }
                let (rcm, ph, rt) = (at[0].value, at[1].value, at[2].value);
                if rcm == 0x8000_0000 || rt & VA_RT_FORMAT_YUV420 == 0 { continue; }
                let need = VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE | VA_ENC_PACKED_HEADER_SLICE;
                if ph == 0x8000_0000 || ph & need != need { continue; }
                let rc = if rcm & VA_RC_CBR != 0 { VA_RC_CBR } else if rcm & VA_RC_VBR != 0 { VA_RC_VBR } else if rcm & VA_RC_CQP != 0 { VA_RC_CQP } else { continue };
                chosen = Some((prof, ep, idc, name, rc, need));
                break;
            }
            if chosen.is_some() { break; }
        }
        let Some((prof, ep, idc, name, rc, need)) = chosen else {
            term(&lib);
            return Err(format!("{} has no {} encoder with packed-header support (VA-API {}.{})", if vendor.is_empty() { "the driver" } else { &vendor }, if hevc { "HEVC" } else { "H.264" }, major, minor));
        };
        let mut e = Self::build(lib, drm, dpy, f, node, w, h, fps, bitrate, hevc, prof, ep, idc, name, rc, need, vendor);
        if let Err(m) = &mut e { *m = format!("{} ({})", m, name); }
        e
    }

    #[allow(clippy::too_many_arguments)]
    fn build(lib: VaLib, drm: libloading::Library, dpy: VADisplay, f: std::fs::File, node: &str, w: u32, h: u32, fps: u32, bitrate: u32, hevc: bool, prof: i32, ep: u32, idc: u8, name: &'static str, rc: u32, ph: u32, vendor: String) -> Result<VaEncoder, String> {
        let _ = &f;
        let mut at = [
            VAConfigAttrib { type_: VAConfigAttribType_VAConfigAttribRTFormat, value: VA_RT_FORMAT_YUV420 },
            VAConfigAttrib { type_: VAConfigAttribType_VAConfigAttribRateControl, value: rc },
            VAConfigAttrib { type_: VAConfigAttribType_VAConfigAttribEncPackedHeaders, value: ph },
        ];
        let mut cfg = 0u32;
        let st = unsafe { (lib.vaCreateConfig.as_ref().map_err(|e| e.to_string())?)(dpy, prof, ep, at.as_mut_ptr(), 3, &mut cfg) };
        ck(&lib, st, "vaCreateConfig")?;
        let (aw, ah) = ((w + 15) & !15, (h + 15) & !15);
        let mut surfaces = vec![0u32; 3];
        let st = unsafe { (lib.vaCreateSurfaces.as_ref().map_err(|e| e.to_string())?)(dpy, VA_RT_FORMAT_YUV420, aw, ah, surfaces.as_mut_ptr(), 3, std::ptr::null_mut(), 0) };
        ck(&lib, st, "vaCreateSurfaces")?;
        let mut ctx = 0u32;
        let st = unsafe { (lib.vaCreateContext.as_ref().map_err(|e| e.to_string())?)(dpy, cfg, aw as i32, ah as i32, VA_PROGRESSIVE as i32, surfaces.as_mut_ptr(), 3, &mut ctx) };
        ck(&lib, st, "vaCreateContext")?;
        let mut coded = 0u32;
        let st = unsafe { (lib.vaCreateBuffer.as_ref().map_err(|e| e.to_string())?)(dpy, ctx, VABufferType_VAEncCodedBufferType, aw * ah * 400 / 256, 1, std::ptr::null_mut(), &mut coded) };
        ck(&lib, st, "vaCreateBuffer (output)")?;
        let (wm, hm) = (aw / 16, ah / 16);
        let mbps = wm * hm * fps;
        let level = if hevc {
            let (px, rate) = (aw as u64 * ah as u64, aw as u64 * ah as u64 * fps as u64);
            if px <= 2_228_224 && rate <= 133_693_440 { 123 } else if px <= 8_912_896 && rate <= 534_773_760 { 153 } else { 156 }
        } else if mbps <= 245_760 { 40 } else if mbps <= 522_240 { 42 } else if mbps <= 983_040 { 51 } else { 52 };
        let mut v = VaEncoder {
            lib, _drm: drm, dpy, cfg, ctx, surfaces, coded, w, h, aw, ah, wm, hm, fps, bps: bitrate,
            idr_period: if hevc { (fps * 2).clamp(30, 250) } else { (fps * 2).max(30) }, hevc, n: 0, idr_id: 0, rc, qp: 24, profile_idc: idc, level,
            crop_r: (aw - w) / 2, crop_b: (ah - h) / 2, drv_fd: f, use_put: false, profile_name: name,
            device: node.to_string(), vendor, sent_misc: false,
        };
        // probe once so unsupported drivers fail now (with a clear message), not on the first replay
        let psnr = verify_encoder(w, h, hevc, |f, idr| v.encode(f, idr)).map_err(|m| format!("self-test: {}", m))?;
        eprintln!("GPU encoder self-test passed ({:.1} dB)", psnr);
        v.n = 0;
        Ok(v)
    }

    fn upload(&mut self, nv12: &[u8]) -> Result<(), String> {
        let (w, h, aw, ah) = (self.w as usize, self.h as usize, self.aw as usize, self.ah as usize);
        let surf = self.surfaces[0];
        let mut img: VAImage = unsafe { std::mem::zeroed() };
        let mut created = false;
        if !self.use_put {
            let st = vacall!(self, vaDeriveImage(self.dpy, surf, &mut img));
            if st != 0 { self.use_put = true; }
        }
        if self.use_put {
            let mut fmt: VAImageFormat = unsafe { std::mem::zeroed() };
            fmt.fourcc = VA_FOURCC_NV12;
            fmt.byte_order = VA_LSB_FIRST;
            fmt.bits_per_pixel = 12;
            let st = vacall!(self, vaCreateImage(self.dpy, &mut fmt, aw as i32, ah as i32, &mut img));
            ck(&self.lib, st, "vaCreateImage")?;
            created = true;
        }
        let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
        let st = vacall!(self, vaMapBuffer(self.dpy, img.buf, &mut p));
        if st != 0 {
            vacall!(self, vaDestroyImage(self.dpy, img.image_id));
            return Err(ck(&self.lib, st, "vaMapBuffer (input)").unwrap_err());
        }
        unsafe {
            let base = p as *mut u8;
            let (yo, yp) = (img.offsets[0] as usize, img.pitches[0] as usize);
            for y in 0..ah {
                let sy = y.min(h - 1);
                let d = std::slice::from_raw_parts_mut(base.add(yo + y * yp), aw);
                d[..w].copy_from_slice(&nv12[sy * w..sy * w + w]);
                for x in w..aw { d[x] = d[w - 1]; }
            }
            let (uo, up) = (img.offsets[1] as usize, img.pitches[1] as usize);
            for y in 0..ah / 2 {
                let sy = y.min(h / 2 - 1);
                let d = std::slice::from_raw_parts_mut(base.add(uo + y * up), aw);
                d[..w].copy_from_slice(&nv12[w * h + sy * w..w * h + sy * w + w]);
                for x in (w..aw).step_by(2) { d[x] = d[w - 2]; d[x + 1] = d[w - 1]; }
            }
        }
        vacall!(self, vaUnmapBuffer(self.dpy, img.buf));
        if created {
            let st = vacall!(self, vaPutImage(self.dpy, surf, img.image_id, 0, 0, aw as u32, ah as u32, 0, 0, aw as u32, ah as u32));
            vacall!(self, vaDestroyImage(self.dpy, img.image_id));
            ck(&self.lib, st, "vaPutImage")?;
        } else {
            vacall!(self, vaDestroyImage(self.dpy, img.image_id));
        }
        Ok(())
    }

    fn buf(&self, ty: u32, size: usize, data: *const std::ffi::c_void) -> Result<u32, String> {
        let mut id = 0u32;
        let st = vacall!(self, vaCreateBuffer(self.dpy, self.ctx, ty, size as u32, 1, data as *mut _, &mut id));
        ck(&self.lib, st, "vaCreateBuffer")?;
        Ok(id)
    }

    fn packed(&self, ty: u32, data: &[u8], bits: u32, ids: &mut Vec<u32>) -> Result<(), String> {
        let mut pp: VAEncPackedHeaderParameterBuffer = unsafe { std::mem::zeroed() };
        pp.type_ = ty;
        pp.bit_length = bits;
        pp.has_emulation_bytes = 0;
        ids.push(self.buf(VABufferType_VAEncPackedHeaderParameterBufferType, std::mem::size_of_val(&pp), &pp as *const _ as *const _)?);
        ids.push(self.buf(VABufferType_VAEncPackedHeaderDataBufferType, data.len(), data.as_ptr() as *const _)?);
        Ok(())
    }

    fn misc(&self, ty: u32, payload: &[u8], ids: &mut Vec<u32>) -> Result<(), String> {
        let mut v = (ty).to_ne_bytes().to_vec();
        v.extend_from_slice(payload);
        while v.len() % 4 != 0 { v.push(0); }
        ids.push(self.buf(VABufferType_VAEncMiscParameterBufferType, v.len(), v.as_ptr() as *const _)?);
        Ok(())
    }

    /// Encodes one NV12 frame; returns the Annex B access unit and whether it is a keyframe.
    fn encode(&mut self, nv12: &[u8], force_idr: bool) -> Result<(Vec<u8>, bool), String> {
        self.upload(nv12)?;
        if self.hevc { return self.encode_hevc(force_idr); }
        let idr = force_idr || self.n % self.idr_period == 0;
        if idr { self.n = 0; self.idr_id = (self.idr_id + 1) & 0xffff; }
        let frame_num = self.n % (1 << LOG2_FRAME_NUM);
        let poc = ((self.n * 2) % 256) as i32;
        let cur_rec = self.surfaces[1 + (self.n % 2) as usize];
        let prev_rec = self.surfaces[1 + ((self.n + 1) % 2) as usize];
        let mut ids: Vec<u32> = vec![];
        let res = (|| -> Result<(), String> {
            let pic_h = |id: u32, fl: u32, fnum: u32, poc: i32| -> VAPictureH264 {
                let mut p: VAPictureH264 = unsafe { std::mem::zeroed() };
                p.picture_id = id; p.frame_idx = fnum; p.flags = fl; p.TopFieldOrderCnt = poc; p.BottomFieldOrderCnt = poc;
                p
            };
            let invalid = pic_h(VA_INVALID_SURFACE, VA_PICTURE_H264_INVALID, 0, 0);
            if idr {
                let mut sp: VAEncSequenceParameterBufferH264 = unsafe { std::mem::zeroed() };
                sp.seq_parameter_set_id = 0;
                sp.level_idc = self.level;
                sp.intra_period = self.idr_period;
                sp.intra_idr_period = self.idr_period;
                sp.ip_period = 1;
                sp.bits_per_second = self.bps;
                sp.max_num_ref_frames = 1;
                sp.picture_width_in_mbs = self.wm as u16;
                sp.picture_height_in_mbs = self.hm as u16;
                sp.seq_fields.value = 1 | (1 << 2) | (1 << 5) | ((LOG2_FRAME_NUM - 4) << 6) | (0 << 10) | ((LOG2_POC_LSB - 4) << 12);
                if self.crop_r > 0 || self.crop_b > 0 {
                    sp.frame_cropping_flag = 1;
                    sp.frame_crop_right_offset = self.crop_r;
                    sp.frame_crop_bottom_offset = self.crop_b;
                }
                sp.num_units_in_tick = 1;
                sp.time_scale = self.fps * 2;
                ids.push(self.buf(VABufferType_VAEncSequenceParameterBufferType, std::mem::size_of_val(&sp), &sp as *const _ as *const _)?);
                let (sps, sbits) = make_sps(self.profile_idc, self.level, self.wm, self.hm, self.crop_r, self.crop_b);
                self.packed(1, &sps, sbits * 1, &mut ids)?;
                if !self.sent_misc || true {
                    let mut fr: VAEncMiscParameterFrameRate = unsafe { std::mem::zeroed() };
                    fr.framerate = self.fps | (1 << 16);
                    self.misc(VAEncMiscParameterType_VAEncMiscParameterTypeFrameRate, struct_bytes(&fr), &mut ids)?;
                    if self.rc != VA_RC_CQP {
                        let mut rc: VAEncMiscParameterRateControl = unsafe { std::mem::zeroed() };
                        rc.bits_per_second = self.bps;
                        rc.target_percentage = 100;
                        rc.window_size = 1000;
                        rc.initial_qp = 26;
                        rc.min_qp = 10;
                        self.misc(VAEncMiscParameterType_VAEncMiscParameterTypeRateControl, struct_bytes(&rc), &mut ids)?;
                        let mut hrd: VAEncMiscParameterHRD = unsafe { std::mem::zeroed() };
                        hrd.buffer_size = self.bps;
                        hrd.initial_buffer_fullness = self.bps / 2;
                        self.misc(VAEncMiscParameterType_VAEncMiscParameterTypeHRD, struct_bytes(&hrd), &mut ids)?;
                    }
                    self.sent_misc = true;
                }
            }
            let mut pp: VAEncPictureParameterBufferH264 = unsafe { std::mem::zeroed() };
            pp.CurrPic = pic_h(cur_rec, 0, frame_num, poc);
            for r in pp.ReferenceFrames.iter_mut() { *r = invalid; }
            if !idr {
                pp.ReferenceFrames[0] = pic_h(prev_rec, VA_PICTURE_H264_SHORT_TERM_REFERENCE, (self.n - 1) % (1 << LOG2_FRAME_NUM), ((self.n - 1) * 2 % 256) as i32);
            }
            pp.coded_buf = self.coded;
            pp.pic_parameter_set_id = 0;
            pp.seq_parameter_set_id = 0;
            pp.frame_num = frame_num as u16;
            pp.pic_init_qp = 26;
            pp.pic_fields.value = (idr as u32) | (1 << 1) | (1 << 9);
            ids.push(self.buf(VABufferType_VAEncPictureParameterBufferType, std::mem::size_of_val(&pp), &pp as *const _ as *const _)?);
            if idr {
                let (pps, pbits) = make_pps();
                self.packed(2, &pps, pbits, &mut ids)?;
            }
            let qp_delta = if self.rc == VA_RC_CQP { self.qp - 26 } else { 0 };
            let (sh, shbits) = make_slice_header(idr, frame_num, self.idr_id, poc as u32, qp_delta);
            self.packed(3, &sh, shbits, &mut ids)?;
            let mut sl: VAEncSliceParameterBufferH264 = unsafe { std::mem::zeroed() };
            sl.macroblock_address = 0;
            sl.num_macroblocks = self.wm * self.hm;
            sl.macroblock_info = VA_INVALID_ID;
            sl.slice_type = if idr { 2 } else { 0 };
            sl.idr_pic_id = self.idr_id as u16;
            sl.pic_order_cnt_lsb = poc as u16;
            for r in sl.RefPicList0.iter_mut() { *r = invalid; }
            for r in sl.RefPicList1.iter_mut() { *r = invalid; }
            if !idr {
                sl.RefPicList0[0] = pp.ReferenceFrames[0];
                sl.num_ref_idx_active_override_flag = 0;
            }
            sl.slice_qp_delta = qp_delta as i8;
            ids.push(self.buf(VABufferType_VAEncSliceParameterBufferType, std::mem::size_of_val(&sl), &sl as *const _ as *const _)?);

            let st = vacall!(self, vaBeginPicture(self.dpy, self.ctx, self.surfaces[0]));
            ck(&self.lib, st, "vaBeginPicture")?;
            let st = vacall!(self, vaRenderPicture(self.dpy, self.ctx, ids.as_mut_ptr(), ids.len() as i32));
            ck(&self.lib, st, "vaRenderPicture")?;
            let st = vacall!(self, vaEndPicture(self.dpy, self.ctx));
            ck(&self.lib, st, "vaEndPicture")?;
            let st = vacall!(self, vaSyncSurface(self.dpy, self.surfaces[0]));
            ck(&self.lib, st, "vaSyncSurface")?;
            Ok(())
        })();
        let out = if res.is_ok() { self.read_coded() } else { Err(String::new()) };
        for id in ids {
            unsafe { if let Ok(f) = self.lib.vaDestroyBuffer.as_ref() { f(self.dpy, id); } }
        }
        res?;
        let data = out?;
        self.n += 1;
        Ok((data, idr))
    }


    /// HEVC: same flow as H.264 (one keyframe, then pictures that each refer to the one before).
    fn encode_hevc(&mut self, force_idr: bool) -> Result<(Vec<u8>, bool), String> {
        let idr = force_idr || self.n % self.idr_period == 0;
        if idr { self.n = 0; }
        let poc = self.n as i32;
        let cur_rec = self.surfaces[1 + (self.n % 2) as usize];
        let prev_rec = self.surfaces[1 + ((self.n + 1) % 2) as usize];
        let mut ids: Vec<u32> = vec![];
        let res = (|| -> Result<(), String> {
            let pic = |id: u32, poc: i32, fl: u32| -> VAPictureHEVC {
                let mut p: VAPictureHEVC = unsafe { std::mem::zeroed() };
                p.picture_id = id; p.pic_order_cnt = poc; p.flags = fl;
                p
            };
            let invalid = pic(VA_INVALID_SURFACE, 0, VA_PICTURE_HEVC_INVALID);
            let cu_qp = self.rc != VA_RC_CQP;
            if idr {
                let mut sp: VAEncSequenceParameterBufferHEVC = unsafe { std::mem::zeroed() };
                sp.general_profile_idc = 1;
                sp.general_level_idc = self.level;
                sp.intra_period = self.idr_period;
                sp.intra_idr_period = self.idr_period;
                sp.ip_period = 1;
                sp.bits_per_second = self.bps;
                sp.pic_width_in_luma_samples = self.aw as u16;
                sp.pic_height_in_luma_samples = self.ah as u16;
                unsafe {
                    sp.seq_fields.bits.set_chroma_format_idc(1);
                    sp.seq_fields.bits.set_strong_intra_smoothing_enabled_flag(1);
                    sp.seq_fields.bits.set_low_delay_seq(1);
                }
                sp.log2_min_luma_coding_block_size_minus3 = 0;
                sp.log2_diff_max_min_luma_coding_block_size = 2;
                sp.log2_min_transform_block_size_minus2 = 0;
                sp.log2_diff_max_min_transform_block_size = 3;
                sp.max_transform_hierarchy_depth_inter = 2;
                sp.max_transform_hierarchy_depth_intra = 2;
                sp.vui_parameters_present_flag = 0;
                ids.push(self.buf(VABufferType_VAEncSequenceParameterBufferType, std::mem::size_of_val(&sp), &sp as *const _ as *const _)?);
                let (vps, vb) = hevc_vps(self.level);
                self.packed(1, &vps, vb, &mut ids)?;
                let (sps, sb) = hevc_sps(self.level, self.aw, self.ah, self.crop_r, self.crop_b);
                self.packed(1, &sps, sb, &mut ids)?;
                let mut fr: VAEncMiscParameterFrameRate = unsafe { std::mem::zeroed() };
                fr.framerate = self.fps | (1 << 16);
                self.misc(VAEncMiscParameterType_VAEncMiscParameterTypeFrameRate, struct_bytes(&fr), &mut ids)?;
                if self.rc != VA_RC_CQP {
                    let mut rc: VAEncMiscParameterRateControl = unsafe { std::mem::zeroed() };
                    rc.bits_per_second = self.bps;
                    rc.target_percentage = 100;
                    rc.window_size = 1000;
                    rc.initial_qp = 26;
                    rc.min_qp = 10;
                    self.misc(VAEncMiscParameterType_VAEncMiscParameterTypeRateControl, struct_bytes(&rc), &mut ids)?;
                    let mut hrd: VAEncMiscParameterHRD = unsafe { std::mem::zeroed() };
                    hrd.buffer_size = self.bps;
                    hrd.initial_buffer_fullness = self.bps / 2;
                    self.misc(VAEncMiscParameterType_VAEncMiscParameterTypeHRD, struct_bytes(&hrd), &mut ids)?;
                }
            }
            let mut pp: VAEncPictureParameterBufferHEVC = unsafe { std::mem::zeroed() };
            pp.decoded_curr_pic = pic(cur_rec, poc, 0);
            for r in pp.reference_frames.iter_mut() { *r = invalid; }
            if !idr { pp.reference_frames[0] = pic(prev_rec, poc - 1, VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE); }
            pp.coded_buf = self.coded;
            pp.collocated_ref_pic_index = 0xff;
            pp.pic_init_qp = 26;
            pp.diff_cu_qp_delta_depth = 0;
            pp.log2_parallel_merge_level_minus2 = 0;
            pp.nal_unit_type = if idr { 19 } else { 1 };
            unsafe {
                pp.pic_fields.bits.set_idr_pic_flag(idr as u32);
                pp.pic_fields.bits.set_coding_type(if idr { 1 } else { 2 });
                pp.pic_fields.bits.set_reference_pic_flag(1);
                pp.pic_fields.bits.set_cu_qp_delta_enabled_flag(cu_qp as u32);
                pp.pic_fields.bits.set_pps_loop_filter_across_slices_enabled_flag(1);
            }
            ids.push(self.buf(VABufferType_VAEncPictureParameterBufferType, std::mem::size_of_val(&pp), &pp as *const _ as *const _)?);
            if idr {
                let (pps, pb) = hevc_pps(cu_qp);
                self.packed(2, &pps, pb, &mut ids)?;
            }
            let qp_delta = if self.rc == VA_RC_CQP { self.qp - 26 } else { 0 };
            let (sh, shb) = hevc_slice_header(idr, (poc as u32) % (1 << HEVC_LOG2_POC), qp_delta);
            self.packed(3, &sh, shb, &mut ids)?;
            let mut sl: VAEncSliceParameterBufferHEVC = unsafe { std::mem::zeroed() };
            sl.slice_segment_address = 0;
            sl.num_ctu_in_slice = self.aw.div_ceil(HEVC_CTB) * self.ah.div_ceil(HEVC_CTB);
            sl.slice_type = if idr { 2 } else { 1 };
            for r in sl.ref_pic_list0.iter_mut() { *r = invalid; }
            for r in sl.ref_pic_list1.iter_mut() { *r = invalid; }
            if !idr { sl.ref_pic_list0[0] = pp.reference_frames[0]; }
            sl.max_num_merge_cand = 5;
            sl.slice_qp_delta = qp_delta as i8;
            unsafe {
                sl.slice_fields.bits.set_last_slice_of_pic_flag(1);
                sl.slice_fields.bits.set_slice_loop_filter_across_slices_enabled_flag(1);
            }
            ids.push(self.buf(VABufferType_VAEncSliceParameterBufferType, std::mem::size_of_val(&sl), &sl as *const _ as *const _)?);

            let st = vacall!(self, vaBeginPicture(self.dpy, self.ctx, self.surfaces[0]));
            ck(&self.lib, st, "vaBeginPicture")?;
            let st = vacall!(self, vaRenderPicture(self.dpy, self.ctx, ids.as_mut_ptr(), ids.len() as i32));
            ck(&self.lib, st, "vaRenderPicture")?;
            let st = vacall!(self, vaEndPicture(self.dpy, self.ctx));
            ck(&self.lib, st, "vaEndPicture")?;
            let st = vacall!(self, vaSyncSurface(self.dpy, self.surfaces[0]));
            ck(&self.lib, st, "vaSyncSurface")?;
            Ok(())
        })();
        let out = if res.is_ok() { self.read_coded() } else { Err(String::new()) };
        for id in ids {
            unsafe { if let Ok(f) = self.lib.vaDestroyBuffer.as_ref() { f(self.dpy, id); } }
        }
        res?;
        let data = out?;
        self.n += 1;
        Ok((data, idr))
    }

    fn read_coded(&mut self) -> Result<Vec<u8>, String> {
        let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
        let st = vacall!(self, vaMapBuffer(self.dpy, self.coded, &mut p));
        ck(&self.lib, st, "vaMapBuffer (output)")?;
        let mut out = vec![];
        let mut seg = p as *const VACodedBufferSegment;
        while !seg.is_null() {
            let s = unsafe { &*seg };
            if !s.buf.is_null() && s.size > 0 {
                out.extend_from_slice(unsafe { std::slice::from_raw_parts(s.buf as *const u8, s.size as usize) });
            }
            seg = s.next as *const VACodedBufferSegment;
        }
        vacall!(self, vaUnmapBuffer(self.dpy, self.coded));
        if out.is_empty() {
            return Err("the encoder produced no data".into());
        }
        Ok(out)
    }
}

fn struct_bytes<T>(t: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts(t as *const T as *const u8, std::mem::size_of::<T>()) }
}


#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn self_test_accepts_a_good_encoder_and_rejects_garbage() {
        let (w, h) = (320u32, 180u32);
        let mut sw = SwEncoder::open(w, h, 30, 4_000_000).unwrap();
        let p = verify_encoder(w, h, false, |f, i| sw.encode(f, i)).unwrap();
        assert!(p > 24.0, "{}", p);
        let mut sw2 = SwEncoder::open(w, h, 30, 4_000_000).unwrap();
        let bad = verify_encoder(w, h, false, |f, i| { let (mut d, k) = sw2.encode(f, i)?; let n = d.len(); for b in d[n / 2..].iter_mut() { *b ^= 0x5a; } Ok((d, k)) });
        assert!(bad.is_err(), "garbage passed");
    }
    #[test]
    fn no_gpu_is_a_clean_error() {
        match VaEncoder::open(1920, 1080, 60, 20_000_000, false) { Ok(_) => println!("GPU present"), Err(e) => { println!("{}", e); assert!(!e.is_empty()); } }
    }
    #[test]
    fn hevc_headers_dump() {
        let mut f = vec![];
        f.extend(hevc_vps(123).0);
        f.extend(hevc_sps(123, 1920, 1088, 0, 8).0);
        f.extend(hevc_pps(true).0);
        let mut sl = hevc_slice_header(true, 0, 0).0;
        sl.extend([0x55u8; 64]);
        f.extend(sl);
        let mut sl = hevc_slice_header(false, 1, 0).0;
        sl.extend([0x55u8; 64]);
        f.extend(sl);
        std::fs::write("/tmp/hevc_hdr.h265", f).unwrap();
    }
    #[test]
    fn headers_dump() {
        let (sps, _) = make_sps(100, 42, 120, 68, 0, 4);
        let (pps, _) = make_pps();
        let mut f = sps.clone();
        f.extend(pps);
        std::fs::write("/tmp/hdr.h264", f).unwrap();
        // bgra conversion sanity: white -> Y 235, black -> 16
        let src = vec![255u8; 4 * 4 * 4];
        let mut out = vec![0u8; 4 * 4 * 3 / 2];
        bgra_to_nv12(&src, 16, 4, 4, false, &mut out);
        assert!(out[0] >= 234 && out[0] <= 236, "{}", out[0]);
        assert!((out[16] as i32 - 128).abs() <= 1);
    }
}

/// A lossless PNG of the screen without ffmpeg (X11 GetImage, or one frame from the Wayland screen-share).
pub fn screenshot_png(monitor: usize, cursor: bool, data_dir: &std::path::Path, out: &std::path::Path) -> Result<(), String> {
    let (rgb, w, h) = if crate::plat::is_wayland() {
        let mut src = crate::way::open_wayland(data_dir, false, cursor, 30, 1, false)?;
        let (w, h) = (src.w as usize, src.h as usize);
        let pix = src.pix.clone();
        let swap = match pix.as_str() { "bgr0" | "bgra" => false, "rgb0" | "rgba" => true, p => { src.kill(); return Err(format!("unsupported pixel format {}", p)); } };
        let mut f = std::fs::File::from(src.frames.take().ok_or("no frame pipe")?);
        let mut raw = vec![0u8; w * h * 4];
        std::io::Read::read_exact(&mut f, &mut raw).map_err(|e| format!("the screen share ended before a picture arrived ({})", e))?;
        src.kill();
        (bgra_to_rgb(&raw, w * 4, w, h, swap), w, h)
    } else {
        let st = Settings { monitor, fps: 30, bitrate_bps: 0, seconds: 0.0, audio: 0, cursor, hevc: false, region: None, record: None, data_dir: data_dir.to_path_buf(), allow_cpu: false, mic: None };
        let x = X11Source::open(&st)?;
        use x11rb::protocol::xproto::*;
        let r = get_image(&x.conn, ImageFormat::Z_PIXMAP, x.root, x.x, x.y, x.w, x.h, !0).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
        let (w, h) = (x.w as usize, x.h as usize);
        if r.data.len() < w * h * 4 { return Err("the X server returned an unexpected pixel format (need 32-bit)".into()); }
        (bgra_to_rgb(&r.data, w * 4, w, h, false), w, h)
    };
    let f = std::fs::File::create(out).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w as u32, h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    let mut wr = enc.write_header().map_err(|e| e.to_string())?;
    wr.write_image_data(&rgb).map_err(|e| e.to_string())
}

fn bgra_to_rgb(src: &[u8], stride: usize, w: usize, h: usize, swap_rb: bool) -> Vec<u8> {
    let (ro, bo) = if swap_rb { (0, 2) } else { (2, 0) };
    let mut o = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let p = &src[y * stride + x * 4..];
            o.extend([p[ro], p[1], p[bo]]);
        }
    }
    o
}
