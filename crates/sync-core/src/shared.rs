//! What all workspaces of an engine have in common.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use bytes::Bytes;
use cells_client::{NodeKind, RateLimiter, RelPath, RemoteNode, RemotePath};
use futures::StreamExt;
use futures::stream::BoxStream;
use tokio::sync::{Notify, Semaphore, mpsc, watch};

use crate::code::{Error, ErrorCode, Result};
use crate::names::Platform;
use crate::provider::{ContentFetcher, WorkspaceId};
use crate::reconcile::remote_changed;
use crate::remote::Remote;
use crate::status::{Connection, Notice, Rate, Transfer, WorkspaceState};
use crate::store::Store;

/// File transfers and metadata operations have their own lanes, architecture section 6.
const TRANSFER_SLOTS: usize = 4;
const METADATA_SLOTS: usize = 2;

/// What one workspace reports for the status.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub state: WorkspaceState,
    pub active: Vec<Transfer>,
    pub queued: Vec<Transfer>,
    pub queued_count: u64,
    pub remaining_bytes: u64,
    pub notices: Vec<Notice>,
}

pub struct Shared {
    pub store: Store,
    remote: RwLock<Option<Arc<dyn Remote>>>,
    pub connection: watch::Sender<Connection>,
    pub paused: watch::Sender<bool>,
    pub transfer_slots: Arc<Semaphore>,
    pub metadata_slots: Arc<Semaphore>,
    pub slot_freed: Notify,
    pub downloads: Arc<RateLimiter>,
    pub uploads: Arc<RateLimiter>,
    pub rate: Mutex<Rate>,
    pub reports: Mutex<HashMap<WorkspaceId, Report>>,
    /// Something the status shows has changed.
    pub dirty: Notify,
    pub device_name: String,
    pub platform: Platform,
}

impl Shared {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            remote: RwLock::new(None),
            connection: watch::channel(Connection::SignedOut).0,
            paused: watch::channel(false).0,
            transfer_slots: Arc::new(Semaphore::new(TRANSFER_SLOTS)),
            metadata_slots: Arc::new(Semaphore::new(METADATA_SLOTS)),
            slot_freed: Notify::new(),
            downloads: Arc::new(RateLimiter::new(0)),
            uploads: Arc::new(RateLimiter::new(0)),
            rate: Mutex::new(Rate::default()),
            reports: Mutex::new(HashMap::new()),
            dirty: Notify::new(),
            device_name: crate::names::device_name(),
            platform: Platform::current(),
        }
    }

    pub fn remote(&self) -> Result<Arc<dyn Remote>> {
        self.remote
            .read()
            .ok()
            .and_then(|r| r.clone())
            .ok_or_else(|| Error::new(ErrorCode::Offline, "no connection"))
    }

    pub fn set_remote(&self, remote: Option<Arc<dyn Remote>>) {
        if let Ok(mut slot) = self.remote.write() {
            *slot = remote;
        }
    }

    pub fn set_connection(&self, connection: Connection) {
        let changed = self.connection.send_if_modified(|current| {
            let changed = *current != connection;
            *current = connection;
            changed
        });
        if changed {
            self.dirty.notify_one();
        }
    }

    /// Records what a failed server call says about the connection.
    pub fn observe(&self, error: &Error) {
        // Signed out stays signed out.
        if *self.connection.borrow() == Connection::SignedOut {
            return;
        }
        match error.code() {
            ErrorCode::Offline => self.set_connection(Connection::Offline),
            ErrorCode::AuthRequired => self.set_connection(Connection::AuthRequired),
            ErrorCode::UntrustedCertificate => {
                self.set_connection(Connection::UntrustedCertificate)
            }
            _ => {}
        }
    }

    pub fn count(&self, bytes: u64) {
        if let Ok(mut rate) = self.rate.lock() {
            rate.add(bytes);
        }
    }
}

/// Content of the server for the providers, see [`ContentFetcher`].
pub struct Fetcher {
    pub shared: Arc<Shared>,
    pub workspace: WorkspaceId,
    pub slug: String,
    /// The version being applied. `None` for a placeholder that is opened: then the base counts.
    pub expected: Option<RemoteNode>,
    pub counter: Option<Arc<AtomicU64>>,
    /// Paths to look at again.
    pub stale: mpsc::UnboundedSender<RelPath>,
}

impl Fetcher {
    async fn is_current(&self, path: &RelPath, node: &RemoteNode) -> Result<bool> {
        if node.kind != NodeKind::File || node.pending {
            return Ok(false);
        }
        Ok(match &self.expected {
            Some(expected) => expected.hash == node.hash && expected.size == node.size,
            None => self
                .shared
                .store
                .node(self.workspace, path)
                .await?
                .is_some_and(|base| !remote_changed(&base, node)),
        })
    }
}

#[async_trait]
impl ContentFetcher for Fetcher {
    async fn fetch(
        &self,
        path: &RelPath,
        range: Option<Range<u64>>,
    ) -> Result<BoxStream<'static, Result<Bytes>>> {
        let remote = self.shared.remote()?;
        let target = RemotePath::new(self.slug.clone(), path.clone());
        let node = remote
            .stat(&target)
            .await
            .map_err(Error::from)
            .inspect_err(|e| self.shared.observe(e))?;
        let current = match &node {
            Some(node) => self.is_current(path, node).await?,
            None => false,
        };
        if !current {
            // The refreshed placeholder serves the next attempt.
            let _ = self.stale.send(path.clone());
            return Err(Error::LocalChanged);
        }
        let stream = remote
            .download(&target, range, self.shared.downloads.clone())
            .await?;
        let (shared, counter) = (self.shared.clone(), self.counter.clone());
        Ok(stream
            .map(move |chunk| {
                let chunk = chunk?;
                shared.count(chunk.len() as u64);
                if let Some(counter) = &counter {
                    counter.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                }
                Ok(chunk)
            })
            .boxed())
    }
}
