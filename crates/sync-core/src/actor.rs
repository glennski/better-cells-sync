//! One task per workspace. It examines paths, plans operations and is the only writer of the
//! base of its workspace.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use cells_client::{BlockHash, NodeKind, RelPath, RemoteNode, RemotePath};
use tokio::sync::{Notify, OwnedSemaphorePermit, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::code::{Error, ErrorCode, Result};
use crate::exec::{Job, OpKind, Outcome, base_from, content_hash, stat_exact};
use crate::names::{self, is_ignored};
use crate::provider::{
    LocalEvent, LocalNode, LocalProvider, LocalVersion, WorkspaceConfig, WorkspaceId,
};
use crate::reconcile::{Decision, LocalState, decide, remote_changed};
use crate::shared::{Fetcher, Report, Shared};
use crate::status::{Connection, Notice, Transfer, WorkspaceState};
use crate::store::{BaseChange, BaseNode, ConflictRow, Lifecycle, WorkspaceRow, now_ms};
use crate::watch::{RemoteEvent, Watcher};

/// A path is examined this long after its last event.
const SETTLE: Duration = Duration::from_secs(2);
/// Deletions wait longer: programs save by renaming and deleting.
const SETTLE_REMOVAL: Duration = Duration::from_secs(5);
/// A file that is written all the time is examined anyway after this.
const SETTLE_LIMIT: Duration = Duration::from_secs(60);
const MAX_ATTEMPTS: u32 = 5;
/// Files hashed at once; more would queue ahead of the database on the blocking threads.
const HASHING_AT_ONCE: usize = 4;
/// Paths examined before commands and transfers get their turn again.
const BATCH: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub enum Choice {
    KeepBoth,
    UseLocal,
    UseRemote,
}

pub enum Command {
    SetPaused(bool),
    Retry(i64),
    Resolve {
        conflict: i64,
        choice: Choice,
        /// `detected_at` of the conflict as the user saw it.
        seen: i64,
        reply: oneshot::Sender<Result<()>>,
    },
    Stop(oneshot::Sender<()>),
}

enum Internal {
    Hashed {
        path: RelPath,
        version: LocalVersion,
        result: Result<BlockHash>,
    },
    Done {
        path: RelPath,
        op_id: i64,
        result: Result<Option<Outcome>>,
    },
}

#[derive(Debug, Clone, Copy)]
struct Due {
    at: Instant,
    first: Instant,
    /// Since when the entry is known to be gone.
    missing_since: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpState {
    Queued,
    Running,
    Failed(ErrorCode),
}

struct Planned {
    id: i64,
    kind: OpKind,
    target: Option<RelPath>,
    expected: Option<LocalVersion>,
    remote_hash: Option<BlockHash>,
    bytes: u64,
    attempts: u32,
    /// Failures without a server or session. They are not counted as attempts.
    stalls: u32,
    not_before: Instant,
    created: Instant,
    state: OpState,
    multipart: Option<String>,
    progress: Arc<AtomicU64>,
    cancel: CancellationToken,
}

pub struct ActorHandle {
    pub commands: mpsc::Sender<Command>,
    pub task: JoinHandle<()>,
}

struct Actor {
    shared: Arc<Shared>,
    row: WorkspaceRow,
    provider: Arc<dyn LocalProvider>,
    dirty: HashMap<RelPath, Due>,
    /// Server state known from a listing, until the path was examined.
    remote_seen: HashMap<RelPath, Option<RemoteNode>>,
    hashes: HashMap<RelPath, (LocalVersion, BlockHash)>,
    hashing: HashSet<RelPath>,
    waits: HashMap<RelPath, u32>,
    ops: HashMap<RelPath, Planned>,
    conflicted: HashSet<RelPath>,
    unsupported: HashSet<RelPath>,
    blocked: HashSet<RelPath>,
    listed: bool,
    halted: Option<ErrorCode>,
    attached: bool,
    attach_tried: Instant,
    rescan: bool,
    progress_saved: Instant,
    internal: mpsc::UnboundedSender<Internal>,
    stale: mpsc::UnboundedSender<RelPath>,
    multipart_states: mpsc::UnboundedSender<(i64, String)>,
    local_events: mpsc::Sender<LocalEvent>,
    relist: Arc<Notify>,
}

pub fn config(row: &WorkspaceRow) -> WorkspaceConfig {
    WorkspaceConfig {
        id: row.id,
        account_id: row.account_id.clone(),
        label: row.label.clone(),
        slug: row.slug.clone(),
        mode: row.mode,
        local_root: row.local_root.clone().into(),
        readonly: row.readonly,
        initialized: false,
    }
}

pub fn spawn(
    shared: Arc<Shared>,
    row: WorkspaceRow,
    provider: Arc<dyn LocalProvider>,
) -> ActorHandle {
    let (commands, command_rx) = mpsc::channel(32);
    let (internal, internal_rx) = mpsc::unbounded_channel();
    let (stale, stale_rx) = mpsc::unbounded_channel();
    let (multipart_states, multipart_rx) = mpsc::unbounded_channel();
    let (local_events, local_rx) = mpsc::channel(1024);
    let actor = Actor {
        shared,
        row,
        provider,
        dirty: HashMap::new(),
        remote_seen: HashMap::new(),
        hashes: HashMap::new(),
        hashing: HashSet::new(),
        waits: HashMap::new(),
        ops: HashMap::new(),
        conflicted: HashSet::new(),
        unsupported: HashSet::new(),
        blocked: HashSet::new(),
        listed: false,
        halted: None,
        attached: false,
        attach_tried: Instant::now(),
        rescan: false,
        progress_saved: Instant::now(),
        internal,
        stale,
        multipart_states,
        local_events,
        relist: Arc::new(Notify::new()),
    };
    let channels = Channels {
        command_rx,
        internal_rx,
        stale_rx,
        multipart_rx,
        local_rx,
    };
    ActorHandle {
        commands,
        task: tokio::spawn(actor.run(channels)),
    }
}

struct Channels {
    command_rx: mpsc::Receiver<Command>,
    internal_rx: mpsc::UnboundedReceiver<Internal>,
    stale_rx: mpsc::UnboundedReceiver<RelPath>,
    multipart_rx: mpsc::UnboundedReceiver<(i64, String)>,
    local_rx: mpsc::Receiver<LocalEvent>,
}

/// The folders above `path`.
fn ancestors(path: &RelPath) -> impl Iterator<Item = RelPath> {
    std::iter::successors(path.parent(), RelPath::parent)
}

/// What holds operations back, collected once per round of scheduling.
#[derive(Default)]
struct Blockers {
    /// New folders, renames and running deletions: everything below them waits.
    above: HashSet<RelPath>,
    /// Deletions on the server, which include the deletions below them.
    deletes: HashSet<RelPath>,
    /// Folders with an open operation below.
    open: HashSet<RelPath>,
    /// Folders with an open operation below that is not a deletion on the server.
    open_other: HashSet<RelPath>,
    /// Folders with paths below that still have to be examined.
    unexamined: HashSet<RelPath>,
}

/// Is `path` strictly below `ancestor`?
fn below(path: &RelPath, ancestor: &RelPath) -> bool {
    path != ancestor && path.starts_with(ancestor)
}

fn backoff(attempts: u32) -> Duration {
    let seconds = 5u64
        .saturating_mul(1 << attempts.clamp(1, 8).saturating_sub(1))
        .min(600);
    // A fifth of jitter, taken from the clock.
    let jitter = u64::from(
        std::time::UNIX_EPOCH
            .elapsed()
            .map_or(0, |d| d.subsec_nanos()),
    ) % 401;
    Duration::from_millis(seconds * (800 + jitter))
}

impl Actor {
    async fn run(mut self, mut channels: Channels) {
        let id = self.row.id;
        if let Err(e) = self.load().await {
            tracing::error!("workspace {} cannot be loaded: {e}", id.0);
        }
        self.attach().await;

        let (remote_events, mut remote_rx) = mpsc::channel(64);
        let watcher = Watcher {
            shared: self.shared.clone(),
            uuid: self.row.ws_uuid.clone(),
            slug: self.row.slug.clone(),
            events: remote_events,
            relist: self.relist.clone(),
        };
        let watcher = tokio::spawn(watcher.run());

        let shared = self.shared.clone();
        let mut paused = shared.paused.subscribe();
        let mut connection = shared.connection.subscribe();
        let stopped = loop {
            self.publish();
            let wake = self.next_wake();
            tokio::select! {
                command = channels.command_rx.recv() => match command {
                    Some(Command::Stop(reply)) => break Some(reply),
                    Some(command) => self.command(command).await,
                    None => break None,
                },
                Some(event) = channels.local_rx.recv() => self.local_event(event).await,
                Some(event) = remote_rx.recv() => self.remote_event(event).await,
                Some(message) = channels.internal_rx.recv() => self.internal(message).await,
                Some(path) = channels.stale_rx.recv() => self.mark(path, Duration::ZERO),
                Some((op_id, state)) = channels.multipart_rx.recv() => {
                    if let Some(op) = self.ops.values_mut().find(|o| o.id == op_id) {
                        op.multipart = Some(state.clone());
                    }
                    self.log(self.shared.store.set_op_multipart(op_id, state).await);
                }
                _ = paused.changed() => {}
                _ = connection.changed() => {
                    if *connection.borrow() == Connection::Online {
                        let now = Instant::now();
                        // What failed again and again while online keeps its pause.
                        self.ops
                            .values_mut()
                            .filter(|o| o.stalls <= 1)
                            .for_each(|o| o.not_before = now);
                    }
                }
                () = shared.slot_freed.notified() => {}
                () = sleep_until(wake) => {}
            }
            self.tick().await;
        };

        watcher.abort();
        self.cancel_running();
        // Give cancelled transfers a moment to report, so their state is stored.
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.ops.values().any(|o| o.state == OpState::Running) {
            tokio::select! {
                Some(message) = channels.internal_rx.recv() => self.internal(message).await,
                () = sleep_until(deadline) => break,
            }
        }
        while let Ok((op_id, state)) = channels.multipart_rx.try_recv() {
            self.log(self.shared.store.set_op_multipart(op_id, state).await);
        }
        if let Ok(mut reports) = self.shared.reports.lock() {
            reports.remove(&id);
        }
        if let Some(reply) = stopped {
            let _ = reply.send(());
        }
    }

    fn log<T>(&self, result: Result<T>) -> Option<T> {
        result
            .inspect_err(|e| tracing::warn!("workspace {}: {e}", self.row.id.0))
            .ok()
    }

    async fn load(&mut self) -> Result<()> {
        let store = &self.shared.store;
        store.drop_stale_ops(self.row.id).await?;
        for op in store.failed_ops().await? {
            // The comparison after the start decides again.
            if op.workspace_id == self.row.id {
                store.delete_op(op.id).await?;
            }
        }
        self.conflicted = store
            .conflicts()
            .await?
            .into_iter()
            .filter(|c| c.workspace_id == self.row.id)
            .map(|c| c.path)
            .collect();
        Ok(())
    }

    async fn attach(&mut self) {
        self.attach_tried = Instant::now();
        let fetch = Arc::new(Fetcher {
            shared: self.shared.clone(),
            workspace: self.row.id,
            slug: self.row.slug.clone(),
            expected: None,
            counter: None,
            stale: self.stale.clone(),
        });
        // Unknown counts as synchronized: then a wrong folder is refused rather than adopted.
        let initialized = self
            .log(self.shared.store.has_nodes(self.row.id).await)
            .unwrap_or(true);
        let config = WorkspaceConfig {
            initialized,
            ..config(&self.row)
        };
        let result = self
            .provider
            .attach(&config, self.local_events.clone(), fetch)
            .await;
        match result {
            Ok(()) => {
                self.attached = true;
                if self.halted.is_some() {
                    self.set_halted(None).await;
                    // What was missed while the folder was away.
                    self.relist.notify_one();
                }
            }
            Err(e) => self.set_halted(Some(e.code())).await,
        }
    }

    async fn set_halted(&mut self, code: Option<ErrorCode>) {
        if self.halted == code {
            return;
        }
        self.halted = code;
        if code.is_some() {
            self.cancel_running();
        }
        self.log(self.shared.store.set_halted(self.row.id, code).await);
    }

    fn cancel_running(&mut self) {
        for op in self.ops.values().filter(|o| o.state == OpState::Running) {
            op.cancel.cancel();
        }
    }

    fn paused(&self) -> bool {
        self.row.paused || *self.shared.paused.borrow()
    }

    fn online(&self) -> bool {
        *self.shared.connection.borrow() == Connection::Online
    }

    // Events

    fn mark(&mut self, path: RelPath, delay: Duration) {
        self.enqueue(path, delay, None);
    }

    /// An entry that is gone is only believed after [`SETTLE_REMOVAL`].
    fn mark_removed(&mut self, path: RelPath) {
        self.enqueue(path, SETTLE_REMOVAL, Some(Instant::now()));
    }

    fn enqueue(&mut self, path: RelPath, delay: Duration, missing_since: Option<Instant>) {
        if path.is_root() {
            self.rescan = true;
            return;
        }
        let now = Instant::now();
        let first = self.dirty.get(&path).map_or(now, |d| d.first);
        let at = (now + delay).min(first + SETTLE_LIMIT);
        self.dirty.insert(
            path,
            Due {
                at,
                first,
                missing_since,
            },
        );
    }

    /// Looks again later for a reason other than new events, so the time limit starts anew.
    fn postpone(&mut self, path: RelPath, due: Due, at: Instant) {
        self.dirty.insert(
            path,
            Due {
                at,
                first: at,
                missing_since: due.missing_since,
            },
        );
    }

    async fn local_event(&mut self, event: LocalEvent) {
        // Rule 7: while a workspace is switched or removed, its local events mean nothing.
        if self.row.lifecycle != Lifecycle::Active {
            return;
        }
        match event {
            LocalEvent::Changed(path) => self.mark(path, SETTLE),
            LocalEvent::Removed(path) => self.mark_removed(path),
            LocalEvent::Renamed { from, to } => {
                self.mark_removed(from);
                self.mark(to, SETTLE);
            }
            LocalEvent::Rescan => self.rescan = true,
            LocalEvent::Lost(code) => {
                self.attached = false;
                self.set_halted(Some(code)).await;
            }
        }
    }

    async fn remote_event(&mut self, event: RemoteEvent) {
        match event {
            RemoteEvent::Listing { nodes, readonly } => {
                if matches!(
                    self.halted,
                    Some(ErrorCode::WorkspaceForbidden | ErrorCode::UnsupportedHashing)
                ) {
                    self.set_halted(None).await;
                }
                if self.row.readonly != readonly {
                    self.row.readonly = readonly;
                    self.blocked.clear();
                    self.log(self.shared.store.update_workspace(self.row.clone()).await);
                }
                self.listing(nodes).await;
            }
            RemoteEvent::Touched(path) => {
                self.remote_seen.remove(&path);
                self.mark(path, SETTLE);
            }
            RemoteEvent::Subtree(nodes) => {
                for node in nodes {
                    let path = node.path.rel.clone();
                    self.remote_seen.insert(path.clone(), Some(node));
                    // After the folder itself, which may turn out to be a rename.
                    self.mark(path, SETTLE + Duration::from_secs(1));
                }
            }
            RemoteEvent::Halted(code) => self.set_halted(Some(code)).await,
            // Renamed on the server. Paths and the content for placeholders need the new one.
            RemoteEvent::Slug(slug) => {
                self.row.slug = slug;
                self.log(self.shared.store.update_workspace(self.row.clone()).await);
                self.attach().await;
            }
        }
    }

    /// Entries that cannot exist on this system, or differ from another one only in case.
    fn supported(
        &mut self,
        nodes: Vec<RemoteNode>,
        base: &HashMap<RelPath, BaseNode>,
    ) -> HashMap<RelPath, RemoteNode> {
        self.unsupported.clear();
        let platform = self.shared.platform;
        let mut nodes: Vec<RemoteNode> = nodes
            .into_iter()
            .filter(|n| !is_ignored(&n.path.rel))
            .collect();
        // What was synchronized before wins a collision, then the first name.
        nodes.sort_by(|a, b| {
            let known = |n: &RemoteNode| !base.contains_key(&n.path.rel);
            (known(a), &a.path.rel).cmp(&(known(b), &b.path.rel))
        });
        let mut taken: HashSet<String> = HashSet::new();
        let mut found = HashMap::new();
        for node in nodes {
            let path = node.path.rel.clone();
            let collides =
                platform == names::Platform::Windows && !taken.insert(path.as_str().to_lowercase());
            if collides || !names::path_representable(&path, platform) {
                self.unsupported.insert(path);
                continue;
            }
            found.insert(path, node);
        }
        // Nothing below a skipped folder can be created either.
        let skipped = self.unsupported.clone();
        found.retain(|path, _| !skipped.iter().any(|s| below(path, s)));
        found
    }

    async fn scan(&mut self) -> Option<HashMap<RelPath, LocalNode>> {
        match self.provider.scan(self.row.id).await {
            Ok(nodes) => Some(
                nodes
                    .into_iter()
                    .filter(|n| !is_ignored(&n.path))
                    .map(|n| (n.path.clone(), n))
                    .collect(),
            ),
            // Rule 1 and 2: unknown is not empty.
            Err(e) => {
                tracing::warn!("scan of workspace {} failed: {e}", self.row.id.0);
                self.attached = false;
                self.set_halted(Some(e.code())).await;
                None
            }
        }
    }

    async fn base_map(&mut self) -> Option<HashMap<RelPath, BaseNode>> {
        let nodes = self.log(self.shared.store.nodes(self.row.id).await)?;
        Some(nodes.into_iter().map(|n| (n.path.clone(), n)).collect())
    }

    /// Compares base, a complete listing and a complete scan.
    async fn listing(&mut self, nodes: Vec<RemoteNode>) {
        if !self.attached {
            return;
        }
        let (Some(base), Some(local)) = (self.base_map().await, self.scan().await) else {
            return;
        };
        let remote = self.supported(nodes, &base);
        let paths: HashSet<&RelPath> = base
            .keys()
            .chain(local.keys())
            .chain(remote.keys())
            .collect();
        self.remote_seen.clear();
        for path in paths {
            let (b, l, r) = (base.get(path), local.get(path), remote.get(path));
            let in_sync = matches!((b, l, r), (Some(b), Some(l), Some(r))
                if !remote_changed(b, r) && b.uuid == r.uuid && l.kind == b.kind && !l.dirty
                    && (b.kind == NodeKind::Folder || b.local.is_some_and(|v| v.same(&l.version))));
            // A name that is skipped on this system must not count as deleted.
            if !in_sync && !self.unsupported.contains(path) && !is_ignored(path) {
                self.remote_seen.insert(path.clone(), r.cloned());
                self.mark(path.clone(), Duration::ZERO);
            }
        }
        for path in self.conflicted.clone() {
            self.mark(path, Duration::ZERO);
        }
        self.listed = true;
    }

    /// Looks for local changes that no event announced.
    async fn rescan(&mut self) {
        let (Some(base), Some(local)) = (self.base_map().await, self.scan().await) else {
            return;
        };
        for (path, node) in &local {
            let changed = base.get(path).is_none_or(|b| {
                node.dirty
                    || node.kind != b.kind
                    || (b.kind == NodeKind::File && !b.local.is_some_and(|v| v.same(&node.version)))
            });
            if changed {
                self.mark(path.clone(), SETTLE);
            }
        }
        for path in base.keys().filter(|p| !local.contains_key(*p)) {
            self.mark_removed(path.clone());
        }
    }

    async fn command(&mut self, command: Command) {
        match command {
            Command::SetPaused(paused) => self.row.paused = paused,
            Command::Retry(op_id) => {
                let now = Instant::now();
                if let Some(op) = self.ops.values_mut().find(|o| o.id == op_id) {
                    op.state = OpState::Queued;
                    op.attempts = 0;
                    op.not_before = now;
                    self.log(
                        self.shared
                            .store
                            .set_op_state(op_id, "queued", 0, None, None)
                            .await,
                    );
                }
            }
            Command::Resolve {
                conflict,
                choice,
                seen,
                reply,
            } => {
                let result = self.resolve(conflict, choice, seen).await;
                let _ = reply.send(result);
            }
            Command::Stop(_) => {}
        }
    }

    async fn internal(&mut self, message: Internal) {
        match message {
            Internal::Hashed {
                path,
                version,
                result,
            } => {
                self.hashing.remove(&path);
                match result {
                    Ok(hash) => {
                        self.hashes.insert(path.clone(), (version, hash));
                        self.mark(path, Duration::ZERO);
                    }
                    // Most likely another program holds the file.
                    Err(e) => {
                        tracing::debug!("hashing failed: {e}");
                        self.mark(path, Duration::from_secs(10));
                    }
                }
            }
            Internal::Done {
                path,
                op_id,
                result,
            } => self.done(path, op_id, result).await,
        }
    }

    // Examination

    async fn tick(&mut self) {
        if !self.attached {
            if self.attach_tried.elapsed() < Duration::from_secs(30) {
                return;
            }
            self.attach().await;
            if !self.attached {
                return;
            }
        }
        if self.halted.is_none() {
            if std::mem::take(&mut self.rescan) {
                self.rescan().await;
            }
            if self.online() && self.row.lifecycle == Lifecycle::Active {
                self.process_due().await;
            }
        }
        self.schedule();
        if self.progress_saved.elapsed() >= Duration::from_secs(5) {
            self.progress_saved = Instant::now();
            for op in self.ops.values().filter(|o| o.state == OpState::Running) {
                let done = op.progress.load(Ordering::Relaxed);
                self.log(self.shared.store.set_op_progress(op.id, done).await);
            }
        }
    }

    fn next_wake(&self) -> Instant {
        let now = Instant::now();
        let mut wake = now + Duration::from_secs(30);
        if self.halted.is_none() && self.online() {
            wake = self.dirty.values().map(|d| d.at).fold(wake, Instant::min);
        }
        // Progress and free slots are looked at regularly while there is work.
        if self
            .ops
            .values()
            .any(|o| !matches!(o.state, OpState::Failed(_)))
        {
            wake = wake.min(now + Duration::from_millis(250));
        }
        // Never spin.
        wake.max(now + Duration::from_millis(20))
    }

    async fn process_due(&mut self) {
        let now = Instant::now();
        let mut due: Vec<(RelPath, Due)> = self
            .dirty
            .iter()
            .filter(|(_, d)| d.at <= now)
            .map(|(p, d)| (p.clone(), *d))
            .collect();
        // Parents before their content.
        due.sort_by(|a, b| (a.0.depth(), &a.0).cmp(&(b.0.depth(), &b.0)));
        due.truncate(BATCH);
        for (path, _) in due {
            if !self.online() || self.halted.is_some() {
                return;
            }
            // An earlier path of this batch may have dealt with this one.
            let Some(entry) = self.dirty.remove(&path) else {
                continue;
            };
            if let Err(e) = self.examine(path.clone(), entry).await {
                self.shared.observe(&e);
                if e.code() == ErrorCode::LocalRootMissing {
                    self.attached = false;
                    self.set_halted(Some(e.code())).await;
                }
                tracing::debug!("examining failed: {e}");
                self.postpone(path, entry, Instant::now() + Duration::from_secs(30));
            }
        }
    }

    /// An operation that makes this path unfit for a decision right now.
    fn covered(&self, path: &RelPath) -> bool {
        self.ops.iter().any(|(from, op)| {
            let touches = from == path || op.target.as_ref() == Some(path);
            let running = op.state == OpState::Running;
            // A rename that failed for good must not freeze what is around it.
            let rename = matches!(op.kind, OpKind::RenameLocal | OpKind::RenameRemote)
                && !matches!(op.state, OpState::Failed(_));
            (running && (touches || (op.kind.is_delete() && below(path, from))))
                || (rename
                    && (touches
                        || below(path, from)
                        || op.target.as_ref().is_some_and(|t| below(path, t))))
        })
    }

    async fn stat_remote(&mut self, path: &RelPath) -> Result<Option<RemoteNode>> {
        if let Some(known) = self.remote_seen.get(path) {
            return Ok(known.clone());
        }
        let target = RemotePath::new(self.row.slug.clone(), path.clone());
        Ok(self.shared.remote()?.stat(&target).await?)
    }

    async fn examine(&mut self, path: RelPath, due: Due) -> Result<()> {
        let id = self.row.id;
        if is_ignored(&path) || self.conflicted.iter().any(|c| below(&path, c)) {
            self.remote_seen.remove(&path);
            return Ok(());
        }
        // Before the local side is asked: it may not even accept such a name.
        if !names::path_representable(&path, self.shared.platform) {
            self.remote_seen.remove(&path);
            self.unsupported.insert(path);
            return Ok(());
        }
        if self.covered(&path) || self.hashing.contains(&path) {
            self.postpone(path, due, Instant::now() + Duration::from_secs(1));
            return Ok(());
        }
        let found = self.provider.stat(id, &path).await?;
        let spelled_differently = found.as_ref().is_some_and(|n| n.path != path);
        let local = found.clone().filter(|n| n.path == path);
        let base = self.shared.store.node(id, &path).await?;
        let remote = self.stat_remote(&path).await?;

        if base.is_some()
            && local.is_none()
            && due
                .missing_since
                .is_none_or(|since| since.elapsed() < SETTLE_REMOVAL)
        {
            let since = due.missing_since.unwrap_or_else(Instant::now);
            let due = Due {
                missing_since: Some(since),
                ..due
            };
            self.postpone(path, due, since + SETTLE_REMOVAL);
            return Ok(());
        }
        self.remote_seen.remove(&path);
        // The old side of a rename that failed: deleting it on the server would be the wrong
        // conclusion while the file simply has another name here.
        if local.is_none()
            && self.ops.get(&path).is_some_and(|o| {
                o.kind == OpKind::RenameRemote && matches!(o.state, OpState::Failed(_))
            })
        {
            return Ok(());
        }

        if base.is_none() {
            if let (Some(remote), None) = (&remote, &local) {
                if self.remote_rename(&path, remote).await? {
                    return Ok(());
                }
                // Another entry already uses this name in a different case.
                if spelled_differently && let Some(other) = &found {
                    let other_path = other.path.clone();
                    if self.stat_remote(&other_path).await?.is_some() {
                        self.unsupported.insert(path);
                    } else {
                        self.mark(path, SETTLE);
                        self.mark(other_path, Duration::ZERO);
                    }
                    return Ok(());
                }
            }
            if let (None, Some(local)) = (&remote, &local)
                && self.local_rename(&path, local).await?
            {
                return Ok(());
            }
        }

        let state = match &local {
            None => None,
            Some(node) if node.kind == NodeKind::Folder => Some(LocalState {
                kind: NodeKind::Folder,
                changed: false,
                hash: None,
            }),
            Some(node) => {
                let differs = match &base {
                    Some(b) => node.dirty || !b.local.is_some_and(|v| v.same(&node.version)),
                    None => remote.is_some(),
                };
                let mut hash = None;
                if differs {
                    hash = node.hash.or_else(|| {
                        self.hashes
                            .get(&path)
                            .filter(|(v, _)| v.same(&node.version))
                            .map(|(_, h)| *h)
                    });
                    if hash.is_none() {
                        if remote.is_some() {
                            self.remote_seen.insert(path.clone(), remote);
                        }
                        if self.hashing.len() < HASHING_AT_ONCE {
                            self.start_hashing(path).await;
                        } else {
                            self.postpone(path, due, Instant::now() + Duration::from_millis(200));
                        }
                        return Ok(());
                    }
                }
                let changed = match &base {
                    None => true,
                    Some(b) => {
                        differs
                            && match (hash, b.hash) {
                                (Some(now), Some(then)) => now != then,
                                _ => true,
                            }
                    }
                };
                Some(LocalState {
                    kind: NodeKind::File,
                    changed,
                    hash,
                })
            }
        };

        // What happened to a folder happened to its content.
        if base.as_ref().is_some_and(|b| b.kind == NodeKind::Folder)
            && (local.is_none() || remote.is_none())
        {
            for child in self.shared.store.subtree(id, &path).await? {
                if child.path != path
                    && !self.dirty.contains_key(&child.path)
                    && !self.ops.contains_key(&child.path)
                {
                    self.mark(child.path, Duration::ZERO);
                }
            }
        }
        if base.is_none()
            && remote.is_none()
            && local.as_ref().is_some_and(|l| l.kind == NodeKind::Folder)
        {
            // Its content may not have been announced.
            if !self.ops.contains_key(&path) && !self.blocked.contains(&path) {
                self.rescan = true;
            }
        }

        let decision = decide(
            base.as_ref(),
            state.as_ref(),
            remote.as_ref(),
            self.row.readonly,
        );
        self.act(path, due, decision, base, local, remote, state)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn act(
        &mut self,
        path: RelPath,
        due: Due,
        decision: Decision,
        base: Option<BaseNode>,
        local: Option<LocalNode>,
        remote: Option<RemoteNode>,
        state: Option<LocalState>,
    ) -> Result<()> {
        use Decision as D;
        let id = self.row.id;
        if !matches!(decision, D::Conflict | D::Wait) && self.conflicted.remove(&path) {
            self.shared.store.delete_conflict(id, &path).await?;
        }
        if decision != D::Blocked {
            self.blocked.remove(&path);
        }
        if decision != D::Wait {
            self.waits.remove(&path);
        }
        // A folder with something that may not be uploaded stays.
        if decision == D::DeleteLocal && self.blocked.iter().any(|p| below(p, &path)) {
            self.drop_op(&path).await;
            self.blocked.insert(path);
            return Ok(());
        }
        // Recycling the folder would take content that could never be shown here. It comes
        // back instead, and the notice about the names says why.
        if decision == D::DeleteRemote
            && base.as_ref().is_some_and(|b| b.kind == NodeKind::Folder)
            && self.unsupported.iter().any(|p| below(p, &path))
        {
            self.drop_op(&path).await;
            let known = self.shared.store.subtree(id, &path).await?;
            self.shared
                .store
                .apply(id, None, vec![BaseChange::Delete(path)])
                .await?;
            for node in known {
                self.mark(node.path, Duration::ZERO);
            }
            return Ok(());
        }
        let expected = local.as_ref().map(|l| l.version);
        let kind = match decision {
            D::Nothing => {
                self.drop_op(&path).await;
                if let (Some(mut base), Some(local), Some(remote)) = (base, local, remote) {
                    // Only times or attributes changed: remember the new version.
                    let touched = local.kind == NodeKind::File
                        && (local.dirty || !base.local.is_some_and(|v| v.same(&local.version)));
                    if local.dirty {
                        match self
                            .provider
                            .mark_synced(id, &path, &remote, &local.version)
                            .await
                        {
                            Ok(()) => {}
                            Err(Error::LocalChanged) => {
                                self.mark(path, SETTLE);
                                return Ok(());
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    if touched || base.uuid != remote.uuid {
                        base.local = Some(local.version);
                        base.uuid = remote.uuid;
                        base.remote_mtime = remote.mtime;
                        self.shared
                            .store
                            .apply(id, None, vec![BaseChange::Upsert(base)])
                            .await?;
                    }
                }
                return Ok(());
            }
            D::Adopt => {
                self.drop_op(&path).await;
                if let (Some(local), Some(remote)) = (local, remote) {
                    match self
                        .provider
                        .mark_synced(id, &path, &remote, &local.version)
                        .await
                    {
                        Ok(()) => {}
                        Err(Error::LocalChanged) => {
                            self.mark(path, SETTLE);
                            return Ok(());
                        }
                        Err(e) => return Err(e),
                    }
                    // The provider may have turned the entry into a placeholder.
                    let local = stat_exact(self.provider.as_ref(), id, &path)
                        .await?
                        .unwrap_or(local);
                    let mut node = base_from(&path, &remote, Some(&local));
                    node.hash = node.hash.or(state.and_then(|s| s.hash));
                    self.shared
                        .store
                        .apply(id, None, vec![BaseChange::Upsert(node)])
                        .await?;
                }
                return Ok(());
            }
            D::ForgetBase => {
                self.drop_op(&path).await;
                return self
                    .shared
                    .store
                    .apply(id, None, vec![BaseChange::Delete(path)])
                    .await;
            }
            D::Blocked => {
                self.drop_op(&path).await;
                self.blocked.insert(path);
                return Ok(());
            }
            D::Wait => {
                let count = self.waits.entry(path.clone()).or_default();
                let delay = [500, 1000, 2000, 5000, 10_000, 30_000].get(*count as usize);
                *count += 1;
                // After the last try the next full listing looks again.
                if let Some(delay) = delay {
                    self.postpone(path, due, Instant::now() + Duration::from_millis(*delay));
                } else {
                    self.waits.remove(&path);
                }
                return Ok(());
            }
            D::Conflict => {
                self.drop_op(&path).await;
                let file = |kind: NodeKind| kind == NodeKind::File;
                let row = ConflictRow {
                    id: 0,
                    workspace_id: id,
                    path: path.clone(),
                    local_size: local
                        .as_ref()
                        .filter(|l| file(l.kind))
                        .map(|l| l.version.size),
                    local_mtime: local.as_ref().map_or(0, |l| l.version.mtime_ns / 1_000_000),
                    remote_size: remote.as_ref().filter(|r| file(r.kind)).map(|r| r.size),
                    remote_mtime: remote.as_ref().map_or(0, |r| r.mtime.saturating_mul(1000)),
                    remote_hash: remote.as_ref().and_then(|r| r.hash).map(|h| h.to_string()),
                    detected_at: now_ms(),
                };
                self.shared.store.put_conflict(row).await?;
                self.conflicted.insert(path);
                return Ok(());
            }
            D::ApplyRemote => OpKind::ApplyRemote,
            D::Upload => OpKind::Upload,
            D::CreateRemoteFolder => OpKind::CreateRemoteFolder,
            D::CreateLocalFolder => OpKind::CreateLocalFolder,
            D::DeleteRemote => OpKind::DeleteRemote,
            D::DeleteLocal => OpKind::DeleteLocal,
        };
        let bytes = match kind {
            OpKind::Upload => expected.map_or(0, |v| v.size),
            OpKind::ApplyRemote if self.row.mode == crate::provider::Mode::Mirror => {
                remote.as_ref().map_or(0, |r| r.size)
            }
            _ => 0,
        };
        self.plan(
            kind,
            path,
            None,
            remote.and_then(|r| r.hash),
            expected,
            bytes,
        )
        .await
    }

    async fn start_hashing(&mut self, path: RelPath) {
        let (provider, sender, id) = (self.provider.clone(), self.internal.clone(), self.row.id);
        self.hashing.insert(path.clone());
        tokio::spawn(async move {
            let (version, result) = match provider.open_for_upload(id, &path).await {
                Ok((source, version)) => (
                    version,
                    content_hash(source, CancellationToken::new()).await,
                ),
                Err(e) => (LocalVersion::default(), Err(e)),
            };
            let _ = sender.send(Internal::Hashed {
                path,
                version,
                result,
            });
        });
    }

    /// A node with a known id at a new path while its old path is gone on the server.
    async fn remote_rename(&mut self, path: &RelPath, remote: &RemoteNode) -> Result<bool> {
        let candidates: Vec<BaseNode> = self
            .shared
            .store
            .nodes_by_uuid(self.row.id, &remote.uuid)
            .await?
            .into_iter()
            .filter(|b| b.path != *path && b.kind == remote.kind)
            .collect();
        let [old] = candidates.as_slice() else {
            return Ok(false);
        };
        let old = old.path.clone();
        if self
            .stat_remote(&old)
            .await?
            .is_some_and(|n| n.uuid == remote.uuid)
            || stat_exact(self.provider.as_ref(), self.row.id, &old)
                .await?
                .is_none()
        {
            return Ok(false);
        }
        self.plan_rename(OpKind::RenameLocal, old, path.clone())
            .await?;
        Ok(true)
    }

    /// The same file under a new name while the old one is gone.
    async fn local_rename(&mut self, path: &RelPath, local: &LocalNode) -> Result<bool> {
        if local.version.file_id == 0 {
            return Ok(false);
        }
        let candidates: Vec<BaseNode> = self
            .shared
            .store
            .nodes_by_file_id(self.row.id, local.version.file_id)
            .await?
            .into_iter()
            .filter(|b| {
                b.path != *path
                    && b.kind == local.kind
                    && (b.kind == NodeKind::Folder || b.size == local.version.size)
            })
            .collect();
        // Two matches are ambiguous: then it is a deletion and a new entry.
        let [old] = candidates.as_slice() else {
            return Ok(false);
        };
        let (old, uuid) = (old.path.clone(), old.uuid.clone());
        if self.row.readonly
            || stat_exact(self.provider.as_ref(), self.row.id, &old)
                .await?
                .is_some()
            || self.stat_remote(&old).await?.is_none_or(|n| n.uuid != uuid)
        {
            return Ok(false);
        }
        self.plan_rename(OpKind::RenameRemote, old, path.clone())
            .await?;
        Ok(true)
    }

    async fn plan_rename(&mut self, kind: OpKind, from: RelPath, to: RelPath) -> Result<()> {
        if let Some(op) = self
            .ops
            .get_mut(&from)
            .filter(|o| o.state == OpState::Running)
        {
            op.cancel.cancel();
            op.not_before = Instant::now() + SETTLE_REMOVAL;
            self.mark(to, Duration::from_secs(1));
            return Ok(());
        }
        // What was planned or noted below either side is looked at again after the rename.
        let stale: Vec<RelPath> = self
            .ops
            .keys()
            .filter(|p| below(p, &from) || below(p, &to) || **p == to)
            .cloned()
            .collect();
        for path in stale {
            self.drop_op(&path).await;
        }
        self.dirty.retain(|p, _| !below(p, &from) && !below(p, &to));
        self.remote_seen
            .retain(|p, _| !p.starts_with(&from) && !p.starts_with(&to));
        self.plan(kind, from, Some(to), None, None, 0).await
    }

    async fn plan(
        &mut self,
        kind: OpKind,
        path: RelPath,
        target: Option<RelPath>,
        remote_hash: Option<BlockHash>,
        expected: Option<LocalVersion>,
        bytes: u64,
    ) -> Result<()> {
        let (mut attempts, mut stalls) = (0, 0);
        if let Some(existing) = self.ops.get(&path) {
            let same = existing.kind == kind
                && existing.target == target
                && existing.remote_hash == remote_hash
                && existing.expected.map(|v| (v.size, v.mtime_ns))
                    == expected.map(|v| (v.size, v.mtime_ns));
            // A failed or waiting operation is not restarted by looking at it again.
            if same {
                return Ok(());
            }
            if existing.kind == kind {
                attempts = existing.attempts;
                stalls = existing.stalls;
            }
        }
        let size = (kind.direction().is_some()).then_some(bytes);
        let row = self
            .shared
            .store
            .plan_op(self.row.id, kind.as_str(), &path, target.as_ref(), size)
            .await?;
        self.ops.insert(
            path,
            Planned {
                id: row.id,
                kind,
                target,
                expected,
                remote_hash,
                bytes,
                attempts,
                stalls,
                not_before: Instant::now(),
                created: Instant::now(),
                state: OpState::Queued,
                multipart: row.multipart,
                progress: Arc::new(AtomicU64::new(0)),
                cancel: CancellationToken::new(),
            },
        );
        Ok(())
    }

    /// Removes a planned operation that is not running.
    async fn drop_op(&mut self, path: &RelPath) {
        if self
            .ops
            .get(path)
            .is_some_and(|o| o.state != OpState::Running)
            && let Some(op) = self.ops.remove(path)
        {
            self.log(self.shared.store.delete_op(op.id).await);
        }
    }

    // Scheduling

    fn blockers(&self) -> Blockers {
        let mut blockers = Blockers::default();
        for (path, op) in &self.ops {
            let failed = matches!(op.state, OpState::Failed(_));
            match op.kind {
                OpKind::CreateRemoteFolder | OpKind::CreateLocalFolder => {
                    blockers.above.insert(path.clone());
                }
                OpKind::RenameRemote | OpKind::RenameLocal if !failed => {
                    blockers.above.insert(path.clone());
                    blockers.above.extend(op.target.clone());
                }
                _ if op.kind.is_delete() && op.state == OpState::Running => {
                    blockers.above.insert(path.clone());
                }
                _ => {}
            }
            if op.kind == OpKind::DeleteRemote && !failed {
                blockers.deletes.insert(path.clone());
            }
            blockers.open.extend(ancestors(path));
            if op.kind != OpKind::DeleteRemote {
                blockers.open_other.extend(ancestors(path));
            }
        }
        for path in self.dirty.keys().chain(self.hashing.iter()) {
            blockers.unexamined.extend(ancestors(path));
        }
        blockers
    }

    fn ready(&self, path: &RelPath, op: &Planned, blockers: &Blockers) -> bool {
        // A new folder, a rename or a running deletion above comes first.
        if ancestors(path).any(|a| blockers.above.contains(&a)) {
            return false;
        }
        if !op.kind.is_delete() {
            return true;
        }
        // Deletions go last: nothing below may be open or unexamined.
        if blockers.unexamined.contains(path) {
            return false;
        }
        if op.kind == OpKind::DeleteRemote {
            !ancestors(path).any(|a| blockers.deletes.contains(&a))
                && !blockers.open_other.contains(path)
        } else {
            !blockers.open.contains(path)
        }
    }

    fn schedule(&mut self) {
        if self.paused() {
            // Running transfers stop and keep their progress.
            for op in self
                .ops
                .values()
                .filter(|o| o.state == OpState::Running && o.kind.direction().is_some())
            {
                op.cancel.cancel();
            }
            return;
        }
        if !self.online() || self.halted.is_some() || self.row.lifecycle != Lifecycle::Active {
            return;
        }
        let now = Instant::now();
        if !self
            .ops
            .values()
            .any(|o| o.state == OpState::Queued && o.not_before <= now)
        {
            return;
        }
        let blockers = self.blockers();
        let mut candidates: Vec<(u8, bool, u64, usize, RelPath)> = self
            .ops
            .iter()
            .filter(|(path, op)| {
                op.state == OpState::Queued
                    && op.not_before <= now
                    && self.ready(path, op, &blockers)
            })
            .map(|(path, op)| {
                let young = now.duration_since(op.created) < Duration::from_secs(600);
                let depth = if op.kind.is_delete() {
                    usize::MAX - path.depth()
                } else {
                    path.depth()
                };
                (op.kind.class(), young, op.bytes, depth, path.clone())
            })
            .collect();
        candidates.sort();
        for (.., path) in candidates {
            let transfer = self
                .ops
                .get(&path)
                .is_some_and(|o| o.kind.direction().is_some());
            let slots = if transfer {
                &self.shared.transfer_slots
            } else {
                &self.shared.metadata_slots
            };
            let Ok(permit) = slots.clone().try_acquire_owned() else {
                continue;
            };
            self.start(path, permit);
        }
    }

    fn start(&mut self, path: RelPath, permit: OwnedSemaphorePermit) {
        let Some(op) = self.ops.get_mut(&path) else {
            return;
        };
        op.state = OpState::Running;
        op.cancel = CancellationToken::new();
        op.progress.store(0, Ordering::Relaxed);
        let job = Job {
            shared: self.shared.clone(),
            provider: self.provider.clone(),
            workspace: self.row.id,
            slug: self.row.slug.clone(),
            op_id: op.id,
            kind: op.kind,
            path: path.clone(),
            target: op.target.clone(),
            expected: op.expected,
            multipart: op.multipart.clone(),
            progress: op.progress.clone(),
            stale: self.stale.clone(),
            multipart_states: self.multipart_states.clone(),
        };
        let (cancel, sender, op_id) = (op.cancel.clone(), self.internal.clone(), op.id);
        let (store, attempts, shared) =
            (self.shared.store.clone(), op.attempts, self.shared.clone());
        tokio::spawn(async move {
            let result = match store
                .set_op_state(op_id, "running", attempts, None, None)
                .await
            {
                Ok(()) => tokio::select! {
                    () = cancel.cancelled() => Ok(None),
                    result = job.execute() => result.map(Some),
                },
                Err(e) => Err(e),
            };
            drop(permit);
            shared.slot_freed.notify_waiters();
            let _ = sender.send(Internal::Done {
                path,
                op_id,
                result,
            });
        });
    }

    async fn done(&mut self, path: RelPath, op_id: i64, result: Result<Option<Outcome>>) {
        let Some(op) = self.ops.get(&path).filter(|o| o.id == op_id) else {
            return;
        };
        if let Some(target) = &op.target {
            self.remote_seen.remove(target);
        }
        self.remote_seen.remove(&path);
        match result {
            Ok(None) => {
                if let Some(op) = self.ops.get_mut(&path) {
                    op.state = OpState::Queued;
                    let attempts = op.attempts;
                    self.log(
                        self.shared
                            .store
                            .set_op_state(op_id, "queued", attempts, None, None)
                            .await,
                    );
                }
            }
            Ok(Some(Outcome::Done { changes, redo })) => {
                if self
                    .log(
                        self.shared
                            .store
                            .apply(self.row.id, Some(op_id), changes)
                            .await,
                    )
                    .is_none()
                {
                    // The next comparison finds both sides equal and records it.
                    self.log(self.shared.store.delete_op(op_id).await);
                }
                let Some(op) = self.ops.remove(&path) else {
                    return;
                };
                self.hashes.remove(&path);
                if op.kind.is_delete() {
                    let covered: Vec<RelPath> = self
                        .ops
                        .keys()
                        .filter(|p| below(p, &path))
                        .cloned()
                        .collect();
                    for child in covered {
                        self.drop_op(&child).await;
                        // It may have been created again meanwhile.
                        self.mark(child, SETTLE);
                    }
                }
                if matches!(op.kind, OpKind::RenameRemote | OpKind::RenameLocal) {
                    // Changes inside a moved folder were put aside: look at everything again.
                    self.rescan = true;
                    self.relist.notify_one();
                }
                for p in redo {
                    self.remote_seen.remove(&p);
                    self.mark(p, SETTLE);
                }
            }
            Ok(Some(Outcome::Stale { redo })) => self.forget(path, redo).await,
            Err(Error::LocalChanged) => {
                let mut redo = vec![path.clone()];
                redo.extend(self.ops.get(&path).and_then(|o| o.target.clone()));
                self.forget(path, redo).await;
            }
            Err(e) => self.failed(path, op_id, e).await,
        }
    }

    async fn forget(&mut self, path: RelPath, redo: Vec<RelPath>) {
        if let Some(op) = self.ops.remove(&path) {
            self.log(self.shared.store.delete_op(op.id).await);
        }
        for p in redo {
            self.hashes.remove(&p);
            self.remote_seen.remove(&p);
            self.mark(p, SETTLE);
        }
    }

    async fn failed(&mut self, path: RelPath, op_id: i64, error: Error) {
        tracing::warn!("operation failed in workspace {}: {error}", self.row.id.0);
        self.shared.observe(&error);
        let code = error.code();
        match code {
            ErrorCode::UnsupportedHashing => self.set_halted(Some(code)).await,
            // Attaching again checks the folder and clears this.
            ErrorCode::LocalRootMissing => {
                self.attached = false;
                self.set_halted(Some(code)).await;
            }
            _ => {}
        }
        let Some(op) = self.ops.get_mut(&path) else {
            return;
        };
        // Without server or session nothing is counted.
        let free = matches!(
            code,
            ErrorCode::Offline | ErrorCode::AuthRequired | ErrorCode::UntrustedCertificate
        );
        if free {
            op.stalls += 1;
        } else {
            op.attempts += 1;
        }
        let waits = free
            || error.is_transient()
            || matches!(code, ErrorCode::DiskFull | ErrorCode::QuotaExceeded);
        let delay = backoff(if free { op.stalls } else { op.attempts });
        let (state, stored, next) = if waits || op.attempts < MAX_ATTEMPTS {
            op.not_before = Instant::now() + delay;
            (
                OpState::Queued,
                "waiting",
                Some(now_ms() + delay.as_millis() as i64),
            )
        } else {
            (OpState::Failed(code), "failed", None)
        };
        op.state = state;
        let attempts = op.attempts;
        self.log(
            self.shared
                .store
                .set_op_state(op_id, stored, attempts, next, Some(code))
                .await,
        );
    }

    // Conflicts

    async fn resolve(&mut self, conflict: i64, choice: Choice, seen: i64) -> Result<()> {
        let id = self.row.id;
        let Some(mut row) = self
            .shared
            .store
            .conflict(conflict)
            .await?
            .filter(|c| c.workspace_id == id)
        else {
            return Ok(());
        };
        // The row is renewed whenever a side changes: then the user decided about something else.
        if row.detected_at != seen {
            return Err(Error::new(ErrorCode::ConflictChanged, "a version changed"));
        }
        let path = row.path.clone();
        self.remote_seen.remove(&path);
        let local = stat_exact(self.provider.as_ref(), id, &path).await?;
        let remote = self.stat_remote(&path).await?;
        let files = row.local_size.is_some() && row.remote_size.is_some();
        let (Some(local), Some(remote)) = (local, remote) else {
            // One side is gone: the ordinary rules decide.
            self.mark(path, Duration::ZERO);
            return Ok(());
        };

        match choice {
            Choice::KeepBoth => {
                let copy = self.free_copy_name(&path).await?;
                // Without base entries the two sides are new to each other: the server version
                // is loaded at the old path and the copy is uploaded.
                self.shared
                    .store
                    .apply(id, None, vec![BaseChange::Delete(path.clone())])
                    .await?;
                self.provider.rename(id, &path, &copy).await?;
                self.mark(copy, Duration::ZERO);
                self.rescan = true;
                // Against a folder: its content has to be listed.
                self.relist.notify_one();
            }
            _ if !files => {
                return Err(Error::new(
                    ErrorCode::InvalidTarget,
                    "only keeping both is possible",
                ));
            }
            Choice::UseLocal => {
                let hash = remote.hash.map(|h| h.to_string());
                if hash != row.remote_hash
                    || Some(remote.size) != row.remote_size
                    || (hash.is_none() && remote.mtime.saturating_mul(1000) != row.remote_mtime)
                {
                    row.remote_hash = hash;
                    row.remote_size = Some(remote.size);
                    row.remote_mtime = remote.mtime.saturating_mul(1000);
                    self.shared.store.put_conflict(row).await?;
                    return Err(Error::new(
                        ErrorCode::ConflictChanged,
                        "the server version changed",
                    ));
                }
                // The server version is taken as seen: only the local side counts as changed.
                let base = base_from(&path, &remote, None);
                self.shared
                    .store
                    .apply(id, None, vec![BaseChange::Upsert(base)])
                    .await?;
            }
            Choice::UseRemote => {
                let mtime = local.version.mtime_ns / 1_000_000;
                if Some(local.version.size) != row.local_size || mtime != row.local_mtime {
                    row.local_size = Some(local.version.size);
                    row.local_mtime = mtime;
                    self.shared.store.put_conflict(row).await?;
                    return Err(Error::new(
                        ErrorCode::ConflictChanged,
                        "the local file changed",
                    ));
                }
                self.provider.discard(id, &path, &local.version).await?;
                self.shared
                    .store
                    .apply(id, None, vec![BaseChange::Delete(path.clone())])
                    .await?;
            }
        }
        self.shared.store.delete_conflict(id, &path).await?;
        self.conflicted.remove(&path);
        self.hashes.remove(&path);
        self.mark(path, Duration::ZERO);
        Ok(())
    }

    async fn free_copy_name(&mut self, path: &RelPath) -> Result<RelPath> {
        let parent = path.parent().unwrap_or_default();
        let mut taken: HashSet<String> = HashSet::new();
        loop {
            let name = names::conflict_copy_name(path.file_name(), &self.shared.device_name, |n| {
                taken.contains(n)
            });
            let candidate = parent.join(&name).map_err(Error::internal)?;
            let local = self.provider.stat(self.row.id, &candidate).await?;
            if local.is_none() && self.stat_remote(&candidate).await?.is_none() {
                return Ok(candidate);
            }
            taken.insert(name);
        }
    }

    // Status

    fn publish(&self) {
        let id = self.row.id;
        let mut report = Report::default();
        let (mut uploads, mut downloads) = (0, 0);
        let mut failed: HashMap<ErrorCode, Notice> = HashMap::new();
        let mut entries: Vec<(&RelPath, &Planned)> = self.ops.iter().collect();
        entries.sort_by_key(|(path, op)| (op.kind.class(), op.bytes, (*path).clone()));
        for (path, op) in entries {
            if let OpState::Failed(code) = op.state {
                let notice = failed.entry(code).or_insert_with(|| Notice {
                    code,
                    workspace_id: Some(id),
                    count: 0,
                    names: Vec::new(),
                    op_id: Some(op.id),
                });
                notice.count += 1;
                if notice.names.len() < 5 {
                    notice.names.push(path.to_string());
                }
                continue;
            }
            let Some(direction) = op.kind.direction() else {
                continue;
            };
            match direction {
                crate::status::Direction::Up => uploads += 1,
                crate::status::Direction::Down => downloads += 1,
            }
            let done = op.progress.load(Ordering::Relaxed).min(op.bytes);
            report.remaining_bytes += op.bytes - done;
            let transfer = Transfer {
                op_id: op.id,
                workspace_id: id,
                path: path.clone(),
                direction,
                bytes_done: done,
                bytes_total: op.bytes,
            };
            if op.state == OpState::Running {
                report.active.push(transfer);
            } else {
                report.queued_count += 1;
                if report.queued.len() < 100 {
                    report.queued.push(transfer);
                }
            }
        }
        report.notices = failed.into_values().collect();
        report.notices.sort_by_key(|n| n.code.as_str());

        let listed = |code, paths: &HashSet<RelPath>| {
            let mut names: Vec<String> = paths.iter().map(ToString::to_string).collect();
            names.sort();
            names.truncate(5);
            Notice {
                code,
                workspace_id: Some(id),
                count: paths.len() as u64,
                names,
                op_id: None,
            }
        };
        for (code, paths) in [
            (ErrorCode::Conflict, &self.conflicted),
            (ErrorCode::NameNotSupported, &self.unsupported),
            (ErrorCode::WorkspaceReadonly, &self.blocked),
        ] {
            if !paths.is_empty() {
                report.notices.push(listed(code, paths));
            }
        }
        if let Some(code) = self.halted {
            report.notices.push(Notice {
                code,
                workspace_id: Some(id),
                count: 1,
                names: Vec::new(),
                op_id: None,
            });
        }

        let busy = self
            .ops
            .values()
            .any(|o| !matches!(o.state, OpState::Failed(_)))
            || !self.dirty.is_empty()
            || !self.hashing.is_empty();
        report.state = if let Some(code) = self.halted {
            WorkspaceState::Halted { code }
        } else if self.paused() {
            WorkspaceState::Paused
        } else if !self.online() {
            WorkspaceState::Offline
        } else if !self.listed {
            WorkspaceState::Starting
        } else if busy {
            WorkspaceState::Syncing { uploads, downloads }
        } else {
            WorkspaceState::UpToDate
        };

        if let Ok(mut reports) = self.shared.reports.lock() {
            reports.insert(id, report);
        }
        self.shared.dirty.notify_one();
    }
}

/// Removes the report of a workspace whose actor is gone.
pub fn forget_report(shared: &Shared, id: WorkspaceId) {
    if let Ok(mut reports) = shared.reports.lock() {
        reports.remove(&id);
    }
    shared.dirty.notify_one();
}
