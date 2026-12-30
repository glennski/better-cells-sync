//! What the uninstaller needs. It works without the database and without the server.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use cells_client::RelPath;
use sync_core::local::plain;
use sync_core::names::{is_ignored, to_nfc};
use sync_core::{Error, ErrorCode, Result};

use crate::entry::{self, cf_error};
use crate::registration;

/// Saves every file that was never uploaded below `recovery`, then removes the sync roots from
/// Windows. A root whose files cannot all be saved stays registered, so nothing is lost.
pub fn uninstall(recovery: &Path) -> Result<()> {
    let mut failed = None;
    for (id, root) in registration::roots()? {
        let saved = save_unsynced(&root, recovery);
        match saved {
            Ok(()) => id.unregister().map_err(cf_error)?,
            Err(e) => failed = Some(e),
        }
    }
    failed.map_or(Ok(()), Err)
}

/// Copies what is complete on this disk and not marked as in sync: new files and changed ones.
fn save_unsynced(root: &Path, recovery: &Path) -> Result<()> {
    if !root.try_exists()? {
        return Ok(());
    }
    for (path, e) in entry::walk(root)? {
        let ignored = path
            .file_name()
            .and_then(|n| RelPath::new(to_nfc(&n.to_string_lossy())).ok())
            .is_some_and(|n| is_ignored(&n));
        // A file that was never loaded has no content of its own to lose.
        if e.folder || ignored || e.in_sync == Some(true) || !e.complete() {
            continue;
        }
        let below = plain(&path)
            .strip_prefix(plain(root))
            .map(PathBuf::from)
            .map_err(|_| Error::new(ErrorCode::Internal, "a file outside of its folder"))?;
        copy_new(&path, &recovery.join(below))?;
    }
    Ok(())
}

/// Never overwrites: a taken name gets a number.
fn copy_new(source: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let stem = target.file_stem().unwrap_or_default().to_string_lossy();
    let extension = target
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for number in 1..1000 {
        let candidate = match number {
            1 => target.to_path_buf(),
            n => target.with_file_name(format!("{stem} ({n}){extension}")),
        };
        match File::create_new(&candidate) {
            Ok(mut file) => {
                io::copy(&mut File::open(source)?, &mut file)?;
                file.sync_all()?;
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::new(ErrorCode::Internal, "no free name for a copy"))
}
