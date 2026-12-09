//! The small "Saved ..." message in the top right corner: one short-lived process (this exe run with --toast).
//! A plain Win32 popup (layered, click-through, never takes focus), drawn with GDI. Unverified on real Windows.
use std::sync::OnceLock;
use std::time::Instant;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateRoundRectRgn, CreateSolidBrush, DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect, GetDC,
    GetTextExtentPoint32W, ReleaseDC, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, PAINTSTRUCT, DT_NOPREFIX,
    DT_SINGLELINE, DT_VCENTER,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, PostQuitMessage, RegisterClassW,
    SetLayeredWindowAttributes, SetTimer, ShowWindow, SystemParametersInfoW, TranslateMessage, MSG, SPI_GETWORKAREA,
    SW_SHOWNOACTIVATE, WM_DESTROY, WM_ERASEBKGND, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, LWA_ALPHA,
};

struct Toast {
    text: Vec<u16>, // no terminating zero
    err: bool,
    scale: f64,
    born: Instant,
}

static TOAST: OnceLock<Toast> = OnceLock::new();

fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

fn sc(v: i32, scale: f64) -> i32 {
    (v as f64 * scale).round() as i32
}

fn make_font(scale: f64) -> windows_sys::Win32::Graphics::Gdi::HFONT {
    let face: Vec<u16> = "Segoe UI".encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { CreateFontW(-sc(19, scale), 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr()) }
}

fn measure(t: &Toast) -> (i32, i32) {
    unsafe {
        let dc = GetDC(std::ptr::null_mut());
        let f = make_font(t.scale);
        let old = SelectObject(dc, f as _);
        let mut sz = SIZE { cx: 0, cy: 0 };
        GetTextExtentPoint32W(dc, t.text.as_ptr(), t.text.len() as i32, &mut sz);
        SelectObject(dc, old);
        DeleteObject(f as _);
        ReleaseDC(std::ptr::null_mut(), dc);
        (sz.cx, sz.cy)
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(t) = TOAST.get() else { return DefWindowProcW(hwnd, msg, wp, lp) };
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
            let bg = CreateSolidBrush(rgb(15, 9, 10));
            FillRect(dc, &rc, bg);
            DeleteObject(bg as _);
            // coloured edge on the left
            let edge = CreateSolidBrush(if t.err { rgb(242, 166, 38) } else { rgb(232, 36, 43) });
            let bar = RECT { left: 0, top: 0, right: sc(5, t.scale), bottom: rc.bottom };
            FillRect(dc, &bar, edge);
            DeleteObject(edge as _);
            // a white dot
            let white = CreateSolidBrush(rgb(255, 255, 255));
            let old = SelectObject(dc, white as _);
            let (d, cx) = (sc(14, t.scale), sc(5 + 18, t.scale) + sc(10, t.scale));
            let cy = (rc.bottom - rc.top) / 2;
            Ellipse(dc, cx - d / 2, cy - d / 2, cx + d / 2, cy + d / 2);
            SelectObject(dc, old);
            DeleteObject(white as _);
            // text
            let f = make_font(t.scale);
            let oldf = SelectObject(dc, f as _);
            SetBkMode(dc, 1); // TRANSPARENT
            SetTextColor(dc, rgb(255, 255, 255));
            let mut tr = RECT { left: sc(5 + 18 * 2 + 20, t.scale), top: 0, right: rc.right, bottom: rc.bottom };
            DrawTextW(dc, t.text.as_ptr(), t.text.len() as i32, &mut tr, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
            SelectObject(dc, oldf);
            DeleteObject(f as _);
            EndPaint(hwnd, &ps);
            0
        }
        WM_TIMER => {
            let age = t.born.elapsed().as_secs_f64() * 1000.0;
            let (life, fade) = (3600.0, 400.0);
            if age >= life {
                DestroyWindow(hwnd);
                return 0;
            }
            let o = if age < 150.0 { age / 150.0 } else if age > life - fade { (life - age) / fade } else { 1.0 };
            SetLayeredWindowAttributes(hwnd, 0, (o.clamp(0.0, 1.0) * 245.0) as u8, LWA_ALPHA);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

pub fn run(kind: &str, text: &str) -> ! {
    let dpi = unsafe { GetDpiForSystem() };
    let scale = if dpi < 96 { 1.0 } else { dpi as f64 / 96.0 };
    let t = Toast { text: text.encode_utf16().collect(), err: kind == "err" || kind == "error", scale, born: Instant::now() };
    let _ = TOAST.set(t);
    let t = TOAST.get().unwrap();
    let (tw, th) = measure(t);
    let width = sc(5 + 18 * 2 + 20, scale) + tw + sc(22, scale);
    let height = th.max(sc(30, scale)) + sc(36, scale);
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let cls: Vec<u16> = "EvilDuckClipToast\0".encode_utf16().collect();
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(proc);
        wc.hInstance = hinst;
        wc.lpszClassName = cls.as_ptr();
        RegisterClassW(&wc);
        let mut wa: RECT = std::mem::zeroed();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut wa as *mut RECT as *mut _, 0);
        if wa.right == 0 {
            wa = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        }
        let (x, y) = (wa.right - width - sc(24, scale), wa.top + sc(24, scale));
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            cls.as_ptr(), cls.as_ptr(), WS_POPUP, x, y, width, height,
            std::ptr::null_mut(), std::ptr::null_mut(), hinst, std::ptr::null(),
        );
        if hwnd.is_null() {
            std::process::exit(2);
        }
        SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
        let r = sc(14, scale) * 2;
        SetWindowRgn(hwnd, CreateRoundRectRgn(0, 0, width + 1, height + 1, r, r), 1);
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(hwnd, 1, 30, None);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    std::process::exit(0)
}
