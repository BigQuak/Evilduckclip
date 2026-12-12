//! Tiny blocking HTTP client for the daemon's local API (127.0.0.1 only).
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

#[derive(Clone)]
pub struct Api {
    pub addr: String,
    pub token: String,
}

impl Api {
    pub fn raw(&self, method: &str, path: &str, body: Option<&str>) -> Option<Vec<u8>> {
        let mut s = TcpStream::connect(&self.addr).ok()?;
        s.set_read_timeout(Some(Duration::from_secs(60))).ok()?;
        s.set_write_timeout(Some(Duration::from_secs(10))).ok()?;
        let b = body.unwrap_or("");
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nX-GSR: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
            self.addr,
            b.len()
        );
        s.write_all(req.as_bytes()).ok()?;
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).ok()?;
        let i = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
        let head = String::from_utf8_lossy(&buf[..i]).to_string();
        if !head.starts_with("HTTP/1.1 200") {
            return None;
        }
        Some(buf[i + 4..].to_vec())
    }
    pub fn json(&self, method: &str, path: &str, body: Option<&str>) -> Option<serde_json::Value> {
        serde_json::from_slice(&self.raw(method, path, body)?).ok()
    }
}

pub fn boot(addr: &str) -> Option<Api> {
    let mut a = Api { addr: addr.to_string(), token: String::new() };
    for _ in 0..40 {
        if let Some(v) = a.json("GET", "/api/boot", None) {
            a.token = v["token"].as_str()?.to_string();
            return Some(a);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}

pub fn enc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            o += &format!("%{:02X}", b);
        }
    }
    o
}
