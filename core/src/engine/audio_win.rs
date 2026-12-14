//! Desktop sound for the Windows engine: WASAPI loopback capture of the default output device (48 kHz stereo 16-bit,
//! converted by Windows itself) -> Media Foundation AAC-LC encoder -> raw AAC frames in a RAM ring.
//! Loopback delivers nothing while the PC is silent, so gaps are filled with silence to keep sound and picture in sync.
use super::mp4::AudioTrack;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

pub const RATE: u32 = 48000;
const CH: u16 = 2;

pub struct AudioRing {
    q: Mutex<VecDeque<(i64, Vec<u8>)>>,
    keep_us: i64,
    pub sink: Mutex<Option<Box<dyn FnMut(i64, &[u8]) + Send>>>,
    pub done: AtomicBool,
}

impl AudioRing {
    pub fn new(secs: f64) -> AudioRing { AudioRing { q: Mutex::new(VecDeque::new()), keep_us: ((secs + 4.0) * 1e6) as i64, sink: Mutex::new(None), done: AtomicBool::new(false) } }
    fn push(&self, pts: i64, d: Vec<u8>) {
        if let Some(f) = self.sink.lock().unwrap().as_mut() { f(pts, &d); }
        let mut q = self.q.lock().unwrap();
        q.push_back((pts, d));
        while q.front().map(|f| pts - f.0 > self.keep_us).unwrap_or(false) { q.pop_front(); }
    }
    pub fn track(&self) -> Option<AudioTrack> {
        let q = self.q.lock().unwrap();
        if q.is_empty() { return None; }
        // AudioSpecificConfig for AAC-LC, 48 kHz (index 3), stereo
        Some(AudioTrack { rate: RATE, channels: CH, asc: vec![0x11, 0x90], frames: q.iter().cloned().collect() })
    }
}

fn hr(e: windows::core::Error) -> String { format!("{} (0x{:08X})", e.message(), e.code().0 as u32) }

pub fn start(ring: Arc<AudioRing>, stop: Arc<AtomicBool>, t0: Instant, status: Arc<Mutex<String>>, mode: u8) {
    let _ = std::thread::Builder::new().name("native-audio".into()).spawn(move || {
        if let Err(m) = unsafe { run(&ring, &stop, t0, mode) } {
            let mut s = status.lock().unwrap();
            *s = format!("{} (no sound: {})", *s, m);
        }
        ring.done.store(true, Ordering::SeqCst);
    });
}

unsafe fn encoder() -> Result<IMFTransform, String> {
    let t: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER).map_err(hr)?;
    let o = MFCreateMediaType().map_err(hr)?;
    o.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(hr)?;
    o.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).map_err(hr)?;
    o.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).map_err(hr)?;
    o.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE).map_err(hr)?;
    o.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CH as u32).map_err(hr)?;
    o.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24000).map_err(hr)?; // 192 kbit/s
    o.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).map_err(hr)?; // raw frames, no ADTS
    o.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29).map_err(hr)?;
    t.SetOutputType(0, &o, 0).map_err(hr)?;
    let i = MFCreateMediaType().map_err(hr)?;
    i.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(hr)?;
    i.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).map_err(hr)?;
    i.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).map_err(hr)?;
    i.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE).map_err(hr)?;
    i.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CH as u32).map_err(hr)?;
    i.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, CH as u32 * 2).map_err(hr)?;
    i.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * CH as u32 * 2).map_err(hr)?;
    t.SetInputType(0, &i, 0).map_err(hr)?;
    t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(hr)?;
    t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(hr)?;
    Ok(t)
}

unsafe fn feed(t: &IMFTransform, pcm: &[u8], out_size: u32, ring: &AudioRing, frame_no: &mut i64) -> Result<(), String> {
    let buf = MFCreateMemoryBuffer(pcm.len() as u32).map_err(hr)?;
    let mut p: *mut u8 = std::ptr::null_mut();
    buf.Lock(&mut p, None, None).map_err(hr)?;
    std::ptr::copy_nonoverlapping(pcm.as_ptr(), p, pcm.len());
    buf.Unlock().map_err(hr)?;
    buf.SetCurrentLength(pcm.len() as u32).map_err(hr)?;
    let s = MFCreateSample().map_err(hr)?;
    s.AddBuffer(&buf).map_err(hr)?;
    t.ProcessInput(0, &s, 0).map_err(hr)?;
    loop {
        let ob = MFCreateMemoryBuffer(out_size.max(8192)).map_err(hr)?;
        let os = MFCreateSample().map_err(hr)?;
        os.AddBuffer(&ob).map_err(hr)?;
        let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
        out[0].pSample = std::mem::ManuallyDrop::new(Some(os));
        let mut status = 0u32;
        let r = t.ProcessOutput(0, &mut out, &mut status);
        let sample = std::mem::ManuallyDrop::take(&mut out[0].pSample);
        let _ = std::mem::ManuallyDrop::take(&mut out[0].pEvents);
        match r {
            Ok(()) => {
                let Some(smp) = sample else { return Ok(()) };
                let b = smp.ConvertToContiguousBuffer().map_err(hr)?;
                let mut p: *mut u8 = std::ptr::null_mut();
                let mut len = 0u32;
                b.Lock(&mut p, None, Some(&mut len)).map_err(hr)?;
                let data = std::slice::from_raw_parts(p, len as usize).to_vec();
                b.Unlock().map_err(hr)?;
                if !data.is_empty() {
                    let pts = *frame_no * 1024 * 1_000_000 / RATE as i64;
                    *frame_no += 1;
                    ring.push(pts, data);
                }
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
            Err(e) => return Err(hr(e)),
        }
    }
}

struct Src {
    client: IAudioClient,
    cap: IAudioCaptureClient,
    pcm: Vec<i16>, // interleaved stereo, aligned to the engine clock (silence is inserted when the device sends nothing)
    total: i64,    // frames this source has produced so far, including inserted silence
}

unsafe fn open_src(enumr: &IMMDeviceEnumerator, mic: bool) -> Result<Src, String> {
    let dev = enumr.GetDefaultAudioEndpoint(if mic { eCapture } else { eRender }, eConsole).map_err(hr)?;
    let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(hr)?;
    let fmt = WAVEFORMATEX { wFormatTag: 1, nChannels: CH, nSamplesPerSec: RATE, nAvgBytesPerSec: RATE * CH as u32 * 2, nBlockAlign: CH * 2, wBitsPerSample: 16, cbSize: 0 };
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY | if mic { 0 } else { AUDCLNT_STREAMFLAGS_LOOPBACK };
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &fmt, None).map_err(hr)?;
    let cap: IAudioCaptureClient = client.GetService().map_err(hr)?;
    client.Start().map_err(hr)?;
    Ok(Src { client, cap, pcm: Vec::new(), total: 0 })
}

impl Src {
    unsafe fn pull(&mut self, t0: Instant) -> Result<(), String> {
        loop {
            let n = self.cap.GetNextPacketSize().map_err(hr)?;
            if n == 0 { break; }
            let mut p: *mut u8 = std::ptr::null_mut();
            let mut nf = 0u32;
            let mut flags = 0u32;
            self.cap.GetBuffer(&mut p, &mut nf, &mut flags, None, None).map_err(hr)?;
            let samples = nf as usize * CH as usize;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || p.is_null() {
                self.pcm.resize(self.pcm.len() + samples, 0);
            } else {
                let sl = std::slice::from_raw_parts(p as *const i16, samples);
                self.pcm.extend_from_slice(sl);
            }
            self.total += nf as i64;
            self.cap.ReleaseBuffer(nf).map_err(hr)?;
        }
        // keep this source on the wall clock: loopback sends nothing while the PC is silent
        let want = t0.elapsed().as_micros() as i64 * RATE as i64 / 1_000_000;
        if want - self.total > (RATE / 20) as i64 {
            let miss = (want - self.total) as usize;
            self.pcm.resize(self.pcm.len() + miss * CH as usize, 0);
            self.total += miss as i64;
        }
        Ok(())
    }
}

/// mode: 1 = desktop sound, 2 = microphone, 3 = both mixed
unsafe fn run(ring: &AudioRing, stop: &AtomicBool, t0: Instant, mode: u8) -> Result<(), String> {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let enumr: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(hr)?;
    let mut srcs: Vec<Src> = vec![];
    if mode & 1 != 0 { srcs.push(open_src(&enumr, false)?); }
    if mode & 2 != 0 {
        match open_src(&enumr, true) {
            Ok(s) => srcs.push(s),
            Err(e) if !srcs.is_empty() => { let _ = e; } // no microphone: carry on with the desktop sound
            Err(e) => return Err(e),
        }
    }
    let enc = encoder()?;
    let out_size = enc.GetOutputStreamInfo(0).map(|i| i.cbSize).unwrap_or(8192);
    let chunk_samples = 1024 * CH as usize;
    let mut aac_no: i64 = 0;
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(10));
        for s in srcs.iter_mut() { s.pull(t0)?; }
        loop {
            let ready = srcs.iter().map(|s| s.pcm.len()).min().unwrap_or(0);
            if ready < chunk_samples { break; }
            let mut mix = vec![0i32; chunk_samples];
            for s in srcs.iter_mut() {
                for (m, v) in mix.iter_mut().zip(s.pcm.drain(..chunk_samples)) { *m += v as i32; }
            }
            let mut bytes = Vec::with_capacity(chunk_samples * 2);
            for m in mix { bytes.extend_from_slice(&(m.clamp(-32768, 32767) as i16).to_le_bytes()); }
            feed(&enc, &bytes, out_size, ring, &mut aac_no)?;
        }
    }
    for s in &srcs { let _ = s.client.Stop(); }
    Ok(())
}
