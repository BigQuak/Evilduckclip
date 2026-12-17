use super::Packet;
use std::collections::VecDeque;

/// Time-bounded ring of encoded packets. Old data is dropped only at keyframe boundaries so a snapshot always starts on a keyframe.
enum Loc {
    Mem(Vec<u8>),
    /// (segment id, offset, length) inside a file of the on-disk buffer
    #[allow(dead_code)]
    Disk(u64, u64, usize),
}

struct Item {
    pts_us: i64,
    key: bool,
    len: usize,
    loc: Loc,
}

/// The on-disk buffer: video is appended to segment files that are dropped as a whole once every packet in them is too old,
/// so the instant-replay buffer costs almost no memory. The files live in the app's data folder (not /tmp, which can be RAM).
#[cfg(unix)]
struct Disk {
    dir: std::path::PathBuf,
    segs: VecDeque<(u64, std::fs::File, i64)>, // id, file, pts of its first packet
    next: u64,
    off: u64,
    buf: Vec<u8>,
}

#[cfg(unix)]
impl Disk {
    fn path(&self, id: u64) -> std::path::PathBuf {
        self.dir.join(format!("{}.seg", id))
    }
    fn flush(&mut self) {
        use std::io::Write;
        if self.buf.is_empty() { return; }
        if let Some((_, f, _)) = self.segs.back_mut() { let _ = f.write_all(&self.buf); }
        self.buf.clear();
    }
    fn new_seg(&mut self, pts: i64) {
        self.flush();
        let id = self.next;
        self.next += 1;
        if let Ok(f) = std::fs::OpenOptions::new().read(true).append(true).create(true).open(self.path(id)) {
            self.segs.push_back((id, f, pts));
            self.off = 0;
        }
    }
}

#[cfg(unix)]
impl Drop for Disk {
    fn drop(&mut self) {
        let ids: Vec<u64> = self.segs.iter().map(|s| s.0).collect();
        self.segs.clear();
        for id in ids { let _ = std::fs::remove_file(self.path(id)); }
        let _ = std::fs::remove_dir(&self.dir);
    }
}

pub struct Ring {
    pub sink: Option<Box<dyn FnMut(&Packet) + Send>>,
    max_us: i64,
    q: VecDeque<Item>,
    bytes: usize,
    #[cfg(unix)]
    disk: Option<Disk>,
}

impl Ring {
    pub fn new(max_secs: f64) -> Ring {
        Ring { sink: None, max_us: (max_secs * 1e6) as i64, q: VecDeque::new(), bytes: 0, #[cfg(unix)] disk: None }
    }
    /// Keeps the packets in files under `dir` instead of in memory. Falls back to memory if the folder cannot be used.
    #[cfg(unix)]
    pub fn on_disk(max_secs: f64, dir: &std::path::Path) -> Ring {
        let mut r = Ring::new(max_secs);
        let _ = std::fs::remove_dir_all(dir); // leftovers of a crashed run
        if std::fs::create_dir_all(dir).is_ok() {
            r.disk = Some(Disk { dir: dir.to_path_buf(), segs: VecDeque::new(), next: 0, off: 0, buf: Vec::new() });
        }
        r
    }
    pub fn set_len(&mut self, max_secs: f64) {
        self.max_us = (max_secs * 1e6) as i64;
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn span_secs(&self) -> f64 {
        match (self.q.front(), self.q.back()) {
            (Some(a), Some(b)) => (b.pts_us - a.pts_us) as f64 / 1e6,
            _ => 0.0,
        }
    }
    pub fn clear(&mut self) {
        self.q.clear();
        self.bytes = 0;
        #[cfg(unix)]
        if let Some(d) = self.disk.as_mut() { d.segs.clear(); d.buf.clear(); d.off = 0; }
    }
    pub fn push(&mut self, p: Packet) {
        if let Some(f) = self.sink.as_mut() { f(&p); }
        let (pts, key, len) = (p.pts_us, p.key, p.data.len());
        #[allow(unused_mut)]
        let mut loc = None;
        #[cfg(unix)]
        if let Some(d) = self.disk.as_mut() {
            // a new segment starts at a keyframe once the current one covers half the window
            let start = d.segs.back().map(|s| s.2);
            if d.segs.is_empty() || (key && pts - start.unwrap_or(pts) >= self.max_us / 2) {
                d.new_seg(pts);
            }
            if let Some(id) = d.segs.back().map(|s| s.0) {
                loc = Some(Loc::Disk(id, d.off, len));
                d.off += len as u64;
                d.buf.extend_from_slice(&p.data);
                if d.buf.len() >= 256 * 1024 || key { d.flush(); }
            }
        }
        let loc = loc.unwrap_or(Loc::Mem(p.data));
        self.bytes += len;
        self.q.push_back(Item { pts_us: pts, key, len, loc });
        let newest = pts;
        // drop whole GOPs from the front while what remains (starting at the next keyframe) still covers the window
        loop {
            let Some(k) = self.q.iter().skip(1).position(|p| p.key).map(|i| i + 1) else { break };
            if newest - self.q[k].pts_us < self.max_us {
                break;
            }
            for _ in 0..k {
                if let Some(old) = self.q.pop_front() {
                    self.bytes -= old.len;
                }
            }
        }
        // delete segment files that no remaining packet points into
        #[cfg(unix)]
        if let Some(d) = self.disk.as_mut() {
            let first = self.q.iter().find_map(|i| if let Loc::Disk(id, _, _) = i.loc { Some(id) } else { None });
            if let Some(first) = first {
                while d.segs.len() > 1 && d.segs.front().map(|s| s.0 < first).unwrap_or(false) {
                    if let Some((id, _, _)) = d.segs.pop_front() { let _ = std::fs::remove_file(d.path(id)); }
                }
            }
        }
    }
    /// The last `secs` seconds (a little more, because it starts on the preceding keyframe).
    pub fn snapshot(&mut self, secs: f64) -> Vec<Packet> {
        let Some(last) = self.q.back() else { return vec![] };
        let want = last.pts_us - (secs * 1e6) as i64;
        let start = self.q.iter().rposition(|p| p.key && p.pts_us <= want).or_else(|| self.q.iter().position(|p| p.key));
        let Some(i) = start else { return vec![] };
        #[cfg(unix)]
        if let Some(d) = self.disk.as_mut() { d.flush(); }
        let mut out = Vec::new();
        for it in self.q.iter().skip(i) {
            let data = match &it.loc {
                Loc::Mem(v) => v.clone(),
                #[cfg(unix)]
                Loc::Disk(id, off, len) => {
                    use std::os::unix::fs::FileExt;
                    let mut v = vec![0u8; *len];
                    let ok = self.disk.as_ref().and_then(|d| d.segs.iter().find(|s| s.0 == *id)).map(|s| s.1.read_exact_at(&mut v, *off).is_ok()).unwrap_or(false);
                    if !ok { continue; }
                    v
                }
                #[cfg(not(unix))]
                Loc::Disk(..) => continue,
            };
            out.push(Packet { data, pts_us: it.pts_us, key: it.key });
        }
        out
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn disk_ring_keeps_the_window_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!("edc-ring-test-{}", std::process::id()));
        let mut r = Ring::on_disk(4.0, &dir);
        for i in 0..600i64 {
            r.push(Packet { data: vec![(i % 251) as u8; 5000], pts_us: i * 33_333, key: i % 60 == 0 });
        }
        let snap = r.snapshot(3.0);
        assert!(snap.first().unwrap().key && snap.len() >= 90 && snap.len() <= 200, "{}", snap.len());
        let last = 599i64;
        assert_eq!(snap.last().unwrap().data[0], (last % 251) as u8);
        assert_eq!(snap.last().unwrap().data.len(), 5000);
        let files = std::fs::read_dir(&dir).unwrap().count();
        assert!(files <= 4, "{} segment files", files);
        drop(r);
        assert!(!dir.exists());
    }
}
