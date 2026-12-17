#![cfg_attr(windows, windows_subsystem = "windows")]
mod app;
mod engine;
mod appname;
mod clip;
mod hk;
mod http;
mod keys;
mod update;
#[cfg(unix)]
mod plat;
#[cfg(windows)]
#[path = "plat_win.rs"]
mod plat;
#[cfg(windows)]
mod toast_win;
#[cfg(windows)]
mod tray_win;
#[cfg(unix)]
mod way;
#[cfg(windows)]
#[path = "way_win.rs"]
mod way;
#[cfg(unix)]
mod x11;

use std::net::TcpListener;
use std::time::Duration;

fn main() {
    // glibc gives every thread its own memory pool, which multiplied the memory use of the capture/encode threads; two pools and
    // prompt returning of freed memory keep the background program small
    #[cfg(target_os = "linux")]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 128 * 1024);
    }
    // glibc keeps a separate memory pool per thread and hands memory back late; with capture, encoder and audio threads that
    // adds up to hundreds of MB. Two pools and eager trimming keep the background program small.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 128 * 1024);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if std::env::var("EDC_DELAY").is_ok() {
        // started by the updater: let the old copy finish exiting first
        std::env::remove_var("EDC_DELAY");
        std::thread::sleep(Duration::from_millis(1800));
    }
    update::cleanup();
    if args.len() >= 2 && args[0] == "--do" {
        let ok = http::client("POST", &format!("/api/do?a={}", args[1]), Duration::from_secs(5)).is_some();
        if !ok {
            eprintln!("EvilDuckClip is not running");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(windows)]
    {
        plat::enable_dpi_aware();
        if args.len() >= 4 && args[0] == "--ui" {
            evilduckclip_gui::run_ui(args.clone());
            std::process::exit(0);
        }
        if args.len() >= 3 && args[0] == "--toast" {
            toast_win::run(&args[1], &args[2]);
        }
    }
    if args.first().map(|s| s.as_str()) == Some("--mux-annexb") {
        std::process::exit(engine::mp4::dev_main(&args[1..]));
    }
    #[cfg(target_os = "linux")]
    if args.first().map(|s| s.as_str()) == Some("--sw") {
        // developer tool: --sw jpeg IN OUT AT W | --sw trim IN OUT START END KBPS
        let a = &args[1..];
        let f = |i: usize| a.get(i).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
        let t0 = std::time::Instant::now();
        let r = match a.first().map(|s| s.as_str()) {
            Some("jpeg") => engine::sw::frame_jpeg(std::path::Path::new(&a[1]), f(3), f(4) as u32).and_then(|b| std::fs::write(&a[2], b).map_err(|e| e.to_string())),
            Some("trim") => engine::sw::trim_precise(std::path::Path::new(&a[1]), std::path::Path::new(&a[2]), f(3), f(4), (f(5) * 1000.0) as u32),
            _ => Err("usage".into()),
        };
        println!("{:?} in {:.2}s", r, t0.elapsed().as_secs_f64());
        std::process::exit(if r.is_ok() { 0 } else { 1 });
    }
    if args.first().map(|s| s.as_str()) == Some("--mp4") {
        std::process::exit(engine::mp4r::dev_main(&args[1..]));
    }
    if args.first().map(|s| s.as_str()) == Some("--pwcap") {
        way::pwcap_main(&args[1..]);
    }
    if args.first().map(|s| s.as_str()) == Some("--version") {
        println!("{}", app::VERSION);
        return;
    }
    let mut ln = TcpListener::bind(app::LISTEN);
    if ln.is_err() && http::take_over() {
        for _ in 0..25 {
            if ln.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
            ln = TcpListener::bind(app::LISTEN);
        }
    }
    let ln = match ln {
        Ok(l) => l,
        Err(_) => {
            // Same version already running: ask it to show its window.
            let _ = http::client("POST", "/api/show", Duration::from_secs(5));
            return;
        }
    };
    #[cfg(unix)]
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        eprintln!("EvilDuckClip: no graphical display found (DISPLAY is not set)");
        std::process::exit(1);
    }
    if way::wants_wayland_keys() {
        way::loop_start(); // shortcut presses and portal replies arrive on a GLib main loop
    }
    let a = app::init_app();
    plat::reap_strays(&a.seg_dir.to_string_lossy());
    let (mode, custom) = {
        let g = a.m.lock().unwrap();
        (g.settings.hotkeys.clone(), g.settings.hotkey_custom.clone())
    };
    let res = keys::start(&mode, &custom, |id| app::app().on_hotkey(id));
    {
        let mut g = a.m.lock().unwrap();
        g.hotkey_bad = res.bad;
        g.hotkey_labs = res.labels;
    }
    std::thread::Builder::new().stack_size(256 * 1024).spawn(move || http::serve(ln)).ok();
    std::thread::Builder::new().stack_size(256 * 1024).spawn(|| app::app().track_foreground()).ok();
    plat::tray_start();
    let startup = args.iter().any(|x| x == "--startup");
    if startup {
        std::thread::sleep(Duration::from_secs(6)); // let the desktop and graphics driver finish starting
    }
    a.auto_start_replay();
    if !(startup && plat::tray_available()) {
        a.show_ui(); // a login start with a tray icon stays hidden in the tray
    }
    loop {
        std::thread::park();
    }
}
