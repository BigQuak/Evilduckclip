//! Folder names for the program in front (port of appname.go).
use std::collections::HashMap;

pub const DESKTOP_NAME: &str = "Desktop";

const SHELL_EXES: &[&str] = &[
    "explorer.exe", "searchhost.exe", "searchapp.exe", "startmenuexperiencehost.exe", "shellexperiencehost.exe",
    "lockapp.exe", "textinputhost.exe", "applicationframehost.exe",
    // Linux desktop shells
    "gnome-shell", "plasmashell", "xfdesktop", "xfce4-panel", "cinnamon", "mate-panel", "budgie-panel", "budgie-wm",
    "pcmanfm", "pcmanfm-qt", "lxqt-panel", "lxpanel", "kwin_x11", "kdesktop", "nemo-desktop", "caja",
    "gnome-session-binary", "xorg", "xwayland", "ibus-ui-gtk3", "mutter", "conky",
];

const GENERIC: &[&str] = &["operating system", "unreal engine", "unity", "microsoft windows", "java(tm)", "electron"];

/// (key, exact, name)
const KNOWN_GAMES: &[(&str, bool, &str)] = &[
    ("fortnite", false, "Fortnite"),
    ("valorant", false, "VALORANT"),
    ("cs2", true, "Counter-Strike 2"),
    ("csgo", true, "Counter-Strike GO"),
    ("rocketleague", false, "Rocket League"),
    ("robloxplayer", false, "Roblox"),
    ("leagueoflegends", false, "League of Legends"),
    ("r5apex", false, "Apex Legends"),
    ("apexlegends", false, "Apex Legends"),
    ("overwatch", false, "Overwatch"),
    ("gta5", true, "Grand Theft Auto V"),
    ("minecraft", false, "Minecraft"),
];

pub fn win_base(p: &str) -> &str {
    match p.rfind(['\\', '/']) {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

fn is_generic(s: &str) -> bool {
    let l = s.to_lowercase();
    GENERIC.iter().any(|g| l.contains(g))
}

pub fn sanitize_folder(s: &str) -> String {
    let mut b = String::new();
    for r in s.chars() {
        if (r as u32) < 32 || "<>:\"/\\|?*".contains(r) {
            continue;
        }
        b.push(r);
    }
    let collapsed = b.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = collapsed.trim_end_matches(['.', ' ']).to_string();
    if out.chars().count() > 60 {
        out = out.chars().take(60).collect::<String>().trim_end_matches(['.', ' ']).to_string();
    }
    let l = out.to_lowercase();
    let bytes = l.as_bytes();
    if ["con", "prn", "aux", "nul"].contains(&l.as_str())
        || (bytes.len() == 4 && (l.starts_with("com") || l.starts_with("lpt")) && bytes[3].is_ascii_digit())
    {
        out.push('_');
    }
    out
}

fn strip_stem_suffix(stem: &str) -> String {
    let l = stem.to_lowercase();
    for suf in ["win64", "win32", "x64", "x86", "shipping", "client"] {
        if l.len() > suf.len() + 1 && l.ends_with(suf) {
            let sep = l.as_bytes()[l.len() - suf.len() - 1];
            if sep == b'-' || sep == b'_' || sep == b' ' {
                // ASCII separators and suffixes: byte offsets are char boundaries in the original too
                // as long as to_lowercase did not change lengths; fall back to chars to be safe.
                let n = stem.chars().count() - suf.chars().count() - 1;
                return stem.chars().take(n).collect();
            }
        }
    }
    stem.to_string()
}

pub fn app_folder_name(exe_path: &str, product: &str, desc: &str, aliases: &HashMap<String, String>) -> String {
    if exe_path.is_empty() {
        return DESKTOP_NAME.into();
    }
    let file = win_base(exe_path);
    let key = file.to_lowercase();
    if let Some(v) = aliases.get(&key) {
        let v = sanitize_folder(v);
        if !v.is_empty() {
            return v;
        }
    }
    if SHELL_EXES.contains(&key.as_str()) {
        return DESKTOP_NAME.into();
    }
    let mut stem = match file.rfind('.') {
        Some(i) if i > 0 => file[..i].to_string(),
        _ => file.to_string(),
    };
    loop {
        let n = strip_stem_suffix(&stem);
        if n == stem || n.is_empty() {
            break;
        }
        stem = n;
    }
    let ls = stem.to_lowercase();
    for (k, exact, name) in KNOWN_GAMES {
        if (*exact && ls == *k) || (!*exact && ls.contains(k)) {
            return name.to_string();
        }
    }
    for c in [product, desc] {
        let c = c.trim();
        if !c.is_empty() && !is_generic(c) {
            let v = sanitize_folder(c);
            if !v.is_empty() {
                return v;
            }
        }
    }
    let v = sanitize_folder(&stem);
    if !v.is_empty() {
        return v;
    }
    DESKTOP_NAME.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders() {
        let none = HashMap::new();
        assert_eq!(app_folder_name("/usr/bin/FortniteClient-Win64-Shipping.exe", "", "", &none), "Fortnite");
        assert_eq!(app_folder_name("/usr/bin/cs2", "", "", &none), "Counter-Strike 2");
        assert_eq!(app_folder_name("/usr/bin/gnome-shell", "", "", &none), "Desktop");
        assert_eq!(app_folder_name("/opt/x/Game-Win64-Shipping", "", "", &none), "Game");
        assert_eq!(app_folder_name("/usr/bin/foo", "My: Game?", "", &none), "My Game");
        let mut al = HashMap::new();
        al.insert("foo".to_string(), "Custom".to_string());
        assert_eq!(app_folder_name("/usr/bin/foo", "x", "", &al), "Custom");
        assert_eq!(sanitize_folder("con"), "con_");
        assert_eq!(sanitize_folder("a<b>c  d. "), "abc d");
    }
}
