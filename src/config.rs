//! Tiny persistent settings: one text file per key in %APPDATA%\LiteTrimmer.

use std::path::PathBuf;

fn file(key: &str) -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA").or_else(|| std::env::var_os("HOME"))?;
    let base = PathBuf::from(base);
    let dir = base.join("LiteTrimmer");
    // Carry settings over from the old "LightTrimmer" name.
    let old = base.join("LightTrimmer");
    if !dir.exists() && old.is_dir() {
        let _ = std::fs::rename(&old, &dir);
    }
    Some(dir.join(format!("{key}.txt")))
}

pub fn load(key: &str) -> Option<String> {
    let text = std::fs::read_to_string(file(key)?).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

pub fn save(key: &str, value: &str) {
    if let Some(path) = file(key) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, value);
    }
}
