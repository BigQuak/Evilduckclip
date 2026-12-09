# EvilDuckClip Rust rewrite (4.2.0, Linux X11 + Wayland)

Layout: `core/` = daemon (`evilduckclip`), `ui/` = window helper (`evilduckclip-ui`). Same HTTP API and same `index.html` as the Go 4.1 build.
Deps (daemon): serde, serde_json, libc, x11rb (core + randr). No tokio, no HTTP crate (hand-rolled loopback server), no TLS.

## Ported (tested under Xvfb :97 + openbox, software x264)
- Settings load/sanitize/save, presets (quak/shadowplay/ctrlshift/custom), combo parsing (unit tests ported).
- HTTP routes: / /api/state /api/devices /api/delete /api/recent /api/settings /api/replay/{start,stop,save} /api/record/{start,stop}
  /api/screenshot /api/clear-error /api/install-ffmpeg /api/hotkeys/{pause,resume} /api/show /api/do /api/open-folder /api/open /api/alias
  /clip (Range) /api/clipinfo /api/trim /api/window /duck.png /api/quit; Host check, X-GSR check, token on /clip + clipinfo, path traversal refused.
- ffmpeg: encoder probing (nvenc/vaapi/cpu), replay segment ring, save by concat, record, screenshot, fast stop (~0.17 s), niced child,
  watchdog for stalled capture, auto-restart + conv-CPU fallback, stray reaping on start, runtime blackout (`cdrawbox@bo ... enable`) verified on real frames.
- X11: foreground window (+ wine/proton exe, class fallback, ignores its own helper windows), game-window capture region, RandR monitors with EDID names,
  XGrabKey hotkeys incl. Caps/Num lock variants (Ctrl+Z showed/hid the window via xdotool), `--do <action>`.
- Gallery list/delete/trim (fast + precise), aliases, blacklist, Steam game names, .desktop names, GPU/CPU labels.
- UI helper spawn + stdin/stdout protocol (close/min/max/drag/resize, `maxed 0|1`), toast spawn, single-instance "show" on second launch.
- Live page in Chrome (Playwright): no JS errors (only the favicon 404, same as Go), encoder list, gallery, footer render.

## Wayland (added)
- Capture: portal ScreenCast + PipeWire helper (C, csrc/pwcap_linux.c, compiled by cc crate, run as `evilduckclip --pwcap`), frames on fd 3 to ffmpeg. Same logic as Go 4.1.
  Tested only as far as the portal `Start` call under sway headless + xdg-desktop-portal-wlr: the compositor here cannot screencopy ("unable to receive a valid format from wlr_screencopy"),
  so no frames could be captured. The Go 4.1 build fails identically in this VM, so this is the VM, not the port. Real KDE/PipeWire capture is UNTESTED.
- Shortcuts: KDE kglobalaccel (csrc/gs_linux.c) verified against real kglobalaccel5: component registered, 5 shortcuts written to kglobalshortcutsrc,
  `invokeShortcut save` reached the daemon and ran the action. GNOME gsettings route and GlobalShortcuts portal route are ported but untested.
- AppImage: /home/claude/EvilDuckClip-rust-x86_64.AppImage (1.8 MB). Opens under sway headless with rounded transparent corners (green desktop visible outside corners).

## Not done / differences
- ffmpeg auto-install shells out to curl/wget + tar (no TLS in the binary); not exercised here.
- Version takeover of an older daemon is untested; same-version second launch works.
- Hardware encoders (NVENC/VAAPI) not testable in this VM.
- Windows: not started (no Windows Rust toolchain here; plan: GitHub Actions build).

## Numbers (this VM)
- evilduckclip: 1.0 MB binary, RSS 3.3 MB idle, 3.7 MB with replay running. evilduckclip-ui: 650 KB binary.
- ffmpeg software x264 ultrafast 1280x800@30: ~79 MB. Window open: helper 154 MB + WebKit web 360 MB + network 50 MB (WebKit dominates; closed = 0).
- Window open in the AppImage test: daemon 8 MB, helper 165 MB, WebKit web 172 MB + network 53 MB (software GL under sway).
