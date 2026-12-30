//! A server and a file system in memory.

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use bytes::Bytes;
use cells_client::{
    BlockHash, BlockHasher, CellsError, ChangeKind, MultipartState, NodeKind, RateLimiter, RelPath,
    RemoteChange, RemoteNode, RemotePath, RemoteWorkspace, UploadSource, WorkspaceStats,
};
use futures::StreamExt;
use futures::stream::BoxStream;
use tokio::sync::mpsc;

use crate::code::{Error, ErrorCode, Result};
use crate::names::is_ignored;
use crate::provider::{
    Availability, ContentFetcher, LocalEvent, LocalNode, LocalProvider, LocalUsage, LocalVersion,
    WorkspaceConfig, WorkspaceId,
};
use crate::remote::{Remote, Upload};

type ServerResult<T> = cells_client::Result<T>;
type Hook = Box<dyn FnOnce() + Send>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn hash(data: &[u8]) -> BlockHash {
    let mut hasher = BlockHasher::default();
    hasher.update(data);
    hasher.finish()
}

// Server

#[derive(Clone)]
struct Entry {
    uuid: String,
    folder: bool,
    data: Bytes,
    mtime: i64,
}

#[derive(Default)]
struct Server {
    /// Keyed by server path, `slug/a/b`.
    entries: BTreeMap<String, Entry>,
    workspaces: Vec<String>,
    recycled: Vec<Bytes>,
    watchers: Vec<(String, mpsc::UnboundedSender<ServerResult<RemoteChange>>)>,
    next: i64,
    offline: bool,
    broken_listing: bool,
    uploads: u32,
    deletes: u32,
    during_listing: Option<Hook>,
    during_upload: Option<Hook>,
    /// The next upload reports one finished part and then loses the connection.
    break_upload: bool,
    /// What the last upload was asked to continue.
    resumed: Option<MultipartState>,
}

impl Server {
    fn check(&self) -> ServerResult<()> {
        match self.offline {
            true => Err(CellsError::Offline("fake".into())),
            false => Ok(()),
        }
    }

    fn node(&self, path: &str) -> Option<RemoteNode> {
        let entry = self.entries.get(path)?;
        Some(RemoteNode {
            uuid: entry.uuid.clone(),
            path: RemotePath::parse(path)?,
            kind: if entry.folder {
                NodeKind::Folder
            } else {
                NodeKind::File
            },
            size: entry.data.len() as u64,
            mtime: entry.mtime,
            hash: (!entry.folder).then(|| hash(&entry.data)),
            pending: false,
            readonly: false,
        })
    }

    fn insert(&mut self, path: &str, folder: bool, data: Bytes) {
        if let Some((parent, _)) = path.rsplit_once('/')
            && parent.contains('/')
            && !self.entries.contains_key(parent)
        {
            self.insert(parent, true, Bytes::new());
        }
        self.next += 1;
        let existed = self.entries.get(path).map(|e| e.uuid.clone());
        let kind = if existed.is_some() {
            ChangeKind::Updated
        } else {
            ChangeKind::Created
        };
        let uuid = existed.unwrap_or_else(|| format!("node-{}", self.next));
        self.entries.insert(
            path.to_string(),
            Entry {
                uuid,
                folder,
                data,
                mtime: self.next,
            },
        );
        self.emit(kind, path, None, folder);
    }

    fn below(&self, path: &str) -> Vec<String> {
        let prefix = format!("{path}/");
        self.entries
            .keys()
            .filter(|k| *k == path || k.starts_with(&prefix))
            .cloned()
            .collect()
    }

    fn remove(&mut self, path: &str) {
        let folder = self.entries.get(path).is_some_and(|e| e.folder);
        for key in self.below(path) {
            if let Some(entry) = self.entries.remove(&key)
                && !entry.folder
            {
                self.recycled.push(entry.data);
            }
        }
        self.emit(ChangeKind::Deleted, path, None, folder);
    }

    fn rename(&mut self, from: &str, to: &str) {
        let folder = self.entries.get(from).is_some_and(|e| e.folder);
        for key in self.below(from) {
            if let Some(entry) = self.entries.remove(&key) {
                self.entries
                    .insert(format!("{to}{}", &key[from.len()..]), entry);
            }
        }
        self.emit(ChangeKind::Moved, to, Some(from), folder);
    }

    fn emit(&mut self, kind: ChangeKind, path: &str, from: Option<&str>, is_folder: bool) {
        let Some(path) = RemotePath::parse(path) else {
            return;
        };
        let change = RemoteChange {
            kind,
            from: from.and_then(RemotePath::parse),
            is_folder,
            path,
        };
        self.watchers.retain(|(slug, sender)| {
            *slug != change.path.slug || sender.send(Ok(change.clone())).is_ok()
        });
    }
}

#[derive(Clone, Default)]
pub struct FakeRemote(Arc<Mutex<Server>>);

impl FakeRemote {
    pub fn new(workspaces: &[&str]) -> Self {
        let remote = Self::default();
        lock(&remote.0).workspaces = workspaces.iter().map(ToString::to_string).collect();
        remote
    }

    pub fn put(&self, path: &str, data: &str) {
        lock(&self.0).insert(path, false, Bytes::copy_from_slice(data.as_bytes()));
    }

    pub fn mkdir(&self, path: &str) {
        lock(&self.0).insert(path, true, Bytes::new());
    }

    pub fn delete(&self, path: &str) {
        lock(&self.0).remove(path);
    }

    pub fn move_entry(&self, from: &str, to: &str) {
        lock(&self.0).rename(from, to);
    }

    /// Server path and content of every file.
    pub fn files(&self) -> BTreeMap<String, String> {
        lock(&self.0)
            .entries
            .iter()
            .filter(|(_, e)| !e.folder)
            .map(|(k, e)| (k.clone(), String::from_utf8_lossy(&e.data).into_owned()))
            .collect()
    }

    pub fn recycled(&self) -> Vec<String> {
        lock(&self.0)
            .recycled
            .iter()
            .map(|d| String::from_utf8_lossy(d).into_owned())
            .collect()
    }

    pub fn set_offline(&self, offline: bool) {
        let mut server = lock(&self.0);
        server.offline = offline;
        if offline {
            server.watchers.clear();
        }
    }

    pub fn set_broken_listing(&self, broken: bool) {
        lock(&self.0).broken_listing = broken;
    }

    /// Takes the right away.
    pub fn revoke(&self, slug: &str) {
        let mut server = lock(&self.0);
        server.workspaces.retain(|s| s != slug);
        server.watchers.clear();
    }

    /// Runs `hook` after the next listing was taken but before it is delivered.
    pub fn during_next_listing(&self, hook: impl FnOnce() + Send + 'static) {
        lock(&self.0).during_listing = Some(Box::new(hook));
    }

    /// Runs `hook` after the next upload has read its content.
    pub fn during_next_upload(&self, hook: impl FnOnce() + Send + 'static) {
        lock(&self.0).during_upload = Some(Box::new(hook));
    }

    pub fn break_next_upload(&self) {
        lock(&self.0).break_upload = true;
    }

    pub fn resumed(&self) -> Option<MultipartState> {
        lock(&self.0).resumed.clone()
    }

    pub fn uploads(&self) -> u32 {
        lock(&self.0).uploads
    }

    pub fn deletes(&self) -> u32 {
        lock(&self.0).deletes
    }
}

#[async_trait]
impl Remote for FakeRemote {
    async fn workspaces(&self) -> ServerResult<Vec<RemoteWorkspace>> {
        let server = lock(&self.0);
        server.check()?;
        Ok(server
            .workspaces
            .iter()
            .map(|slug| RemoteWorkspace {
                uuid: slug.clone(),
                slug: slug.clone(),
                label: slug.clone(),
                scope: "ROOM".into(),
                readonly: false,
            })
            .collect())
    }

    async fn workspace_stats(&self, _slug: &str) -> ServerResult<WorkspaceStats> {
        Ok(WorkspaceStats::default())
    }

    async fn stat(&self, path: &RemotePath) -> ServerResult<Option<RemoteNode>> {
        let server = lock(&self.0);
        server.check()?;
        Ok(server.node(&path.server_path()))
    }

    fn list_recursive(&self, path: &RemotePath) -> BoxStream<'static, ServerResult<RemoteNode>> {
        let mut server = lock(&self.0);
        let hook = server.during_listing.take();
        let prefix = format!("{}/", path.server_path());
        let mut items: Vec<ServerResult<RemoteNode>> = server
            .entries
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .filter_map(|k| server.node(k))
            .map(Ok)
            .collect();
        if server.broken_listing || server.offline {
            items.truncate(items.len() / 2);
            items.push(Err(CellsError::Offline("listing broke off".into())));
        }
        drop(server);
        if let Some(hook) = hook {
            hook();
        }
        futures::stream::iter(items).boxed()
    }

    async fn changes(
        &self,
        slug: &str,
    ) -> ServerResult<BoxStream<'static, ServerResult<RemoteChange>>> {
        let mut server = lock(&self.0);
        server.check()?;
        let (sender, receiver) = mpsc::unbounded_channel();
        server.watchers.push((slug.to_string(), sender));
        Ok(futures::stream::unfold(
            receiver,
            |mut r| async move { r.recv().await.map(|i| (i, r)) },
        )
        .boxed())
    }

    async fn create_folder(&self, path: &RemotePath) -> ServerResult<RemoteNode> {
        let mut server = lock(&self.0);
        server.check()?;
        let key = path.server_path();
        if !server.entries.contains_key(&key) {
            server.insert(&key, true, Bytes::new());
        }
        server.node(&key).ok_or(CellsError::NotFound)
    }

    async fn rename(&self, from: &RemotePath, to: &RemotePath) -> ServerResult<RemoteNode> {
        let mut server = lock(&self.0);
        server.check()?;
        if server.entries.contains_key(&to.server_path()) {
            return Err(CellsError::AlreadyExists);
        }
        server.rename(&from.server_path(), &to.server_path());
        server.node(&to.server_path()).ok_or(CellsError::NotFound)
    }

    async fn delete_to_recycle_bin(&self, path: &RemotePath) -> ServerResult<()> {
        let mut server = lock(&self.0);
        server.check()?;
        server.deletes += 1;
        server.remove(&path.server_path());
        Ok(())
    }

    async fn search(
        &self,
        text: &str,
        slugs: &[String],
        limit: u32,
    ) -> ServerResult<Vec<RemoteNode>> {
        let server = lock(&self.0);
        Ok(server
            .entries
            .keys()
            .filter(|k| k.contains(text))
            .filter_map(|k| server.node(k))
            .filter(|n| slugs.contains(&n.path.slug))
            .take(limit as usize)
            .collect())
    }

    async fn download(
        &self,
        path: &RemotePath,
        range: Option<Range<u64>>,
        _limiter: Arc<RateLimiter>,
    ) -> ServerResult<BoxStream<'static, ServerResult<Bytes>>> {
        let server = lock(&self.0);
        server.check()?;
        let data = server
            .entries
            .get(&path.server_path())
            .ok_or(CellsError::NotFound)?
            .data
            .clone();
        let data = match range {
            Some(r) => data.slice(r.start as usize..(r.end as usize).min(data.len())),
            None => data,
        };
        Ok(futures::stream::iter([Ok(data)]).boxed())
    }

    async fn upload(&self, path: &RemotePath, upload: Upload) -> ServerResult<RemoteNode> {
        let mut data = Vec::new();
        upload.source.reader(0)?.read_to_end(&mut data)?;
        let hook = lock(&self.0).during_upload.take();
        if let Some(hook) = hook {
            hook();
        }
        {
            // The guard must be gone before the sleep below.
            let mut server = lock(&self.0);
            server.check()?;
            server.resumed = upload.resume;
            if !std::mem::take(&mut server.break_upload) {
                server.uploads += 1;
                (upload.on_progress)(data.len() as u64);
                let key = path.server_path();
                server.insert(&key, false, data.into());
                return server.node(&key).ok_or(CellsError::NotFound);
            }
        }
        (upload.on_state)(&MultipartState {
            upload_id: "u".into(),
            part_size: 1,
            parts: vec![(1, "t".into())],
        });
        // Lets the engine store the part before the connection is gone.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        Err(CellsError::Offline("connection lost".into()))
    }
}

// File system

#[derive(Clone)]
struct File {
    folder: bool,
    data: Bytes,
    mtime_ns: i64,
    id: u64,
}

impl File {
    fn version(&self) -> LocalVersion {
        LocalVersion {
            size: self.data.len() as u64,
            mtime_ns: self.mtime_ns,
            file_id: self.id,
            usn: None,
        }
    }

    fn node(&self, path: &RelPath) -> LocalNode {
        LocalNode {
            path: path.clone(),
            kind: if self.folder {
                NodeKind::Folder
            } else {
                NodeKind::File
            },
            version: self.version(),
            availability: Availability::Mirrored,
            dirty: false,
            hash: None,
        }
    }
}

type Tree = BTreeMap<RelPath, File>;

#[derive(Default)]
struct Disk {
    /// Folders by their path, so they survive detaching.
    roots: HashMap<PathBuf, Tree>,
    attached: HashMap<WorkspaceId, (PathBuf, mpsc::Sender<LocalEvent>)>,
    trash: Vec<Bytes>,
    next: u64,
    /// Calls that fail the next time.
    failing: Vec<&'static str>,
}

impl Disk {
    fn fail(&mut self, call: &'static str) -> Result<()> {
        match self.failing.iter().position(|c| *c == call) {
            Some(i) => {
                self.failing.remove(i);
                Err(Error::internal(format!("{call} was told to fail")))
            }
            None => Ok(()),
        }
    }

    fn tick(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn tree(&mut self, ws: WorkspaceId) -> Result<&mut Tree> {
        let root = self
            .attached
            .get(&ws)
            .map(|(root, _)| root.clone())
            .ok_or_else(|| Error::new(ErrorCode::LocalRootMissing, "not attached"))?;
        Ok(self.roots.entry(root).or_default())
    }

    fn emit(&self, ws: WorkspaceId, event: LocalEvent) {
        if let Some((_, sender)) = self.attached.get(&ws) {
            let _ = sender.try_send(event);
        }
    }

    fn put(
        &mut self,
        ws: WorkspaceId,
        path: &RelPath,
        folder: bool,
        data: Bytes,
    ) -> Result<LocalNode> {
        let mut parent = path.parent();
        while let Some(p) = parent.filter(|p| !p.is_root()) {
            parent = p.parent();
            if !self.tree(ws)?.contains_key(&p) {
                let id = self.tick();
                let file = File {
                    folder: true,
                    data: Bytes::new(),
                    mtime_ns: id as i64,
                    id,
                };
                self.tree(ws)?.insert(p, file);
            }
        }
        let now = self.tick();
        let id = self.tree(ws)?.get(path).map_or(now, |f| f.id);
        let file = File {
            folder,
            data,
            mtime_ns: now as i64 * 1_000_000,
            id,
        };
        let node = file.node(path);
        self.tree(ws)?.insert(path.clone(), file);
        Ok(node)
    }

    fn take(&mut self, ws: WorkspaceId, path: &RelPath) -> Result<()> {
        let keys: Vec<RelPath> = self
            .tree(ws)?
            .keys()
            .filter(|k| k.starts_with(path))
            .cloned()
            .collect();
        for key in keys {
            if let Some(file) = self.tree(ws)?.remove(&key)
                && !file.folder
            {
                self.trash.push(file.data);
            }
        }
        Ok(())
    }

    fn shift(&mut self, ws: WorkspaceId, from: &RelPath, to: &RelPath) -> Result<()> {
        let tree = self.tree(ws)?;
        if tree.contains_key(to) {
            return Err(Error::LocalChanged);
        }
        let keys: Vec<RelPath> = tree
            .keys()
            .filter(|k| k.starts_with(from))
            .cloned()
            .collect();
        for key in keys {
            let new = if key == *from {
                Some(to.clone())
            } else {
                key.rebase(from, to)
            };
            if let (Some(new), Some(file)) = (new, tree.remove(&key)) {
                tree.insert(new, file);
            }
        }
        Ok(())
    }
}

/// Behaves like a mirror folder.
#[derive(Clone, Default)]
pub struct FakeProvider(Arc<Mutex<Disk>>);

fn rel(path: &str) -> RelPath {
    RelPath::new(path).unwrap_or_default()
}

impl FakeProvider {
    // What a user does.

    pub fn write(&self, ws: WorkspaceId, path: &str, data: &str) {
        let mut disk = lock(&self.0);
        if disk
            .put(
                ws,
                &rel(path),
                false,
                Bytes::copy_from_slice(data.as_bytes()),
            )
            .is_ok()
        {
            disk.emit(ws, LocalEvent::Changed(rel(path)));
        }
    }

    pub fn delete(&self, ws: WorkspaceId, path: &str) {
        let mut disk = lock(&self.0);
        if disk.take(ws, &rel(path)).is_ok() {
            disk.emit(ws, LocalEvent::Removed(rel(path)));
        }
    }

    pub fn move_entry(&self, ws: WorkspaceId, from: &str, to: &str) {
        let mut disk = lock(&self.0);
        if disk.shift(ws, &rel(from), &rel(to)).is_ok() {
            disk.emit(
                ws,
                LocalEvent::Renamed {
                    from: rel(from),
                    to: rel(to),
                },
            );
        }
    }

    pub fn files(&self, ws: WorkspaceId) -> BTreeMap<String, String> {
        let mut disk = lock(&self.0);
        let Ok(tree) = disk.tree(ws) else {
            return BTreeMap::new();
        };
        tree.iter()
            .filter(|(_, f)| !f.folder)
            .map(|(k, f)| (k.to_string(), String::from_utf8_lossy(&f.data).into_owned()))
            .collect()
    }

    /// Makes the next call of this name fail: `scan` or `remove_workspace`.
    pub fn fail_next(&self, call: &'static str) {
        lock(&self.0).failing.push(call);
    }

    pub fn trash(&self) -> Vec<String> {
        lock(&self.0)
            .trash
            .iter()
            .map(|d| String::from_utf8_lossy(d).into_owned())
            .collect()
    }
}

#[async_trait]
impl LocalProvider for FakeProvider {
    async fn attach(
        &self,
        ws: &WorkspaceConfig,
        events: mpsc::Sender<LocalEvent>,
        _fetch: Arc<dyn ContentFetcher>,
    ) -> Result<()> {
        lock(&self.0)
            .attached
            .insert(ws.id, (ws.local_root.clone(), events));
        Ok(())
    }

    async fn detach(&self, ws: WorkspaceId) -> Result<()> {
        lock(&self.0).attached.remove(&ws);
        Ok(())
    }

    async fn remove_workspace(&self, ws: &WorkspaceConfig) -> Result<()> {
        let mut disk = lock(&self.0);
        disk.fail("remove_workspace")?;
        disk.attached.remove(&ws.id);
        disk.roots.remove(&ws.local_root);
        Ok(())
    }

    async fn stat(&self, ws: WorkspaceId, path: &RelPath) -> Result<Option<LocalNode>> {
        Ok(lock(&self.0).tree(ws)?.get(path).map(|f| f.node(path)))
    }

    async fn scan(&self, ws: WorkspaceId) -> Result<Vec<LocalNode>> {
        let mut disk = lock(&self.0);
        disk.fail("scan")?;
        Ok(disk.tree(ws)?.iter().map(|(p, f)| f.node(p)).collect())
    }

    async fn create_folder(&self, ws: WorkspaceId, node: &RemoteNode) -> Result<()> {
        let mut disk = lock(&self.0);
        if !disk.tree(ws)?.contains_key(&node.path.rel) {
            disk.put(ws, &node.path.rel, true, Bytes::new())?;
        }
        Ok(())
    }

    async fn apply_remote_file(
        &self,
        ws: WorkspaceId,
        node: &RemoteNode,
        expected: Option<&LocalVersion>,
        fetch: &dyn ContentFetcher,
    ) -> Result<LocalNode> {
        let path = node.path.rel.clone();
        let mut stream = fetch.fetch(&path, None).await?;
        let mut data = Vec::new();
        while let Some(chunk) = stream.next().await {
            data.extend_from_slice(&chunk?);
        }
        let mut disk = lock(&self.0);
        let current = disk.tree(ws)?.get(&path).map(File::version);
        let as_expected = match (current, expected) {
            (None, None) => true,
            (Some(c), Some(e)) => c.same(e),
            _ => false,
        };
        if !as_expected {
            return Err(Error::LocalChanged);
        }
        let content = hash(&data);
        let mut local = disk.put(ws, &path, false, data.into())?;
        local.hash = Some(content);
        Ok(local)
    }

    async fn rename(&self, ws: WorkspaceId, from: &RelPath, to: &RelPath) -> Result<()> {
        lock(&self.0).shift(ws, from, to)
    }

    async fn remove(
        &self,
        ws: WorkspaceId,
        path: &RelPath,
        expected: Option<&LocalVersion>,
    ) -> Result<()> {
        let mut disk = lock(&self.0);
        let tree = disk.tree(ws)?;
        let Some(file) = tree.get(path) else {
            return Ok(());
        };
        if file.folder {
            if tree
                .keys()
                .any(|k| k != path && k.starts_with(path) && !is_ignored(k))
            {
                return Err(Error::LocalChanged);
            }
        } else if expected.is_none_or(|e| !e.same(&file.version())) {
            return Err(Error::LocalChanged);
        }
        disk.take(ws, path)
    }

    async fn discard(
        &self,
        ws: WorkspaceId,
        path: &RelPath,
        expected: &LocalVersion,
    ) -> Result<()> {
        let mut disk = lock(&self.0);
        if disk
            .tree(ws)?
            .get(path)
            .is_some_and(|f| !f.version().same(expected))
        {
            return Err(Error::LocalChanged);
        }
        disk.take(ws, path)
    }

    async fn mark_synced(
        &self,
        ws: WorkspaceId,
        path: &RelPath,
        _node: &RemoteNode,
        version: &LocalVersion,
    ) -> Result<()> {
        match lock(&self.0).tree(ws)?.get(path) {
            Some(f) if f.folder || f.version().same(version) => Ok(()),
            _ => Err(Error::LocalChanged),
        }
    }

    async fn open_for_upload(
        &self,
        ws: WorkspaceId,
        path: &RelPath,
    ) -> Result<(UploadSource, LocalVersion)> {
        let mut disk = lock(&self.0);
        let file = disk.tree(ws)?.get(path).ok_or(Error::LocalChanged)?;
        Ok((UploadSource::from_bytes(file.data.clone()), file.version()))
    }

    async fn usage(&self, _ws: WorkspaceId) -> Result<LocalUsage> {
        Ok(LocalUsage::default())
    }
}
