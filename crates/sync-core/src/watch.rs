//! Keeps the engine informed about one workspace on the server, protocol section 5.3.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use cells_client::{ChangeKind, RelPath, RemoteChange, RemoteNode, RemotePath};
use futures::StreamExt;
use tokio::sync::{Notify, mpsc};
use tokio::time::{Instant, sleep, sleep_until, timeout};

use crate::code::{Error, ErrorCode, Result};
use crate::remote::Remote;
use crate::shared::Shared;
use crate::status::Connection;

const RELIST_EVERY: Duration = Duration::from_secs(30 * 60);
const MERGE_WINDOW: Duration = Duration::from_millis(500);
const EVENT_LIMIT: usize = 10_000;
const HALTED_RETRY: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone)]
pub enum RemoteEvent {
    /// A complete listing of the workspace. Only this and `stat` may show that something is gone.
    Listing {
        nodes: Vec<RemoteNode>,
        readonly: bool,
    },
    /// Something happened at this path; its current state has to be read.
    Touched(RelPath),
    /// Content of a folder that appeared. Not complete in the sense of `Listing`.
    Subtree(Vec<RemoteNode>),
    /// The workspace cannot be used until further notice.
    Halted(ErrorCode),
    /// The workspace has another slug on the server now.
    Slug(String),
}

pub struct Watcher {
    pub shared: Arc<Shared>,
    /// Identifies the workspace. Its slug can change and can be given to another one.
    pub uuid: String,
    pub slug: String,
    pub events: mpsc::Sender<RemoteEvent>,
    /// Asks for a new full listing.
    pub relist: Arc<Notify>,
}

impl Watcher {
    /// Runs until the engine stops listening.
    pub async fn run(mut self) {
        let mut connection = self.shared.connection.subscribe();
        let mut backoff = Duration::from_secs(5);
        loop {
            if connection
                .wait_for(|c| *c == Connection::Online)
                .await
                .is_err()
            {
                return;
            }
            let Ok(remote) = self.shared.remote() else {
                sleep(Duration::from_secs(1)).await;
                continue;
            };
            let outcome = self.follow(remote.as_ref()).await;
            if self.events.is_closed() {
                return;
            }
            let wait = match outcome {
                // Asked to list again, or the safety net is due.
                Ok(()) => {
                    backoff = Duration::from_secs(5);
                    Duration::ZERO
                }
                Err(e) => match e.code() {
                    ErrorCode::WorkspaceForbidden | ErrorCode::UnsupportedHashing => {
                        if self
                            .events
                            .send(RemoteEvent::Halted(e.code()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        HALTED_RETRY
                    }
                    _ => {
                        tracing::warn!("watching {} failed: {e}", self.slug);
                        self.shared.observe(&e);
                        let wait = backoff;
                        backoff = (backoff * 2).min(Duration::from_secs(300));
                        wait
                    }
                },
            };
            tokio::select! {
                () = sleep(wait) => {}
                () = self.relist.notified() => {}
            }
        }
    }

    /// One connection: open the event stream, list, then follow the events.
    async fn follow(&mut self, remote: &dyn Remote) -> Result<()> {
        let workspace = remote
            .workspaces()
            .await?
            .into_iter()
            .find(|w| w.uuid == self.uuid)
            // Revoked or removed. An empty listing must never be read as "all files deleted".
            .ok_or_else(|| {
                Error::new(ErrorCode::WorkspaceForbidden, "workspace is not available")
            })?;

        if workspace.slug != self.slug {
            self.slug = workspace.slug.clone();
            if !self.send(RemoteEvent::Slug(self.slug.clone())).await {
                return Ok(());
            }
        }

        let mut changes = remote.changes(&self.slug).await?;
        let root = RemotePath::new(self.slug.clone(), RelPath::root());
        let mut listing = remote.list_recursive(&root);
        let mut nodes = Vec::new();
        let mut buffered: VecDeque<RemoteChange> = VecDeque::new();
        let mut overflow = false;
        let mut open = true;
        loop {
            tokio::select! {
                node = listing.next() => match node {
                    Some(node) => nodes.push(node?),
                    None => break,
                },
                change = changes.next(), if open => match change {
                    Some(change) => {
                        if buffered.len() < EVENT_LIMIT {
                            buffered.push_back(change?);
                        } else {
                            overflow = true;
                        }
                    }
                    None => open = false,
                },
            }
        }
        if !self
            .send(RemoteEvent::Listing {
                nodes,
                readonly: workspace.readonly,
            })
            .await
        {
            return Ok(());
        }
        if overflow {
            return Ok(());
        }
        if !open {
            return Err(Error::new(ErrorCode::Offline, "change stream ended"));
        }

        let relist = sleep(RELIST_EVERY);
        tokio::pin!(relist);
        let mut pending: HashSet<RelPath> = HashSet::new();
        let mut flush_at = None::<Instant>;
        loop {
            while let Some(change) = buffered.pop_front() {
                if change.is_folder
                    && matches!(change.kind, ChangeKind::Created | ChangeKind::Moved)
                {
                    self.send_subtree(remote, &change.path).await?;
                }
                pending.extend(change.from.map(|p| p.rel));
                pending.insert(change.path.rel);
                flush_at.get_or_insert_with(|| Instant::now() + MERGE_WINDOW);
            }
            tokio::select! {
                change = changes.next() => match change {
                    Some(change) => buffered.push_back(change?),
                    None => return Err(Error::new(ErrorCode::Offline, "change stream ended")),
                },
                () = sleep_until(flush_at.unwrap_or_else(Instant::now)), if flush_at.is_some() => {
                    flush_at = None;
                    for path in pending.drain() {
                        if !self.send(RemoteEvent::Touched(path)).await {
                            return Ok(());
                        }
                    }
                }
                () = &mut relist => return Ok(()),
                () = self.relist.notified() => return Ok(()),
                () = self.events.closed() => return Ok(()),
            }
        }
    }

    async fn send(&self, event: RemoteEvent) -> bool {
        self.events.send(event).await.is_ok()
    }

    /// Content moved or copied into the workspace does not always produce single events.
    async fn send_subtree(&self, remote: &dyn Remote, path: &RemotePath) -> Result<()> {
        let mut listing = remote.list_recursive(path);
        let mut nodes = Vec::new();
        while let Ok(Some(node)) = timeout(Duration::from_secs(120), listing.next()).await {
            nodes.push(node?);
        }
        self.send(RemoteEvent::Subtree(nodes)).await;
        Ok(())
    }
}
