//! Mode "mirror": a complete local copy in an ordinary folder, architecture section 10.

mod watch;

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use cells_client::{BlockHasher, NodeKind, RelPath, RemoteNode, UploadSource};
use futures::StreamExt;
use sync_core::names::{TEMP_DIR, is_ignored, to_nfc};
use sync_core::{
    Availability, ContentFetcher, Error, ErrorCode, LocalEvent, LocalNode, LocalProvider,
    LocalUsage, LocalVersion, Result, WorkspaceConfig, WorkspaceId,
};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

/// Free space that downloads leave on the disk.
const RESERVE: u64 = 500 * 1024 * 1024;
const MARKER: &str = "root.json";

struct Attached {
    /// Canonical, on Windows in the `\\?\` form, so long paths work.
    root: PathBuf,
    _watcher: watch::Watcher,
}

#[derive(Default)]
pub struct MirrorProvider(Arc<Mutex<HashMap<WorkspaceId, Attached>>>);

fn root_missing() -> Error {
    Error::new(ErrorCode::LocalRootMissing, "folder is not there")
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(Error::internal)?
}

fn marker_path(root: &Path) -> PathBuf {
    root.join(TEMP_DIR).join(MARKER)
}

/// Rule 2: a folder without its marker is not the folder of this workspace, for example another
/// drive with the same letter.
fn check_root(root: &Path, id: WorkspaceId) -> Result<()> {
    let text = fs::read_to_string(marker_path(root)).map_err(|_| root_missing())?;
    let marker: serde_json::Value = serde_json::from_str(&text).map_err(|_| root_missing())?;
    if marker["workspace"].as_i64() == Some(id.0) {
        Ok(())
    } else {
        Err(root_missing())
    }
}

fn prepare_root(ws: &WorkspaceConfig) -> Result<PathBuf> {
    let root = fs::canonicalize(&ws.local_root).map_err(|_| root_missing())?;
    if !root.is_dir() {
        return Err(root_missing());
    }
    let temp = root.join(TEMP_DIR);
    if ws.initialized {
        check_root(&root, ws.id)?;
    } else {
        fs::create_dir_all(&temp)?;
        fs::write(marker_path(&root), format!("{{\"workspace\":{}}}", ws.id.0))?;
    }
    // Downloads that were interrupted.
    for entry in fs::read_dir(&temp)?.flatten() {
        if entry.file_name() != MARKER {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(root)
}

fn join(root: &Path, path: &RelPath) -> PathBuf {
    let mut full = root.to_path_buf();
    path.segments().for_each(|s| full.push(s));
    full
}

/// The entry that `path` names, also if its name on disk is not in NFC. `None` = not there.
fn locate(root: &Path, path: &RelPath) -> Result<Option<(PathBuf, fs::Metadata)>> {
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

fn file_id(path: &Path) -> u64 {
    #[cfg(windows)]
    let id = file_id::get_low_res_file_id(path);
    #[cfg(not(windows))]
    let id = file_id::get_file_id(path);
    match id {
        Ok(file_id::FileId::LowRes { file_index, .. }) => file_index,
        Ok(file_id::FileId::Inode { inode_number, .. }) => inode_number,
        Ok(file_id::FileId::HighRes { file_id, .. }) => file_id as u64,
        Err(_) => 0,
    }
}

fn mtime_ns(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

fn node(path: RelPath, full: &Path, metadata: &fs::Metadata) -> LocalNode {
    let folder = metadata.is_dir();
    LocalNode {
        path,
        kind: if folder {
            NodeKind::Folder
        } else {
            NodeKind::File
        },
        version: LocalVersion {
            // The time of a folder changes with its content, which would only cause noise.
            size: if folder { 0 } else { metadata.len() },
            mtime_ns: if folder { 0 } else { mtime_ns(metadata) },
            file_id: file_id(full),
            usn: None,
        },
        availability: Availability::Mirrored,
        dirty: false,
        hash: None,
    }
}

/// The spelling on disk, relative to the root.
fn spelled(root: &Path, full: &Path, requested: &RelPath) -> RelPath {
    fs::canonicalize(full)
        .ok()
        .and_then(|real| {
            let rest = real.strip_prefix(root).ok()?;
            let parts: Vec<String> = rest
                .components()
                .map(|c| to_nfc(&c.as_os_str().to_string_lossy()))
                .collect();
            RelPath::new(parts.join("/")).ok()
        })
        .unwrap_or_else(|| requested.clone())
}

fn stat_sync(root: &Path, path: &RelPath) -> Result<Option<LocalNode>> {
    let Some((full, metadata)) = locate(root, path)? else {
        return Ok(None);
    };
    if metadata.is_symlink() {
        return Err(Error::new(
            ErrorCode::NameNotSupported,
            "links are not synchronized",
        ));
    }
    Ok(Some(node(spelled(root, &full, path), &full, &metadata)))
}

fn scan_sync(root: &Path) -> Result<Vec<LocalNode>> {
    let walk = walkdir::WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !(e.depth() == 1 && e.file_name() == TEMP_DIR));
    let mut nodes = Vec::new();
    for entry in walk {
        // One unreadable folder makes the whole scan unknown (rule 1).
        let entry = entry.map_err(|e| Error::internal(format!("scan failed: {e}")))?;
        if entry.path_is_symlink() {
            continue;
        }
        let Ok(rest) = entry.path().strip_prefix(root) else {
            continue;
        };
        let parts: Vec<String> = rest
            .components()
            .map(|c| to_nfc(&c.as_os_str().to_string_lossy()))
            .collect();
        let Ok(path) = RelPath::new(parts.join("/")) else {
            continue;
        };
        let metadata = fs::symlink_metadata(entry.path())
            .map_err(|e| Error::internal(format!("scan failed: {e}")))?;
        nodes.push(node(path, entry.path(), &metadata));
    }
    Ok(nodes)
}

/// The version at `full`, `None` if there is no file.
fn version_at(full: &Path) -> Result<Option<LocalVersion>> {
    match fs::symlink_metadata(full) {
        Ok(metadata) => Ok(Some(node(RelPath::root(), full, &metadata).version)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn expect_version(full: &Path, expected: Option<&LocalVersion>) -> Result<()> {
    let same = match (version_at(full)?, expected) {
        (None, None) => true,
        (Some(current), Some(expected)) => current.same(expected),
        _ => false,
    };
    if same {
        Ok(())
    } else {
        Err(Error::LocalChanged)
    }
}

/// The recycle bin of Windows does not take the `\\?\` form.
fn plain(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.len() < 250 && !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => path.to_path_buf(),
    }
}

fn to_trash(path: &Path) -> Result<()> {
    trash::delete(plain(path)).map_err(Error::internal)
}

/// Moves a finished download into place. A new file never replaces one that appeared meanwhile.
fn install(temp: &Path, target: &Path, expected: Option<&LocalVersion>) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    expect_version(target, expected)?;
    if expected.is_none() {
        match fs::hard_link(temp, target) {
            Ok(()) => {
                fs::remove_file(temp)?;
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(Error::LocalChanged),
            // File systems without hard links.
            Err(_) => expect_version(target, None)?,
        }
    }
    fs::rename(temp, target)?;
    Ok(())
}

impl MirrorProvider {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<WorkspaceId, Attached>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn root(&self, ws: WorkspaceId) -> Result<PathBuf> {
        self.lock()
            .get(&ws)
            .map(|a| a.root.clone())
            .ok_or_else(root_missing)
    }

    /// Runs `f` with the checked root on a blocking thread.
    async fn with_root<T: Send + 'static>(
        &self,
        ws: WorkspaceId,
        f: impl FnOnce(PathBuf) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let root = self.root(ws)?;
        blocking(move || {
            check_root(&root, ws)?;
            f(root)
        })
        .await
    }
}

#[async_trait]
impl LocalProvider for MirrorProvider {
    async fn attach(
        &self,
        ws: &WorkspaceConfig,
        events: mpsc::Sender<LocalEvent>,
        _fetch: Arc<dyn ContentFetcher>,
    ) -> Result<()> {
        let config = ws.clone();
        let (root, watcher) = blocking(move || {
            let root = prepare_root(&config)?;
            let watcher = watch::start(&root, events)?;
            Ok((root, watcher))
        })
        .await?;
        self.lock().insert(
            ws.id,
            Attached {
                root,
                _watcher: watcher,
            },
        );
        Ok(())
    }

    async fn detach(&self, ws: WorkspaceId) -> Result<()> {
        let removed = self.lock().remove(&ws);
        // Stopping the watcher waits for its thread.
        blocking(move || {
            drop(removed);
            Ok(())
        })
        .await
    }

    /// The files of a mirror stay; only our folder for downloads goes.
    async fn remove_workspace(&self, ws: &WorkspaceConfig) -> Result<()> {
        self.detach(ws.id).await?;
        let root = ws.local_root.clone();
        let id = ws.id;
        blocking(move || {
            if check_root(&root, id).is_ok() {
                fs::remove_dir_all(root.join(TEMP_DIR))?;
            }
            Ok(())
        })
        .await
    }

    async fn stat(&self, ws: WorkspaceId, path: &RelPath) -> Result<Option<LocalNode>> {
        let path = path.clone();
        self.with_root(ws, move |root| stat_sync(&root, &path))
            .await
    }

    async fn scan(&self, ws: WorkspaceId) -> Result<Vec<LocalNode>> {
        self.with_root(ws, |root| scan_sync(&root)).await
    }

    async fn create_folder(&self, ws: WorkspaceId, node: &RemoteNode) -> Result<()> {
        let path = node.path.rel.clone();
        self.with_root(ws, move |root| Ok(fs::create_dir_all(join(&root, &path))?))
            .await
    }

    async fn apply_remote_file(
        &self,
        ws: WorkspaceId,
        node: &RemoteNode,
        expected: Option<&LocalVersion>,
        fetch: &dyn ContentFetcher,
    ) -> Result<LocalNode> {
        let path = node.path.rel.clone();
        let (size, expected) = (node.size, expected.copied());
        let (target, temp) = {
            let path = path.clone();
            self.with_root(ws, move |root| {
                let target = match locate(&root, &path)? {
                    Some((full, _)) => full,
                    None => join(&root, &path),
                };
                // Refused before anything is loaded.
                expect_version(&target, expected.as_ref())?;
                if fs4::available_space(&root)? < size.saturating_add(RESERVE) {
                    return Err(Error::new(ErrorCode::DiskFull, "not enough free space"));
                }
                let temp = root.join(TEMP_DIR).join(format!("{}.part", uuid_like()));
                Ok((target, temp))
            })
            .await?
        };

        let download = async {
            let mut stream = fetch.fetch(&path, None).await?;
            let mut file = tokio::fs::File::create_new(&temp).await?;
            let mut hasher = BlockHasher::default();
            let mut received = 0u64;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                received += chunk.len() as u64;
                hasher.update(&chunk);
                file.write_all(&chunk).await?;
            }
            file.flush().await?;
            let hash = hasher.finish();
            if received != size || node.hash.is_some_and(|h| h != hash) {
                return Err(Error::internal(
                    "downloaded content differs from the server",
                ));
            }
            let file = file.into_std().await;
            let mtime = node.mtime;
            blocking(move || {
                if let Ok(secs) = u64::try_from(mtime) {
                    let _ = file.set_modified(UNIX_EPOCH + Duration::from_secs(secs));
                }
                file.sync_all()?;
                Ok(())
            })
            .await?;
            Ok(hash)
        };
        let result = match download.await {
            Ok(hash) => {
                let (temp, target, path) = (temp.clone(), target.clone(), path.clone());
                self.with_root(ws, move |_| {
                    install(&temp, &target, expected.as_ref())?;
                    let metadata = fs::symlink_metadata(&target)?;
                    let mut local = self::node(path, &target, &metadata);
                    local.hash = Some(hash);
                    Ok(local)
                })
                .await
            }
            Err(e) => Err(e),
        };
        if result.is_err() {
            let _ = tokio::fs::remove_file(&temp).await;
        }
        result
    }

    async fn rename(&self, ws: WorkspaceId, from: &RelPath, to: &RelPath) -> Result<()> {
        let (from, to) = (from.clone(), to.clone());
        self.with_root(ws, move |root| {
            let Some((source, _)) = locate(&root, &from)? else {
                return Err(Error::LocalChanged);
            };
            let target = join(&root, &to);
            // A change of case only names the same entry.
            let only_case = from.as_str().to_lowercase() == to.as_str().to_lowercase();
            if !only_case && locate(&root, &to)?.is_some() {
                return Err(Error::LocalChanged);
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            Ok(fs::rename(source, target)?)
        })
        .await
    }

    async fn remove(
        &self,
        ws: WorkspaceId,
        path: &RelPath,
        expected: Option<&LocalVersion>,
    ) -> Result<()> {
        let (path, expected) = (path.clone(), expected.copied());
        self.with_root(ws, move |root| {
            let Some((full, metadata)) = locate(&root, &path)? else {
                return Ok(());
            };
            if path.is_root() || metadata.is_symlink() {
                return Err(Error::LocalChanged);
            }
            if !metadata.is_dir() {
                expect_version(&full, expected.as_ref())?;
                return to_trash(&full);
            }
            let mut leftovers = Vec::new();
            for entry in fs::read_dir(&full)? {
                let entry = entry?;
                let name = to_nfc(&entry.file_name().to_string_lossy());
                let ignored = RelPath::new(name).is_ok_and(|n| is_ignored(&n));
                if !ignored || entry.file_type()?.is_dir() {
                    return Err(Error::LocalChanged);
                }
                leftovers.push(entry.path());
            }
            leftovers.iter().try_for_each(|f| to_trash(f))?;
            Ok(fs::remove_dir(&full)?)
        })
        .await
    }

    async fn discard(
        &self,
        ws: WorkspaceId,
        path: &RelPath,
        expected: &LocalVersion,
    ) -> Result<()> {
        let (path, expected) = (path.clone(), *expected);
        self.with_root(ws, move |root| {
            let Some((full, _)) = locate(&root, &path)? else {
                return Ok(());
            };
            if path.is_root() {
                return Err(Error::LocalChanged);
            }
            let current = stat_sync(&root, &path)?.ok_or(Error::LocalChanged)?;
            if !current.version.same(&expected) {
                return Err(Error::LocalChanged);
            }
            to_trash(&full)
        })
        .await
    }

    async fn mark_synced(
        &self,
        ws: WorkspaceId,
        path: &RelPath,
        _node: &RemoteNode,
        version: &LocalVersion,
    ) -> Result<()> {
        let (path, version) = (path.clone(), *version);
        self.with_root(ws, move |root| match stat_sync(&root, &path)? {
            Some(n) if n.kind == NodeKind::Folder || n.version.same(&version) => Ok(()),
            _ => Err(Error::LocalChanged),
        })
        .await
    }

    async fn open_for_upload(
        &self,
        ws: WorkspaceId,
        path: &RelPath,
    ) -> Result<(UploadSource, LocalVersion)> {
        let path = path.clone();
        self.with_root(ws, move |root| {
            let Some((full, metadata)) = locate(&root, &path)? else {
                return Err(Error::LocalChanged);
            };
            if !metadata.is_file() {
                return Err(Error::LocalChanged);
            }
            // Fails while another program has the file open for writing. Not kept open:
            // programs must be able to save while their file is uploaded.
            let mut probe = fs::OpenOptions::new();
            probe.read(true);
            #[cfg(windows)]
            std::os::windows::fs::OpenOptionsExt::share_mode(&mut probe, 1);
            drop(probe.open(&full)?);
            let version = self::node(path, &full, &metadata).version;
            Ok((UploadSource::from_file(full, version.size), version))
        })
        .await
    }

    async fn usage(&self, ws: WorkspaceId) -> Result<LocalUsage> {
        self.with_root(ws, |root| {
            let pinned = scan_sync(&root)?.iter().map(|n| n.version.size).sum();
            Ok(LocalUsage { pinned, cached: 0 })
        })
        .await
    }
}

/// A name for a temporary file that no other download uses.
fn uuid_like() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "{time:x}-{:x}-{:x}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests;
