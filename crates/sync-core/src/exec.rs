//! Carries out one operation. Every executor checks both sides again right before it acts
//! (safety rules of architecture section 5); a failed check means the path is examined again.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cells_client::{
    BlockHash, MultipartState, NodeKind, RelPath, RemoteNode, RemotePath, UploadSource, hash_reader,
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::code::{Error, Result};
use crate::provider::{LocalNode, LocalProvider, LocalVersion, WorkspaceId};
use crate::reconcile::remote_changed;
use crate::remote::{Remote, Upload};
use crate::shared::{Fetcher, Shared};
use crate::status::Direction;
use crate::store::{BaseChange, BaseNode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    RenameRemote,
    RenameLocal,
    CreateRemoteFolder,
    CreateLocalFolder,
    Upload,
    ApplyRemote,
    DeleteRemote,
    DeleteLocal,
}

impl OpKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RenameRemote => "rename_remote",
            Self::RenameLocal => "rename_local",
            Self::CreateRemoteFolder => "create_remote_folder",
            Self::CreateLocalFolder => "create_local_folder",
            Self::Upload => "upload",
            Self::ApplyRemote => "apply_remote",
            Self::DeleteRemote => "delete_remote",
            Self::DeleteLocal => "delete_local",
        }
    }

    /// `None` for metadata operations.
    pub fn direction(self) -> Option<Direction> {
        match self {
            Self::Upload => Some(Direction::Up),
            Self::ApplyRemote => Some(Direction::Down),
            _ => None,
        }
    }

    /// Order inside a workspace: renames, folders, content, deletions.
    pub fn class(self) -> u8 {
        match self {
            Self::RenameRemote | Self::RenameLocal => 0,
            Self::CreateRemoteFolder | Self::CreateLocalFolder => 1,
            Self::Upload | Self::ApplyRemote => 2,
            Self::DeleteRemote | Self::DeleteLocal => 3,
        }
    }

    pub fn is_delete(self) -> bool {
        self.class() == 3
    }
}

pub struct Job {
    pub shared: Arc<Shared>,
    pub provider: Arc<dyn LocalProvider>,
    pub workspace: WorkspaceId,
    pub slug: String,
    pub op_id: i64,
    pub kind: OpKind,
    pub path: RelPath,
    /// The new path of a rename.
    pub target: Option<RelPath>,
    /// The local version that was examined.
    pub expected: Option<LocalVersion>,
    pub multipart: Option<String>,
    pub progress: Arc<AtomicU64>,
    pub stale: mpsc::UnboundedSender<RelPath>,
    pub multipart_states: mpsc::UnboundedSender<(i64, String)>,
}

#[derive(Debug)]
pub enum Outcome {
    Done {
        changes: Vec<BaseChange>,
        redo: Vec<RelPath>,
    },
    /// Something is not as examined: nothing was done, look at these paths again.
    Stale { redo: Vec<RelPath> },
}

fn done(change: BaseChange) -> Outcome {
    Outcome::Done {
        changes: vec![change],
        redo: Vec::new(),
    }
}

/// What is stored to resume a multipart upload: valid only for the same content.
#[derive(Serialize, Deserialize)]
struct StoredUpload {
    state: MultipartState,
    size: u64,
    mtime_ns: i64,
    file_id: u64,
    hash: String,
}

/// The entry at exactly this spelling.
pub(crate) async fn stat_exact(
    provider: &dyn LocalProvider,
    ws: WorkspaceId,
    path: &RelPath,
) -> Result<Option<LocalNode>> {
    Ok(provider.stat(ws, path).await?.filter(|n| n.path == *path))
}

pub(crate) async fn content_hash(
    source: UploadSource,
    cancel: CancellationToken,
) -> Result<BlockHash> {
    tokio::task::spawn_blocking(move || {
        let reader = source.reader(0)?;
        Ok(hash_reader(reader, &cancel)?)
    })
    .await
    .map_err(Error::internal)?
}

pub(crate) fn base_from(path: &RelPath, node: &RemoteNode, local: Option<&LocalNode>) -> BaseNode {
    BaseNode {
        path: path.clone(),
        kind: node.kind,
        uuid: node.uuid.clone(),
        size: node.size,
        hash: node.hash.or_else(|| local.and_then(|l| l.hash)),
        remote_mtime: node.mtime,
        local: local.map(|l| l.version),
    }
}

impl Job {
    fn remote_path(&self, path: &RelPath) -> RemotePath {
        RemotePath::new(self.slug.clone(), path.clone())
    }

    fn stale(&self) -> Outcome {
        let mut redo = vec![self.path.clone()];
        redo.extend(self.target.clone());
        Outcome::Stale { redo }
    }

    async fn base(&self, path: &RelPath) -> Result<Option<BaseNode>> {
        self.shared.store.node(self.workspace, path).await
    }

    async fn local(&self, path: &RelPath) -> Result<Option<LocalNode>> {
        stat_exact(self.provider.as_ref(), self.workspace, path).await
    }

    async fn stat_remote(&self, remote: &dyn Remote, path: &RelPath) -> Result<Option<RemoteNode>> {
        Ok(remote.stat(&self.remote_path(path)).await?)
    }

    pub async fn execute(self) -> Result<Outcome> {
        match self.kind {
            OpKind::Upload => self.upload().await,
            OpKind::ApplyRemote => self.apply_remote().await,
            OpKind::CreateRemoteFolder => self.create_remote_folder().await,
            OpKind::CreateLocalFolder => self.create_local_folder().await,
            OpKind::RenameRemote => self.rename_remote().await,
            OpKind::RenameLocal => self.rename_local().await,
            OpKind::DeleteRemote => self.delete_remote().await,
            OpKind::DeleteLocal => self.delete_local().await,
        }
    }

    async fn upload(&self) -> Result<Outcome> {
        let remote = self.shared.remote()?;
        let (source, version) = self
            .provider
            .open_for_upload(self.workspace, &self.path)
            .await?;
        let size = source.size;
        let hash = content_hash(source.clone(), CancellationToken::new()).await?;
        let base = self.base(&self.path).await?;
        let synced = |node: &RemoteNode| BaseNode {
            path: self.path.clone(),
            kind: NodeKind::File,
            uuid: node.uuid.clone(),
            size,
            hash: Some(hash),
            remote_mtime: node.mtime,
            local: Some(version),
        };

        // Rule 4: never overwrite a version of the server that was not seen.
        if let Some(current) = self.stat_remote(remote.as_ref(), &self.path).await? {
            if current.kind != NodeKind::File || current.pending {
                return Ok(self.stale());
            }
            if current.hash == Some(hash) {
                self.mark_synced(&self.path, &current, &version).await?;
                return Ok(done(BaseChange::Upsert(synced(&current))));
            }
            if base.as_ref().is_none_or(|b| remote_changed(b, &current)) {
                return Ok(self.stale());
            }
        }

        let resume = self
            .multipart
            .as_deref()
            .and_then(|json| serde_json::from_str::<StoredUpload>(json).ok())
            .filter(|s| {
                s.size == version.size
                    && s.mtime_ns == version.mtime_ns
                    && s.file_id == version.file_id
                    && s.hash == hash.to_string()
            })
            .map(|s| s.state);

        let (shared, progress) = (self.shared.clone(), self.progress.clone());
        let (states, op_id) = (self.multipart_states.clone(), self.op_id);
        let upload = Upload {
            source: source.with_hash(hash),
            resume,
            limiter: self.shared.uploads.clone(),
            on_progress: Arc::new(move |total| {
                let before = progress.swap(total, Ordering::Relaxed);
                shared.count(total.saturating_sub(before));
            }),
            on_state: Arc::new(move |state: &MultipartState| {
                let stored = StoredUpload {
                    state: state.clone(),
                    size: version.size,
                    mtime_ns: version.mtime_ns,
                    file_id: version.file_id,
                    hash: hash.to_string(),
                };
                if let Ok(json) = serde_json::to_string(&stored) {
                    let _ = states.send((op_id, json));
                }
            }),
        };
        let node = remote.upload(&self.remote_path(&self.path), upload).await?;

        let unchanged = self
            .local(&self.path)
            .await?
            .is_some_and(|l| l.version.same(&version));
        let arrived = node.size == size && node.hash.is_none_or(|h| h == hash);
        if !unchanged {
            // Never recorded as synchronized. The base says what the server has now, so the
            // next comparison uploads the file again and sees no conflict with ourselves.
            let server_only = BaseNode {
                local: None,
                ..base_from(&self.path, &node, None)
            };
            return Ok(Outcome::Done {
                changes: vec![BaseChange::Upsert(server_only)],
                redo: vec![self.path.clone()],
            });
        }
        if !arrived {
            return Err(Error::internal("the server stored different content"));
        }
        self.mark_synced(&self.path, &node, &version).await?;
        Ok(done(BaseChange::Upsert(synced(&node))))
    }

    /// A change that happens right now is found by the next comparison.
    async fn mark_synced(
        &self,
        path: &RelPath,
        node: &RemoteNode,
        version: &LocalVersion,
    ) -> Result<()> {
        match self
            .provider
            .mark_synced(self.workspace, path, node, version)
            .await
        {
            Ok(()) | Err(Error::LocalChanged) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn apply_remote(&self) -> Result<Outcome> {
        let remote = self.shared.remote()?;
        let Some(node) = self.stat_remote(remote.as_ref(), &self.path).await? else {
            return Ok(self.stale());
        };
        if node.kind != NodeKind::File || node.pending {
            return Ok(self.stale());
        }
        let fetch = Fetcher {
            shared: self.shared.clone(),
            workspace: self.workspace,
            slug: self.slug.clone(),
            expected: Some(node.clone()),
            counter: Some(self.progress.clone()),
            stale: self.stale.clone(),
        };
        let local = self
            .provider
            .apply_remote_file(self.workspace, &node, self.expected.as_ref(), &fetch)
            .await?;
        Ok(done(BaseChange::Upsert(base_from(
            &self.path,
            &node,
            Some(&local),
        ))))
    }

    async fn create_local_folder(&self) -> Result<Outcome> {
        let remote = self.shared.remote()?;
        let Some(node) = self.stat_remote(remote.as_ref(), &self.path).await? else {
            return Ok(self.stale());
        };
        if node.kind != NodeKind::Folder {
            return Ok(self.stale());
        }
        self.provider.create_folder(self.workspace, &node).await?;
        let local = self.local(&self.path).await?.ok_or(Error::LocalChanged)?;
        Ok(done(BaseChange::Upsert(base_from(
            &self.path,
            &node,
            Some(&local),
        ))))
    }

    async fn create_remote_folder(&self) -> Result<Outcome> {
        let remote = self.shared.remote()?;
        let Some(local) = self
            .local(&self.path)
            .await?
            .filter(|l| l.kind == NodeKind::Folder)
        else {
            return Ok(self.stale());
        };
        let node = remote.create_folder(&self.remote_path(&self.path)).await?;
        self.mark_synced(&self.path, &node, &local.version).await?;
        Ok(done(BaseChange::Upsert(base_from(
            &self.path,
            &node,
            Some(&local),
        ))))
    }

    async fn rename_remote(&self) -> Result<Outcome> {
        let remote = self.shared.remote()?;
        let to = self
            .target
            .clone()
            .ok_or_else(|| Error::internal("rename without target"))?;
        let (base, moved, old_local) = (
            self.base(&self.path).await?,
            self.local(&to).await?,
            self.local(&self.path).await?,
        );
        let (Some(base), Some(moved), None) = (base, moved, old_local) else {
            return Ok(self.stale());
        };
        let source = self.stat_remote(remote.as_ref(), &self.path).await?;
        if source.is_none_or(|s| s.uuid != base.uuid)
            || self.stat_remote(remote.as_ref(), &to).await?.is_some()
        {
            return Ok(self.stale());
        }
        let node = remote
            .rename(&self.remote_path(&self.path), &self.remote_path(&to))
            .await?;
        // Edited as well as renamed: it stays marked as not synchronized until it is uploaded.
        if !moved.dirty && base.local.is_some_and(|v| v.same(&moved.version)) {
            self.mark_synced(&to, &node, &moved.version).await?;
        }
        let renamed = BaseNode {
            path: to.clone(),
            uuid: node.uuid,
            remote_mtime: node.mtime,
            ..base
        };
        Ok(Outcome::Done {
            changes: vec![
                BaseChange::Rename(self.path.clone(), to.clone()),
                BaseChange::Upsert(renamed),
            ],
            redo: vec![to],
        })
    }

    async fn rename_local(&self) -> Result<Outcome> {
        let remote = self.shared.remote()?;
        let to = self
            .target
            .clone()
            .ok_or_else(|| Error::internal("rename without target"))?;
        let (Some(base), Some(_)) = (self.base(&self.path).await?, self.local(&self.path).await?)
        else {
            return Ok(self.stale());
        };
        let Some(node) = self
            .stat_remote(remote.as_ref(), &to)
            .await?
            .filter(|n| n.uuid == base.uuid)
        else {
            return Ok(self.stale());
        };
        self.provider
            .rename(self.workspace, &self.path, &to)
            .await?;
        let renamed = BaseNode {
            path: to.clone(),
            remote_mtime: node.mtime,
            ..base
        };
        Ok(Outcome::Done {
            changes: vec![
                BaseChange::Rename(self.path.clone(), to.clone()),
                BaseChange::Upsert(renamed),
            ],
            redo: vec![to],
        })
    }

    async fn delete_remote(&self) -> Result<Outcome> {
        let remote = self.shared.remote()?;
        let Some(base) = self.base(&self.path).await? else {
            return Ok(self.stale());
        };
        if self.local(&self.path).await?.is_some() {
            return Ok(self.stale());
        }
        let Some(current) = self.stat_remote(remote.as_ref(), &self.path).await? else {
            return Ok(done(BaseChange::Delete(self.path.clone())));
        };
        if current.kind != base.kind
            || (base.kind == NodeKind::File && remote_changed(&base, &current))
        {
            return Ok(self.stale());
        }
        if base.kind == NodeKind::Folder {
            // Everything on the server below the folder must be known and unchanged: otherwise
            // deleting it would take content that was never here.
            let known = self
                .shared
                .store
                .subtree(self.workspace, &self.path)
                .await?;
            let mut listing = remote.list_recursive(&self.remote_path(&self.path));
            let mut unexpected = Vec::new();
            while let Some(node) = listing.next().await {
                let node = node?;
                let same = known
                    .iter()
                    .find(|b| b.path == node.path.rel)
                    .is_some_and(|b| !node.pending && !remote_changed(b, &node));
                if !same && !crate::names::is_ignored(&node.path.rel) {
                    unexpected.push(node.path.rel);
                }
            }
            if !unexpected.is_empty() {
                unexpected.push(self.path.clone());
                return Ok(Outcome::Stale { redo: unexpected });
            }
        }
        if self.local(&self.path).await?.is_some() {
            return Ok(self.stale());
        }
        remote
            .delete_to_recycle_bin(&self.remote_path(&self.path))
            .await?;
        Ok(done(BaseChange::Delete(self.path.clone())))
    }

    async fn delete_local(&self) -> Result<Outcome> {
        let remote = self.shared.remote()?;
        if self
            .stat_remote(remote.as_ref(), &self.path)
            .await?
            .is_some()
        {
            return Ok(self.stale());
        }
        let below = self
            .shared
            .store
            .subtree(self.workspace, &self.path)
            .await?;
        if below.len() > 1 {
            // Children go first.
            return Ok(Outcome::Stale {
                redo: below.into_iter().map(|n| n.path).collect(),
            });
        }
        match self
            .provider
            .remove(self.workspace, &self.path, self.expected.as_ref())
            .await
        {
            Ok(()) => Ok(done(BaseChange::Delete(self.path.clone()))),
            // A folder holds something that was never uploaded: it is created on the server
            // again, the new content wins over the deletion.
            Err(Error::LocalChanged)
                if below.first().is_some_and(|n| n.kind == NodeKind::Folder) =>
            {
                Ok(Outcome::Done {
                    changes: vec![BaseChange::Delete(self.path.clone())],
                    redo: vec![self.path.clone()],
                })
            }
            Err(e) => Err(e),
        }
    }
}
