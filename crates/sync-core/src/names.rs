//! Rules about names, architecture section 8.

use cells_client::RelPath;
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Unix,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }
}

pub const TEMP_DIR: &str = ".better-cells-tmp";

fn ignored_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    matches!(
        lower.as_str(),
        ".pydio" | ".ds_store" | "thumbs.db" | "desktop.ini" | ".better-cells-tmp" | ".minio.sys"
    ) || lower.starts_with("~$")
        || lower.starts_with(".~lock.")
        || lower.ends_with(".tmp")
}

/// Never synchronized, in either direction.
pub fn is_ignored(path: &RelPath) -> bool {
    path.segments().next() == Some("recycle_bin") || path.segments().any(ignored_name)
}

fn reserved_on_windows(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    stem.strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| matches!(n, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"))
}

fn windows_forbidden(c: char) -> bool {
    c.is_control() || "<>:\"|?*\\/".contains(c)
}

/// Can one path segment exist on this system?
pub fn representable(name: &str, platform: Platform) -> bool {
    match platform {
        Platform::Windows => {
            !name.chars().any(windows_forbidden)
                && !name.ends_with(['.', ' '])
                && !reserved_on_windows(name)
                && name.encode_utf16().count() <= 255
        }
        Platform::Unix => !name.contains(['/', '\0']) && name.len() <= 255,
    }
}

pub fn path_representable(path: &RelPath, platform: Platform) -> bool {
    // Local names are reported in NFC. A server name in another form would look like two
    // different files, one of them deleted.
    path.segments()
        .all(|s| representable(s, platform) && to_nfc(s) == s)
}

/// Server names are NFC; local names are compared in NFC.
pub fn to_nfc(value: &str) -> String {
    value.nfc().collect()
}

/// Splits `name` into stem and extension including the dot.
fn split_extension(name: &str) -> (&str, &str) {
    let last = match name.rfind('.') {
        Some(0) | None => return (name, ""),
        Some(i) => i,
    };
    let stem = &name[..last];
    match stem
        .len()
        .checked_sub(4)
        .filter(|i| *i > 0 && stem.is_char_boundary(*i))
    {
        Some(i) if stem[i..].eq_ignore_ascii_case(".tar") => name.split_at(i),
        _ => name.split_at(last),
    }
}

/// `Name (Device).ext`, then `Name (Device 2).ext`.
pub fn conflict_copy_name(name: &str, device: &str, exists: impl Fn(&str) -> bool) -> String {
    let (stem, extension) = split_extension(name);
    let device = sanitize(device, 32);
    let mut number = 1;
    loop {
        let suffix = match number {
            1 => format!(" ({device}){extension}"),
            n => format!(" ({device} {n}){extension}"),
        };
        // Keeps the whole name within the limit of the file system.
        let room = 250usize.saturating_sub(suffix.encode_utf16().count());
        let stem: String = stem.chars().take(room).collect();
        let candidate = format!("{stem}{suffix}");
        if !exists(&candidate) {
            return candidate;
        }
        number += 1;
    }
}

fn sanitize(value: &str, max: usize) -> String {
    let cleaned: String = value
        .chars()
        .map(|c| if windows_forbidden(c) { '_' } else { c })
        .take(max)
        .collect();
    cleaned.trim().trim_end_matches(['.', ' ']).to_string()
}

/// A folder name for a workspace that no other workspace uses.
pub fn workspace_folder_name(label: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut base = sanitize(&to_nfc(label), 100);
    if base.is_empty() {
        base = "Workspace".into();
    }
    if reserved_on_windows(&base) || ignored_name(&base) {
        base.push('_');
    }
    let mut name = base.clone();
    let mut number = 2;
    while taken(&name) {
        name = format!("{base} ({number})");
        number += 1;
    }
    name
}

pub fn device_name() -> String {
    let name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    match sanitize(&name, 32) {
        s if s.is_empty() => "PC".into(),
        s => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignored() {
        let p = |s: &str| RelPath::new(s).unwrap();
        for path in [
            ".pydio",
            "a/Thumbs.db",
            "a/~$x.docx",
            ".~lock.a#",
            "x.TMP",
            "recycle_bin/a",
        ] {
            assert!(is_ignored(&p(path)), "{path}");
        }
        for path in ["a/recycle_bin", "tmp", "a.tmpl"] {
            assert!(!is_ignored(&p(path)), "{path}");
        }
    }

    #[test]
    fn windows_names() {
        for name in ["a:b", "a.", "a ", "CON", "com1.txt", "a\u{1}", "q?"] {
            assert!(!representable(name, Platform::Windows), "{name:?}");
        }
        for name in ["a", "COM10", "console", ".env"] {
            assert!(representable(name, Platform::Windows), "{name}");
        }
        assert!(representable("a:b", Platform::Unix));
    }

    #[test]
    fn copy_names() {
        for (name, expected) in [
            ("a.txt", "a (PC).txt"),
            ("archive.tar.gz", "archive (PC).tar.gz"),
            ("my.report.docx", "my.report (PC).docx"),
            (".env", ".env (PC)"),
            ("folder", "folder (PC)"),
        ] {
            assert_eq!(conflict_copy_name(name, "PC", |_| false), expected);
        }
        assert_eq!(
            conflict_copy_name("a.txt", "PC", |n| n == "a (PC).txt"),
            "a (PC 2).txt"
        );
    }

    #[test]
    fn folder_names() {
        assert_eq!(workspace_folder_name("A/B: C.", |_| false), "A_B_ C");
        assert_eq!(workspace_folder_name("Team", |n| n == "Team"), "Team (2)");
        assert_eq!(workspace_folder_name("..", |_| false), "Workspace");
    }
}
