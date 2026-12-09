# EvilDuckClip (Rust) - Windows build

**Status: written but never compiled or run on Windows.** The authoring sandbox is Linux and cannot build Windows
targets, so every Windows file below was written against the `windows-sys` 0.59 sources and the Go Windows build
without a compiler. Expect a first round of compile errors; the CI log will show them.

## What is where
- `core/src/plat_win.rs`   foreground window/process, monitors, hardware (PowerShell), ffmpeg find/install (winget, then
  a PowerShell download), job object (ffmpeg dies with the app), below-normal priority, window-helper process, beeps, dshow audio list
- `core/src/keys_win.rs`   RegisterHotKey on a message-loop thread (changes are posted to that thread)
- `core/src/cap_win.rs`    ddagrab capture with a GDI fallback (`conv_cpu` doubles as "use GDI"), screenshots, dshow audio
- `core/src/ui_win.rs`     frameless WebView2 window (tao + wry) - the same exe run with `--ui URL W H`
- `core/src/toast_win.rs`  the top-right "Saved ..." popup - the same exe run with `--toast KIND TEXT`
- `core/src/way_win.rs`    stand-ins for the Wayland code (not used on Windows)
- `.github/workflows/build.yml`  builds on `windows-latest` (artifact `EvilDuckClip-windows`) and Linux

One `evilduckclip.exe` does everything: the daemon, and (when started with `--ui` / `--toast`) the window and popup.

## Building
GitHub: put this folder in a repo (the `.github` folder must be at the root), open the Actions tab, run `build`, download the artifact.
Or on a Windows PC with Rust (https://rustup.rs): `cd core` then `cargo build --release`; the exe is `core\target\release\evilduckclip.exe`.
It needs the WebView2 runtime (already part of Windows 10/11) and an ffmpeg 6.1 or newer (the app can install one).

## Known risks (check these first once it runs)
1. Window drag/resize use tao's `drag_window` / `drag_resize_window`; they need the mouse button still down when the command arrives
   (it travels page -> local HTTP -> daemon -> helper). If dragging does nothing, this is why.
2. Rounded corners come from `SetWindowRgn` on every resize plus the Windows 11 DWM preference.
3. ddagrab chooses the monitor by enumeration order (`output_idx`); on odd multi-GPU setups it may differ from the list in the app.
4. The toast is plain GDI (no per-pixel alpha); it is click-through and never takes focus.
5. Foreground detection treats this exe's own `--ui`/`--toast` processes as "self" via their process ids.
6. `windows-sys` features were chosen by reading the crate; a missing feature shows up as an unresolved import.

## Keep using the Go 4.1 `evilduckclip.exe` until this one has been tried at home.
