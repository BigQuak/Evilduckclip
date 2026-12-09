//! X11 queries (foreground window, screens) and global key grabs through x11rb (pure Rust, no libX11).
use std::sync::Mutex;
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::*;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

pub struct Query {
    conn: RustConnection,
    root: Window,
    a_active: Atom,
    a_pid: Atom,
    scr_w: u16,
    scr_h: u16,
}

pub struct Active {
    pub win: u32,
    pub pid: i32,
    pub class: String,
}

impl Query {
    pub fn open() -> Option<Query> {
        let (conn, n) = RustConnection::connect(None).ok()?;
        let scr = &conn.setup().roots[n];
        let (root, scr_w, scr_h) = (scr.root, scr.width_in_pixels, scr.height_in_pixels);
        let a_active = conn.intern_atom(true, b"_NET_ACTIVE_WINDOW").ok()?.reply().ok()?.atom;
        let a_pid = conn.intern_atom(true, b"_NET_WM_PID").ok()?.reply().ok()?.atom;
        Some(Query { conn, root, a_active, a_pid, scr_w, scr_h })
    }

    pub fn active(&self) -> Option<Active> {
        if self.a_active == 0 {
            return None;
        }
        let r = self.conn.get_property(false, self.root, self.a_active, AtomEnum::WINDOW, 0, 1).ok()?.reply().ok()?;
        let win = r.value32()?.next()?;
        if win == 0 {
            return None;
        }
        let mut pid = 0;
        if self.a_pid != 0 {
            if let Some(r) = self.conn.get_property(false, win, self.a_pid, AtomEnum::CARDINAL, 0, 1).ok().and_then(|c| c.reply().ok()) {
                if let Some(mut v) = r.value32() {
                    pid = v.next().unwrap_or(0) as i32;
                }
            }
        }
        let mut class = String::new();
        if let Some(r) = self.conn.get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64).ok().and_then(|c| c.reply().ok()) {
            // two NUL separated strings: instance, class
            let parts: Vec<&[u8]> = r.value.split(|b| *b == 0).collect();
            if parts.len() >= 2 {
                class = String::from_utf8_lossy(parts[1]).to_string();
            }
        }
        Some(Active { win, pid, class })
    }

    /// Client area of a window in screen coordinates (only if it is on screen).
    pub fn region(&self, win: u32) -> Option<(i32, i32, i32, i32)> {
        let at = self.conn.get_window_attributes(win).ok()?.reply().ok()?;
        if at.map_state != MapState::VIEWABLE {
            return None;
        }
        let g = self.conn.get_geometry(win).ok()?.reply().ok()?;
        let t = self.conn.translate_coordinates(win, self.root, 0, 0).ok()?.reply().ok()?;
        Some((t.dst_x as i32, t.dst_y as i32, g.width as i32, g.height as i32))
    }

    /// (x, y, w, h, connector name)
    pub fn monitors(&self) -> Vec<(i32, i32, i32, i32, String)> {
        let mut out = vec![];
        if let Some(r) = self.conn.randr_get_monitors(self.root, true).ok().and_then(|c| c.reply().ok()) {
            for m in r.monitors {
                let name = if m.name != 0 {
                    self.conn.get_atom_name(m.name).ok().and_then(|c| c.reply().ok()).map(|r| String::from_utf8_lossy(&r.name).to_string()).unwrap_or_default()
                } else {
                    String::new()
                };
                out.push((m.x as i32, m.y as i32, m.width as i32, m.height as i32, name));
            }
        }
        if out.is_empty() {
            out.push((0, 0, self.scr_w as i32, self.scr_h as i32, String::new()));
        }
        out
    }
}

/// Global key grabs on the root window. Events are read on a thread of their own.
pub struct Keys {
    conn: RustConnection,
    root: Window,
    min_kc: u8,
    per: u8,
    syms: Vec<u32>,
    grabs: Mutex<Vec<(u8, u16, usize)>>, // keycode, state, action id
}

impl Keys {
    pub fn open() -> Option<std::sync::Arc<Keys>> {
        let (conn, n) = RustConnection::connect(None).ok()?;
        let setup = conn.setup();
        let root = setup.roots[n].root;
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let m = conn.get_keyboard_mapping(min, max - min + 1).ok()?.reply().ok()?;
        Some(std::sync::Arc::new(Keys { conn, root, min_kc: min, per: m.keysyms_per_keycode, syms: m.keysyms, grabs: Mutex::new(vec![]) }))
    }

    pub fn keycode(&self, keysym: u32) -> u8 {
        if keysym == 0 || self.per == 0 {
            return 0;
        }
        for (i, chunk) in self.syms.chunks(self.per as usize).enumerate() {
            if chunk.iter().take(2).any(|s| *s == keysym) {
                return self.min_kc.wrapping_add(i as u8);
            }
        }
        0
    }

    pub fn ungrab_all(&self) {
        let _ = self.conn.ungrab_key(0, self.root, ModMask::ANY);
        self.sync();
        self.grabs.lock().unwrap().clear();
    }

    /// Grabs the key with every combination of Caps Lock / Num Lock. Returns false when the key is taken.
    pub fn grab(&self, keysym: u32, mods: u16, id: usize) -> bool {
        let kc = self.keycode(keysym);
        if kc == 0 {
            return false;
        }
        let locks = [0u16, 2, 16, 2 | 16];
        let mut ok = true;
        for l in locks {
            let c = self.conn.grab_key(false, self.root, ModMask::from(mods | l), kc, GrabMode::ASYNC, GrabMode::ASYNC);
            match c {
                Ok(cookie) => {
                    if cookie.check().is_err() {
                        ok = false;
                    }
                }
                Err(_) => ok = false,
            }
        }
        if !ok {
            for l in locks {
                let _ = self.conn.ungrab_key(kc, self.root, ModMask::from(mods | l));
            }
            self.sync();
            return false;
        }
        self.grabs.lock().unwrap().push((kc, mods, id));
        true
    }

    /// Blocks forever, calling `f(action id)` for each grabbed key press.
    pub fn run(self: &std::sync::Arc<Self>, f: impl Fn(usize) + Send + 'static) {
        let me = self.clone();
        std::thread::Builder::new().stack_size(256 * 1024).spawn(move || {
            let mut last = std::time::Instant::now() - std::time::Duration::from_secs(10);
            loop {
                match me.conn.wait_for_event() {
                    Ok(Event::KeyPress(ev)) => {
                        let st = u16::from(ev.state) & !(2 | 16);
                        let hit = me.grabs.lock().unwrap().iter().find(|g| g.0 == ev.detail && g.1 == st).map(|g| g.2);
                        if let Some(id) = hit {
                            if last.elapsed() > std::time::Duration::from_millis(250) {
                                last = std::time::Instant::now();
                                f(id);
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        }).ok();
    }
}

impl Keys {
    fn sync(&self) {
        if let Ok(c) = self.conn.get_input_focus() {
            let _ = c.reply();
        }
    }
}
