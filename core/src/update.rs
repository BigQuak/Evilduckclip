//! In-app updater: checks the GitHub releases of the project and swaps the running
//! program for the newest build. Uses the system `curl` (no TLS code in our binary).
use serde_json::{json, Value};
use std::process::{Command, Stdio};
use std::sync::Mutex;

const REPO: &str = "BigQuak/Evilduckclip";
#[cfg(windows)]
const ASSET: &str = "EvilDuckClip-windows.exe";
#[cfg(unix)]
const ASSET: &str = "EvilDuckClip-x86_64.AppImage";

pub fn current_build() -> u32 {
    option_env!("EDC_BUILD").and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

#[derive(Clone, Default)]
struct St {
    state: String, // idle | checking | uptodate | available | downloading | restarting | error
    latest: u32,
    msg: String,
}
static ST: Mutex<Option<St>> = Mutex::new(None);

fn set(state: &str, latest: Option<u32>, msg: &str) {
    let mut g = ST.lock().unwrap();
    let mut s = g.clone().unwrap_or_default();
    s.state = state.into();
    if let Some(l) = latest {
        s.latest = l;
    }
    s.msg = msg.into();
    *g = Some(s);
}

pub fn status() -> Value {
    let s = ST.lock().unwrap().clone().unwrap_or(St { state: "idle".into(), ..Default::default() });
    json!({"state": s.state, "latest": s.latest, "current": current_build(), "msg": s.msg})
}

fn busy() -> bool {
    matches!(ST.lock().unwrap().as_ref().map(|s| s.state.as_str()), Some("checking" | "downloading" | "restarting"))
}

fn curl() -> Command {
    #[cfg(windows)]
    let mut c = Command::new("curl.exe");
    #[cfg(unix)]
    let mut c = Command::new("curl");
    c.args(["-fsSL", "--max-time", "300", "-H", "User-Agent: EvilDuckClip"]);
    crate::plat::clean_env(&mut c);
    crate::plat::hide_window(&mut c);
    c
}

pub fn check() {
    if busy() {
        return;
    }
    set("checking", None, "");
    std::thread::spawn(|| {
        let out = curl().arg(format!("https://api.github.com/repos/{}/releases/latest", REPO)).stderr(Stdio::null()).output();
        let body = match out {
            Ok(o) if o.status.success() => o.stdout,
            _ => return set("error", None, "Could not reach GitHub"),
        };
        let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let n: Option<u32> = v["tag_name"].as_str().and_then(|t| t.strip_prefix("build-")).and_then(|n| n.parse().ok());
        let has_asset = v["assets"].as_array().map_or(false, |a| a.iter().any(|x| x["name"] == ASSET));
        match n {
            Some(n) if has_asset => {
                if current_build() == 0 {
                    set("uptodate", Some(n), &format!("Development build; latest release is build {}", n));
                } else if n > current_build() {
                    set("available", Some(n), "");
                } else {
                    set("uptodate", Some(n), "");
                }
            }
            _ => set("error", None, "No release found"),
        }
    });
}

pub fn apply() {
    if busy() {
        return;
    }
    let latest = ST.lock().unwrap().as_ref().map(|s| s.latest).unwrap_or(0);
    if latest == 0 {
        return set("error", None, "Check for updates first");
    }
    set("downloading", None, "");
    std::thread::spawn(move || match do_apply(latest) {
        Ok(()) => {}
        Err(e) => set("error", None, &e),
    });
}

fn target_path() -> Result<std::path::PathBuf, String> {
    #[cfg(unix)]
    {
        match std::env::var("APPIMAGE") {
            Ok(p) if !p.is_empty() => Ok(p.into()),
            _ => Err("Not running as an AppImage, so it can't update itself".into()),
        }
    }
    #[cfg(windows)]
    {
        std::env::current_exe().map_err(|e| e.to_string())
    }
}

fn do_apply(n: u32) -> Result<(), String> {
    let target = target_path()?;
    let mut tmp = target.clone().into_os_string();
    tmp.push(".new");
    let tmp: std::path::PathBuf = tmp.into();
    let url = format!("https://github.com/{}/releases/download/build-{}/{}", REPO, n, ASSET);
    let st = curl().arg("-o").arg(&tmp).arg(&url).stderr(Stdio::null()).status().map_err(|e| e.to_string())?;
    if !st.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err("Download failed".into());
    }
    // sanity checks: size and executable magic
    let data_ok = (|| {
        use std::io::Read;
        let len = std::fs::metadata(&tmp).ok()?.len();
        let mut m = [0u8; 4];
        std::fs::File::open(&tmp).ok()?.read_exact(&mut m).ok()?;
        let magic = if cfg!(windows) { &m[..2] == b"MZ" } else { &m[..4] == b"\x7fELF" };
        Some(len > 200_000 && len < 100_000_000 && magic)
    })()
    .unwrap_or(false);
    if !data_ok {
        let _ = std::fs::remove_file(&tmp);
        return Err("Downloaded file looks wrong, update cancelled".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
        std::fs::rename(&tmp, &target).map_err(|e| format!("Could not replace the AppImage: {}", e))?;
    }
    #[cfg(windows)]
    {
        let mut old = target.clone().into_os_string();
        old.push(".old");
        let old: std::path::PathBuf = old.into();
        let _ = std::fs::remove_file(&old);
        std::fs::rename(&target, &old).map_err(|e| format!("Could not replace the program: {}", e))?;
        if let Err(e) = std::fs::rename(&tmp, &target) {
            let _ = std::fs::rename(&old, &target);
            return Err(format!("Could not replace the program: {}", e));
        }
    }
    set("restarting", None, "");
    let mut c = Command::new(&target);
    c.env("EDC_DELAY", "1");
    crate::plat::clean_env(&mut c);
    crate::plat::hide_window(&mut c);
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    c.spawn().map_err(|e| format!("Updated, but could not restart: {}", e))?;
    let a = crate::app::app();
    a.stop_all();
    crate::plat::tray_remove();
    std::thread::sleep(std::time::Duration::from_millis(300));
    std::process::exit(0);
}

/// Removes the leftover file from a previous update (Windows keeps the old exe around).
pub fn cleanup() {
    #[cfg(windows)]
    if let Ok(p) = std::env::current_exe() {
        let mut old = p.into_os_string();
        old.push(".old");
        let _ = std::fs::remove_file(old);
    }
}
