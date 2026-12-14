use super::Packet;
use std::collections::VecDeque;

/// Time-bounded ring of encoded packets. Old data is dropped only at keyframe boundaries so a snapshot always starts on a keyframe.
pub struct Ring {
    pub sink: Option<Box<dyn FnMut(&Packet) + Send>>,
    max_us: i64,
    q: VecDeque<Packet>,
    bytes: usize,
}

impl Ring {
    pub fn new(max_secs: f64) -> Ring {
        Ring { sink: None, max_us: (max_secs * 1e6) as i64, q: VecDeque::new(), bytes: 0 }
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
    }
    pub fn push(&mut self, p: Packet) {
        if let Some(f) = self.sink.as_mut() { f(&p); }
        self.bytes += p.data.len();
        self.q.push_back(p);
        let newest = self.q.back().unwrap().pts_us;
        // drop whole GOPs from the front while what remains (starting at the next keyframe) still covers the window
        loop {
            let Some(k) = self.q.iter().skip(1).position(|p| p.key).map(|i| i + 1) else { break };
            if newest - self.q[k].pts_us < self.max_us {
                break;
            }
            for _ in 0..k {
                if let Some(old) = self.q.pop_front() {
                    self.bytes -= old.data.len();
                }
            }
        }
    }
    /// The last `secs` seconds (a little more, because it starts on the preceding keyframe).
    pub fn snapshot(&self, secs: f64) -> Vec<Packet> {
        let Some(last) = self.q.back() else { return vec![] };
        let want = last.pts_us - (secs * 1e6) as i64;
        let start = self.q.iter().rposition(|p| p.key && p.pts_us <= want).or_else(|| self.q.iter().position(|p| p.key));
        match start {
            Some(i) => self.q.iter().skip(i).cloned().collect(),
            None => vec![],
        }
    }
}
