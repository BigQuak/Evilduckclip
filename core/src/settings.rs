use crate::hk::{normalize_combo, HK_COUNT};
use crate::names::sanitize_folder;
use crate::plat::home;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;

fn null_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

fn hk_array<'de, D: Deserializer<'de>>(d: D) -> Result<[String; HK_COUNT], D::Error> {
    let v: Vec<String> = null_default(d)?;
    let mut out: [String; HK_COUNT] = Default::default();
    for (i, s) in v.into_iter().take(HK_COUNT).enumerate() {
        out[i] = s;
    }
    Ok(out)
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub fps: i64,
    pub codec: String,
    pub quality: String,
    pub encoder: String,
    pub replay_seconds: i64,
    pub monitor: i64,
    #[serde(deserialize_with = "null_default")]
    pub audio_device: String,
    pub cursor: bool,
    pub sounds: bool,
    pub no_indicator: bool,
    pub output_dir: String,
    pub hotkeys: String,
    #[serde(deserialize_with = "hk_array")]
    pub hotkey_custom: [String; HK_COUNT],
    pub capture: String,
    pub app_folders: bool,
    #[serde(deserialize_with = "null_default")]
    pub aliases: BTreeMap<String, String>,
    #[serde(deserialize_with = "null_default")]
    pub blacklist: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            fps: 60,
            codec: "h264".into(),
            quality: "very_high".into(),
            encoder: "auto".into(),
            replay_seconds: 60,
            monitor: 0,
            audio_device: String::new(),
            cursor: true,
            sounds: true,
            no_indicator: false,
            output_dir: home().join("Videos").join("EvilDuckClip").to_string_lossy().into_owned(),
            hotkeys: "auto".into(),
            hotkey_custom: Default::default(),
            capture: "screen".into(),
            app_folders: true,
            aliases: BTreeMap::new(),
            blacklist: vec![],
        }
    }
}

pub fn clean_blacklist(inp: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = vec![];
    for b in inp {
        let mut b = b.trim().to_string();
        if b.len() > 80 {
            let mut n = 80;
            while !b.is_char_boundary(n) {
                n -= 1;
            }
            b.truncate(n);
        }
        let k = b.to_lowercase();
        if b.is_empty() || seen.contains(&k) || out.len() >= 40 {
            continue;
        }
        seen.insert(k);
        out.push(b);
    }
    out
}

pub fn sanitize(mut s: Settings, monitors: usize) -> Settings {
    let d = Settings::default();
    if s.fps < 15 || s.fps > 240 {
        s.fps = d.fps;
    }
    if !["h264", "hevc", "av1"].contains(&s.codec.as_str()) {
        s.codec = d.codec.clone();
    }
    if !["medium", "high", "very_high", "ultra"].contains(&s.quality.as_str()) {
        s.quality = d.quality.clone();
    }
    if !["auto", "nvenc", "amf", "qsv", "vaapi", "cpu"].contains(&s.encoder.as_str()) {
        s.encoder = d.encoder.clone();
    }
    if s.replay_seconds < 10 || s.replay_seconds > 3600 {
        s.replay_seconds = d.replay_seconds;
    }
    if s.monitor < 0 || s.monitor as usize >= monitors {
        s.monitor = 0;
    }
    if !["screen", "game"].contains(&s.capture.as_str()) {
        s.capture = d.capture.clone();
    }
    if !["auto", "shadowplay", "ctrlshift", "quak", "murphycuteboy", "custom"].contains(&s.hotkeys.as_str()) {
        s.hotkeys = d.hotkeys.clone();
    }
    for c in s.hotkey_custom.iter_mut() {
        *c = normalize_combo(c);
    }
    if s.hotkey_custom[0].is_empty() {
        s.hotkey_custom[0] = "Ctrl+Shift+F8".into(); // the overlay key is the way back to this window
    }
    let mut clean = BTreeMap::new();
    for (k, v) in &s.aliases {
        let (k, v) = (k.trim().to_lowercase(), sanitize_folder(v));
        if !k.is_empty() && !v.is_empty() && clean.len() < 200 {
            clean.insert(k, v);
        }
    }
    s.aliases = clean;
    s.blacklist = clean_blacklist(&s.blacklist);
    if s.output_dir.trim().is_empty() {
        s.output_dir = d.output_dir;
    }
    s
}

pub fn quality_value(q: &str) -> &'static str {
    match q {
        "medium" => "30",
        "high" => "26",
        "ultra" => "19",
        _ => "23",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_bounds() {
        let mut s = Settings::default();
        s.fps = 5;
        s.codec = "x".into();
        s.monitor = 3;
        s.hotkey_custom[1] = "ctrl+shift+f9".into();
        s.blacklist = vec!["Discord".into(), "discord".into(), " ".into()];
        let s = sanitize(s, 1);
        assert_eq!(s.fps, 60);
        assert_eq!(s.codec, "h264");
        assert_eq!(s.monitor, 0);
        assert_eq!(s.hotkey_custom[0], "Ctrl+Shift+F8");
        assert_eq!(s.hotkey_custom[1], "Ctrl+Shift+F9");
        assert_eq!(s.blacklist, vec!["Discord".to_string()]);
    }

    #[test]
    fn json_roundtrip_and_nulls() {
        let s: Settings = serde_json::from_str(r#"{"fps":30,"aliases":null,"blacklist":null,"hotkeyCustom":["a"]}"#).unwrap();
        assert_eq!(s.fps, 30);
        assert_eq!(s.hotkey_custom[0], "a");
        let j = serde_json::to_value(Settings::default()).unwrap();
        assert!(j.get("replaySeconds").is_some() && j.get("hotkeyCustom").unwrap().as_array().unwrap().len() == 5);
    }
}
