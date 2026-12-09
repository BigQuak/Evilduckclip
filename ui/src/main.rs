//! evilduckclip-ui: the only part of EvilDuckClip that links a browser engine. The daemon starts it when the
//! window is wanted; it exits when the window closes. See NOTES.md for the protocol.
use std::io::{BufRead, Write};

#[cfg(target_os = "linux")]
mod toast;
mod window;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(target_os = "linux")]
    {
        if args.len() >= 3 && args[0] == "--toast" {
            std::process::exit(toast::run(&args[1], &args[2]));
        }
    }
    if args.len() >= 4 && args[0] == "--ui" {
        let w: i32 = args[2].parse().unwrap_or(1280);
        let h: i32 = args[3].parse().unwrap_or(840);
        window::run(&args[1], w, h);
    }
    eprintln!("usage: evilduckclip-ui --ui URL W H | --toast KIND TEXT");
    std::process::exit(1);
}

pub fn say(line: &str) {
    let out = std::io::stdout();
    let mut o = out.lock();
    let _ = writeln!(o, "{line}");
    let _ = o.flush();
}

/// Reads commands from stdin and forwards them; EOF means the daemon is gone.
pub fn stdin_lines(mut f: impl FnMut(String) + Send + 'static) {
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for l in stdin.lock().lines() {
            match l {
                Ok(l) => f(l),
                Err(_) => break,
            }
        }
        f("__eof__".to_string());
    });
}
