//! Draws the mouse pointer into the NV12 picture. Neither GDI's BitBlt nor Desktop Duplication frames contain it
//! (duplication hands over the pointer separately), so the current pointer is rendered once onto black and once onto
//! white; the difference gives its exact transparency, which works for masked, inverted-free and alpha cursors alike.
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const SZ: i32 = 96;

pub struct Cursor {
    dc_b: HDC,
    dc_w: HDC,
    bm_b: HBITMAP,
    bm_w: HBITMAP,
    px_b: *mut u8,
    px_w: *mut u8,
}

unsafe impl Send for Cursor {}

unsafe fn surface(screen: HDC) -> Option<(HDC, HBITMAP, *mut u8)> {
    let dc = CreateCompatibleDC(screen);
    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = SZ;
    bmi.bmiHeader.biHeight = -SZ;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let bm = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
    SelectObject(dc, bm);
    Some((dc, bm, bits as *mut u8))
}

impl Cursor {
    pub unsafe fn new(screen: HDC) -> Option<Cursor> {
        let (dc_b, bm_b, px_b) = surface(screen)?;
        let (dc_w, bm_w, px_w) = surface(screen)?;
        Some(Cursor { dc_b, dc_w, bm_b, bm_w, px_b, px_w })
    }

    pub unsafe fn draw(&mut self, nv12: &mut [u8], w: usize, h: usize, rect: RECT) {
        let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
        if GetCursorInfo(&mut ci).is_err() || ci.flags.0 & 1 == 0 || ci.hCursor.is_invalid() {
            return;
        }
        let mut ii = ICONINFO::default();
        if GetIconInfo(ci.hCursor, &mut ii).is_err() {
            return;
        }
        if !ii.hbmMask.is_invalid() { let _ = DeleteObject(ii.hbmMask); }
        if !ii.hbmColor.is_invalid() { let _ = DeleteObject(ii.hbmColor); }
        let p: POINT = ci.ptScreenPos;
        let ox = p.x - ii.xHotspot as i32 - rect.left;
        let oy = p.y - ii.yHotspot as i32 - rect.top;
        if ox >= w as i32 || oy >= h as i32 || ox <= -SZ || oy <= -SZ {
            return;
        }
        let n = (SZ * SZ * 4) as usize;
        std::ptr::write_bytes(self.px_b, 0, n);
        std::ptr::write_bytes(self.px_w, 0xff, n);
        let _ = DrawIconEx(self.dc_b, 0, 0, ci.hCursor, 0, 0, 0, None, DI_NORMAL);
        let _ = DrawIconEx(self.dc_w, 0, 0, ci.hCursor, 0, 0, 0, None, DI_NORMAL);
        let bk = std::slice::from_raw_parts(self.px_b, n);
        let wh = std::slice::from_raw_parts(self.px_w, n);
        let (y_plane, uv) = nv12.split_at_mut(w * h);
        for cy in 0..SZ {
            let y = oy + cy;
            if y < 0 || y >= h as i32 { continue; }
            for cx in 0..SZ {
                let x = ox + cx;
                if x < 0 || x >= w as i32 { continue; }
                let i = ((cy * SZ + cx) * 4) as usize;
                // transparency from the black/white difference (take the largest channel difference)
                let d = (0..3).map(|k| wh[i + k] as i32 - bk[i + k] as i32).max().unwrap_or(255).clamp(0, 255);
                let a = 255 - d;
                if a <= 4 { continue; }
                let (b, g, r) = ((bk[i] as i32 * 255 / a).min(255), (bk[i + 1] as i32 * 255 / a).min(255), (bk[i + 2] as i32 * 255 / a).min(255));
                let (x, y) = (x as usize, y as usize);
                let yy = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
                let o = y * w + x;
                y_plane[o] = ((y_plane[o] as i32 * (255 - a) + yy * a) / 255) as u8;
                if x % 2 == 0 && y % 2 == 0 {
                    let u = ((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128;
                    let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                    let uo = (y / 2) * w + x;
                    uv[uo] = ((uv[uo] as i32 * (255 - a) + u.clamp(0, 255) * a) / 255) as u8;
                    uv[uo + 1] = ((uv[uo + 1] as i32 * (255 - a) + v.clamp(0, 255) * a) / 255) as u8;
                }
            }
        }
    }
}

impl Drop for Cursor {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.dc_b);
            let _ = DeleteDC(self.dc_w);
            let _ = DeleteObject(self.bm_b);
            let _ = DeleteObject(self.bm_w);
        }
    }
}
