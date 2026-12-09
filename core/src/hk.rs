//! Hotkey names, combos and presets (Windows virtual-key codes are the common currency, as in the Go build).
pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CTRL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;
pub const HK_COUNT: usize = 5;

pub const HK_OVERLAY: usize = 1;
pub const HK_RECORD: usize = 2;
pub const HK_SAVE: usize = 3;
pub const HK_SHOT: usize = 4;
pub const HK_REPLAY: usize = 5;

#[derive(Clone, Debug, Default)]
pub struct Bind {
    pub m: u32,
    pub vk: u32,
    pub label: String,
}

pub const NAMED_KEYS: &[(&str, u32)] = &[
    ("Backspace", 0x08), ("Tab", 0x09), ("Enter", 0x0D), ("Pause", 0x13), ("CapsLock", 0x14),
    ("Space", 0x20), ("PageUp", 0x21), ("PageDown", 0x22), ("End", 0x23), ("Home", 0x24),
    ("Left", 0x25), ("Up", 0x26), ("Right", 0x27), ("Down", 0x28),
    ("PrintScreen", 0x2C), ("Insert", 0x2D), ("Delete", 0x2E), ("Menu", 0x5D),
    ("NumMul", 0x6A), ("NumPlus", 0x6B), ("NumMinus", 0x6D), ("NumDot", 0x6E), ("NumDiv", 0x6F),
    ("NumLock", 0x90), ("ScrollLock", 0x91),
    ("Semicolon", 0xBA), ("Equals", 0xBB), ("Comma", 0xBC), ("Minus", 0xBD), ("Period", 0xBE), ("Slash", 0xBF),
    ("Backtick", 0xC0), ("LeftBracket", 0xDB), ("Backslash", 0xDC), ("RightBracket", 0xDD), ("Quote", 0xDE),
];

pub fn key_vk(name: &str) -> Option<(u32, String)> {
    let n = name.trim();
    if n.is_empty() {
        return None;
    }
    let b = n.as_bytes();
    if n.chars().count() == 1 {
        let c = n.to_ascii_uppercase().as_bytes()[0];
        if c.is_ascii_uppercase() || c.is_ascii_digit() {
            return Some((c as u32, (c as char).to_string()));
        }
        return None;
    }
    if (b[0] == b'F' || b[0] == b'f') && n.len() <= 3 {
        if let Ok(k) = n[1..].parse::<u32>() {
            if (1..=24).contains(&k) {
                return Some((0x70 + k - 1, format!("F{}", k)));
            }
        }
    }
    if n.len() == 4 && n[..3].eq_ignore_ascii_case("Num") && b[3].is_ascii_digit() {
        return Some((0x60 + (b[3] - b'0') as u32, format!("Num{}", b[3] as char)));
    }
    for (canon, vk) in NAMED_KEYS {
        if canon.eq_ignore_ascii_case(n) {
            return Some((*vk, canon.to_string()));
        }
    }
    None
}

pub fn parse_combo(s: &str) -> Option<Bind> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut m = 0;
    let mut key = String::new();
    for tok in s.split('+') {
        match tok.trim().to_lowercase().as_str() {
            "ctrl" | "control" => m |= MOD_CTRL,
            "alt" => m |= MOD_ALT,
            "shift" => m |= MOD_SHIFT,
            "win" | "windows" | "meta" => m |= MOD_WIN,
            _ => {
                if !key.is_empty() {
                    return None;
                }
                key = tok.to_string();
            }
        }
    }
    let (vk, canon) = key_vk(&key)?;
    let mut parts: Vec<String> = vec![];
    if m & MOD_CTRL != 0 { parts.push("Ctrl".into()); }
    if m & MOD_ALT != 0 { parts.push("Alt".into()); }
    if m & MOD_SHIFT != 0 { parts.push("Shift".into()); }
    if m & MOD_WIN != 0 { parts.push("Win".into()); }
    parts.push(canon);
    Some(Bind { m, vk, label: parts.join("+") })
}

pub fn normalize_combo(s: &str) -> String {
    parse_combo(s).map(|b| b.label).unwrap_or_default()
}

fn b(m: u32, vk: u32, l: &str) -> Bind {
    Bind { m, vk, label: l.to_string() }
}

fn mk_preset(prefix: &str, m: u32, vks: [u32; 5], names: [&str; 5], extra: [u32; 5]) -> [Bind; 5] {
    std::array::from_fn(|i| {
        let mm = m | extra[i];
        let mut p = prefix.to_string();
        if extra[i] & MOD_SHIFT != 0 && m & MOD_SHIFT == 0 {
            p += "Shift+";
        }
        b(mm, vks[i], &format!("{}{}", p, names[i]))
    })
}

pub fn preset(name: &str) -> Option<[Bind; 5]> {
    match name {
        "quak" => Some([
            b(MOD_CTRL, 0x5A, "Ctrl+Z"), b(MOD_ALT, 0x78, "Alt+F9"), b(MOD_ALT | MOD_SHIFT, 0x53, "Alt+Shift+S"),
            b(MOD_ALT, 0x70, "Alt+F1"), b(MOD_ALT | MOD_SHIFT, 0x79, "Alt+Shift+F10"),
        ]),
        // "Murphycuteboy": = saves the replay, Ctrl+Z shows/hides the overlay
        "murphycuteboy" => Some([
            b(MOD_CTRL, 0x5A, "Ctrl+Z"), b(MOD_ALT, 0x78, "Alt+F9"), b(0, 0xBB, "Equals"),
            b(MOD_ALT, 0x70, "Alt+F1"), b(MOD_ALT | MOD_SHIFT, 0x79, "Alt+Shift+F10"),
        ]),
        "shadowplay" => Some(mk_preset("Alt+", MOD_ALT, [0x5A, 0x78, 0x79, 0x70, 0x79], ["Z", "F9", "F10", "F1", "F10"], [0, 0, 0, 0, MOD_SHIFT])),
        "ctrlshift" => Some(mk_preset("Ctrl+Shift+", MOD_CTRL | MOD_SHIFT, [0x77, 0x78, 0x79, 0x7A, 0x7B], ["F8", "F9", "F10", "F11", "F12"], [0; 5])),
        _ => None,
    }
}

pub const PRESET_NAMES: [&str; 4] = ["quak", "murphycuteboy", "shadowplay", "ctrlshift"];

/// Windows virtual-key code -> X11 keysym.
pub fn vk_to_keysym(vk: u32) -> u32 {
    match vk {
        0x41..=0x5A => vk + 0x20,
        0x30..=0x39 => vk,
        0x70..=0x87 => 0xffbe + (vk - 0x70),
        0x60..=0x69 => 0xffb0 + (vk - 0x60),
        0x08 => 0xff08, 0x09 => 0xff09, 0x0D => 0xff0d, 0x13 => 0xff13, 0x14 => 0xffe5, 0x20 => 0x20,
        0x21 => 0xff55, 0x22 => 0xff56, 0x23 => 0xff57, 0x24 => 0xff50, 0x25 => 0xff51, 0x26 => 0xff52,
        0x27 => 0xff53, 0x28 => 0xff54, 0x2C => 0xff61, 0x2D => 0xff63, 0x2E => 0xffff, 0x5D => 0xff67,
        0x6A => 0xffaa, 0x6B => 0xffab, 0x6D => 0xffad, 0x6E => 0xffae, 0x6F => 0xffaf, 0x90 => 0xff7f,
        0x91 => 0xff14, 0xBA => 0x3b, 0xBB => 0x3d, 0xBC => 0x2c, 0xBD => 0x2d, 0xBE => 0x2e, 0xBF => 0x2f,
        0xC0 => 0x60, 0xDB => 0x5b, 0xDC => 0x5c, 0xDD => 0x5d, 0xDE => 0x27,
        _ => 0,
    }
}

/// Windows modifier flags -> X11 modifier mask.
pub fn x_mods(m: u32) -> u16 {
    let mut r = 0u16;
    if m & MOD_SHIFT != 0 { r |= 1; }
    if m & MOD_CTRL != 0 { r |= 4; }
    if m & MOD_ALT != 0 { r |= 8; }
    if m & MOD_WIN != 0 { r |= 64; }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        let good = [
            ("ctrl+shift+f9", "Ctrl+Shift+F9"), ("Shift+Ctrl+K", "Ctrl+Shift+K"), ("alt+z", "Alt+Z"),
            ("F9", "F9"), ("Ctrl+Alt+Delete", "Ctrl+Alt+Delete"), (" ctrl + 5 ", "Ctrl+5"), ("Ctrl+pageup", "Ctrl+PageUp"),
            ("F24", "F24"), ("Z", "Z"), ("5", "5"), ("Space", "Space"), ("Tab", "Tab"), ("Enter", "Enter"), ("Backtick", "Backtick"),
            ("Num0", "Num0"), ("num7", "Num7"), ("NumPlus", "NumPlus"), ("Semicolon", "Semicolon"),
            ("Win+Shift+S", "Shift+Win+S"), ("meta+x", "Win+X"), ("Ctrl+Slash", "Ctrl+Slash"), ("PrintScreen", "PrintScreen"),
        ];
        for (i, w) in good {
            assert_eq!(normalize_combo(i), w, "{}", i);
        }
        for i in ["", "Ctrl", "Ctrl+", "Ctrl+Shift", "Ctrl+A+B", "Ctrl+F25", "Num10", "Foo", "Ctrl+Bar", "+", "Ctrl++"] {
            assert_eq!(normalize_combo(i), "", "{}", i);
        }
        let x = parse_combo("Ctrl+Shift+F9").unwrap();
        assert_eq!((x.m, x.vk), (MOD_CTRL | MOD_SHIFT, 0x78));
        let z = parse_combo("z").unwrap();
        assert_eq!((z.m, z.vk), (0, 0x5A));
        assert_eq!(parse_combo("Num3").unwrap().vk, 0x63);
        for (canon, _) in NAMED_KEYS {
            assert_eq!(&normalize_combo(canon), canon);
        }
    }

    #[test]
    fn presets() {
        for name in PRESET_NAMES {
            let set = preset(name).unwrap();
            let mut seen = std::collections::HashSet::new();
            for (i, x) in set.iter().enumerate() {
                assert!(x.vk != 0 && !x.label.is_empty(), "{}[{}]", name, i);
                assert!(seen.insert(x.label.clone()), "{} dup {}", name, x.label);
                assert_eq!(normalize_combo(&x.label), x.label);
            }
        }
        assert_eq!(preset("shadowplay").unwrap()[4].label, "Alt+Shift+F10");
        assert_eq!(preset("ctrlshift").unwrap()[4].label, "Ctrl+Shift+F12");
    }
}
