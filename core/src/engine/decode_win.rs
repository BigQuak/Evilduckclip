//! Video frame grabbing with Windows' own Media Foundation decoders (no ffmpeg): thumbnails, the clip editor preview.
use windows::core::{Interface, GUID, PCWSTR};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VT_I8;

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
        let mut pv = PROPVARIANT::default();
        (*pv.Anonymous.Anonymous).vt = VT_I8;
        (*pv.Anonymous.Anonymous).Anonymous.hVal = (at * 1e7) as i64;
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
