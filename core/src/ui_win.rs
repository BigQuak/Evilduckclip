//! The app window on Windows: a frameless WebView2 window (this exe run with --ui). Same stdin/stdout protocol as the
//! Linux helper: close|min|max|drag|resize <edge> in, "maxed 0|1" out. Unverified on real Windows.
use std::io::{BufRead, Write};
use tao::dpi::{PhysicalPosition, PhysicalSize};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::windows::WindowExtWindows;
use tao::window::{ResizeDirection, WindowBuilder};
use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE};
use windows_sys::Win32::Foundation::{POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{ClientToScreen, CreateRoundRectRgn, SetWindowRgn};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect, IsZoomed};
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

/// Clips the window to a rounded rectangle (Windows 10 has no automatic rounding), or lifts the clip when maximised.
/// The clip covers only the client area: a window can have an invisible frame around it, and showing that frame
/// is what produced pale bars on the left and bottom.
fn round_corners(hwnd: isize) {
    let h = hwnd as *mut std::ffi::c_void;
    unsafe {
        if IsZoomed(h) != 0 {
            SetWindowRgn(h, std::ptr::null_mut(), 1);
            return;
        }
        let mut wr: RECT = std::mem::zeroed();
        let mut cr: RECT = std::mem::zeroed();
        if GetWindowRect(h, &mut wr) == 0 || GetClientRect(h, &mut cr) == 0 {
            return;
        }
        let mut origin = POINT { x: 0, y: 0 };
        if ClientToScreen(h, &mut origin) == 0 {
            return;
        }
        let (cw, ch) = (cr.right - cr.left, cr.bottom - cr.top);
        if cw <= 0 || ch <= 0 {
            return;
        }
        // region coordinates are relative to the window's top-left corner
        let (x0, y0) = (origin.x - wr.left, origin.y - wr.top);
        SetWindowRgn(h, CreateRoundRectRgn(x0, y0, x0 + cw + 1, y0 + ch + 1, 20, 20), 1); // the system owns the region from here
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
        // We round the corners ourselves (SetWindowRgn), so DWM must not draw its own frame:
        // that frame was the thin dark/transparent line visible just outside the app.
        let pref: u32 = 1; // DWMWCP_DONOTROUND
        DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE as u32, &pref as *const u32 as *const std::ffi::c_void, 4);
        let none: u32 = 0xFFFFFFFE; // DWMWA_COLOR_NONE
        DwmSetWindowAttribute(h, 34, &none as *const u32 as *const std::ffi::c_void, 4); // DWMWA_BORDER_COLOR
        let off: u32 = 1; // DWMNCRP_DISABLED: no non-client frame or shadow
        DwmSetWindowAttribute(h, 2, &off as *const u32 as *const std::ffi::c_void, 4); // DWMWA_NCRENDERING_POLICY
    }
    round_corners(hwnd);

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
                round_corners(hwnd);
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
