//! Global hotkeys. X11: key grabs via x11rb. Wayland: TODO (KDE kglobalaccel / GNOME gsettings / portal live in
//! the Go build); here Wayland sessions get a clear hint to bind `evilduckclip --do <action>` in the desktop's own settings.
use crate::hk::*;
#[cfg(unix)]
use crate::x11::Keys;
#[cfg(unix)]
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(windows)]
#[path = "keys_win.rs"]
mod win;
#[cfg(windows)]
pub use win::{set_mode, start};

/// Something that can register one global key combination (X11 grabs, Win32 RegisterHotKey).
pub trait Grab {
    fn grab_bind(&self, b: &Bind, id: usize) -> bool;
    fn ungrab_all(&self);
}

#[cfg(unix)]
impl Grab for Keys {
    fn grab_bind(&self, b: &Bind, id: usize) -> bool {
        let ks = vk_to_keysym(b.vk);
        ks != 0 && self.grab(ks, x_mods(b.m), id)
    }
    fn ungrab_all(&self) {
        Keys::ungrab_all(self)
    }
}

#[derive(Default, Clone)]
pub struct HkResult {
    pub labels: [String; HK_COUNT],
    pub bad: Vec<String>,
}

#[cfg(unix)]
fn keys_slot() -> &'static Mutex<Option<Arc<Keys>>> {
    static K: OnceLock<Mutex<Option<Arc<Keys>>>> = OnceLock::new();
    K.get_or_init(|| Mutex::new(None))
}

fn labels_of(binds: &[Bind; HK_COUNT], on: &[bool; HK_COUNT]) -> [String; HK_COUNT] {
    std::array::from_fn(|i| if on[i] { binds[i].label.clone() } else { String::new() })
}

fn register<G: Grab>(k: &G, binds: &[Bind; HK_COUNT], on: &[bool; HK_COUNT]) -> Vec<String> {
    let mut bad = vec![];
    for i in 0..HK_COUNT {
        if !on[i] {
            continue;
        }
        if !k.grab_bind(&binds[i], i + 1) {
            bad.push(binds[i].label.clone());
        }
    }
    bad
}

pub fn apply<G: Grab>(k: &G, mode: &str, custom: &[String; HK_COUNT]) -> HkResult {
    k.ungrab_all();
    let all = [true; HK_COUNT];
    match mode {
        "none" => return HkResult::default(),
        "custom" => {
            let mut binds: [Bind; HK_COUNT] = Default::default();
            let mut on = [false; HK_COUNT];
            for i in 0..HK_COUNT {
                if let Some(b) = parse_combo(&custom[i]) {
                    binds[i] = b;
                    on[i] = true;
                }
            }
            return HkResult { labels: labels_of(&binds, &on), bad: register(k, &binds, &on) };
        }
        "quak" | "murphycuteboy" => {
            let binds = preset(mode).unwrap();
            return HkResult { labels: labels_of(&binds, &all), bad: register(k, &binds, &all) };
        }
        _ => {}
    }
    let order: Vec<&str> = if mode == "shadowplay" || mode == "ctrlshift" { vec![mode] } else { vec!["shadowplay", "ctrlshift"] };
    let mut last = HkResult::default();
    for (i, name) in order.iter().enumerate() {
        let binds = preset(name).unwrap();
        let bad = register(k, &binds, &all);
        last = HkResult { labels: labels_of(&binds, &all), bad };
        if last.bad.is_empty() || i == order.len() - 1 {
            return last;
        }
        k.ungrab_all();
    }
    last
}

#[allow(dead_code)]
#[cfg(unix)]
fn wayland_labels_stub(mode: &str, custom: &[String; HK_COUNT]) -> HkResult {
    // TODO(wayland): register through kglobalaccel (KDE), gsettings (GNOME) or the GlobalShortcuts portal, as the Go build does.
    let mut binds: [Bind; HK_COUNT] = Default::default();
    let mut on = [false; HK_COUNT];
    match mode {
        "none" => return HkResult::default(),
        "custom" => {
            for i in 0..HK_COUNT {
                if let Some(b) = parse_combo(&custom[i]) {
                    binds[i] = b;
                    on[i] = true;
                }
            }
        }
        m => {
            binds = preset(if PRESET_NAMES.contains(&m) { m } else { "shadowplay" }).unwrap();
            on = [true; HK_COUNT];
        }
    }
    HkResult { labels: labels_of(&binds, &on), bad: vec![] }
}

#[cfg(unix)]
pub fn start(mode: &str, custom: &[String; HK_COUNT], handler: impl Fn(usize) + Send + 'static) -> HkResult {
    if crate::way::wants_wayland_keys() {
        return crate::way::wayland_hotkeys(mode, custom);
    }
    let Some(k) = Keys::open() else {
        return HkResult { bad: vec!["no X11 display".into()], ..Default::default() };
    };
    let r = apply(&*k, mode, custom);
    k.run(handler);
    *keys_slot().lock().unwrap() = Some(k);
    r
}

#[cfg(unix)]
pub fn set_mode(mode: &str, custom: &[String; HK_COUNT]) -> HkResult {
    if crate::way::wants_wayland_keys() {
        return crate::way::wayland_hotkeys(mode, custom);
    }
    let k = keys_slot().lock().unwrap().clone();
    match k {
        Some(k) => apply(&*k, mode, custom),
        None => HkResult::default(),
    }
}

/// How shortcuts are set up: "" on X11 (grabs), nothing for Wayland in this build.
pub fn status() -> String {
    #[cfg(unix)]
    return crate::way::shortcut_status();
    #[cfg(windows)]
    return String::new();
}

pub fn cmd_hint() -> String {
    let exe = std::env::var("APPIMAGE").ok().filter(|s| !s.is_empty())
        .unwrap_or_else(|| std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_default());
    format!("{} --do save", exe)
}
