//! One file or folder below the sync root: reading its state and changing it.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use cells_client::{NodeKind, RelPath};
use cloud_filter::ext::FileExt;
use cloud_filter::metadata::Metadata;
use cloud_filter::placeholder::{ConvertOptions, PinOptions, PinState, Placeholder, UpdateOptions};
use cloud_filter::placeholder_create_info::PlaceholderCreateInfo;
use nt_time::FileTime;
use serde::{Deserialize, Serialize};
use sync_core::local::plain;
use sync_core::{Availability, Error, ErrorCode, LocalNode, LocalVersion, Result};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_CLOUD_FILE_IN_USE, ERROR_CLOUD_FILE_NOT_IN_SYNC,
};

const ATTRIBUTE_PINNED: u32 = 0x0008_0000;
const ATTRIBUTE_UNPINNED: u32 = 0x0010_0000;
/// Set while content is missing on this disk.
const ATTRIBUTE_RECALL: u32 = 0x0040_0000;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const SHARE_ALL: u32 = 0x7;
const SHARE_READ: u32 = 0x1;

/// What a placeholder remembers about itself, stored by Windows with the entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub ws: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub uuid: String,
    /// Only on workspace folders: the registration the folder was created under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<u64>,
}

impl Identity {
    pub fn node(ws: i64, uuid: &str) -> Self {
        Self {
            ws,
            uuid: uuid.to_owned(),
            epoch: None,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    pub fn decode(blob: &[u8]) -> Option<Self> {
        serde_json::from_slice(blob).ok()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Entry {
    pub folder: bool,
    pub size: u64,
    pub mtime_ns: i64,
    pub attributes: u32,
    /// `None` = an ordinary file or folder, `Some` = a placeholder and whether it is in sync.
    pub in_sync: Option<bool>,
}

impl Entry {
    pub fn pinned(&self) -> bool {
        self.attributes & ATTRIBUTE_PINNED != 0
    }

    pub fn unpinned(&self) -> bool {
        self.attributes & ATTRIBUTE_UNPINNED != 0
    }

    pub fn complete(&self) -> bool {
        self.attributes & ATTRIBUTE_RECALL == 0
    }

    /// Something only this disk knows about.
    pub fn dirty(&self) -> bool {
        match self.in_sync {
            None => true,
            Some(in_sync) => !self.folder && !in_sync,
        }
    }

    fn availability(&self) -> Availability {
        if self.pinned() {
            Availability::Pinned
        } else if !self.complete() {
            Availability::OnlineOnly
        } else {
            Availability::Cached
        }
    }
}

/// A handle for attributes only: it never loads content and never blocks other programs.
fn attribute_handle(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(0)
        .share_mode(SHARE_ALL)
        .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
        .open(path)
}

/// `None` = nothing there. Errors mean "unknown".
pub fn read(path: &Path) -> Result<Option<Entry>> {
    let file = match attribute_handle(path) {
        Ok(file) => file,
        Err(e)
            if e.kind() == io::ErrorKind::NotFound || e.kind() == io::ErrorKind::NotADirectory =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    let metadata = file.metadata()?;
    if metadata.is_symlink() {
        return Err(Error::new(
            ErrorCode::NameNotSupported,
            "links are not synchronized",
        ));
    }
    let folder = metadata.is_dir();
    let mtime_ns = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    let attributes = metadata.file_attributes();
    let in_sync = Placeholder::from(file)
        .state()
        .map_err(cf_error)?
        .map(|state| state.in_sync());
    Ok(Some(Entry {
        folder,
        size: if folder { 0 } else { metadata.len() },
        mtime_ns: if folder { 0 } else { mtime_ns },
        attributes,
        in_sync,
    }))
}

fn file_id(path: &Path) -> u64 {
    match file_id::get_low_res_file_id(path) {
        Ok(file_id::FileId::LowRes { file_index, .. }) => file_index,
        Ok(file_id::FileId::HighRes { file_id, .. }) => file_id as u64,
        _ => 0,
    }
}

/// The version the engine compares, with the change journal number as guard for later changes.
pub fn version(path: &Path, entry: &Entry) -> LocalVersion {
    let usn = attribute_handle(path).ok().and_then(|f| f.usn().ok());
    LocalVersion {
        size: entry.size,
        mtime_ns: entry.mtime_ns,
        file_id: file_id(path),
        usn,
    }
}

pub fn node(rel: RelPath, full: &Path, entry: &Entry) -> LocalNode {
    LocalNode {
        path: rel,
        kind: if entry.folder {
            NodeKind::Folder
        } else {
            NodeKind::File
        },
        version: version(full, entry),
        availability: entry.availability(),
        dirty: entry.dirty(),
        hash: None,
    }
}

/// Windows errors as codes of the engine.
pub fn cf_error(e: windows::core::Error) -> Error {
    let code = e.code();
    if code == ERROR_CLOUD_FILE_NOT_IN_SYNC.to_hresult()
        || code == ERROR_ALREADY_EXISTS.to_hresult()
    {
        return Error::LocalChanged;
    }
    if code == ERROR_CLOUD_FILE_IN_USE.to_hresult() {
        return Error::new(ErrorCode::FileInUse, e);
    }
    let raw = code.0 as u32;
    if raw & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((raw & 0xFFFF) as i32).into()
    } else {
        Error::internal(e)
    }
}

pub fn identity(path: &Path) -> Option<Identity> {
    let info = Placeholder::open(path).ok()?.info().ok()??;
    Identity::decode(info.blob())
}

/// Bytes of a placeholder that are on this disk.
pub fn bytes_on_disk(path: &Path) -> u64 {
    attribute_handle(path)
        .ok()
        .and_then(|file| Placeholder::from(file).info().ok().flatten())
        .map_or(0, |info| {
            u64::try_from(info.on_disk_data_size()).unwrap_or(0)
        })
}

/// Creates a placeholder. Never replaces anything: an existing entry is `LocalChanged`.
pub fn create(path: &Path, folder: bool, size: u64, mtime: i64, identity: &Identity) -> Result<()> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(Error::internal("path without parent"));
    };
    let info = PlaceholderCreateInfo::new(name)
        .metadata(metadata(folder, size, mtime))
        .mark_in_sync()
        .blob(identity.encode());
    let info = if folder { info.has_no_children() } else { info };
    info.create(parent).map_err(cf_error)?;
    Ok(())
}

fn metadata(folder: bool, size: u64, mtime: i64) -> Metadata {
    let base = if folder {
        Metadata::directory()
    } else {
        Metadata::file().size(size)
    };
    match FileTime::from_unix_time_secs(mtime) {
        Ok(time) => base
            .created(time)
            .written(time)
            .changed(time)
            .accessed(time),
        Err(_) => base,
    }
}

fn open_for_change(path: &Path) -> Result<Placeholder> {
    Placeholder::options()
        .write_access()
        .open(path)
        .map_err(cf_error)
}

/// Turns an ordinary entry into a placeholder that is in sync, or confirms that a placeholder is.
/// With `usn` this fails if the entry was written since that number was read.
pub fn mark_synced(
    path: &Path,
    is_placeholder: bool,
    identity: &Identity,
    usn: Option<i64>,
) -> Result<()> {
    let blob = identity.encode();
    let mut current = usn.unwrap_or(0);
    let slot = usn.map(|_| &mut current);
    let mut placeholder = open_for_change(path)?;
    if is_placeholder {
        let options = UpdateOptions::default().mark_in_sync().blob(&blob);
        placeholder.update(options, slot).map_err(cf_error)?;
    } else {
        let options = ConvertOptions::default().mark_in_sync().blob(blob.clone());
        placeholder
            .convert_to_placeholder(options, slot)
            .map_err(cf_error)?;
    }
    Ok(())
}

/// Shows the new version of the server and drops the old content. Fails for anything that is
/// not in sync, so content that was never uploaded stays.
pub fn refresh(
    path: &Path,
    folder: bool,
    size: u64,
    mtime: i64,
    identity: &Identity,
) -> Result<()> {
    let blob = identity.encode();
    let mut options = UpdateOptions::default()
        .metadata(metadata(folder, size, mtime))
        .blob(&blob)
        .mark_in_sync()
        .update_if_in_sync();
    if !folder {
        options = options.dehydrate();
    }
    open_for_change(path)?
        .update(options, None)
        .map_err(cf_error)?;
    Ok(())
}

/// Frees the content of a file that is in sync.
pub fn dehydrate(path: &Path) -> Result<()> {
    let options = UpdateOptions::default().dehydrate().update_if_in_sync();
    Placeholder::options()
        .write_access()
        .exclusive()
        .open(path)
        .map_err(cf_error)?
        .update(options, None)
        .map_err(cf_error)?;
    Ok(())
}

/// Loads the whole content. Blocks until the callback has delivered it.
pub fn hydrate(path: &Path) -> Result<()> {
    Placeholder::open(path)
        .map_err(cf_error)?
        .hydrate(..)
        .map_err(cf_error)
}

pub fn set_pinned(path: &Path, pinned: bool) -> Result<()> {
    let state = if pinned {
        PinState::Pinned
    } else {
        PinState::Unspecified
    };
    open_for_change(path)?
        .mark_pin(state, PinOptions::default())
        .map_err(cf_error)?;
    Ok(())
}

/// Keeps Windows from freeing content that is not on the server yet.
pub fn mark_not_in_sync(path: &Path) -> Result<()> {
    open_for_change(path)?
        .mark_in_sync(false, None)
        .map_err(cf_error)?;
    Ok(())
}

/// Removes a placeholder that is in sync or a file without value; everything else goes to the
/// recycle bin, so nothing that was never uploaded is lost.
pub fn delete_file(path: &Path, expendable: bool) -> Result<()> {
    if expendable {
        Ok(fs::remove_file(path)?)
    } else {
        to_trash(path)
    }
}

pub fn to_trash(path: &Path) -> Result<()> {
    trash::delete(plain(path)).map_err(Error::internal)
}

/// Everything below `folder`, parents first. One unreadable folder fails the whole walk (rule 1).
pub fn walk(folder: &Path) -> Result<Vec<(PathBuf, Entry)>> {
    let mut found = Vec::new();
    for item in walkdir::WalkDir::new(folder)
        .min_depth(1)
        .follow_links(false)
    {
        let item = match item {
            Ok(item) => item,
            // Removed while the scan ran.
            Err(e)
                if e.depth() > 0
                    && e.io_error()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                continue;
            }
            Err(e) => return Err(Error::internal(format!("scan failed: {e}"))),
        };
        if item.path_is_symlink() {
            continue;
        }
        if let Some(entry) = read(item.path())? {
            found.push((item.into_path(), entry));
        }
    }
    Ok(found)
}

/// Whether anything below or at `path` has content that is not on this disk.
pub fn has_missing_content(path: &Path) -> Result<bool> {
    match read(path)? {
        None => Ok(false),
        Some(entry) if !entry.folder => Ok(!entry.complete()),
        Some(_) => Ok(walk(path)?.iter().any(|(_, e)| !e.folder && !e.complete())),
    }
}

/// A share mode that fails while another program has the file open for writing.
pub fn probe_readable(path: &Path) -> Result<()> {
    OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ)
        .open(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_survives_a_round_trip() {
        let node = Identity::node(7, "abc");
        assert_eq!(Identity::decode(&node.encode()), Some(node));
        let root = Identity {
            ws: 1,
            uuid: String::new(),
            epoch: Some(9),
        };
        assert_eq!(Identity::decode(&root.encode()), Some(root));
        assert_eq!(Identity::decode(b"not json"), None);
    }

    #[test]
    fn only_entries_that_are_not_in_sync_are_dirty() {
        let entry = |folder, in_sync| Entry {
            folder,
            size: 0,
            mtime_ns: 0,
            attributes: 0,
            in_sync,
        };
        assert!(entry(false, None).dirty());
        assert!(entry(false, Some(false)).dirty());
        assert!(!entry(false, Some(true)).dirty());
        assert!(entry(true, None).dirty());
        assert!(!entry(true, Some(false)).dirty());
    }
}
