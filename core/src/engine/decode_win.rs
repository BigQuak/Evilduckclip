//! Video frame grabbing with Windows' own Media Foundation decoders (no ffmpeg): thumbnails, the clip editor preview.
use windows::core::{GUID, PCWSTR, PROPVARIANT};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

fn hr(e: windows::core::Error) -> String { format!("{} (0x{:08X})", e.message(), e.code().0 as u32) }

/// Decodes the frame at `at` seconds of `path`, scales it to at most `max_w` pixels wide and returns it as a JPEG.
pub fn frame_jpeg(path: &std::path::Path, at: f64, max_w: u32) -> Result<Vec<u8>, String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(hr)?;
        let r = grab(path, at, max_w);
        let _ = MFShutdown();
        r
    }
}

unsafe fn grab(path: &std::path::Path, at: f64, max_w: u32) -> Result<Vec<u8>, String> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut attrs, 2).map_err(hr)?;
    let attrs = attrs.ok_or("no attributes")?;
    attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1).map_err(hr)?;
    attrs.SetUINT32(&MF_READWRITE_DISABLE_CONVERTERS, 0).map_err(hr)?;
    let rd: IMFSourceReader = MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attrs).map_err(hr)?;
    let vs = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mt = MFCreateMediaType().map_err(hr)?;
    mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(hr)?;
    mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).map_err(hr)?;
    rd.SetCurrentMediaType(vs, None, &mt).map_err(hr)?;
    let cur = rd.GetCurrentMediaType(vs).map_err(hr)?;
    let fs = cur.GetUINT64(&MF_MT_FRAME_SIZE).map_err(hr)?;
    let (w, h) = ((fs >> 32) as usize, (fs & 0xffff_ffff) as usize);
    let stride = cur.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|v| v as i32).unwrap_or((w * 4) as i32);
    if at > 0.05 {
        let pv = PROPVARIANT::from((at * 1e7) as i64);
        rd.SetCurrentPosition(&GUID::zeroed(), &pv).map_err(hr)?;
    }
    let target = (at * 1e7) as i64;
    let mut frame: Option<IMFSample> = None;
    for _ in 0..240 {
        let (mut idx, mut flags, mut ts) = (0u32, 0u32, 0i64);
        let mut s: Option<IMFSample> = None;
        rd.ReadSample(vs, 0, Some(&mut idx), Some(&mut flags), Some(&mut ts), Some(&mut s)).map_err(hr)?;
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 && s.is_none() { break; }
        if let Some(smp) = s {
            frame = Some(smp);
            if ts >= target - 5_000_000 / 100 { break; } // within half a frame-ish of the wanted time
        }
    }
    let smp = frame.ok_or("no frame could be decoded")?;
    let buf = smp.ConvertToContiguousBuffer().map_err(hr)?;
    let mut p: *mut u8 = std::ptr::null_mut();
    let mut len = 0u32;
    buf.Lock(&mut p, None, Some(&mut len)).map_err(hr)?;
    let data = std::slice::from_raw_parts(p, len as usize);
    let row = stride.unsigned_abs() as usize;
    if data.len() < row * h { buf.Unlock().ok(); return Err("short frame".into()); }
    // scale by sampling to at most max_w wide (keeps it cheap), RGB out
    let ow = (max_w as usize).min(w).max(2) & !1;
    let oh = (h * ow / w).max(2) & !1;
    let mut rgb = vec![0u8; ow * oh * 3];
    for y in 0..oh {
        let sy = y * h / oh;
        let line = if stride < 0 { h - 1 - sy } else { sy };
        let src = &data[line * row..line * row + row];
        for x in 0..ow {
            let sx = x * w / ow;
            let o = (y * ow + x) * 3;
            rgb[o] = src[sx * 4 + 2];
            rgb[o + 1] = src[sx * 4 + 1];
            rgb[o + 2] = src[sx * 4];
        }
    }
    buf.Unlock().ok();
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, 82).encode(&rgb, ow as u16, oh as u16, jpeg_encoder::ColorType::Rgb).map_err(|e| e.to_string())?;
    Ok(out)
}

/// Frame-exact cut: decodes [start, end) of `src`, re-encodes it with the Media Foundation encoder and muxes it with
/// the matching slice of the original AAC sound. Slower than the lossless cut, but it starts exactly where asked.
pub fn trim_precise(src: &std::path::Path, dst: &std::path::Path, start: f64, end: f64, bitrate_bps: u32, hevc: bool) -> Result<(), String> {
    use super::mp4r;
    let mp4 = mp4r::open(src)?;
    let vt = mp4.video().ok_or("the clip has no video track")?;
    let (w, h) = ((vt.width & !1) as u32, (vt.height & !1) as u32);
    // audio slice (raw AAC frames) for write_av
    let audio = mp4.tracks.iter().find(|t| !t.video).and_then(|a| mp4r::aac_slice(src, a, start, end).ok());
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(hr)?;
        let r = (|| -> Result<Vec<super::Packet>, String> {
            use std::os::windows::ffi::OsStrExt;
            let wide: Vec<u16> = src.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 2).map_err(hr)?;
            let attrs = attrs.ok_or("no attributes")?;
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1).map_err(hr)?;
            let rd: IMFSourceReader = MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attrs).map_err(hr)?;
            let vs = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let mt = MFCreateMediaType().map_err(hr)?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(hr)?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(hr)?;
            rd.SetCurrentMediaType(vs, None, &mt).map_err(hr)?;
            let cur = rd.GetCurrentMediaType(vs).map_err(hr)?;
            let fs = cur.GetUINT64(&MF_MT_FRAME_SIZE).map_err(hr)?;
            let (rw, rh) = (((fs >> 32) as u32) as usize, ((fs & 0xffff_ffff) as u32) as usize);
            let fr = cur.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or((30u64 << 32) | 1);
            let fps = (((fr >> 32) as f64) / ((fr & 0xffff_ffff).max(1) as f64)).round().clamp(5.0, 120.0) as u32;
            if start > 0.05 {
                let pv = PROPVARIANT::from((start * 1e7) as i64);
                rd.SetCurrentPosition(&GUID::zeroed(), &pv).map_err(hr)?;
            }
            let (t_start, t_end) = ((start * 1e7) as i64, (end * 1e7) as i64);
            let next = || -> Option<(Vec<u8>, i64)> {
                loop {
                    let (mut idx, mut flags, mut ts) = (0u32, 0u32, 0i64);
                    let mut s: Option<IMFSample> = None;
                    if rd.ReadSample(vs, 0, Some(&mut idx), Some(&mut flags), Some(&mut ts), Some(&mut s)).is_err() { return None; }
                    if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 && s.is_none() { return None; }
                    let Some(smp) = s else { continue };
                    if ts < t_start { continue; }
                    if ts >= t_end { return None; }
                    let buf = smp.ConvertToContiguousBuffer().ok()?;
                    let mut p: *mut u8 = std::ptr::null_mut();
                    let mut len = 0u32;
                    buf.Lock(&mut p, None, Some(&mut len)).ok()?;
                    let d = std::slice::from_raw_parts(p, len as usize);
                    // crop/copy to the even size the encoder was opened with
                    let (cw, ch) = (w as usize, h as usize);
                    let mut out = vec![0u8; cw * ch * 3 / 2];
                    if d.len() >= rw * rh * 3 / 2 {
                        for y in 0..ch { out[y * cw..y * cw + cw].copy_from_slice(&d[y * rw..y * rw + cw]); }
                        for y in 0..ch / 2 { out[cw * ch + y * cw..cw * ch + y * cw + cw].copy_from_slice(&d[rw * rh + y * rw..rw * rh + y * rw + cw]); }
                    }
                    buf.Unlock().ok();
                    return Some((out, (ts - t_start) / 10));
                }
            };
            super::win::encode_frames(w, h, fps, bitrate_bps, hevc, next)
        })();
        let _ = MFShutdown();
        let pk = r?;
        if pk.is_empty() { return Err("nothing was decoded".into()); }
        let codec = if hevc { super::Codec::Hevc } else { super::Codec::H264 };
        super::mp4::write_av(dst, codec, w, h, &pk, audio.as_ref())
    }
}
