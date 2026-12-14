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

pub fn start(ring: Arc<AudioRing>, stop: Arc<AtomicBool>, t0: Instant, status: Arc<Mutex<String>>) {
    let _ = std::thread::Builder::new().name("native-audio".into()).spawn(move || {
        if let Err(m) = unsafe { run(&ring, &stop, t0) } {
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

unsafe fn run(ring: &AudioRing, stop: &AtomicBool, t0: Instant) -> Result<(), String> {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let enumr: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(hr)?;
    let dev = enumr.GetDefaultAudioEndpoint(eRender, eConsole).map_err(hr)?;
    let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(hr)?;
    let fmt = WAVEFORMATEX {
        wFormatTag: 1, // WAVE_FORMAT_PCM
        nChannels: CH,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * CH as u32 * 2,
        nBlockAlign: CH * 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    client
        .Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, 2_000_000, 0, &fmt, None)
        .map_err(hr)?;
    let cap: IAudioCaptureClient = client.GetService().map_err(hr)?;
    let enc = encoder()?;
    let out_size = enc.GetOutputStreamInfo(0).map(|i| i.cbSize).unwrap_or(8192);
    client.Start().map_err(hr)?;

    let frame_bytes = CH as usize * 2;
    let chunk = 1024 * frame_bytes;
    let mut pcm: Vec<u8> = Vec::with_capacity(chunk * 4);
    let mut frames_in: i64 = 0; // PCM frames handed to the encoder so far
    let mut aac_no: i64 = 0;
    let started = Instant::now();
    let lead = t0.elapsed(); // the encoder's first frame is time zero of the engine clock only if we start when t0 does
    let _ = lead;
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(10));
        loop {
            let n = cap.GetNextPacketSize().map_err(hr)?;
            if n == 0 { break; }
            let mut p: *mut u8 = std::ptr::null_mut();
            let mut nf = 0u32;
            let mut flags = 0u32;
            cap.GetBuffer(&mut p, &mut nf, &mut flags, None, None).map_err(hr)?;
            let bytes = nf as usize * frame_bytes;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || p.is_null() {
                pcm.resize(pcm.len() + bytes, 0);
            } else {
                pcm.extend_from_slice(std::slice::from_raw_parts(p, bytes));
            }
            cap.ReleaseBuffer(nf).map_err(hr)?;
        }
        // keep the audio clock on the wall clock: while the PC is silent loopback sends nothing, so insert silence
        let want = (t0.elapsed().as_micros() as i64 * RATE as i64 / 1_000_000) as i64;
        let have = frames_in + (pcm.len() / frame_bytes) as i64;
        if want - have > (RATE / 20) as i64 {
            pcm.resize(pcm.len() + (want - have) as usize * frame_bytes, 0);
        }
        while pcm.len() >= chunk {
            let rest = pcm.split_off(chunk);
            let part = std::mem::replace(&mut pcm, rest);
            feed(&enc, &part, out_size, ring, &mut aac_no)?;
            frames_in += 1024;
        }
    }
    let _ = started;
    let _ = client.Stop();
    Ok(())
}
