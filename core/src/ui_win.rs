//! The app window on Windows: a frameless WebView2 window (this exe run with --ui). Same stdin/stdout protocol as the
//! Linux helper: close|min|max|drag|resize <edge> in, "maxed 0|1" out. Unverified on real Windows.
use std::io::{BufRead, Write};
use tao::dpi::{PhysicalPosition, PhysicalSize};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::windows::WindowExtWindows;
use tao::window::{ResizeDirection, WindowBuilder};
use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE};
use windows_sys::Win32::Graphics::Gdi::SetWindowRgn;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, IsZoomed, SetWindowPos, NCCALCSIZE_PARAMS, SM_CXPADDEDBORDER, SM_CXSIZEFRAME, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WM_NCCALCSIZE,
};
use wry::WebViewBuilder;

#[derive(Debug)]
enum Cmd {
    Close,
    Min,
    Max,
    Drag,
    Show,
    Resize(ResizeDirection),
}

fn parse(line: &str) -> Option<Cmd> {
    let mut it = line.split_whitespace();
    match it.next()? {
        "close" | "__eof__" => Some(Cmd::Close),
        "min" => Some(Cmd::Min),
        "max" => Some(Cmd::Max),
        "drag" => Some(Cmd::Drag),
        "show" => Some(Cmd::Show),
        "resize" => Some(Cmd::Resize(match it.next()? {
            "n" => ResizeDirection::North,
            "s" => ResizeDirection::South,
            "e" => ResizeDirection::East,
            "w" => ResizeDirection::West,
            "ne" => ResizeDirection::NorthEast,
            "nw" => ResizeDirection::NorthWest,
            "se" => ResizeDirection::SouthEast,
            "sw" => ResizeDirection::SouthWest,
            _ => return None,
        })),
        _ => None,
    }
}

fn say(line: &str) {
    let out = std::io::stdout();
    let mut o = out.lock();
    let _ = writeln!(o, "{line}");
    let _ = o.flush();
}

/// Makes the whole window the client area (no invisible resize frame around it). That frame is what showed up as a pale
/// bar, then as a thin see-through line next to the app. Rounded corners come from Windows 11 itself.
unsafe extern "system" fn frameless_proc(h: *mut std::ffi::c_void, msg: u32, w: usize, l: isize, _id: usize, _data: usize) -> isize {
    if msg == WM_NCCALCSIZE && w != 0 {
        if IsZoomed(h) != 0 {
            // a maximised window overhangs the screen by the frame width: pull it back in
            let p = l as *mut NCCALCSIZE_PARAMS;
            let f = GetSystemMetrics(SM_CXSIZEFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER);
            let r = &mut (*p).rgrc[0];
            r.left += f;
            r.top += f;
            r.right -= f;
            r.bottom -= f;
        }
        return 0;
    }
    DefSubclassProc(h, msg, w, l)
}

fn make_frameless(hwnd: isize) {
    let h = hwnd as *mut std::ffi::c_void;
    unsafe {
        SetWindowSubclass(h, Some(frameless_proc), 1, 0);
        SetWindowRgn(h, std::ptr::null_mut(), 1);
        SetWindowPos(h, std::ptr::null_mut(), 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

pub fn run(url: &str, w: i32, h: i32) -> ! {
    // no white flash before the page loads
    std::env::set_var("WEBVIEW2_DEFAULT_BACKGROUND_COLOR", "FF0A0707");
    let data = std::env::temp_dir().join(format!("edc-ui-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&data);
    std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", &data);

    let event_loop = EventLoopBuilder::<Cmd>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // the process is per-monitor DPI aware, so sizes here are real pixels
    let (mut ww, mut wh) = ((w as f64 * 1.0) as i32, h as i32);
    let mut pos: Option<PhysicalPosition<i32>> = None;
    let mut scale = 1.0;
    if let Some(m) = event_loop.primary_monitor().or_else(|| event_loop.available_monitors().next()) {
        scale = m.scale_factor();
        let ms = m.size();
        ww = ((w as f64 * scale) as i32).min(ms.width as i32 - (40.0 * scale) as i32);
        wh = ((h as f64 * scale) as i32).min(ms.height as i32 - (60.0 * scale) as i32);
        let mp = m.position();
        pos = Some(PhysicalPosition::new(mp.x + (ms.width as i32 - ww) / 2, mp.y + (ms.height as i32 - wh) / 2));
    }
    let min = PhysicalSize::new(((800.0 * scale) as i32).min(ww) as u32, ((540.0 * scale) as i32).min(wh) as u32);

    let mut wb = WindowBuilder::new()
        .with_title("EvilDuckClip")
        .with_decorations(false)
        .with_inner_size(PhysicalSize::new(ww as u32, wh as u32))
        .with_min_inner_size(min);
    if let Some(p) = pos {
        wb = wb.with_position(p);
    }
    let window = match wb.build(&event_loop) {
        Ok(w) => w,
        Err(_) => std::process::exit(2),
    };
    let hwnd = window.hwnd();
    unsafe {
        let h = hwnd as *mut std::ffi::c_void;
        let pref: u32 = 2; // DWMWCP_ROUND: rounded corners on Windows 11 (ignored on 10)
        DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE as u32, &pref as *const u32 as *const std::ffi::c_void, 4);
        let none: u32 = 0xFFFFFFFE; // DWMWA_COLOR_NONE: no 1px outline
        DwmSetWindowAttribute(h, 34, &none as *const u32 as *const std::ffi::c_void, 4);
    }
    make_frameless(hwnd);

    let webview = WebViewBuilder::new()
        .with_url(url)
        .with_background_color((10, 7, 7, 255))
        .with_incognito(true)
        .with_devtools(false)
        .with_hotkeys_zoom(false)
        .build(&window);
    let webview = match webview {
        Ok(v) => v,
        Err(_) => std::process::exit(2),
    };

    let p2 = proxy.clone();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for l in stdin.lock().lines() {
            match l {
                Ok(l) => {
                    if let Some(c) = parse(&l) {
                        let _ = p2.send_event(c);
                    }
                }
                Err(_) => break,
            }
        }
        let _ = p2.send_event(Cmd::Close);
    });

    let mut maxed = false;
    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        let _keep = &webview;
        match event {
            Event::UserEvent(c) => match c {
                Cmd::Close => {
                    let _ = std::fs::remove_dir_all(&data);
                    std::process::exit(0)
                }
                Cmd::Min => window.set_minimized(true),
                Cmd::Max => window.set_maximized(!window.is_maximized()),
                Cmd::Show => {
                    window.set_minimized(false);
                    window.set_visible(true);
                    window.set_focus();
                }
                Cmd::Drag => {
                    let _ = window.drag_window();
                }
                Cmd::Resize(d) => {
                    if !window.is_maximized() {
                        let _ = window.drag_resize_window(d);
                    }
                }
            },
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                let _ = std::fs::remove_dir_all(&data);
                std::process::exit(0)
            }
            Event::WindowEvent { event: WindowEvent::Resized(_), .. } | Event::WindowEvent { event: WindowEvent::Moved(_), .. } => {
                let m = window.is_maximized();
                if m != maxed {
                    maxed = m;
                    say(if m { "maxed 1" } else { "maxed 0" });
                }
            }
            _ => {}
        }
    })
}
