//! The one object the application talks to.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cells_client::oauth::{KeyringStore, LoginSession, TokenManager, TokenStore, begin_login};
use cells_client::{
    CellsClient, CellsError, NodeKind, RelPath, ServerUrl, TlsTrust, discover, hash_reader,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::actor::{self, ActorHandle, Choice, Command};
use crate::code::{Error, ErrorCode, Result};
use crate::exec::content_hash;
use crate::names::{self, is_ignored};
use crate::provider::{Availability, LocalNode, LocalProvider, LocalUsage, Mode, WorkspaceId};
#[cfg(any(test, feature = "testing"))]
use crate::remote::Remote;
use crate::settings::Settings;
use crate::shared::Shared;
use crate::status::{
    AccountInfo, ConflictInfo, Connection, Finished, Notice, StatusSnapshot, WorkspaceInfo,
};
use crate::store::{Account, Lifecycle, Store, WorkspaceRow};

const SEARCH_LIMIT: usize = 50;

#[derive(Clone)]
pub struct Providers {
    /// `None` where the system has no cloud file interface.
    pub stream: Option<Arc<dyn LocalProvider>>,
    pub mirror: Arc<dyn LocalProvider>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignInError {
    pub code: ErrorCode,
    /// SHA-256 of an untrusted certificate, for the user to confirm.
    pub fingerprint: Option<[u8; 32]>,
}

impl From<CellsError> for SignInError {
    fn from(e: CellsError) -> Self {
        let fingerprint = match &e {
            CellsError::UntrustedCertificate { fingerprint } => *fingerprint,
            _ => None,
        };
        Self {
            code: Error::from(e).code(),
            fingerprint,
        }
    }
}

impl From<Error> for SignInError {
    fn from(e: Error) -> Self {
        Self {
            code: e.code(),
            fingerprint: None,
        }
    }
}

/// A sign-in waiting for the browser.
pub struct PendingSignIn {
    session: LoginSession,
    url: ServerUrl,
    trust: TlsTrust,
    label: String,
}

impl PendingSignIn {
    pub fn authorize_url(&self) -> &str {
        &self.session.authorize_url
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct AvailableWorkspace {
    pub id: String,
    pub label: String,
    pub slug: String,
    pub readonly: bool,
    pub added: bool,
    pub files: Option<u64>,
    pub bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct PendingFile {
    #[cfg_attr(feature = "ts", ts(type = "string"))]
    pub path: RelPath,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub enum TargetCheck {
    Ok,
    /// Usable after the user confirms that the content is uploaded.
    NotEmpty,
    Invalid,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct SearchHit {
    pub workspace_id: WorkspaceId,
    #[cfg_attr(feature = "ts", ts(type = "string"))]
    pub path: RelPath,
    #[cfg_attr(feature = "ts", ts(type = "'file' | 'folder'"))]
    pub kind: NodeKind,
    pub size: u64,
    pub mtime: i64,
    pub availability: Availability,
}

#[derive(Serialize, Deserialize)]
struct SwitchPlan {
    mirror: bool,
    root: String,
}

struct Session {
    tokens: Arc<TokenManager>,
    url: ServerUrl,
    trust: TlsTrust,
}

struct Inner {
    shared: Arc<Shared>,
    providers: Providers,
    token_store: Arc<dyn TokenStore>,
    session: Mutex<Option<Arc<Session>>>,
    actors: tokio::sync::Mutex<HashMap<WorkspaceId, ActorHandle>>,
    /// Commands that change workspaces run one after the other.
    changing: tokio::sync::Mutex<()>,
    status: watch::Sender<StatusSnapshot>,
    usage: Mutex<HashMap<WorkspaceId, LocalUsage>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// The database was damaged at start and has been replaced.
    database_recreated: bool,
}

#[derive(Clone)]
pub struct Engine(Arc<Inner>);

fn invalid_target() -> Error {
    Error::new(ErrorCode::InvalidTarget, "folder cannot be used")
}

fn pending_error() -> Error {
    Error::new(ErrorCode::PendingChanges, "not everything is uploaded")
}

/// True if one path contains the other, ignoring case.
fn overlaps(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| PathBuf::from(p.to_string_lossy().replace('\\', "/").to_lowercase());
    let (a, b) = (norm(a), norm(b));
    a.starts_with(&b) || b.starts_with(&a)
}

fn is_empty_or_missing(path: &Path) -> Result<bool> {
    match std::fs::read_dir(path) {
        Ok(mut entries) => Ok(entries.next().is_none()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
    }
}

/// File system calls of commands, off the threads of the runtime.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(Error::internal)?
}

/// Whether files can be created in the folder, or in the closest parent that is there.
fn is_writable(path: &Path) -> bool {
    let Some(folder) = path.ancestors().find(|p| p.exists()) else {
        return false;
    };
    let probe = folder.join(format!(".better-cells-probe-{}", std::process::id()));
    match std::fs::File::create_new(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(e) => e.kind() == std::io::ErrorKind::AlreadyExists,
    }
}

/// A folder below `root` for a workspace that holds nothing and belongs to no other one.
async fn free_folder(root: PathBuf, label: String, taken: Vec<PathBuf>) -> Result<PathBuf> {
    blocking(move || {
        // Fails here if the folder cannot be read; every name would look taken otherwise.
        is_empty_or_missing(&root)?;
        let name = names::workspace_folder_name(&label, |name| {
            let candidate = root.join(name);
            taken.iter().any(|t| overlaps(&candidate, t))
                || !is_empty_or_missing(&candidate).unwrap_or(false)
        });
        Ok(root.join(name))
    })
    .await
}

impl Engine {
    /// Opens the state and starts synchronizing. Works without a network.
    pub async fn start(db: PathBuf, providers: Providers) -> Result<Engine> {
        let engine = Self::open(db, providers, Arc::new(KeyringStore)).await?;
        if let Err(e) = engine.restore_session().await {
            tracing::error!("session cannot be restored: {e}");
            engine.0.shared.set_connection(Connection::AuthRequired);
        }
        engine.spawn(engine.clone().connect_loop());
        engine.run().await?;
        Ok(engine)
    }

    /// An engine against a fake server, for tests.
    #[cfg(any(test, feature = "testing"))]
    pub async fn start_with_remote(
        db: PathBuf,
        providers: Providers,
        remote: Arc<dyn Remote>,
    ) -> Result<Engine> {
        let store = Arc::new(cells_client::oauth::MemoryStore::default());
        let engine = Self::open(db, providers, store).await?;
        if engine.0.shared.store.account().await?.is_none() {
            engine
                .0
                .shared
                .store
                .save_account(Account {
                    id: "test".into(),
                    server_url: "https://test.invalid".into(),
                    username: "test".into(),
                    server_label: "Test".into(),
                    pinned_cert: None,
                })
                .await?;
        }
        engine.0.shared.set_remote(Some(remote));
        engine.0.shared.set_connection(Connection::Online);
        engine.run().await?;
        Ok(engine)
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn set_connection(&self, connection: Connection) {
        self.0.shared.set_connection(connection);
    }

    async fn open(
        db: PathBuf,
        providers: Providers,
        token_store: Arc<dyn TokenStore>,
    ) -> Result<Engine> {
        if let Some(parent) = db.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let (store, recreated) = Store::open(&db).await?;
        if recreated {
            tracing::warn!("the database was damaged and has been replaced");
        }
        let shared = Arc::new(Shared::new(store));
        let settings = shared.store.settings().await?;
        shared.downloads.set_rate(settings.download_limit);
        shared.uploads.set_rate(settings.upload_limit);
        let paused = shared.store.value("paused").await?.is_some();
        shared.paused.send_replace(paused);
        Ok(Engine(Arc::new(Inner {
            shared,
            providers,
            token_store,
            session: Mutex::new(None),
            actors: Default::default(),
            changing: Default::default(),
            status: watch::channel(StatusSnapshot::default()).0,
            usage: Mutex::new(HashMap::new()),
            tasks: Mutex::new(Vec::new()),
            database_recreated: recreated,
        })))
    }

    async fn run(&self) -> Result<()> {
        self.recover().await?;
        for row in self.store().workspaces().await? {
            self.start_actor(row).await;
        }
        // So that the first question is answered with what is there, not with "signed out".
        self.0.status.send_replace(self.snapshot().await?);
        self.spawn(self.clone().publish_loop());
        self.spawn(self.clone().usage_loop());
        Ok(())
    }

    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        if let Ok(mut tasks) = self.0.tasks.lock() {
            tasks.push(tokio::spawn(task));
        }
    }

    fn store(&self) -> &Store {
        &self.0.shared.store
    }

    pub fn status(&self) -> watch::Receiver<StatusSnapshot> {
        self.0.status.subscribe()
    }

    /// Stops all work and keeps what is needed to continue.
    pub async fn shutdown(&self) {
        if let Ok(mut tasks) = self.0.tasks.lock() {
            tasks.drain(..).for_each(|t| t.abort());
        }
        let ids: Vec<WorkspaceId> = self.0.actors.lock().await.keys().copied().collect();
        let stop = async {
            futures::future::join_all(ids.iter().map(|id| self.stop_actor(*id))).await;
            for row in self.store().workspaces().await.unwrap_or_default() {
                if let Ok(provider) = self.provider(row.mode) {
                    let _ = provider.detach(row.id).await;
                }
            }
        };
        if tokio::time::timeout(Duration::from_secs(5), stop)
            .await
            .is_err()
        {
            tracing::warn!("shutdown did not finish in time");
        }
    }

    // Connection and sign-in

    fn session(&self) -> Option<Arc<Session>> {
        self.0.session.lock().ok().and_then(|s| s.clone())
    }

    fn set_session(&self, session: Option<Session>) {
        if let Ok(mut slot) = self.0.session.lock() {
            *slot = session.map(Arc::new);
        }
    }

    async fn client_uuid(&self) -> Result<Uuid> {
        if let Some(id) = self
            .store()
            .value("client_uuid")
            .await?
            .and_then(|v| v.parse().ok())
        {
            return Ok(id);
        }
        let id = Uuid::new_v4();
        self.store()
            .set_value("client_uuid", Some(id.to_string()))
            .await?;
        Ok(id)
    }

    async fn restore_session(&self) -> Result<()> {
        let Some(account) = self.store().account().await? else {
            return Ok(());
        };
        let url = ServerUrl::parse(&account.server_url)?;
        let trust = TlsTrust {
            pinned_sha256: account.pinned_cert,
        };
        let tokens =
            TokenManager::open(&url, &trust, &account.id, self.0.token_store.clone()).await?;
        self.set_session(Some(Session {
            tokens: Arc::new(tokens),
            url,
            trust,
        }));
        self.0.shared.set_connection(Connection::Connecting);
        Ok(())
    }

    /// Asks the server whether it is reachable and the session valid.
    async fn connect(&self, session: &Session) -> Result<()> {
        let client = CellsClient::connect(
            session.url.clone(),
            session.trust.clone(),
            session.tokens.clone(),
            self.client_uuid().await?,
        )
        .await?;
        session.tokens.access_token().await?;
        self.0.shared.set_remote(Some(Arc::new(client)));
        Ok(())
    }

    /// While the server is unreachable, this one task probes it for everybody.
    async fn connect_loop(self) {
        let mut connection = self.0.shared.connection.subscribe();
        let mut backoff = Duration::from_secs(5);
        loop {
            let waiting = |c: &Connection| {
                matches!(
                    c,
                    Connection::Connecting | Connection::Offline | Connection::UntrustedCertificate
                )
            };
            if connection.wait_for(waiting).await.is_err() {
                return;
            }
            let Some(session) = self.session() else {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            match self.connect(&session).await {
                Ok(()) => {
                    backoff = Duration::from_secs(5);
                    self.0.shared.set_connection(Connection::Online);
                }
                Err(e) => {
                    tracing::debug!("not connected: {e}");
                    match e.code() {
                        ErrorCode::AuthRequired => {
                            self.0.shared.set_connection(Connection::AuthRequired)
                        }
                        ErrorCode::UntrustedCertificate => self
                            .0
                            .shared
                            .set_connection(Connection::UntrustedCertificate),
                        _ => self.0.shared.set_connection(Connection::Offline),
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(300));
                }
            }
        }
    }

    /// `done_page` is the static HTML the browser shows afterwards.
    pub async fn begin_sign_in(
        &self,
        server: &str,
        pinned: Option<[u8; 32]>,
        done_page: String,
    ) -> std::result::Result<PendingSignIn, SignInError> {
        let url = ServerUrl::parse(server)?;
        let trust = TlsTrust {
            pinned_sha256: pinned,
        };
        let info = discover(&url, &trust).await?;
        let session = begin_login(&url, &trust, done_page).await?;
        Ok(PendingSignIn {
            session,
            url,
            trust,
            label: info.label,
        })
    }

    /// The same for the account that is already set up.
    pub async fn begin_reauthentication(
        &self,
        done_page: String,
    ) -> std::result::Result<PendingSignIn, SignInError> {
        let account = self
            .store()
            .account()
            .await?
            .ok_or_else(|| Error::new(ErrorCode::NotSignedIn, "no account"))?;
        self.begin_sign_in(&account.server_url, account.pinned_cert, done_page)
            .await
    }

    pub async fn finish_sign_in(
        &self,
        pending: PendingSignIn,
    ) -> std::result::Result<(), SignInError> {
        let PendingSignIn {
            session,
            url,
            trust,
            label,
        } = pending;
        let login = session.finish().await?;
        let existing = self.store().account().await?;
        // Another user or server would silently take over the files of this one.
        if let Some(a) = &existing
            && (a.server_url != url.as_str() || a.username != login.username)
        {
            return Err(Error::new(ErrorCode::DifferentUser, "another account is set up").into());
        }
        let id = existing.map_or_else(|| Uuid::new_v4().to_string(), |a| a.id);
        let tokens = TokenManager::open(&url, &trust, &id, self.0.token_store.clone()).await?;
        tokens.sign_in(login.tokens).await;
        self.store()
            .save_account(Account {
                id,
                server_url: url.as_str().to_string(),
                username: login.username,
                server_label: label,
                pinned_cert: trust.pinned_sha256,
            })
            .await?;
        let session = Session {
            tokens: Arc::new(tokens),
            url,
            trust,
        };
        let connected = self.connect(&session).await;
        self.set_session(Some(session));
        match connected {
            Ok(()) => self.0.shared.set_connection(Connection::Online),
            Err(_) => self.0.shared.set_connection(Connection::Offline),
        }
        Ok(())
    }

    /// Stops all workspaces, then forgets the account. Refuses while something is not uploaded,
    /// unless copies of it are saved below `save_copies_to`.
    pub async fn sign_out(&self, save_copies_to: Option<PathBuf>) -> Result<()> {
        let _guard = self.0.changing.lock().await;
        let rows = self.store().workspaces().await?;
        if save_copies_to.is_none() {
            for row in &rows {
                if row.mode == Mode::Stream && !self.pending_of(row).await?.is_empty() {
                    return Err(pending_error());
                }
            }
        }
        for row in rows {
            let folder = Path::new(&row.local_root).file_name().map(PathBuf::from);
            let target = save_copies_to
                .as_ref()
                .zip(folder)
                .map(|(base, f)| base.join(f));
            self.stop_locked(row, target).await?;
        }
        if let Some(session) = self.session()
            && let Err(e) = session.tokens.sign_out().await
        {
            tracing::warn!("stored credential not removed: {e}");
        }
        self.set_session(None);
        self.0.shared.set_remote(None);
        self.store().delete_account().await?;
        self.0.shared.set_connection(Connection::SignedOut);
        Ok(())
    }

    pub async fn server_url(&self) -> Result<Option<String>> {
        Ok(self.store().account().await?.map(|a| a.server_url))
    }

    // Workspaces

    fn provider(&self, mode: Mode) -> Result<Arc<dyn LocalProvider>> {
        match mode {
            Mode::Mirror => Ok(self.0.providers.mirror.clone()),
            Mode::Stream => self.0.providers.stream.clone().ok_or_else(|| {
                Error::new(ErrorCode::ProviderUnavailable, "no cloud file interface")
            }),
        }
    }

    async fn start_actor(&self, row: WorkspaceRow) {
        match self.provider(row.mode) {
            Ok(provider) => {
                let id = row.id;
                let handle = actor::spawn(self.0.shared.clone(), row, provider);
                self.0.actors.lock().await.insert(id, handle);
            }
            Err(e) => {
                let _ = self.store().set_halted(row.id, Some(e.code())).await;
            }
        }
    }

    async fn stop_actor(&self, id: WorkspaceId) {
        let handle = self.0.actors.lock().await.remove(&id);
        if let Some(handle) = handle {
            let (reply, stopped) = oneshot::channel();
            if handle.commands.send(Command::Stop(reply)).await.is_ok() {
                let _ = stopped.await;
            }
            let _ = handle.task.await;
        }
        actor::forget_report(&self.0.shared, id);
    }

    async fn command(&self, id: WorkspaceId, command: Command) -> bool {
        let sender = self
            .0
            .actors
            .lock()
            .await
            .get(&id)
            .map(|h| h.commands.clone());
        match sender {
            Some(sender) => sender.send(command).await.is_ok(),
            None => false,
        }
    }

    async fn row(&self, id: WorkspaceId) -> Result<WorkspaceRow> {
        self.store()
            .workspace(id)
            .await?
            .ok_or_else(|| Error::internal("unknown workspace"))
    }

    pub async fn list_remote_workspaces(&self) -> Result<Vec<AvailableWorkspace>> {
        let remote = self.0.shared.remote()?;
        let added: HashSet<String> = self
            .store()
            .workspaces()
            .await?
            .into_iter()
            .map(|w| w.ws_uuid)
            .collect();
        let mut result = Vec::new();
        for ws in remote.workspaces().await? {
            // Numbers are nice to have; the list works without them.
            let stats = remote.workspace_stats(&ws.slug).await.unwrap_or_default();
            result.push(AvailableWorkspace {
                added: added.contains(&ws.uuid),
                id: ws.uuid,
                label: ws.label,
                slug: ws.slug,
                readonly: ws.readonly,
                files: stats.files,
                bytes: stats.bytes,
            });
        }
        Ok(result)
    }

    /// Adds workspaces in stream mode. Returns those that could not be added.
    pub async fn add_workspaces(&self, ids: Vec<String>) -> Result<Vec<(String, ErrorCode)>> {
        let _guard = self.0.changing.lock().await;
        self.provider(Mode::Stream)?;
        let account = self
            .store()
            .account()
            .await?
            .ok_or_else(|| Error::new(ErrorCode::NotSignedIn, "no account"))?;
        let available = self.0.shared.remote()?.workspaces().await?;
        let root = PathBuf::from(self.store().settings().await?.stream_root);
        let mut failed = Vec::new();
        for id in ids {
            let rows = self.store().workspaces().await?;
            if rows.iter().any(|r| r.ws_uuid == id) {
                failed.push((id, ErrorCode::AlreadyAdded));
                continue;
            }
            let Some(ws) = available.iter().find(|w| w.uuid == id) else {
                failed.push((id, ErrorCode::WorkspaceForbidden));
                continue;
            };
            let taken = rows.iter().map(|r| PathBuf::from(&r.local_root)).collect();
            // A folder with foreign content would be uploaded: another name is used.
            let folder = free_folder(root.clone(), ws.label.clone(), taken).await?;
            let row = WorkspaceRow {
                id: WorkspaceId(0),
                account_id: account.id.clone(),
                ws_uuid: ws.uuid.clone(),
                slug: ws.slug.clone(),
                label: ws.label.clone(),
                mode: Mode::Stream,
                local_root: folder.to_string_lossy().into_owned(),
                paused: false,
                readonly: ws.readonly,
                lifecycle: Lifecycle::Active,
                halted: None,
            };
            let new = self.store().insert_workspace(row).await?;
            let row = self.row(new).await?;
            self.start_actor(row).await;
        }
        Ok(failed)
    }

    pub async fn pause(&self, workspace: Option<WorkspaceId>) -> Result<()> {
        self.set_paused(workspace, true).await
    }

    pub async fn resume(&self, workspace: Option<WorkspaceId>) -> Result<()> {
        self.set_paused(workspace, false).await
    }

    async fn set_paused(&self, workspace: Option<WorkspaceId>, paused: bool) -> Result<()> {
        match workspace {
            Some(id) => {
                self.store().set_paused(id, paused).await?;
                self.command(id, Command::SetPaused(paused)).await;
            }
            None => {
                self.store()
                    .set_value("paused", paused.then(|| "1".to_string()))
                    .await?;
                self.0.shared.paused.send_replace(paused);
            }
        }
        self.0.shared.dirty.notify_one();
        Ok(())
    }

    /// Files that are not on the server yet, from a fresh look at the folder.
    pub async fn pending_changes(&self, id: WorkspaceId) -> Result<Vec<PendingFile>> {
        let row = self.row(id).await?;
        self.pending_of(&row).await
    }

    async fn pending_of(&self, row: &WorkspaceRow) -> Result<Vec<PendingFile>> {
        let provider = self.provider(row.mode)?;
        let base: HashMap<RelPath, _> = self
            .store()
            .nodes(row.id)
            .await?
            .into_iter()
            .map(|n| (n.path.clone(), n))
            .collect();
        let conflicted: HashSet<RelPath> = self
            .store()
            .conflicts()
            .await?
            .into_iter()
            .filter(|c| c.workspace_id == row.id)
            .map(|c| c.path)
            .collect();
        let mut pending = Vec::new();
        for node in provider.scan(row.id).await? {
            if node.kind != NodeKind::File || is_ignored(&node.path) {
                continue;
            }
            let changed = conflicted.contains(&node.path)
                || match base.get(&node.path) {
                    None => true,
                    Some(b) if !node.dirty && b.local.is_some_and(|v| v.same(&node.version)) => {
                        false
                    }
                    Some(b) => {
                        let (source, _) = provider.open_for_upload(row.id, &node.path).await?;
                        let hash = content_hash(source, CancellationToken::new()).await?;
                        b.hash != Some(hash)
                    }
                };
            if changed {
                pending.push(PendingFile {
                    size: node.version.size,
                    path: node.path,
                });
            }
        }
        pending.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(pending)
    }

    /// Stops synchronizing a workspace. Mirror folders stay; loaded or unsynchronized files of
    /// a stream folder are copied to `save_copies_to` if given.
    pub async fn stop_workspace(
        &self,
        id: WorkspaceId,
        save_copies_to: Option<PathBuf>,
    ) -> Result<()> {
        let _guard = self.0.changing.lock().await;
        let row = self.row(id).await?;
        self.stop_locked(row, save_copies_to).await
    }

    async fn stop_locked(&self, mut row: WorkspaceRow, save_to: Option<PathBuf>) -> Result<()> {
        self.stop_actor(row.id).await;
        let prepared = async {
            if row.mode != Mode::Stream {
                return Ok(());
            }
            let pending: HashSet<RelPath> = self
                .pending_of(&row)
                .await?
                .into_iter()
                .map(|f| f.path)
                .collect();
            match &save_to {
                Some(target) => self.copy_loaded(&row, target, &pending).await,
                None if !pending.is_empty() => Err(pending_error()),
                None => Ok(()),
            }
        }
        .await;
        if let Err(e) = prepared {
            self.start_actor(row).await;
            return Err(e);
        }
        // Set first: from here on, removing local entries must never delete on the server.
        row.lifecycle = Lifecycle::Removing;
        self.store().update_workspace(row.clone()).await?;
        self.finish_removal(&row).await
    }

    async fn finish_removal(&self, row: &WorkspaceRow) -> Result<()> {
        let provider = self.provider(row.mode)?;
        match row.mode {
            Mode::Stream => provider.remove_workspace(&actor::config(row)).await?,
            Mode::Mirror => provider.detach(row.id).await?,
        }
        self.store().delete_workspace(row.id).await?;
        self.0.shared.dirty.notify_one();
        Ok(())
    }

    /// Copies the files of a stream folder that are on this disk, and checks each copy.
    async fn copy_loaded(
        &self,
        row: &WorkspaceRow,
        target: &Path,
        pending: &HashSet<RelPath>,
    ) -> Result<()> {
        let provider = self.provider(row.mode)?;
        for node in provider.scan(row.id).await? {
            let loaded = node.dirty
                || pending.contains(&node.path)
                || matches!(
                    node.availability,
                    Availability::Cached | Availability::Pinned
                );
            if node.kind == NodeKind::File && loaded && !is_ignored(&node.path) {
                self.copy_file(provider.as_ref(), row.id, &node, target)
                    .await?;
            }
        }
        Ok(())
    }

    async fn copy_file(
        &self,
        provider: &dyn LocalProvider,
        id: WorkspaceId,
        node: &LocalNode,
        target: &Path,
    ) -> Result<()> {
        let (source, _) = provider.open_for_upload(id, &node.path).await?;
        let target = node
            .path
            .segments()
            .fold(target.to_path_buf(), |p, s| p.join(s));
        tokio::task::spawn_blocking(move || {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let cancel = CancellationToken::new();
            let expected = hash_reader(source.reader(0)?, &cancel)?;
            if target.exists() {
                // Never overwrite something of the user; an identical file is fine.
                return match hash_reader(std::fs::File::open(&target)?, &cancel)? == expected {
                    true => Ok(()),
                    false => Err(invalid_target()),
                };
            }
            let mut file = std::fs::File::create_new(&target)?;
            std::io::copy(&mut source.reader(0)?, &mut file)?;
            file.sync_all()?;
            if hash_reader(std::fs::File::open(&target)?, &cancel)? != expected {
                return Err(Error::internal("copy differs from the original"));
            }
            Ok(())
        })
        .await
        .map_err(Error::internal)?
    }

    pub async fn check_mirror_target(&self, id: WorkspaceId, path: &Path) -> Result<TargetCheck> {
        let stream_root = PathBuf::from(self.store().settings().await?.stream_root);
        let taken = self.store().workspaces().await?;
        if !path.is_absolute()
            || path.parent().is_none()
            || overlaps(path, &stream_root)
            || taken
                .iter()
                .any(|w| w.id != id && overlaps(path, Path::new(&w.local_root)))
        {
            return Ok(TargetCheck::Invalid);
        }
        let path = path.to_path_buf();
        blocking(move || {
            if (path.exists() && !path.is_dir()) || !is_writable(&path) {
                return Ok(TargetCheck::Invalid);
            }
            Ok(if is_empty_or_missing(&path)? {
                TargetCheck::Ok
            } else {
                TargetCheck::NotEmpty
            })
        })
        .await
    }

    /// Switches between stream and mirror. `path` is the folder of a mirror; a non-empty one
    /// counts as confirmed by the user.
    pub async fn set_workspace_mode(
        &self,
        id: WorkspaceId,
        mode: Mode,
        path: Option<PathBuf>,
    ) -> Result<()> {
        let _guard = self.0.changing.lock().await;
        let row = self.row(id).await?;
        if row.mode == mode {
            return Ok(());
        }
        let root = match mode {
            Mode::Mirror => {
                let path = path.ok_or_else(invalid_target)?;
                if self.check_mirror_target(id, &path).await? == TargetCheck::Invalid {
                    return Err(invalid_target());
                }
                tokio::fs::create_dir_all(&path).await?;
                path
            }
            Mode::Stream => {
                self.provider(Mode::Stream)?;
                let root = PathBuf::from(self.store().settings().await?.stream_root);
                let rows = self.store().workspaces().await?;
                let taken = rows
                    .iter()
                    .filter(|r| r.id != id)
                    .map(|r| PathBuf::from(&r.local_root))
                    .collect();
                free_folder(root, row.label.clone(), taken).await?
            }
        };
        if !self.pending_of(&row).await?.is_empty() {
            return Err(pending_error());
        }
        let row = self.leave(row, mode, &root, true).await?;
        self.arrive(row, mode, root).await
    }

    /// First half of a change of folder or mode: stop, keep loaded content, remove the old side.
    async fn leave(
        &self,
        mut row: WorkspaceRow,
        mode: Mode,
        root: &Path,
        copy: bool,
    ) -> Result<WorkspaceRow> {
        let plan = SwitchPlan {
            mirror: mode == Mode::Mirror,
            root: root.to_string_lossy().into_owned(),
        };
        let json = serde_json::to_string(&plan).map_err(Error::internal)?;
        self.store()
            .set_value(&format!("switch:{}", row.id.0), Some(json))
            .await?;
        row.lifecycle = Lifecycle::Switching;
        self.store().update_workspace(row.clone()).await?;
        self.stop_actor(row.id).await;
        let left = self.clear_side(&row, root, copy).await;
        if let Err(e) = left {
            row.lifecycle = Lifecycle::Active;
            self.store().update_workspace(row.clone()).await?;
            self.start_actor(row).await;
            return Err(e);
        }
        Ok(row)
    }

    /// Takes a stopped workspace away from its provider.
    async fn clear_side(&self, row: &WorkspaceRow, root: &Path, copy: bool) -> Result<()> {
        // Loaded content moves along, so it is not downloaded again. A failure only costs time.
        if copy
            && row.mode == Mode::Stream
            && let Err(e) = self.copy_loaded(row, root, &HashSet::new()).await
        {
            tracing::warn!("loaded files not copied: {e}");
        }
        // Without base entries nothing can look deleted; equal files are adopted by hash.
        self.store().clear_nodes(row.id).await?;
        let old = self.provider(row.mode)?;
        match row.mode {
            Mode::Stream => old.remove_workspace(&actor::config(row)).await?,
            Mode::Mirror => old.detach(row.id).await?,
        }
        Ok(())
    }

    /// Second half: record the new folder and start again.
    async fn arrive(&self, mut row: WorkspaceRow, mode: Mode, root: PathBuf) -> Result<()> {
        row.mode = mode;
        row.local_root = root.to_string_lossy().into_owned();
        row.lifecycle = Lifecycle::Active;
        row.halted = None;
        self.store().update_workspace(row.clone()).await?;
        self.store()
            .set_value(&format!("switch:{}", row.id.0), None)
            .await?;
        self.start_actor(row).await;
        Ok(())
    }

    /// Finishes what was interrupted.
    async fn recover(&self) -> Result<()> {
        for row in self.store().workspaces().await? {
            let id = row.id;
            let result = match row.lifecycle {
                Lifecycle::Active => continue,
                Lifecycle::Removing => self.finish_removal(&row).await,
                Lifecycle::Switching => {
                    let plan = self
                        .store()
                        .value(&format!("switch:{}", id.0))
                        .await?
                        .and_then(|json| serde_json::from_str::<SwitchPlan>(&json).ok());
                    let stream_root = PathBuf::from(self.store().settings().await?.stream_root);
                    let moving = plan.filter(|p| {
                        !p.mirror
                            && row.mode == Mode::Stream
                            && Path::new(&p.root).parent() == Some(stream_root.as_path())
                    });
                    match moving {
                        Some(plan) => {
                            let mode = if plan.mirror {
                                Mode::Mirror
                            } else {
                                Mode::Stream
                            };
                            let root = PathBuf::from(plan.root);
                            // `run` starts the actor afterwards.
                            async {
                                let mut row = self.leave(row, mode, &root, false).await?;
                                row.mode = mode;
                                row.local_root = root.to_string_lossy().into_owned();
                                row.lifecycle = Lifecycle::Active;
                                self.store().update_workspace(row).await
                            }
                            .await
                        }
                        None => {
                            let row = WorkspaceRow {
                                lifecycle: Lifecycle::Active,
                                ..row
                            };
                            self.store().update_workspace(row).await
                        }
                    }
                }
            };
            if let Err(e) = result {
                tracing::error!("interrupted change of workspace {} not finished: {e}", id.0);
            }
        }
        Ok(())
    }

    /// Moves all stream folders below a new root.
    pub async fn move_stream_root(&self, root: PathBuf) -> Result<()> {
        let _guard = self.0.changing.lock().await;
        let settings = self.store().settings().await?;
        let old = PathBuf::from(&settings.stream_root);
        let rows = self.store().workspaces().await?;
        let overlaps_any = rows
            .iter()
            .filter(|r| r.mode == Mode::Mirror)
            .any(|r| overlaps(&root, Path::new(&r.local_root)));
        if !root.is_absolute() || root.parent().is_none() || overlaps(&root, &old) || overlaps_any {
            return Err(invalid_target());
        }
        let target = root.clone();
        blocking(move || {
            if !is_empty_or_missing(&target)? || !is_writable(&target) {
                return Err(invalid_target());
            }
            Ok(std::fs::create_dir_all(&target)?)
        })
        .await?;
        let streams: Vec<WorkspaceRow> = rows
            .into_iter()
            .filter(|r| r.mode == Mode::Stream)
            .collect();
        for row in &streams {
            if !self.pending_of(row).await?.is_empty() {
                return Err(pending_error());
            }
        }
        // All leave before the first arrives: the system knows one root.
        let mut moved = Vec::new();
        for row in streams {
            let folder = Path::new(&row.local_root)
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_default();
            let target = root.join(folder);
            match self.leave(row, Mode::Stream, &target, true).await {
                Ok(row) => moved.push((row, target)),
                Err(e) => {
                    for (row, _) in moved {
                        let old = PathBuf::from(&row.local_root);
                        self.arrive(row, Mode::Stream, old).await?;
                    }
                    return Err(e);
                }
            }
        }
        let settings = Settings {
            stream_root: root.to_string_lossy().into_owned(),
            ..settings
        };
        self.store().save_settings(&settings).await?;
        for (row, target) in moved {
            self.arrive(row, Mode::Stream, target).await?;
        }
        Ok(())
    }

    // Files, search, operations

    /// The folder or file on this computer. Without a workspace, the stream root.
    pub async fn local_path(
        &self,
        workspace: Option<WorkspaceId>,
        path: Option<RelPath>,
    ) -> Result<PathBuf> {
        let mut result = match workspace {
            Some(id) => PathBuf::from(self.row(id).await?.local_root),
            None => PathBuf::from(self.store().settings().await?.stream_root),
        };
        if let Some(path) = path {
            path.segments().for_each(|s| result.push(s));
        }
        Ok(result)
    }

    /// Files and folders on the server.
    pub async fn search(
        &self,
        text: &str,
        workspace: Option<WorkspaceId>,
    ) -> Result<Vec<SearchHit>> {
        let rows = self.searched(workspace).await?;
        let slugs: Vec<String> = rows.iter().map(|r| r.slug.clone()).collect();
        let found = self
            .0
            .shared
            .remote()?
            .search(text, &slugs, SEARCH_LIMIT as u32)
            .await?;
        let mut hits = Vec::new();
        for node in found {
            let Some(row) = rows.iter().find(|r| r.slug == node.path.slug) else {
                continue;
            };
            if !is_ignored(&node.path.rel) {
                let hit = self.hit(row, node.path.rel, node.kind, node.size, node.mtime);
                hits.push(hit.await);
            }
        }
        Ok(hits)
    }

    /// What was synchronized before and matches by name. Answers without the server.
    pub async fn search_local(
        &self,
        text: &str,
        workspace: Option<WorkspaceId>,
    ) -> Result<Vec<SearchHit>> {
        let mut hits = Vec::new();
        for row in self.searched(workspace).await? {
            let limit = SEARCH_LIMIT - hits.len();
            for node in self.store().find(row.id, text, limit).await? {
                let hit = self.hit(&row, node.path, node.kind, node.size, node.remote_mtime);
                hits.push(hit.await);
            }
            if hits.len() >= SEARCH_LIMIT {
                break;
            }
        }
        Ok(hits)
    }

    async fn searched(&self, workspace: Option<WorkspaceId>) -> Result<Vec<WorkspaceRow>> {
        let mut rows = self.store().workspaces().await?;
        rows.retain(|r| workspace.is_none_or(|id| r.id == id));
        Ok(rows)
    }

    async fn hit(
        &self,
        row: &WorkspaceRow,
        path: RelPath,
        kind: NodeKind,
        size: u64,
        mtime: i64,
    ) -> SearchHit {
        // Unknown is shown like not there: opening it loads it.
        let availability = match self.provider(row.mode) {
            Ok(provider) => provider
                .stat(row.id, &path)
                .await
                .ok()
                .flatten()
                .map_or(Availability::OnlineOnly, |n| n.availability),
            Err(_) => Availability::OnlineOnly,
        };
        SearchHit {
            workspace_id: row.id,
            path,
            kind,
            size,
            mtime,
            availability,
        }
    }

    pub async fn retry_operation(&self, op_id: i64) -> Result<()> {
        if let Some(op) = self.store().op(op_id).await? {
            self.command(op.workspace_id, Command::Retry(op_id)).await;
        }
        Ok(())
    }

    /// `seen` is `detected_at` of the conflict the user decided about.
    pub async fn resolve_conflict(&self, id: i64, choice: Choice, seen: i64) -> Result<()> {
        let Some(conflict) = self.store().conflict(id).await? else {
            return Ok(());
        };
        let (reply, answer) = oneshot::channel();
        let command = Command::Resolve {
            conflict: id,
            choice,
            seen,
            reply,
        };
        if !self.command(conflict.workspace_id, command).await {
            return Err(Error::internal("workspace is not running"));
        }
        answer.await.map_err(Error::internal)?
    }

    // Settings

    pub async fn settings(&self) -> Result<Settings> {
        self.store().settings().await
    }

    /// The stream root is changed with [`Engine::move_stream_root`] only, once a workspace uses it.
    pub async fn save_settings(&self, settings: Settings) -> Result<()> {
        let mut settings = settings.validated();
        let current = self.store().settings().await?;
        if self
            .store()
            .workspaces()
            .await?
            .iter()
            .any(|w| w.mode == Mode::Stream)
        {
            settings.stream_root = current.stream_root;
        }
        self.store().save_settings(&settings).await?;
        self.0.shared.downloads.set_rate(settings.download_limit);
        self.0.shared.uploads.set_rate(settings.upload_limit);
        self.0.shared.dirty.notify_one();
        Ok(())
    }

    // Status

    async fn usage_loop(self) {
        loop {
            for row in self.store().workspaces().await.unwrap_or_default() {
                if let Ok(provider) = self.provider(row.mode)
                    && let Ok(usage) = provider.usage(row.id).await
                    && let Ok(mut map) = self.0.usage.lock()
                {
                    map.insert(row.id, usage);
                }
            }
            self.0.shared.dirty.notify_one();
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    }

    /// At most four snapshots per second, and only changed ones.
    async fn publish_loop(self) {
        loop {
            tokio::select! {
                () = self.0.shared.dirty.notified() => {}
                () = tokio::time::sleep(Duration::from_secs(5)) => {}
            }
            match self.snapshot().await {
                Ok(snapshot) => {
                    self.0.status.send_if_modified(|current| {
                        let changed = *current != snapshot;
                        *current = snapshot;
                        changed
                    });
                }
                Err(e) => tracing::warn!("status not available: {e}"),
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn snapshot(&self) -> Result<StatusSnapshot> {
        let shared = &self.0.shared;
        let store = self.store();
        let connection = *shared.connection.borrow();
        let account = store.account().await?.map(|a| AccountInfo {
            plain_http: a.server_url.starts_with("http://"),
            server_url: a.server_url,
            username: a.username,
            server_label: a.server_label,
        });
        let mut snapshot = StatusSnapshot {
            connection,
            account,
            paused: *shared.paused.borrow(),
            ..Default::default()
        };
        let global = match connection {
            Connection::Offline => Some(ErrorCode::Offline),
            Connection::AuthRequired => Some(ErrorCode::AuthRequired),
            Connection::UntrustedCertificate => Some(ErrorCode::UntrustedCertificate),
            _ => None,
        };
        let recreated = self
            .0
            .database_recreated
            .then_some(ErrorCode::DatabaseRecreated);
        snapshot
            .notices
            .extend(global.into_iter().chain(recreated).map(|code| Notice {
                code,
                workspace_id: None,
                count: 1,
                names: Vec::new(),
                op_id: None,
            }));

        let mut remaining = 0;
        for row in store.workspaces().await? {
            let (file_count, size_bytes) = store.file_totals(row.id).await?;
            let report = shared
                .reports
                .lock()
                .ok()
                .and_then(|r| r.get(&row.id).cloned())
                .unwrap_or_default();
            remaining += report.remaining_bytes;
            snapshot.active.extend(report.active);
            snapshot.queued.extend(report.queued);
            snapshot.queued_count += report.queued_count;
            snapshot.notices.extend(report.notices);
            let usage = self
                .0
                .usage
                .lock()
                .ok()
                .and_then(|u| u.get(&row.id).copied())
                .unwrap_or_default();
            snapshot.workspaces.push(WorkspaceInfo {
                id: row.id,
                ws_uuid: row.ws_uuid,
                label: row.label,
                slug: row.slug,
                mode: row.mode,
                local_path: row.local_root,
                paused: row.paused,
                readonly: row.readonly,
                state: report.state,
                file_count,
                size_bytes,
                usage,
            });
        }
        snapshot.queued.truncate(100);
        snapshot.recent = store
            .recent_ops(50)
            .await?
            .into_iter()
            .map(|op| Finished {
                op_id: op.id,
                workspace_id: op.workspace_id,
                path: op.target_path.unwrap_or(op.path),
                kind: op.kind,
                finished_at: op.finished_at.unwrap_or(op.created_at),
                bytes: op.bytes_total,
                error: op.error,
            })
            .collect();
        snapshot.conflicts = store
            .conflicts()
            .await?
            .into_iter()
            .map(|c| ConflictInfo {
                id: c.id,
                workspace_id: c.workspace_id,
                kind: if c.local_size.is_some() && c.remote_size.is_some() {
                    NodeKind::File
                } else {
                    NodeKind::Folder
                },
                path: c.path,
                local_size: c.local_size,
                local_mtime: c.local_mtime,
                remote_size: c.remote_size,
                remote_mtime: c.remote_mtime,
                detected_at: c.detected_at,
            })
            .collect();
        let (rate, stable) = shared
            .rate
            .lock()
            .map(|mut r| r.per_second())
            .unwrap_or_default();
        snapshot.rate = rate;
        snapshot.remaining_seconds =
            (stable && rate > 0 && remaining > 0).then(|| remaining.div_ceil(rate));
        Ok(snapshot)
    }
}
