use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{ResizeDirection, WindowBuilder};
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

pub fn run(url: &str, w: i32, h: i32) -> ! {
    let wayland = std::env::var("XDG_SESSION_TYPE").map(|v| v == "wayland").unwrap_or(false)
        || std::env::var_os("WAYLAND_DISPLAY").is_some();
    std::env::set_var("GDK_BACKEND", if wayland { "wayland,x11" } else { "x11" });
    // no persistent data: WebKit gets a throw-away directory that is removed on exit
    let tmp = std::env::temp_dir().join(format!("edc-ui-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp);
    std::env::set_var("XDG_CACHE_HOME", &tmp);
    std::env::set_var("XDG_DATA_HOME", &tmp);

    #[cfg(target_os = "linux")]
    if gtk::init().is_err() {
        std::process::exit(2);
    }

    let event_loop = EventLoopBuilder::<Cmd>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // size: the asked size, clamped to the screen, centred
    let (mut ww, mut wh) = (w, h);
    let mut pos: Option<PhysicalPosition<i32>> = None;
    if let Some(m) = event_loop.primary_monitor().or_else(|| event_loop.available_monitors().next()) {
        let s = m.scale_factor();
        let ms = m.size();
        let (mw, mh) = ((ms.width as f64 / s) as i32, (ms.height as f64 / s) as i32);
        ww = ww.min(mw - 40);
        wh = wh.min(mh - 60);
        let mp = m.position();
        pos = Some(PhysicalPosition::new(
            mp.x + ((mw - ww) as f64 / 2.0 * s) as i32,
            mp.y + ((mh - wh) as f64 / 2.0 * s) as i32,
        ));
    }
    let (minw, minh) = (800.min(ww), 540.min(wh));

    let mut wb = WindowBuilder::new()
        .with_title("EvilDuckClip")
        .with_decorations(false)
        .with_transparent(true)
        .with_inner_size(LogicalSize::new(ww, wh))
        .with_min_inner_size(LogicalSize::new(minw, minh));
    if let Some(p) = pos {
        wb = wb.with_position(p);
    }
    let window = match wb.build(&event_loop) {
        Ok(w) => w,
        Err(_) => std::process::exit(2),
    };

    #[cfg(target_os = "linux")]
    {
        use gtk::prelude::*;
        use tao::platform::unix::WindowExtUnix;
        let gw = window.gtk_window();
        gw.set_widget_name("edc");
        gw.set_app_paintable(true);
        if let Some(l) = gdk_pixbuf::PixbufLoader::with_type("png").ok() {
            if l.write(include_bytes!("../icon.png")).is_ok() && l.close().is_ok() {
                if let Some(pb) = l.pixbuf() {
                    gw.set_icon(Some(&pb));
                }
            }
        }
        // start every frame fully transparent so the page's rounded corners show the desktop
        gw.connect_draw(|_, cr| {
            cr.set_operator(cairo::Operator::Clear);
            let _ = cr.paint();
            cr.set_operator(cairo::Operator::Over);
            glib::Propagation::Proceed
        });
        let css = gtk::CssProvider::new();
        let _ = css.load_from_data(b"window#edc{background:transparent;box-shadow:none}");
        gtk::StyleContext::add_provider_for_screen(
            &gdk::Screen::default().unwrap(),
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }

    let builder = WebViewBuilder::new()
        .with_url(url)
        .with_transparent(true)
        .with_background_color((0, 0, 0, 0))
        .with_incognito(true)
        .with_devtools(false)
        .with_hotkeys_zoom(false);
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window.default_vbox().expect("vbox");
        builder.build_gtk(vbox)
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window);
    let webview = match webview {
        Ok(v) => v,
        Err(_) => std::process::exit(2),
    };
    #[cfg(target_os = "linux")]
    {
        // no browser right-click menu
        use wry::WebViewExtUnix;
        use webkit2gtk::WebViewExt;
        webview.webview().connect_context_menu(|_, _, _, _| true);
    }

    let p2 = proxy.clone();
    crate::stdin_lines(move |l| {
        if let Some(c) = parse(&l) {
            let _ = p2.send_event(c);
        }
    });

    let mut maxed = false;
    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        let _keep = &webview;
        match event {
            Event::UserEvent(c) => match c {
                Cmd::Close => {
                    let _ = std::fs::remove_dir_all(&tmp);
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
                let _ = std::fs::remove_dir_all(&tmp);
                std::process::exit(0)
            }
            Event::WindowEvent { event: WindowEvent::Resized(_), .. }
            | Event::WindowEvent { event: WindowEvent::Moved(_), .. } => {
                let m = window.is_maximized();
                if m != maxed {
                    maxed = m;
                    crate::say(if m { "maxed 1" } else { "maxed 0" });
                }
            }
            _ => {}
        }
    })
}
