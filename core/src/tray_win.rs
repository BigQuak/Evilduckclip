//! Notification-area (system tray) icon for Windows. Left click opens the window, right click shows a small menu.
//! Runs on its own thread with a hidden window; menu actions run on worker threads. Unverified on real Windows.
use crate::app::app;
use crate::plat::w;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW,
    LoadIconW, PostMessageW, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu, TranslateMessage,
    MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_DESTROY, WM_LBUTTONUP,
    WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_POPUP,
};

const WM_TRAY: u32 = WM_APP + 1;
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static ADDED: AtomicBool = AtomicBool::new(false);

pub fn available() -> bool {
    ADDED.load(Ordering::SeqCst)
}

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut d: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    d.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    d.hWnd = hwnd;
    d.uID = 1;
    d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    d.uCallbackMessage = WM_TRAY;
    unsafe {
        // the duck is icon number 1 inside this exe; fall back to the stock application icon
        let inst = GetModuleHandleW(std::ptr::null());
        let mut ic = LoadIconW(inst, 1usize as *const u16);
        if ic.is_null() {
            ic = LoadIconW(std::ptr::null_mut(), 32512usize as *const u16);
        }
        d.hIcon = ic;
    }
    for (i, c) in "EvilDuckClip".encode_utf16().enumerate() {
        d.szTip[i] = c;
    }
    d
}

fn add_icon(hwnd: HWND) {
    let d = icon_data(hwnd);
    let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &d) } != 0;
    ADDED.store(ok, Ordering::SeqCst);
}

pub fn remove() {
    let h = TRAY_HWND.load(Ordering::SeqCst);
    if h == 0 {
        return;
    }
    let mut d: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    d.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    d.hWnd = h as HWND;
    d.uID = 1;
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &d);
    }
    ADDED.store(false, Ordering::SeqCst);
}

fn show_menu(hwnd: HWND) {
    let a = app();
    let (replay, rec) = (a.replay_running(), a.record_running());
    unsafe {
        let m = CreatePopupMenu();
        if m.is_null() {
            return;
        }
        let add = |id: usize, text: &str| {
            let t = w(text);
            AppendMenuW(m, MF_STRING, id, t.as_ptr());
        };
        add(1, "Open EvilDuckClip");
        AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null());
        add(2, if replay { "Turn Instant Replay off" } else { "Turn Instant Replay on" });
        add(3, "Save replay now");
        add(4, "Take a screenshot");
        add(5, if rec { "Stop recording" } else { "Start recording" });
        AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null());
        add(6, "Quit");
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd); // required, or the menu does not close when you click elsewhere
        let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, std::ptr::null());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(m);
        if cmd > 0 {
            a.tray_action(cmd as u32);
        }
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_TRAY {
        match (lp as u32) & 0xFFFF {
            WM_LBUTTONUP => app().tray_action(1),
            WM_RBUTTONUP => show_menu(hwnd),
            _ => {}
        }
        return 0;
    }
    if msg != 0 && msg == TASKBAR_CREATED.load(Ordering::SeqCst) {
        add_icon(hwnd); // Explorer restarted: put the icon back
        return 0;
    }
    if msg == WM_DESTROY {
        remove();
        return 0;
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

pub fn start() {
    std::thread::Builder::new()
        .name("tray".into())
        .stack_size(256 * 1024)
        .spawn(|| unsafe {
            let inst = GetModuleHandleW(std::ptr::null());
            let cls = w("EvilDuckClipTray");
            let mut wc: WNDCLASSW = std::mem::zeroed();
            wc.lpfnWndProc = Some(proc);
            wc.hInstance = inst;
            wc.lpszClassName = cls.as_ptr();
            RegisterClassW(&wc);
            let tb = w("TaskbarCreated");
            TASKBAR_CREATED.store(RegisterWindowMessageW(tb.as_ptr()), Ordering::SeqCst);
            // an ordinary hidden window (message-only windows do not receive the TaskbarCreated broadcast)
            let hwnd = CreateWindowExW(0, cls.as_ptr(), cls.as_ptr(), WS_POPUP, 0, 0, 0, 0, std::ptr::null_mut(), std::ptr::null_mut(), inst, std::ptr::null());
            if hwnd.is_null() {
                return;
            }
            TRAY_HWND.store(hwnd as isize, Ordering::SeqCst);
            add_icon(hwnd);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .ok();
}
