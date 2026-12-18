//! Windows backend of the ffmpeg-free engine: screen capture -> Media Foundation H.264 encoder (hardware MFT when the
//! GPU driver offers one, Microsoft's software encoder otherwise) -> encoded packets into the RAM ring.
//! v1 grabs frames with GDI (no cursor) and converts to NV12 on the CPU; the GPU path (Desktop Duplication + video
//! processor) replaces both later without touching anything above this file.
use super::ring::Ring;
use super::{Codec, Packet};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID};
use windows::Win32::Foundation::{BOOL, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};

#[derive(Clone)]
pub struct Settings {
    pub monitor: usize,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub seconds: f64,
    /// 0 = none, 1 = desktop sound, 2 = microphone, 3 = both
    pub audio: u8,
    pub cursor: bool,
    pub hevc: bool,
    /// capture only this area of the screen (x, y, w, h in virtual-screen pixels) instead of a whole monitor
    pub region: Option<(i32, i32, i32, i32)>,
    /// long recording: every packet is also streamed into this recorder (the RAM ring then only keeps a few seconds)
    pub record: Option<Arc<Mutex<Option<super::rec::Recorder>>>>,
}

pub struct Engine {
    stop: Arc<AtomicBool>,
    ring: Arc<Mutex<Ring>>,
    pub w: u32,
    pub h: u32,
    pub info: Arc<Mutex<String>>,
    pub error: Arc<Mutex<String>>,
    pub frames: Arc<AtomicI64>,
    pub audio: Option<Arc<super::audio_win::AudioRing>>,
    done: Arc<AtomicBool>,
    hevc: bool,
}

impl Engine {
    pub fn start(s: Settings) -> Result<Engine, String> {
        let rect = match s.region {
            Some((x, y, w, h)) if w >= 64 && h >= 64 => RECT { left: x, top: y, right: x + w, bottom: y + h },
            _ => monitor_rect(s.monitor).ok_or("no display found")?,
        };
        let w = ((rect.right - rect.left) as u32) & !1;
        let h = ((rect.bottom - rect.top) as u32) & !1;
        let e = Engine {
            stop: Arc::new(AtomicBool::new(false)),
            ring: Arc::new(Mutex::new({
                let mut r = Ring::new(if s.record.is_some() { 3.0 } else { s.seconds });
                if let Some(rec) = s.record.clone() { r.sink = Some(Box::new(move |p| { if let Some(x) = rec.lock().unwrap().as_mut() { x.push_video(p); } })); }
                r
            })),
            w,
            h,
            info: Arc::new(Mutex::new(String::new())),
            error: Arc::new(Mutex::new(String::new())),
            frames: Arc::new(AtomicI64::new(0)),
            audio: if s.audio != 0 { Some(Arc::new(super::audio_win::AudioRing::new(s.seconds))) } else { None },
            done: Arc::new(AtomicBool::new(false)),
            hevc: s.hevc,
        };
        if let (Some(a), Some(rec)) = (&e.audio, s.record.clone()) {
            if let Some(x) = rec.lock().unwrap().as_mut() { x.set_audio(super::audio_win::RATE, 2, vec![0x11, 0x90]); }
            *a.sink.lock().unwrap() = Some(Box::new(move |pts, d| { if let Some(x) = rec.lock().unwrap().as_mut() { x.push_audio(pts, d); } }));
        }
        let t0 = Instant::now();
        let s_audio = s.audio;
        let (stop, ring, info, err, frames, done) = (e.stop.clone(), e.ring.clone(), e.info.clone(), e.error.clone(), e.frames.clone(), e.done.clone());
        let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new()
            .name("native-capture".into())
            .spawn(move || {
                // Ladder: the tuned hardware encoder, then the hardware encoder with its own defaults (what worked before), then
                // Microsoft's software encoder. A step is skipped to the next one on any failure that is not the user stopping.
                let mut r = Ok(());
                let mut notes: Vec<String> = vec![];
                for mode in 0u8..3 {
                    if mode > 0 { ring.lock().unwrap().clear(); }
                    r = unsafe { run(s.clone(), rect, w, h, stop.clone(), ring.clone(), info.clone(), frames.clone(), t0, &tx, mode) };
                    match &r {
                        Err(m) if !stop.load(Ordering::SeqCst) && mode < 2 => { notes.push(format!("{}: {}", ["tuned hardware encoder", "hardware encoder"][mode as usize], m)); }
                        _ => break,
                    }
                }
                if !notes.is_empty() {
                    *info.lock().unwrap() += &format!(" [earlier attempts failed: {}]", notes.join("; "));
                    if let Err(m) = &mut r { *m = format!("{} (earlier: {})", m, notes.join("; ")); }
                }
                if let Err(m) = r {
                    *err.lock().unwrap() = m.clone();
                    let _ = tx.send(Err(m));
                }
                done.store(true, Ordering::SeqCst);
            })
            .map_err(|e| e.to_string())?;
        if let Some(a) = &e.audio { super::audio_win::start(a.clone(), e.stop.clone(), t0, e.info.clone(), s_audio); }
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(Ok(())) => Ok(e),
            Ok(Err(m)) => Err(m),
            Err(_) => {
                e.stop.store(true, Ordering::SeqCst);
                Err("the encoder did not start in time".into())
            }
        }
    }
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
    /// Stops capture and waits (up to 8 s) until the encoder and the audio thread have delivered their last packets.
    pub fn stop_and_wait(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(8) {
            if self.done.load(Ordering::SeqCst) && self.audio.as_ref().map(|a| a.done.load(Ordering::SeqCst)).unwrap_or(true) { break; }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    pub fn running(&self) -> bool {
        !self.stop.load(Ordering::SeqCst) && self.error.lock().unwrap().is_empty()
    }
    pub fn buffered_secs(&self) -> f64 {
        self.ring.lock().unwrap().span_secs()
    }
    pub fn snapshot(&self, secs: f64) -> Vec<Packet> {
        self.ring.lock().unwrap().snapshot(secs)
    }
    pub fn audio_track(&self) -> Option<super::mp4::AudioTrack> {
        self.audio.as_ref().and_then(|a| a.track())
    }
    pub fn codec(&self) -> Codec {
        if self.hevc { Codec::Hevc } else { Codec::H264 }
    }
}

unsafe extern "system" fn mon_cb(_m: HMONITOR, _dc: HDC, r: *mut RECT, lp: LPARAM) -> BOOL {
    let v = &mut *(lp.0 as *mut Vec<RECT>);
    v.push(*r);
    BOOL(1)
}

fn monitor_rect(idx: usize) -> Option<RECT> {
    let mut v: Vec<RECT> = vec![];
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(mon_cb), LPARAM(&mut v as *mut Vec<RECT> as isize));
    }
    // same order the rest of the app uses: primary (at 0,0) first
    v.sort_by_key(|r| (r.left != 0 || r.top != 0, r.left, r.top));
    v.get(idx).or_else(|| v.first()).copied()
}

fn bgra_to_nv12(src: &[u8], w: usize, h: usize, dst: &mut [u8]) {
    let (y_plane, uv) = dst.split_at_mut(w * h);
    for y in 0..h {
        let row = &src[y * w * 4..(y + 1) * w * 4];
        let out = &mut y_plane[y * w..(y + 1) * w];
        for x in 0..w {
            let (b, g, r) = (row[x * 4] as i32, row[x * 4 + 1] as i32, row[x * 4 + 2] as i32);
            out[x] = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8; // BT.709 limited
        }
    }
    for y in (0..h).step_by(2) {
        for x in (0..w).step_by(2) {
            let (mut rs, mut gs, mut bs) = (0, 0, 0);
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let p = ((y + dy) * w + x + dx) * 4;
                bs += src[p] as i32;
                gs += src[p + 1] as i32;
                rs += src[p + 2] as i32;
            }
            let (r, g, b) = (rs >> 2, gs >> 2, bs >> 2);
            let u = ((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
            let o = (y / 2) * w + x;
            uv[o] = u.clamp(0, 255) as u8;
            uv[o + 1] = v.clamp(0, 255) as u8;
        }
    }
}

fn hr(e: windows::core::Error) -> String {
    format!("{} (0x{:08X})", e.message(), e.code().0 as u32)
}

unsafe fn media_type(subtype: GUID, w: u32, h: u32, fps: u32, bitrate: Option<u32>, hevc: bool) -> Result<IMFMediaType, String> {
    let mt = MFCreateMediaType().map_err(hr)?;
    mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(hr)?;
    mt.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(hr)?;
    mt.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64).map_err(hr)?;
    mt.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1).map_err(hr)?;
    mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1).map_err(hr)?;
    mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(hr)?;
    if let Some(b) = bitrate {
        mt.SetUINT32(&MF_MT_AVG_BITRATE, b).map_err(hr)?;
        if !hevc { mt.SetUINT32(&MF_MT_MPEG2_PROFILE, 100).map_err(hr)?; } // H.264 High
        mt.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, fps).map_err(hr)?; // one keyframe per second
    }
    Ok(mt)
}

struct Enc {
    t: IMFTransform,
    asynch: bool,
    hardware: bool,
    provides: bool,
    out_size: u32,
    events: Option<IMFMediaEventGenerator>,
    need_input: i32,
    last_pts: i64,
    bumped: u64,
    fifo: std::collections::VecDeque<i64>,
    hevc: bool,
}

unsafe fn open_encoder(w: u32, h: u32, fps: u32, bitrate: u32, hevc: bool, sw_only: bool, tune: bool) -> Result<Enc, String> {
    let mut last = String::from("no H.264 encoder found");
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: if hevc { MFVideoFormat_HEVC } else { MFVideoFormat_H264 } };
    for (hardware, flags) in [
        (true, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER),
        (false, MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER),
    ] {
        if hardware && sw_only { continue; }
        let mut arr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        if MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &mut arr, &mut n).is_err() || arr.is_null() {
            continue;
        }
        let acts: Vec<Option<IMFActivate>> = (0..n as usize).map(|i| (*arr.add(i)).clone()).collect();
        CoTaskMemFree(Some(arr as *const _));
        for a in acts.into_iter().flatten() {
            match try_open(&a, hardware, w, h, fps, bitrate, hevc, tune) {
                Ok(e) => return Ok(e),
                Err(m) => last = m,
            }
        }
    }
    Err(last)
}

/// Tells the encoder what a live capture needs. Without this, drivers pick their own defaults (B-frames, long look-ahead,
/// quality-driven bitrate, rare keyframes), which gives late or no output and uneven frame times. Every setting is optional:
/// an encoder that does not know one simply ignores it.
unsafe fn configure(t: &IMFTransform, fps: u32, bitrate: u32) {
    use windows::core::VARIANT;
    let Ok(api) = t.cast::<ICodecAPI>() else { return };
    let set = |g: &GUID, v: VARIANT| { let _ = api.SetValue(g, &v); };
    set(&CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32));
    set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bitrate));
    set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from(fps.max(1)));
    set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32));
    set(&CODECAPI_AVEncCommonLowLatency, VARIANT::from(true));
    set(&CODECAPI_AVEncCommonRealTime, VARIANT::from(true));
    set(&CODECAPI_AVLowLatencyMode, VARIANT::from(true));
}

unsafe fn try_open(a: &IMFActivate, hardware: bool, w: u32, h: u32, fps: u32, bitrate: u32, hevc: bool, tune: bool) -> Result<Enc, String> {
    let t: IMFTransform = a.ActivateObject().map_err(hr)?;
    let attrs = t.GetAttributes().map_err(hr)?;
    let asynch = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 1;
    if asynch {
        attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).map_err(hr)?;
    }
    if tune { configure(&t, fps, bitrate); }
    let out_t = media_type(if hevc { MFVideoFormat_HEVC } else { MFVideoFormat_H264 }, w, h, fps, Some(bitrate), hevc)?;
    t.SetOutputType(0, &out_t, 0).map_err(hr)?;
    let in_t = media_type(MFVideoFormat_NV12, w, h, fps, None, false)?;
    t.SetInputType(0, &in_t, 0).map_err(hr)?;
    let _ = t.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
    t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(hr)?;
    t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(hr)?;
    let info = t.GetOutputStreamInfo(0).map_err(hr)?;
    let provides = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
    let events = if asynch { t.cast::<IMFMediaEventGenerator>().ok() } else { None };
    Ok(Enc { t, asynch, hardware, provides, out_size: info.cbSize.max(1 << 20), events, need_input: 0, last_pts: i64::MIN / 2, bumped: 0, fifo: Default::default(), hevc })
}

unsafe fn make_sample(data: &[u8], pts_100ns: i64, dur_100ns: i64) -> Result<IMFSample, String> {
    let buf = MFCreateMemoryBuffer(data.len() as u32).map_err(hr)?;
    let mut p: *mut u8 = std::ptr::null_mut();
    buf.Lock(&mut p, None, None).map_err(hr)?;
    std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
    buf.Unlock().map_err(hr)?;
    buf.SetCurrentLength(data.len() as u32).map_err(hr)?;
    let s = MFCreateSample().map_err(hr)?;
    s.AddBuffer(&buf).map_err(hr)?;
    s.SetSampleTime(pts_100ns).map_err(hr)?;
    s.SetSampleDuration(dur_100ns).map_err(hr)?;
    Ok(s)
}

/// Pulls every finished packet out of the encoder.
unsafe fn drain(e: &mut Enc, ring: &Mutex<Ring>) -> Result<(), String> {
    let ring = &*ring;
    loop {
        let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
        if !e.provides {
            let buf = MFCreateMemoryBuffer(e.out_size).map_err(hr)?;
            let s = MFCreateSample().map_err(hr)?;
            s.AddBuffer(&buf).map_err(hr)?;
            out[0].pSample = std::mem::ManuallyDrop::new(Some(s));
        }
        let mut status = 0u32;
        let r = e.t.ProcessOutput(0, &mut out, &mut status);
        let sample = std::mem::ManuallyDrop::take(&mut out[0].pSample);
        let _events = std::mem::ManuallyDrop::take(&mut out[0].pEvents);
        match r {
            Ok(()) => {
                let Some(s) = sample else { return Ok(()) };
                let b = s.ConvertToContiguousBuffer().map_err(hr)?;
                let mut p: *mut u8 = std::ptr::null_mut();
                let mut len = 0u32;
                b.Lock(&mut p, None, Some(&mut len)).map_err(hr)?;
                let data = std::slice::from_raw_parts(p, len as usize).to_vec();
                b.Unlock().map_err(hr)?;
                // no B-frames: outputs come back in input order, so take the capture times from our own queue
                let mut pts = match e.fifo.pop_front() { Some(t) => t, None => s.GetSampleTime().unwrap_or(0) / 10 };
                // some encoders hand back repeated or non-increasing times; the MP4 needs strictly increasing ones
                if pts <= e.last_pts {
                    pts = e.last_pts + 1000;
                    e.bumped += 1;
                }
                e.last_pts = pts;
                let key = s.GetUINT32(&MFSampleExtension_CleanPoint).map(|v| v == 1).unwrap_or(false)
                    || super::mp4::nals(&data).iter().any(|n| !n.is_empty() && if e.hevc { (16..=21).contains(&((n[0] >> 1) & 0x3f)) } else { n[0] & 0x1f == 5 });
                ring.lock().unwrap().push(Packet { data, pts_us: pts, key });
            }
            Err(er) if er.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
            Err(er) => return Err(hr(er)),
        }
    }
}

unsafe fn pump_events(e: &mut Enc, ring: &Mutex<Ring>) -> Result<(), String> {
    let Some(g) = e.events.clone() else { return Ok(()) };
    loop {
        match g.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
            Ok(ev) => {
                let ty = ev.GetType().map_err(hr)?;
                if ty == METransformNeedInput.0 as u32 {
                    e.need_input += 1;
                } else if ty == METransformHaveOutput.0 as u32 {
                    drain(e, ring)?;
                }
            }
            Err(er) if er.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
            Err(er) => return Err(hr(er)),
        }
    }
}

struct TimerGuard;
impl Drop for TimerGuard {
    fn drop(&mut self) { unsafe { let _ = windows::Win32::Media::timeEndPeriod(1); } }
}

#[allow(clippy::too_many_arguments)]
unsafe fn run(
    s: Settings,
    rect: RECT,
    w: u32,
    h: u32,
    stop: Arc<AtomicBool>,
    ring: Arc<Mutex<Ring>>,
    info: Arc<Mutex<String>>,
    frames: Arc<AtomicI64>,
    t0: Instant,
    ready: &std::sync::mpsc::Sender<Result<(), String>>,
    mode: u8,
) -> Result<(), String> {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    // Windows sleeps in 15.6 ms steps unless asked otherwise, which turns 60 fps into an uneven 32/64 fps mix
    let _ = windows::Win32::Media::timeBeginPeriod(1);
    let _g = TimerGuard;
    MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(hr)?;
    let mut enc = open_encoder(w, h, s.fps, s.bitrate_bps, s.hevc, mode == 2, mode == 0).map_err(|e| if s.hevc { format!("no H.265 encoder is available on this PC ({e}); pick H.264 in the settings") } else { e })?;
    *info.lock().unwrap() = format!("{} H.264 encoder", if enc.hardware { "hardware" } else { "software" });

    // GDI capture surface
    let screen = GetDC(None);
    let mem = CreateCompatibleDC(screen);
    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = w as i32;
    bmi.bmiHeader.biHeight = -(h as i32);
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = 0; // BI_RGB
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let bmp = CreateDIBSection(mem, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).map_err(hr)?;
    let old = SelectObject(mem, bmp);
    let src = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
    let mut nv12 = vec![0u8; (w * h * 3 / 2) as usize];
    // GPU grab (Desktop Duplication + video processor); falls back to the GDI grab above if it ever fails
    let mut gpu = if std::env::var("EDC_NOGPU").is_ok() || s.region.is_some() { None } else {
        match super::gpu::GpuCap::new(rect, w, h) {
            Ok(g) => { *info.lock().unwrap() = format!("{} H.264 encoder, GPU capture on {}", if enc.hardware { "hardware" } else { "software" }, g.name); Some(g) }
            Err(m) => { *info.lock().unwrap() = format!("{} H.264 encoder (GDI capture; GPU capture unavailable: {m})", if enc.hardware { "hardware" } else { "software" }); None }
        }
    };
    let _ = ready.send(Ok(()));

    let mut cursor = if s.cursor { super::cursor_win::Cursor::new(screen) } else { None };
    let step = Duration::from_micros(1_000_000 / s.fps.max(1) as u64);
    let start = Instant::now();
    let mut n: u64 = 0;
    let mut next = start;
    let mut result = Ok(());
    while !stop.load(Ordering::SeqCst) {
        // never burst: if a frame took too long the next one is simply due now, and the schedule restarts from there
        let now = Instant::now();
        let due;
        if next > now { std::thread::sleep(next - now); due = next; next += step; } else { due = now; next = now + step; }
        n += 1;
        // frame times follow the schedule, not how long this particular grab happened to take, so playback stays even
        let pts = due.saturating_duration_since(t0).as_micros() as i64 * 10;
        if n >= 240 && ring.lock().unwrap().bytes() == 0 {
            result = Err(format!("the {} encoder produced no video after 4 seconds", if enc.hardware { "hardware" } else { "software" }));
            break;
        }
        if enc.asynch {
            if let Err(e) = pump_events(&mut enc, &ring) {
                result = Err(e);
                break;
            }
            if enc.need_input <= 0 {
                continue; // the encoder is busy: drop this frame
            }
        }
        let mut got_gpu = false;
        if let Some(g) = gpu.as_mut() {
            match g.grab(&mut nv12) {
                Ok(_) => got_gpu = true,
                Err(m) => {
                    *info.lock().unwrap() = format!("{} H.264 encoder (GDI capture; GPU capture failed: {m})", if enc.hardware { "hardware" } else { "software" });
                    gpu = None;
                }
            }
        }
        if !got_gpu {
            if BitBlt(mem, 0, 0, w as i32, h as i32, screen, rect.left, rect.top, ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0)).is_err() {
                continue;
            }
            bgra_to_nv12(src, w as usize, h as usize, &mut nv12);
        }
        if let Some(c) = cursor.as_mut() {
            c.draw(&mut nv12, w as usize, h as usize, rect);
        }
        let sample = match make_sample(&nv12, pts, step.as_micros() as i64 * 10) {
            Ok(s) => s,
            Err(e) => {
                result = Err(e);
                break;
            }
        };
        if let Err(e) = enc.t.ProcessInput(0, &sample, 0) {
            result = Err(hr(e));
            break;
        }
        enc.need_input -= 1;
        enc.fifo.push_back(pts / 10);
        frames.fetch_add(1, Ordering::Relaxed);
        if !enc.asynch {
            if let Err(e) = drain(&mut enc, &ring) {
                result = Err(e);
                break;
            }
        }
    }
    let _ = enc.t.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
    let _ = enc.t.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
    drop(enc); // release the encoder before Media Foundation is shut down
    SelectObject(mem, old);
    let _ = DeleteObject(bmp);
    let _ = DeleteDC(mem);
    ReleaseDC(None, screen);
    let _ = MFShutdown();
    result
}

pub fn display_size(monitor: usize) -> Option<(u32, u32)> {
    let r = monitor_rect(monitor)?;
    Some((((r.right - r.left) as u32) & !1, ((r.bottom - r.top) as u32) & !1))
}

/// One screenshot of a monitor as a PNG (GDI grab, optional mouse pointer). No ffmpeg involved.
pub fn screenshot_png(monitor: usize, cursor: bool, out: &std::path::Path) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        let rect = monitor_rect(monitor).ok_or("no display found")?;
        let (w, h) = ((rect.right - rect.left) as usize, (rect.bottom - rect.top) as usize);
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(screen);
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w as i32;
        bmi.bmiHeader.biHeight = -(h as i32);
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(mem, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).map_err(hr)?;
        let old = SelectObject(mem, bmp);
        let ok = BitBlt(mem, 0, 0, w as i32, h as i32, screen, rect.left, rect.top, ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0)).is_ok();
        if ok && cursor {
            let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
            if GetCursorInfo(&mut ci).is_ok() && ci.flags.0 & 1 != 0 {
                let mut ii = ICONINFO::default();
                if GetIconInfo(ci.hCursor, &mut ii).is_ok() {
                    let _ = DrawIconEx(mem, ci.ptScreenPos.x - ii.xHotspot as i32 - rect.left, ci.ptScreenPos.y - ii.yHotspot as i32 - rect.top, ci.hCursor, 0, 0, 0, None, DI_NORMAL);
                    if !ii.hbmMask.is_invalid() { let _ = DeleteObject(ii.hbmMask); }
                    if !ii.hbmColor.is_invalid() { let _ = DeleteObject(ii.hbmColor); }
                }
            }
        }
        let src = std::slice::from_raw_parts(bits as *const u8, w * h * 4);
        let mut rgb = Vec::with_capacity(w * h * 3);
        for p in src.chunks_exact(4) { rgb.extend_from_slice(&[p[2], p[1], p[0]]); }
        SelectObject(mem, old);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        if !ok { return Err("the screen could not be captured".into()); }
        let tmp = out.with_extension("png.part");
        let f = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w as u32, h as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        enc.write_header().and_then(|mut wr| wr.write_image_data(&rgb)).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, out).map_err(|e| e.to_string())
    }
}

/// Encodes a stream of NV12 pictures (`next` returns picture bytes + time in microseconds, None at the end) with the
/// same Media Foundation encoder the live engine uses. Used for frame-exact trimming.
pub fn encode_frames(w: u32, h: u32, fps: u32, bitrate_bps: u32, hevc: bool, mut next: impl FnMut() -> Option<(Vec<u8>, i64)>) -> Result<Vec<Packet>, String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(hr)?;
        let r = (|| -> Result<Vec<Packet>, String> {
            let mut enc = open_encoder(w, h, fps, bitrate_bps, hevc, false, true)?;
            let ring = Mutex::new(Ring::new(1e9));
            let step = 10_000_000i64 / fps.max(1) as i64;
            while let Some((nv12, pts_us)) = next() {
                if enc.asynch {
                    let t = Instant::now();
                    while enc.need_input <= 0 {
                        pump_events(&mut enc, &ring)?;
                        if enc.need_input > 0 { break; }
                        if t.elapsed() > Duration::from_secs(10) { return Err("the encoder stopped responding".into()); }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                let sample = make_sample(&nv12, pts_us * 10, step)?;
                enc.t.ProcessInput(0, &sample, 0).map_err(hr)?;
                enc.fifo.push_back(pts_us);
                if enc.asynch { enc.need_input -= 1; } else { drain(&mut enc, &ring)?; }
            }
            let _ = enc.t.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = enc.t.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            let t = Instant::now();
            loop {
                if enc.asynch { pump_events(&mut enc, &ring)?; } else { drain(&mut enc, &ring)?; }
                if enc.fifo.is_empty() || t.elapsed() > Duration::from_secs(10) { break; }
                std::thread::sleep(Duration::from_millis(2));
            }
            let v = ring.lock().unwrap().snapshot(1e9);
            drop(enc);
            Ok(v)
        })();
        let _ = MFShutdown();
        r
    }
}
