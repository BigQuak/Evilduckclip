//! Windows global hotkeys: RegisterHotKey on a thread that owns a message loop.
use super::{apply, Grab, HkResult};
use crate::hk::*;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::Mutex;
use std::time::Duration;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, MOD_NOREPEAT};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetMessageW, PostThreadMessageW, MSG, WM_APP, WM_HOTKEY};

struct WinGrab;

impl Grab for WinGrab {
    fn grab_bind(&self, b: &Bind, id: usize) -> bool {
        unsafe { RegisterHotKey(std::ptr::null_mut(), id as i32, b.m | MOD_NOREPEAT, b.vk) != 0 }
    }
    fn ungrab_all(&self) {
        for id in 1..=HK_COUNT {
            unsafe {
                UnregisterHotKey(std::ptr::null_mut(), id as i32);
            }
        }
    }
}

struct Req {
    mode: String,
    custom: [String; HK_COUNT],
    reply: Sender<HkResult>,
}

static REQS: Mutex<Vec<Req>> = Mutex::new(Vec::new());
static TID: AtomicU32 = AtomicU32::new(0);

pub fn start(mode: &str, custom: &[String; HK_COUNT], handler: impl Fn(usize) + Send + 'static) -> HkResult {
    let (tx, rx) = channel::<HkResult>();
    let (mode, custom) = (mode.to_string(), custom.clone());
    std::thread::Builder::new()
        .name("hotkeys".into())
        .spawn(move || {
            TID.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
            // RegisterHotKey belongs to this thread, so everything is registered (and changed later) here
            let _ = tx.send(apply(&WinGrab, &mode, &custom));
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            loop {
                let r = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
                if r <= 0 {
                    return;
                }
                if msg.message == WM_HOTKEY {
                    handler(msg.wParam as usize);
                } else if msg.message == WM_APP {
                    let reqs: Vec<Req> = std::mem::take(&mut *REQS.lock().unwrap());
                    for q in reqs {
                        let _ = q.reply.send(apply(&WinGrab, &q.mode, &q.custom));
                    }
                }
            }
        })
        .ok();
    rx.recv_timeout(Duration::from_secs(5)).unwrap_or_default()
}

pub fn set_mode(mode: &str, custom: &[String; HK_COUNT]) -> HkResult {
    let tid = TID.load(Ordering::SeqCst);
    if tid == 0 {
        return HkResult::default();
    }
    let (tx, rx) = channel();
    REQS.lock().unwrap().push(Req { mode: mode.to_string(), custom: custom.clone(), reply: tx });
    unsafe {
        PostThreadMessageW(tid, WM_APP, 0, 0);
    }
    rx.recv_timeout(Duration::from_secs(3)).unwrap_or_default()
}
