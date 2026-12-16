//! Sound on Linux without ffmpeg: PulseAudio/PipeWire capture (libpulse-simple, loaded at run time) of the desktop sound
//! and/or the microphone, mixed and encoded to AAC-LC by a pure-Rust encoder.
use super::mp4::AudioTrack;
use rust_motion_aacenc::AacEncoder;
use std::collections::VecDeque;
use std::ffi::{c_char, c_void, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const RATE: u32 = 48000;
const CH: usize = 2;

pub struct AudioRing {
    q: Mutex<VecDeque<(i64, Vec<u8>)>>,
    keep_us: i64,
    pub sink: Mutex<Option<Box<dyn FnMut(i64, &[u8]) + Send>>>,
    asc: Mutex<Vec<u8>>,
}

impl AudioRing {
    pub fn new(secs: f64) -> AudioRing {
        AudioRing { q: Mutex::new(VecDeque::new()), keep_us: ((secs + 4.0) * 1e6) as i64, sink: Mutex::new(None), asc: Mutex::new(vec![0x11, 0x90]) }
    }
    fn push(&self, pts: i64, d: Vec<u8>) {
        if let Some(f) = self.sink.lock().unwrap().as_mut() { f(pts, &d); }
        let mut q = self.q.lock().unwrap();
        q.push_back((pts, d));
        while q.front().map(|f| pts - f.0 > self.keep_us).unwrap_or(false) { q.pop_front(); }
    }
    pub fn track(&self) -> Option<AudioTrack> {
        let q = self.q.lock().unwrap();
        if q.is_empty() { return None; }
        Some(AudioTrack { rate: RATE, channels: CH as u16, asc: self.asc.lock().unwrap().clone(), frames: q.iter().cloned().collect() })
    }
    pub fn asc(&self) -> Vec<u8> { self.asc.lock().unwrap().clone() }
}

#[repr(C)]
struct SampleSpec { format: i32, rate: u32, channels: u8 }
#[repr(C)]
struct BufAttr { maxlength: u32, tlength: u32, prefetch: u32, minreq: u32, fragsize: u32 }

type NewFn = unsafe extern "C" fn(*const c_char, *const c_char, i32, *const c_char, *const c_char, *const SampleSpec, *const c_void, *const BufAttr, *mut i32) -> *mut c_void;
type ReadFn = unsafe extern "C" fn(*mut c_void, *mut c_void, usize, *mut i32) -> i32;
type FreeFn = unsafe extern "C" fn(*mut c_void);

struct Pulse {
    _lib: libloading::Library,
    new: NewFn,
    read: ReadFn,
    free: FreeFn,
}

impl Pulse {
    fn load() -> Result<Pulse, String> {
        let lib = unsafe { libloading::Library::new("libpulse-simple.so.0") }.map_err(|_| "PulseAudio/PipeWire sound is not available (libpulse-simple.so.0 not found)".to_string())?;
        unsafe {
            let new = *lib.get::<NewFn>(b"pa_simple_new\0").map_err(|e| e.to_string())?;
            let read = *lib.get::<ReadFn>(b"pa_simple_read\0").map_err(|e| e.to_string())?;
            let free = *lib.get::<FreeFn>(b"pa_simple_free\0").map_err(|e| e.to_string())?;
            Ok(Pulse { _lib: lib, new, read, free })
        }
    }
}

struct SrcQ {
    pcm: Mutex<VecDeque<f32>>, // interleaved stereo on the engine clock
}

fn reader(p: Arc<Pulse>, dev: Option<&str>, label: &str, q: Arc<SrcQ>, stop: Arc<AtomicBool>, t0: Instant, errs: Arc<Mutex<Vec<String>>>) {
    let dev_c = dev.map(|d| CString::new(d).unwrap());
    let name = CString::new("EvilDuckClip").unwrap();
    let sname = CString::new(label).unwrap();
    let ss = SampleSpec { format: 5, rate: RATE, channels: CH as u8 }; // float32 little endian
    let chunk = 960usize; // 20 ms
    let attr = BufAttr { maxlength: u32::MAX, tlength: u32::MAX, prefetch: u32::MAX, minreq: u32::MAX, fragsize: (chunk * CH * 4) as u32 };
    let mut err = 0i32;
    let s = unsafe { (p.new)(std::ptr::null(), name.as_ptr(), 2, dev_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()), sname.as_ptr(), &ss, std::ptr::null(), &attr, &mut err) };
    if s.is_null() {
        errs.lock().unwrap().push(format!("{} (pulse error {})", label, err));
        return;
    }
    let mut buf = vec![0f32; chunk * CH];
    let mut total: i64 = 0; // frames produced so far incl. inserted silence
    while !stop.load(Ordering::SeqCst) {
        let r = unsafe { (p.read)(s, buf.as_mut_ptr() as *mut c_void, buf.len() * 4, &mut err) };
        if r < 0 {
            errs.lock().unwrap().push(format!("{} stopped (pulse error {})", label, err));
            break;
        }
        let expect = (t0.elapsed().as_secs_f64() * RATE as f64) as i64 - chunk as i64;
        let mut pcm = q.pcm.lock().unwrap();
        // keep the source on the engine clock: pad with silence when the device was quiet or late to start
        if expect - total > 2400 {
            let gap = (expect - total).min(RATE as i64 * 5) as usize;
            pcm.extend(std::iter::repeat(0.0).take(gap * CH));
            total += gap as i64;
        }
        pcm.extend(buf.iter().copied());
        total += chunk as i64;
    }
    unsafe { (p.free)(s) };
}

/// mode: 1 = desktop sound, 2 = microphone, 3 = both mixed. Returns once the capture threads are running.
pub fn start(ring: Arc<AudioRing>, stop: Arc<AtomicBool>, t0: Instant, status: Arc<Mutex<String>>, mode: u8, mic: Option<String>) {
    let _ = std::thread::Builder::new().name("native-audio".into()).spawn(move || {
        let note = |m: String| { let mut s = status.lock().unwrap(); *s = format!("{} (no sound: {})", *s, m); };
        let pulse = match Pulse::load() { Ok(p) => Arc::new(p), Err(e) => return note(e) };
        let errs = Arc::new(Mutex::new(vec![]));
        let mut qs = vec![];
        for (bit, dev, label) in [(1u8, Some("@DEFAULT_MONITOR@".to_string()), "desktop sound"), (2u8, mic.clone(), "microphone")] {
            if mode & bit == 0 { continue; }
            let q = Arc::new(SrcQ { pcm: Mutex::new(VecDeque::new()) });
            qs.push(q.clone());
            let (p, st, er) = (pulse.clone(), stop.clone(), errs.clone());
            let _ = std::thread::Builder::new().name(format!("audio-{}", label)).spawn(move || reader(p, dev.as_deref(), label, q, st, t0, er));
        }
        let mut enc = match AacEncoder::new(RATE, CH as u16, 192_000) { Ok(e) => e, Err(e) => return note(format!("{}", e)) };
        *ring.asc.lock().unwrap() = enc.audio_specific_config();
        let need = 1024 * CH;
        let mut frame_no: i64 = 0;
        let mut noted = false;
        while !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
            if !noted {
                if let Some(e) = errs.lock().unwrap().first().cloned() {
                    // one source failing is fine as long as another still works
                    if errs.lock().unwrap().len() >= qs.len() { return note(e); }
                }
            }
            loop {
                // sources that failed to open never fill up: ignore them once the others have data for a while
                let live: Vec<&Arc<SrcQ>> = qs.iter().filter(|q| !q.pcm.lock().unwrap().is_empty()).collect();
                if live.is_empty() { break; }
                if live.iter().any(|q| q.pcm.lock().unwrap().len() < need) { break; }
                let mut mix = vec![0f32; need];
                for q in &live {
                    let mut p = q.pcm.lock().unwrap();
                    for (m, v) in mix.iter_mut().zip(p.drain(..need)) { *m += v; }
                }
                if live.len() > 1 { for m in mix.iter_mut() { *m *= 0.7; } }
                match enc.encode_interleaved_f32(&mix) {
                    Ok(pk) => for p in pk {
                        let pts = frame_no * 1024 * 1_000_000 / RATE as i64;
                        frame_no += 1;
                        ring.push(pts, p.data);
                    },
                    Err(e) => return note(format!("{}", e)),
                }
            }
            noted = true;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aac_roundtrip_file() {
        let mut enc = AacEncoder::new(RATE, 2, 192_000).unwrap();
        let n = RATE as usize * 3;
        let mut pcm = Vec::with_capacity(n * 2);
        for i in 0..n { let v = (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / RATE as f32).sin() * 0.5; pcm.push(v); pcm.push(v * 0.5); }
        let mut out = vec![];
        for p in enc.encode_interleaved_f32(&pcm).unwrap().into_iter().chain(enc.flush().unwrap()) {
            let len = p.data.len() + 7;
            out.extend([0xFF, 0xF1, 0x4C, 0x80 | ((len >> 11) & 3) as u8, ((len >> 3) & 0xFF) as u8, (((len & 7) << 5) | 0x1F) as u8, 0xFC]);
            out.extend(p.data);
        }
        std::fs::write("/tmp/aac_test.aac", out).unwrap();
        assert_eq!(enc.audio_specific_config(), vec![0x11, 0x90]);
    }
}
