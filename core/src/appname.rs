//! Folder names for clips, derived from the program in front.
use std::collections::HashMap;

pub const DESKTOP: &str = "Desktop";

pub const SHELL_PROCS: &[&str] = &[
    "explorer.exe", "searchhost.exe", "searchapp.exe", "startmenuexperiencehost.exe", "shellexperiencehost.exe",
    "lockapp.exe", "textinputhost.exe", "applicationframehost.exe",
    "gnome-shell", "plasmashell", "xfdesktop", "xfce4-panel", "cinnamon", "mate-panel", "budgie-panel", "budgie-wm",
    "pcmanfm", "pcmanfm-qt", "lxqt-panel", "lxpanel", "kwin_x11", "kdesktop", "nemo-desktop", "caja",
    "gnome-session-binary", "xorg", "xwayland", "ibus-ui-gtk3", "mutter", "conky",
];

const GENERIC: &[&str] = &["operating system", "unreal engine", "unity", "microsoft windows", "java(tm)", "electron"];

const KNOWN: &[(&str, bool, &str)] = &[
    ("fortnite", false, "Fortnite"), ("valorant", false, "VALORANT"), ("cs2", true, "Counter-Strike 2"),
    ("csgo", true, "Counter-Strike GO"), ("rocketleague", false, "Rocket League"), ("robloxplayer", false, "Roblox"),
    ("leagueoflegends", false, "League of Legends"), ("r5apex", false, "Apex Legends"),
    ("apexlegends", false, "Apex Legends"), ("overwatch", false, "Overwatch"), ("gta5", true, "Grand Theft Auto V"),
    ("minecraft", false, "Minecraft"),
];

pub fn win_base(p: &str) -> &str {
    match p.rfind(|c| c == '/' || c == '\\') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

fn is_generic(s: &str) -> bool {
    let l = s.to_lowercase();
    GENERIC.iter().any(|g| l.contains(g))
}

pub fn sanitize_folder(s: &str) -> String {
    let kept: String = s.chars().filter(|&r| (r as u32) >= 32 && !"<>:\"/\\|?*".contains(r)).collect();
    let mut out = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    out = out.trim_end_matches(|c| c == '.' || c == ' ').to_string();
    if out.chars().count() > 60 {
        out = out.chars().take(60).collect::<String>().trim_end_matches(|c| c == '.' || c == ' ').to_string();
    }
    let l = out.to_lowercase();
    let b = l.as_bytes();
    if ["con", "prn", "aux", "nul"].contains(&l.as_str())
        || (l.len() == 4 && (l.starts_with("com") || l.starts_with("lpt")) && b[3].is_ascii_digit())
    {
        out.push('_');
    }
    out
}

fn strip_stem_suffix(stem: &str) -> String {
    let l = stem.to_lowercase();
    for suf in ["win64", "win32", "x64", "x86", "shipping", "client"] {
        if l.ends_with(suf) && l.len() > suf.len() {
            let cut = l.len() - suf.len() - 1;
            if let Some(c) = l.as_bytes().get(cut) {
                if *c == b'-' || *c == b'_' || *c == b' ' {
                    return stem[..cut].to_string();
                }
            }
        }
    }
    stem.to_string()
}

pub fn app_folder_name(exe_path: &str, product: &str, desc: &str, aliases: &HashMap<String, String>) -> String {
    if exe_path.is_empty() {
        return DESKTOP.into();
    }
    let file = win_base(exe_path);
    let key = file.to_lowercase();
    if let Some(a) = aliases.get(&key) {
        let v = sanitize_folder(a);
        if !v.is_empty() {
            return v;
        }
    }
    if SHELL_PROCS.contains(&key.as_str()) {
        return DESKTOP.into();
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
    for (k, exact, name) in KNOWN {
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
        v
    } else {
        DESKTOP.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders() {
        let none = HashMap::new();
        assert_eq!(app_folder_name("/usr/bin/firefox", "Firefox", "", &none), "Firefox");
        assert_eq!(app_folder_name("C:\\g\\FortniteClient-Win64-Shipping.exe", "", "", &none), "Fortnite");
        assert_eq!(app_folder_name("/usr/bin/plasmashell", "", "", &none), "Desktop");
        assert_eq!(app_folder_name("", "", "", &none), "Desktop");
        assert_eq!(app_folder_name("/x/mygame_x64", "Unity", "", &none), "mygame");
        let mut al = HashMap::new();
        al.insert("firefox".to_string(), "Web".to_string());
        assert_eq!(app_folder_name("/usr/bin/firefox", "Firefox", "", &al), "Web");
        assert_eq!(sanitize_folder("a:b/c  d. "), "abc d");
        assert_eq!(sanitize_folder("con"), "con_");
    }
}
