//! Checks GitHub for a newer release on startup. Only ever tells the user:
//! nothing is downloaded or installed. Being offline just means no notice.

use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver};

use crate::ffmpeg::command;

/// GitHub redirects this to `.../releases/tag/<newest tag>`.
pub const LATEST_URL: &str = "https://github.com/AveryX01/LiteTrimmer/releases/latest";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// Check in the background. Receives the new release's tag if there is one.
pub fn check(repaint: impl Fn() + Send + 'static) -> Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        if let Some(tag) = latest_tag().filter(|t| is_newer(t, CURRENT)) {
            let _ = tx.send(tag);
            repaint();
        }
    });
    rx
}

/// Uses the curl that ships with Windows 10/11, so no HTTP library is needed.
fn latest_tag() -> Option<String> {
    let out = command(Path::new("curl"))
        .args(["-sI", "--max-time", "10", LATEST_URL])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    tag_from_headers(&String::from_utf8_lossy(&out.stdout))
}

fn tag_from_headers(headers: &str) -> Option<String> {
    headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if !name.eq_ignore_ascii_case("location") {
            return None;
        }
        Some(value.trim().split_once("/releases/tag/")?.1.to_string())
    })
}

/// `v1.2`, `1.2` and `1.2.0` are all the same version. Anything else is ignored.
fn parse(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.trim().trim_start_matches(['v', 'V']).split('.');
    let mut v = [0; 3];
    v[0] = parts.next()?.parse().ok()?;
    for slot in &mut v[1..] {
        if let Some(p) = parts.next() {
            *slot = p.parse().ok()?;
        }
    }
    parts.next().is_none().then_some(v)
}

fn is_newer(tag: &str, current: &str) -> bool {
    matches!((parse(tag), parse(current)), (Some(t), Some(c)) if t > c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(is_newer("v1.2", "1.1.0"));
        assert!(is_newer("1.10.0", "1.9.9"));
        assert!(!is_newer("v1.1", "1.1.0"));
        assert!(!is_newer("v1.0.9", "1.1.0"));
        assert!(!is_newer("main", "1.1.0"));
        assert!(parse(CURRENT).is_some());
    }

    #[test]
    fn redirect_header() {
        let h = "HTTP/1.1 302 Found\r\nLocation: https://github.com/a/b/releases/tag/v1.2\r\n\r\n";
        assert_eq!(tag_from_headers(h).as_deref(), Some("v1.2"));
        // No releases yet: GitHub redirects to the plain list.
        assert_eq!(tag_from_headers("location: https://github.com/a/b/releases\r\n"), None);
    }

    /// Against the real GitHub; run with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn live() {
        assert!(latest_tag().is_some());
    }
}
