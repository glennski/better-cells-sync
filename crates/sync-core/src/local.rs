//! Paths on the local disk, as every provider needs them.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use cells_client::RelPath;

use crate::code::{Error, ErrorCode, Result};
use crate::names::to_nfc;

/// `path` below `root`.
pub fn join(root: &Path, path: &RelPath) -> PathBuf {
    let mut full = root.to_path_buf();
    path.segments().for_each(|s| full.push(s));
    full
}

/// `full` as a path relative to `root`, in NFC. `None` if it is not below `root`.
pub fn relative(root: &Path, full: &Path) -> Option<RelPath> {
    let rest = full.strip_prefix(root).ok()?;
    let parts: Vec<String> = rest
        .components()
        .map(|c| to_nfc(&c.as_os_str().to_string_lossy()))
        .collect();
    RelPath::new(parts.join("/")).ok()
}

/// The entry that `path` names, also if its name on disk is not in NFC. `None` = not there.
pub fn locate(root: &Path, path: &RelPath) -> Result<Option<(PathBuf, fs::Metadata)>> {
    let mut full = root.to_path_buf();
    let mut found = None;
    for segment in path.segments() {
        // Rule 1: behind a link nothing is known, which is not the same as "not there".
        if found
            .as_ref()
            .is_some_and(|m: &fs::Metadata| m.is_symlink())
        {
            return Err(Error::new(
                ErrorCode::NameNotSupported,
                "path leads through a link",
            ));
        }
        let direct = full.join(segment);
        let metadata = match fs::symlink_metadata(&direct) {
            Ok(metadata) => {
                full = direct;
                metadata
            }
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    || e.kind() == io::ErrorKind::NotADirectory =>
            {
                let other = match fs::read_dir(&full) {
                    Ok(entries) => entries
                        .flatten()
                        .find(|e| to_nfc(&e.file_name().to_string_lossy()) == segment),
                    Err(_) => None,
                };
                let Some(other) = other else { return Ok(None) };
                full = other.path();
                fs::symlink_metadata(&full)?
            }
            Err(e) => return Err(e.into()),
        };
        found = Some(metadata);
    }
    Ok(found.map(|metadata| (full, metadata)))
}

/// The spelling on disk, relative to the root. `root` has to be canonical.
pub fn spelled(root: &Path, full: &Path, requested: &RelPath) -> RelPath {
    fs::canonicalize(full)
        .ok()
        .and_then(|real| relative(root, &real))
        .unwrap_or_else(|| requested.clone())
}

/// Without the `\\?\` prefix, for interfaces of Windows that do not take it.
pub fn plain(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.len() < 250 && !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => path.to_path_buf(),
    }
}
