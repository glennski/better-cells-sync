//! Local provider on the Windows Cloud Files API, architecture section 9.
//!
//! One sync root holds all streaming workspaces, one folder each. The engine creates every
//! placeholder itself, so folders open without waiting for the server.
#![cfg(windows)]

mod entry;
mod filter;
mod registration;
mod uninstall;
mod worker;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use cells_client::{RelPath, RemoteNode, UploadSource};
use cloud_filter::ext::ProviderStatus;
use cloud_filter::root::{Connection, Session as CfSession};
use sync_core::local::{join, locate, plain, relative, spelled};
use sync_core::names::{is_ignored, to_nfc};
use sync_core::{
    ContentFetcher, Error, ErrorCode, LocalEvent, LocalNode, LocalProvider, LocalUsage,
    LocalVersion, Result, WorkspaceConfig, WorkspaceId,
};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::entry::{Entry, Identity, cf_error};
use crate::filter::Filter;

pub use crate::uninstall::uninstall;

#[derive(Clone)]
pub(crate) struct Workspace {
    /// Canonical, in the `\\?\` form, so long paths work.
    root: PathBuf,
    readonly: bool,
    events: mpsc::Sender<LocalEvent>,
    fetch: Arc<dyn ContentFetcher>,
}

/// A path that Windows named, resolved to a workspace.
pub(crate) struct Found {
    id: WorkspaceId,
    rel: RelPath,
    workspace: Workspace,
}

pub(crate) enum Message {
    Event(WorkspaceId, LocalEvent),
    Changed(Vec<PathBuf>),
    Opening(PathBuf),
    Unsync(PathBuf),
    /// Apply pin states that changed while the application was not running.
    Pins(PathBuf),
    Reconnect,
}

struct Download {
    file: i64,
    range: Range<u64>,
    cancel: CancellationToken,
}

/// What the callbacks need.
pub(crate) struct Shared {
    runtime: Handle,
    workspaces: RwLock<HashMap<WorkspaceId, Workspace>>,
    downloads: Mutex<Vec<Download>>,
    loads: Mutex<HashSet<PathBuf>>,
    messages: mpsc::UnboundedSender<Message>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `full` below `root`, ignoring the case of names like Windows does.
fn below(root: &Path, full: &Path) -> Option<PathBuf> {
    let lower = |c: std::path::Component<'_>| c.as_os_str().to_string_lossy().to_lowercase();
    let (root, full) = (plain(root), plain(full));
    let mut parts = full.components();
    for expected in root.components() {
        if lower(parts.next()?) != lower(expected) {
            return None;
        }
    }
    Some(parts.as_path().to_path_buf())
}

impl Shared {
    fn workspaces(&self) -> std::sync::RwLockReadGuard<'_, HashMap<WorkspaceId, Workspace>> {
        self.workspaces
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn find(&self, full: &Path) -> Option<Found> {
        self.workspaces().iter().find_map(|(id, ws)| {
            let rest = below(&ws.root, full)?;
            Some(Found {
                id: *id,
                rel: relative(Path::new(""), &rest)?,
                workspace: ws.clone(),
            })
        })
    }

    fn post(&self, message: Message) {
        let _ = self.messages.send(message);
    }

    async fn send(&self, id: WorkspaceId, event: LocalEvent) {
        let events = self.workspaces().get(&id).map(|ws| ws.events.clone());
        if let Some(events) = events {
            let _ = events.send(event).await;
        }
    }

    async fn rescan(&self) {
        let ids: Vec<WorkspaceId> = self.workspaces().keys().copied().collect();
        for id in ids {
            self.send(id, LocalEvent::Rescan).await;
        }
    }

    fn start_download(&self, file: i64, range: Range<u64>) -> CancellationToken {
        let cancel = CancellationToken::new();
        lock(&self.downloads).push(Download {
            file,
            range,
            cancel: cancel.clone(),
        });
        cancel
    }

    fn end_download(&self, file: i64, range: &Range<u64>) {
        let mut downloads = lock(&self.downloads);
        if let Some(at) = downloads
            .iter()
            .position(|d| d.file == file && d.range == *range)
        {
            downloads.swap_remove(at);
        }
    }

    fn cancel_downloads(&self, file: i64, range: &Range<u64>) {
        lock(&self.downloads)
            .iter()
            .filter(|d| d.file == file && d.range.start < range.end && range.start < d.range.end)
            .for_each(|d| d.cancel.cancel());
    }

    fn claim_load(&self, path: &Path) -> bool {
        lock(&self.loads).insert(path.to_path_buf())
    }

    fn release_load(&self, path: &Path) {
        lock(&self.loads).remove(path);
    }
}

/// The connection to the registered sync root.
pub(crate) struct Session {
    folder: PathBuf,
    epoch: u64,
    connection: Option<Connection<Filter>>,
}

pub(crate) type SessionSlot = tokio::sync::Mutex<Option<Session>>;

fn connect(folder: &Path, shared: Arc<Shared>) -> Result<Connection<Filter>> {
    CfSession::new()
        .connect(plain(folder), Filter(shared))
        .map_err(cf_error)
}

impl Session {
    async fn reconnect(slot: &SessionSlot, shared: &Arc<Shared>) {
        let mut slot = slot.lock().await;
        let Some(session) = slot.as_mut() else { return };
        let (old, folder, shared) = (
            session.connection.take(),
            session.folder.clone(),
            shared.clone(),
        );
        let connected = tokio::task::spawn_blocking(move || {
            drop(old);
            connect(&folder, shared)
        })
        .await
        .map_err(Error::internal)
        .and_then(|r| r);
        match connected {
            Ok(connection) => session.connection = Some(connection),
            Err(e) => {
                tracing::error!("reconnecting the sync root failed: {e}");
                *slot = None;
            }
        }
    }
}

pub struct WindowsProvider {
    shared: Arc<Shared>,
    session: Arc<SessionSlot>,
}

fn root_missing() -> Error {
    Error::new(ErrorCode::LocalRootMissing, "folder is not there")
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(Error::internal)?
}

fn same_folder(a: &Path, b: &Path) -> bool {
    below(a, b).is_some_and(|rest| rest.as_os_str().is_empty())
}

/// Creates or checks the folder of a workspace.
fn prepare_folder(folder: &Path, ws: &WorkspaceConfig, epoch: u64) -> Result<()> {
    let expected = Identity {
        ws: ws.id.0,
        uuid: String::new(),
        epoch: Some(epoch),
    };
    match entry::read(folder)? {
        Some(e) if !e.folder => Err(root_missing()),
        // Rule 2: a folder that is not ours would look like "everything was deleted".
        Some(_) if ws.initialized => {
            if entry::identity(folder) == Some(expected) {
                Ok(())
            } else {
                Err(root_missing())
            }
        }
        Some(e) => entry::mark_synced(folder, e.in_sync.is_some(), &expected, None),
        None if ws.initialized => Err(root_missing()),
        None => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
            entry::create(folder, true, 0, now, &expected)
        }
    }
}

/// Registers the sync root if needed and prepares the folder of the workspace.
/// Answers the sync root, the number of the registration and the workspace folder.
fn prepare(
    ws: &WorkspaceConfig,
    active: Option<(PathBuf, u64)>,
) -> Result<(PathBuf, u64, PathBuf)> {
    let (Some(parent), Some(name)) = (ws.local_root.parent(), ws.local_root.file_name()) else {
        return Err(root_missing());
    };
    if !ws.initialized {
        fs::create_dir_all(parent)?;
    }
    let parent = fs::canonicalize(parent).map_err(|_| root_missing())?;
    let epoch = match active {
        Some((folder, epoch)) if same_folder(&folder, &parent) => epoch,
        // Windows gets one sync root; the engine moves all workspaces together.
        Some(_) => return Err(root_missing()),
        None => {
            registration::check_supported(&parent)?;
            registration::ensure(&parent, &ws.account_id, ws.initialized)?
        }
    };
    let folder = parent.join(name);
    prepare_folder(&folder, ws, epoch)?;
    Ok((parent, epoch, folder))
}

/// Removes the folder of a workspace and, with the last one, the registration.
fn remove_folder(folder: &Path, id: WorkspaceId, account_id: &str) -> Result<()> {
    if entry::identity(folder).is_some_and(|i| i.ws == id.0) {
        let mut entries = entry::walk(folder)?;
        // Content before its folder.
        entries.reverse();
        for (path, e) in entries {
            if e.folder {
                fs::remove_dir(&path)?;
            } else {
                let name = path.file_name().map(|n| to_nfc(&n.to_string_lossy()));
                let ignored = name
                    .and_then(|n| RelPath::new(n).ok())
                    .is_some_and(|n| is_ignored(&n));
                entry::delete_file(&path, ignored || e.in_sync == Some(true))?;
            }
        }
        fs::remove_dir(folder)?;
    }
    if let Some(root) = folder.parent() {
        let others = fs::read_dir(root)
            .map(|entries| entries.flatten().any(|e| e.path().is_dir()))
            .unwrap_or(false);
        if !others {
            registration::unregister(account_id)?;
            // Only if nothing is left in it.
            let _ = fs::remove_dir(root);
        }
    }
    Ok(())
}

impl WindowsProvider {
    /// Must be called inside the Tokio runtime that runs the engine.
    pub fn new() -> Self {
        let (messages, receiver) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            runtime: Handle::current(),
            workspaces: RwLock::default(),
            downloads: Mutex::default(),
            loads: Mutex::default(),
            messages,
        });
        let session = Arc::new(SessionSlot::default());
        tokio::spawn(worker::run(
            Arc::downgrade(&shared),
            Arc::downgrade(&session),
            receiver,
        ));
        Self { shared, session }
    }

    /// The state Explorer shows for the sync root.
    pub async fn set_status(&self, online: bool, syncing: bool) {
        let status = match (online, syncing) {
            (false, _) => ProviderStatus::ConnectivityLost,
            (true, true) => ProviderStatus::SyncIncremental,
            (true, false) => ProviderStatus::Idle,
        };
        let session = self.session.lock().await;
        if let Some(connection) = session.as_ref().and_then(|s| s.connection.as_ref()) {
            let _ = connection.set_status(status);
        }
    }

    fn forget(&self, ws: WorkspaceId) {
        self.shared
            .workspaces
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&ws);
    }

    /// Disconnects once no workspace is attached.
    async fn disconnect_if_unused(&self) -> Result<()> {
        let mut slot = self.session.lock().await;
        // Checked under the lock: an attach may have finished meanwhile.
        if !self.shared.workspaces().is_empty() {
            return Ok(());
        }
        let session = slot.take();
        // Disconnecting waits for the watcher thread.
        blocking(move || {
            drop(session);
            Ok(())
        })
        .await
    }

    /// Runs `f` with the workspace folder, if it is there, on a blocking thread.
    async fn with_root<T: Send + 'static>(
        &self,
        ws: WorkspaceId,
        f: impl FnOnce(PathBuf) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let root = self
            .shared
            .workspaces()
            .get(&ws)
            .map(|w| w.root.clone())
            .ok_or_else(root_missing)?;
        blocking(move || {
            if entry::read(&root)?.is_none_or(|e| !e.folder) {
                return Err(root_missing());
            }
            f(root)
        })
        .await
    }
}

impl Default for WindowsProvider {
    fn default() -> Self {
        Self::new()
    }
}

/// The entry that `path` names with its state.
fn find_entry(root: &Path, path: &RelPath) -> Result<Option<(PathBuf, Entry)>> {
    let Some((full, _)) = locate(root, path)? else {
        return Ok(None);
    };
    Ok(entry::read(&full)?.map(|e| (full, e)))
}

/// Creates the missing folders down to `path` as placeholders. Answers whether the last
/// existing folder is pinned, which new content inherits.
fn create_folders(
    root: &Path,
    path: &RelPath,
    ws: WorkspaceId,
    mtime: i64,
    uuid: &str,
) -> Result<bool> {
    let mut current = root.to_path_buf();
    let mut pinned = entry::read(&current)?.is_some_and(|e| e.pinned());
    let count = path.segments().count();
    for (index, segment) in path.segments().enumerate() {
        current.push(segment);
        match entry::read(&current)? {
            Some(e) if e.folder => pinned = e.pinned(),
            Some(_) => return Err(Error::LocalChanged),
            None => {
                let uuid = if index + 1 == count { uuid } else { "" };
                entry::create(&current, true, 0, mtime, &Identity::node(ws.0, uuid))?;
                if pinned {
                    entry::set_pinned(&current, true)?;
                }
            }
        }
    }
    Ok(pinned)
}

#[async_trait]
impl LocalProvider for WindowsProvider {
    async fn attach(
        &self,
        ws: &WorkspaceConfig,
        events: mpsc::Sender<LocalEvent>,
        fetch: Arc<dyn ContentFetcher>,
    ) -> Result<()> {
        let mut session = self.session.lock().await;
        let active = session.as_ref().map(|s| (s.folder.clone(), s.epoch));
        let (config, shared, connected) = (ws.clone(), self.shared.clone(), session.is_some());
        let (parent, epoch, folder, connection) = blocking(move || {
            let (parent, epoch, folder) = prepare(&config, active)?;
            let connection = if connected {
                None
            } else {
                Some(connect(&parent, shared)?)
            };
            Ok((parent, epoch, folder, connection))
        })
        .await?;
        if let Some(connection) = connection {
            *session = Some(Session {
                folder: parent,
                epoch,
                connection: Some(connection),
            });
        }
        self.shared
            .workspaces
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                ws.id,
                Workspace {
                    root: folder.clone(),
                    readonly: ws.readonly,
                    events,
                    fetch,
                },
            );
        self.shared.post(Message::Pins(folder));
        Ok(())
    }

    async fn detach(&self, ws: WorkspaceId) -> Result<()> {
        self.forget(ws);
        self.disconnect_if_unused().await
    }

    async fn remove_workspace(&self, ws: &WorkspaceConfig) -> Result<()> {
        // Forgotten first: nothing that happens now is reported (rule 7). The connection stays
        // until the placeholders are gone.
        self.forget(ws.id);
        let (folder, id, account) = (ws.local_root.clone(), ws.id, ws.account_id.clone());
        let removed = blocking(move || remove_folder(&folder, id, &account)).await;
        self.disconnect_if_unused().await?;
        removed
    }

    async fn stat(&self, ws: WorkspaceId, path: &RelPath) -> Result<Option<LocalNode>> {
        let path = path.clone();
        self.with_root(ws, move |root| {
            Ok(find_entry(&root, &path)?
                .map(|(full, e)| entry::node(spelled(&root, &full, &path), &full, &e)))
        })
        .await
    }

    async fn scan(&self, ws: WorkspaceId) -> Result<Vec<LocalNode>> {
        self.with_root(ws, |root| {
            Ok(entry::walk(&root)?
                .into_iter()
                .filter_map(|(full, e)| Some(entry::node(relative(&root, &full)?, &full, &e)))
                .collect())
        })
        .await
    }

    async fn create_folder(&self, ws: WorkspaceId, node: &RemoteNode) -> Result<()> {
        let (path, mtime, uuid) = (node.path.rel.clone(), node.mtime, node.uuid.clone());
        self.with_root(ws, move |root| {
            create_folders(&root, &path, ws, mtime, &uuid).map(|_| ())
        })
        .await
    }

    async fn apply_remote_file(
        &self,
        ws: WorkspaceId,
        node: &RemoteNode,
        expected: Option<&LocalVersion>,
        _fetch: &dyn ContentFetcher,
    ) -> Result<LocalNode> {
        let (path, expected) = (node.path.rel.clone(), expected.copied());
        let (size, mtime, uuid) = (node.size, node.mtime, node.uuid.clone());
        self.with_root(ws, move |root| {
            let identity = Identity::node(ws.0, &uuid);
            let full = match (find_entry(&root, &path)?, expected) {
                (None, None) => {
                    let parent = path.parent().unwrap_or_else(RelPath::root);
                    let pinned = create_folders(&root, &parent, ws, mtime, "")?;
                    let full = join(&root, &path);
                    entry::create(&full, false, size, mtime, &identity)?;
                    if pinned {
                        entry::set_pinned(&full, true)?;
                    }
                    full
                }
                (Some((full, e)), Some(expected))
                    if !e.folder && entry::version(&full, &e).same(&expected) =>
                {
                    // Content that is unchanged but not marked so (a new time only, or an
                    // ordinary file) is marked first; the number stops this if it was written.
                    if e.in_sync != Some(true) {
                        entry::mark_synced(&full, e.in_sync.is_some(), &identity, expected.usn)?;
                    }
                    // Pinned content cannot be dropped.
                    if e.pinned() {
                        entry::set_pinned(&full, false)?;
                    }
                    let refreshed = entry::refresh(&full, false, size, mtime, &identity);
                    if e.pinned() {
                        entry::set_pinned(&full, true)?;
                    }
                    refreshed?;
                    full
                }
                _ => return Err(Error::LocalChanged),
            };
            let e = entry::read(&full)?.ok_or(Error::LocalChanged)?;
            Ok(entry::node(path, &full, &e))
        })
        .await
    }

    async fn rename(&self, ws: WorkspaceId, from: &RelPath, to: &RelPath) -> Result<()> {
        let (from, to) = (from.clone(), to.clone());
        self.with_root(ws, move |root| {
            let Some((source, _)) = locate(&root, &from)? else {
                return Err(Error::LocalChanged);
            };
            // A change of case only names the same entry.
            let only_case = from.as_str().to_lowercase() == to.as_str().to_lowercase();
            if !only_case && locate(&root, &to)?.is_some() {
                return Err(Error::LocalChanged);
            }
            let parent = to.parent().unwrap_or_else(RelPath::root);
            create_folders(&root, &parent, ws, 0, "")?;
            Ok(fs::rename(source, join(&root, &to))?)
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
            let Some((full, e)) = find_entry(&root, &path)? else {
                return Ok(());
            };
            if path.is_root() {
                return Err(Error::LocalChanged);
            }
            if !e.folder {
                let current = entry::version(&full, &e);
                if !expected.is_some_and(|v| v.same(&current)) {
                    return Err(Error::LocalChanged);
                }
                // What is not in sync goes to the recycle bin.
                return entry::delete_file(&full, e.in_sync == Some(true));
            }
            let mut leftovers = Vec::new();
            for item in fs::read_dir(&full)? {
                let item = item?;
                let name = to_nfc(&item.file_name().to_string_lossy());
                let ignored = RelPath::new(name).is_ok_and(|n| is_ignored(&n));
                if !ignored || item.file_type()?.is_dir() {
                    return Err(Error::LocalChanged);
                }
                leftovers.push(item.path());
            }
            leftovers.iter().try_for_each(|f| entry::to_trash(f))?;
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
            let Some((full, e)) = find_entry(&root, &path)? else {
                return Ok(());
            };
            if path.is_root() || !entry::version(&full, &e).same(&expected) {
                return Err(Error::LocalChanged);
            }
            entry::to_trash(&full)
        })
        .await
    }

    async fn mark_synced(
        &self,
        ws: WorkspaceId,
        path: &RelPath,
        node: &RemoteNode,
        version: &LocalVersion,
    ) -> Result<()> {
        let (path, version, uuid) = (path.clone(), *version, node.uuid.clone());
        self.with_root(ws, move |root| {
            let Some((full, e)) = find_entry(&root, &path)? else {
                return Err(Error::LocalChanged);
            };
            let identity = Identity::node(ws.0, &uuid);
            let is_placeholder = e.in_sync.is_some();
            if e.folder {
                return entry::mark_synced(&full, is_placeholder, &identity, None);
            }
            if !entry::version(&full, &e).same(&version) {
                return Err(Error::LocalChanged);
            }
            entry::mark_synced(&full, is_placeholder, &identity, version.usn)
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
            let Some((full, e)) = find_entry(&root, &path)? else {
                return Err(Error::LocalChanged);
            };
            if e.folder || e.size != 0 && e.in_sync.is_none() && !e.complete() {
                return Err(Error::LocalChanged);
            }
            // Reading would ask this workspace for content that belongs to another one.
            if !e.complete() && entry::identity(&full).is_some_and(|i| i.ws != ws.0) {
                return Err(Error::internal(
                    "the content of this file is not on this disk",
                ));
            }
            // Fails while another program has the file open for writing. Not kept open:
            // programs must be able to save while their file is uploaded.
            entry::probe_readable(&full)?;
            let version = entry::version(&full, &e);
            Ok((UploadSource::from_file(full, version.size), version))
        })
        .await
    }

    async fn usage(&self, ws: WorkspaceId) -> Result<LocalUsage> {
        self.with_root(ws, |root| {
            let mut usage = LocalUsage::default();
            for (path, e) in entry::walk(&root)? {
                if e.folder {
                    continue;
                }
                match e.in_sync {
                    // Never uploaded: it cannot be freed.
                    None => usage.pinned += e.size,
                    Some(_) if e.pinned() => usage.pinned += entry::bytes_on_disk(&path),
                    Some(_) => usage.cached += entry::bytes_on_disk(&path),
                }
            }
            Ok(usage)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_matched_like_windows_does() {
        let root = Path::new(r"\\?\C:\Users\a\Better Cells\Marketing");
        let inside = Path::new(r"c:\users\A\better cells\marketing\Sub\File.txt");
        assert_eq!(below(root, inside), Some(PathBuf::from(r"Sub\File.txt")));
        assert_eq!(
            below(root, Path::new(r"C:\Users\a\Better Cells\Other")),
            None
        );
        assert!(same_folder(
            root,
            Path::new(r"C:\Users\a\Better Cells\Marketing")
        ));
    }
}
