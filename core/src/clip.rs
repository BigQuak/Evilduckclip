//! Clip length, trim naming and ffmpeg arguments for trimming.

pub fn parse_duration(out: &str) -> Option<f64> {
    let i = out.find("Duration:")? + "Duration:".len();
    let rest = out[i..].trim_start();
    let mut it = rest.splitn(3, ':');
    let h: u32 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let tail = it.next()?;
    let end = tail.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(tail.len());
    let s: f64 = tail[..end].parse().ok()?;
    if tail[..end].is_empty() {
        return None;
    }
    Some(h as f64 * 3600.0 + m as f64 * 60.0 + s)
}

fn split_ext(full: &str) -> (&str, &str) {
    let slash = full.rfind(|c| c == '/' || c == '\\').map(|i| i + 1).unwrap_or(0);
    match full[slash..].rfind('.') {
        Some(i) => (&full[..slash + i], &full[slash + i..]),
        None => (full, ""),
    }
}

/// Picks a free name like "clip_trim.mp4", "clip_trim2.mp4" next to the original.
pub fn trim_name(full: &str, exists: &dyn Fn(&str) -> bool) -> String {
    let (stem, ext) = split_ext(full);
    let stem = stem.strip_suffix("_trim").unwrap_or(stem);
    let mut cand = format!("{}_trim{}", stem, ext);
    let mut i = 2;
    while exists(&cand) && i < 1000 {
        cand = format!("{}_trim{}{}", stem, i, ext);
        i += 1;
    }
    cand
}

pub fn validate_trim(mut start: f64, mut end: f64, dur: f64) -> Result<(f64, f64), String> {
    if dur <= 0.0 {
        return Err("could not read the clip length".into());
    }
    if start < 0.0 {
        start = 0.0;
    }
    if end > dur || end <= 0.0 {
        end = dur;
    }
    if end - start < 0.2 {
        return Err("the selected part is too short".into());
    }
    Ok((start, end))
}

pub fn secs(x: f64) -> String {
    format!("{:.3}", x)
}

/// Fast mode copies the streams (the cut may start up to one keyframe early); precise mode re-encodes video.
pub fn trim_args(inp: &str, out: &str, start: f64, end: f64, precise: bool, venc: &[String]) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-y", "-ss"].iter().map(|s| s.to_string()).collect();
    a.push(secs(start));
    a.extend(["-i".to_string(), inp.to_string(), "-t".to_string(), secs(end - start)]);
    if precise && !venc.is_empty() {
        a.extend(["-map", "0:v:0", "-map", "0:a?"].iter().map(|s| s.to_string()));
        a.extend(venc.iter().cloned());
        a.extend(["-c:a", "copy"].iter().map(|s| s.to_string()));
    } else {
        a.extend(["-map", "0", "-c", "copy", "-avoid_negative_ts", "make_zero"].iter().map(|s| s.to_string()));
    }
    a.extend(["-movflags", "+faststart"].iter().map(|s| s.to_string()));
    a.push(out.to_string());
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration() {
        let d = parse_duration("Input #0, mov...\n  Duration: 00:01:23.45, start: 0.000000, bitrate: 9000 kb/s\n").unwrap();
        assert!(d > 83.44 && d < 83.46);
        assert_eq!(parse_duration("Duration: 01:00:00.00, x"), Some(3600.0));
        assert!(parse_duration("Duration: N/A").is_none());
    }

    #[test]
    fn names() {
        use std::cell::RefCell;
        let taken: RefCell<Vec<String>> = RefCell::new(vec![]);
        let ex = |p: &str| taken.borrow().iter().any(|t| t == p);
        assert_eq!(trim_name(r"C:\v\Fortnite\Replay_1.mp4", &ex), r"C:\v\Fortnite\Replay_1_trim.mp4");
        taken.borrow_mut().push(r"C:\v\Fortnite\Replay_1_trim.mp4".into());
        assert_eq!(trim_name(r"C:\v\Fortnite\Replay_1.mp4", &ex), r"C:\v\Fortnite\Replay_1_trim2.mp4");
        assert!(trim_name(r"C:\v\x\a_trim.mp4", &|_| false).ends_with("a_trim.mp4"));
    }

    #[test]
    fn validate() {
        assert_eq!(validate_trim(-5.0, 99.0, 60.0), Ok((0.0, 60.0)));
        assert!(validate_trim(10.0, 10.1, 60.0).is_err());
        assert!(validate_trim(0.0, 5.0, 0.0).is_err());
    }

    #[test]
    fn args() {
        let fast = trim_args("in.mp4", "out.mp4", 2.5, 12.0, false, &[]).join(" ");
        for w in ["-ss 2.500", "-i in.mp4", "-t 9.500", "-c copy", "-movflags +faststart out.mp4"] {
            assert!(fast.contains(w), "{} in {}", w, fast);
        }
        let venc: Vec<String> = ["-c:v", "libx264", "-crf", "23"].iter().map(|s| s.to_string()).collect();
        let pre = trim_args("in.mp4", "out.mp4", 1.0, 4.0, true, &venc).join(" ");
        for w in ["-map 0:v:0", "-map 0:a?", "-c:v libx264", "-c:a copy"] {
            assert!(pre.contains(w), "{} in {}", w, pre);
        }
        assert!(!pre.contains("-c copy"));
    }
}
