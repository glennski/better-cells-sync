//! Tree operations over gRPC, protocol section 5.

use std::collections::HashMap;
use std::time::Duration;

use futures::StreamExt;
use futures::stream::BoxStream;
use tokio::sync::{mpsc, oneshot};
use tonic::transport::Channel;
use tonic::{Code, Request, Response, Status, Streaming};

use crate::client::CellsClient;
use crate::meta;
use crate::oauth::Secret;
use crate::{BlockHash, CellsError, RemotePath, Result};

pub(crate) mod pb {
    tonic::include_proto!("tree");
}

use pb::node_changes_streamer_client::NodeChangesStreamerClient;
use pb::node_provider_client::NodeProviderClient;
use pb::node_receiver_client::NodeReceiverClient;

const STAT_TIMEOUT: Duration = Duration::from_secs(30);
const CREATE_TIMEOUT: Duration = Duration::from_secs(60);
const RENAME_TIMEOUT: Duration = Duration::from_secs(300);
const LIST_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    File,
    Folder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteNode {
    pub uuid: String,
    pub path: RemotePath,
    pub kind: NodeKind,
    pub size: u64,
    /// Upload time in seconds. Never compare it with a local time.
    pub mtime: i64,
    /// `None` = the server has no block hash for this file.
    pub hash: Option<BlockHash>,
    /// The server is still indexing the file. It exists, but its content must not be stored yet.
    pub pending: bool,
    pub readonly: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteWorkspace {
    pub uuid: String,
    pub slug: String,
    pub label: String,
    pub scope: String,
    pub readonly: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkspaceStats {
    pub bytes: Option<u64>,
    pub files: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Created,
    Updated,
    Moved,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteChange {
    pub kind: ChangeKind,
    pub path: RemotePath,
    /// The old path of a move.
    pub from: Option<RemotePath>,
    pub is_folder: bool,
}

/// `.pydio` markers and the recycle bin of a workspace are never synchronized.
pub(crate) fn hidden(path: &RemotePath) -> bool {
    path.rel.segments().next() == Some("recycle_bin") || path.rel.segments().any(|s| s == ".pydio")
}

fn readonly(meta: &HashMap<String, String>) -> bool {
    meta::flag(meta, "node_readonly") || meta::flag(meta, "level_readonly")
}

/// `None` for entries that are skipped.
pub(crate) fn convert(node: &pb::Node) -> Option<RemoteNode> {
    let Some(path) = RemotePath::parse(&node.path) else {
        if !node.path.trim_matches('/').is_empty() {
            tracing::warn!("skipping a node with an invalid path");
        }
        return None;
    };
    if hidden(&path) {
        return None;
    }
    let kind = match node.r#type() {
        pb::NodeType::Leaf => NodeKind::File,
        pb::NodeType::Collection => NodeKind::Folder,
        pb::NodeType::Unknown => return None,
    };
    let pending = kind == NodeKind::File && node.etag == "temporary";
    Some(RemoteNode {
        uuid: node.uuid.clone(),
        path,
        kind,
        size: u64::try_from(node.size).unwrap_or(0),
        mtime: node.m_time,
        hash: match kind {
            NodeKind::File => BlockHash::parse(&node.etag),
            NodeKind::Folder => None,
        },
        pending,
        readonly: readonly(&node.meta_store),
    })
}

fn workspace(node: &pb::Node) -> Option<RemoteWorkspace> {
    let meta = &node.meta_store;
    let scope = meta::text(meta, "ws_scope")?;
    if !meta::flag(meta, "ws_syncable") {
        return None;
    }
    let slug =
        meta::text(meta, "ws_slug").unwrap_or_else(|| node.path.trim_matches('/').to_string());
    // The slug becomes the first segment of every path.
    RemotePath::parse(&slug).filter(|p| p.rel.is_root())?;
    Some(RemoteWorkspace {
        uuid: meta::text(meta, "ws_uuid").unwrap_or_else(|| node.uuid.clone()),
        label: meta::text(meta, "ws_label").unwrap_or_else(|| slug.clone()),
        slug,
        scope,
        readonly: readonly(meta),
    })
}

fn change(slug: &str, event: &pb::NodeChangeEvent) -> Option<RemoteChange> {
    use pb::node_change_event::EventType;
    // A path outside this stream or inside the recycle bin counts as "not there".
    let visible = |node: &Option<pb::Node>| {
        let node = node.as_ref()?;
        let path = RemotePath::parse(&node.path).filter(|p| p.slug == slug && !hidden(p))?;
        Some((path, node.r#type() == pb::NodeType::Collection))
    };
    let (source, target) = (visible(&event.source), visible(&event.target));
    let (kind, (path, is_folder), from) = match event.r#type() {
        EventType::Create => (ChangeKind::Created, target.or(source)?, None),
        EventType::UpdateContent => (ChangeKind::Updated, target.or(source)?, None),
        EventType::Delete => (ChangeKind::Deleted, source.or(target)?, None),
        EventType::UpdatePath => match (source, target) {
            (Some(from), Some(to)) => (ChangeKind::Moved, to, Some(from.0)),
            (Some(from), None) => (ChangeKind::Deleted, from, None),
            (None, Some(to)) => (ChangeKind::Created, to, None),
            (None, None) => return None,
        },
        EventType::Read | EventType::UpdateMeta | EventType::UpdateUserMeta => return None,
    };
    Some(RemoteChange {
        kind,
        path,
        from,
        is_folder,
    })
}

fn node_at(path: String) -> Option<pb::Node> {
    Some(pb::Node {
        path,
        ..Default::default()
    })
}

impl CellsClient {
    fn request<M>(&self, message: M, token: &Secret) -> Result<Request<M>> {
        let invalid = |_| CellsError::server("internal", "value not allowed in a header");
        let mut request = Request::new(message);
        let metadata = request.metadata_mut();
        metadata.insert("x-pydio-bearer", token.expose().parse().map_err(invalid)?);
        // A protocol constant, not our version: any other value hides all workspaces
        // (protocol section 2, item 1).
        metadata.insert(
            "x-pydio-grpc-user-agent",
            tonic::metadata::MetadataValue::from_static("cells-sync/1.0.0"),
        );
        metadata.insert(
            "x-pydio-client-uuid",
            self.client_uuid.to_string().parse().map_err(invalid)?,
        );
        Ok(request)
    }

    /// One call with deadline, repeated once if the token was refused.
    async fn grpc<M, T, Fut>(
        &self,
        message: M,
        timeout: Duration,
        call: impl Fn(Channel, Request<M>) -> Fut,
    ) -> Result<T>
    where
        M: Clone,
        Fut: Future<Output = std::result::Result<Response<T>, Status>>,
    {
        let mut retried = false;
        loop {
            let token = self.tokens.access_token().await?;
            let mut request = self.request(message.clone(), &token)?;
            request.set_timeout(timeout);
            match tokio::time::timeout(timeout, call(self.channel.clone(), request)).await {
                Err(_) => return Err(CellsError::Offline("timeout".into())),
                Ok(Ok(response)) => return Ok(response.into_inner()),
                Ok(Err(status)) if status.code() == Code::Unauthenticated && !retried => {
                    self.tokens.invalidate(&token).await;
                    retried = true;
                }
                Ok(Err(status)) => return Err(status.into()),
            }
        }
    }

    pub(crate) async fn read_raw(
        &self,
        path: &RemotePath,
        stats: bool,
    ) -> Result<Option<pb::Node>> {
        let message = pb::ReadNodeRequest {
            node: node_at(path.server_path()),
            with_extended_stats: stats,
        };
        let result = self
            .grpc(message, STAT_TIMEOUT, |channel, request| async move {
                NodeProviderClient::new(channel).read_node(request).await
            })
            .await;
        match result {
            Ok(response) => Ok(response.node),
            Err(CellsError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `None` = not there. Hidden entries are reported as not there.
    pub async fn stat(&self, path: &RemotePath) -> Result<Option<RemoteNode>> {
        Ok(self.read_raw(path, false).await?.as_ref().and_then(convert))
    }

    async fn open_listing(
        &self,
        path: String,
        recursive: bool,
    ) -> Result<(Streaming<pb::ListNodesResponse>, Secret)> {
        let token = self.tokens.access_token().await?;
        let message = pb::ListNodesRequest {
            node: node_at(path),
            recursive,
            ..Default::default()
        };
        let request = self.request(message, &token)?;
        let mut client = NodeProviderClient::new(self.channel.clone());
        let response = tokio::time::timeout(LIST_IDLE_TIMEOUT, client.list_nodes(request))
            .await
            .map_err(|_| CellsError::Offline("timeout".into()))?;
        match response {
            Ok(response) => Ok((response.into_inner(), token)),
            Err(status) => {
                if status.code() == Code::Unauthenticated {
                    self.tokens.invalidate(&token).await;
                }
                Err(status.into())
            }
        }
    }

    /// The raw listing. A broken stream ends with an error item: a listing that just stops
    /// would look like deleted files.
    fn list_raw(&self, path: String, recursive: bool) -> BoxStream<'static, Result<pb::Node>> {
        struct State {
            client: CellsClient,
            path: String,
            recursive: bool,
            open: Option<(Streaming<pb::ListNodesResponse>, Secret)>,
            received: bool,
            retried: bool,
        }
        let state = State {
            client: self.clone(),
            path,
            recursive,
            open: None,
            received: false,
            retried: false,
        };
        futures::stream::unfold(Some(state), |state| async move {
            let mut state = state?;
            loop {
                let (mut stream, token) = match state.open.take() {
                    Some(open) => open,
                    None => match state
                        .client
                        .open_listing(state.path.clone(), state.recursive)
                        .await
                    {
                        Ok(open) => open,
                        Err(CellsError::AuthRequired) if !state.retried => {
                            state.retried = true;
                            continue;
                        }
                        Err(e) => return Some((Err(e), None)),
                    },
                };
                match tokio::time::timeout(LIST_IDLE_TIMEOUT, stream.message()).await {
                    Err(_) => return Some((Err(CellsError::Offline("timeout".into())), None)),
                    Ok(Ok(None)) => return None,
                    Ok(Ok(Some(response))) => {
                        state.open = Some((stream, token));
                        if let Some(node) = response.node {
                            state.received = true;
                            return Some((Ok(node), Some(state)));
                        }
                    }
                    Ok(Err(status))
                        if status.code() == Code::Unauthenticated
                            && !state.received
                            && !state.retried =>
                    {
                        state.client.tokens.invalidate(&token).await;
                        state.retried = true;
                    }
                    Ok(Err(status)) => return Some((Err(status.into()), None)),
                }
            }
        })
        .boxed()
    }

    /// Everything below `path`. Yields `Err` as the last item if the listing was cut short.
    pub fn list_recursive(&self, path: &RemotePath) -> BoxStream<'static, Result<RemoteNode>> {
        let base = path.clone();
        self.list_raw(path.server_path(), true)
            .filter_map(move |item| {
                let item = match item {
                    Ok(node) => convert(&node)
                        .filter(|n| n.path != base && n.path.slug == base.slug)
                        .map(Ok),
                    Err(e) => Some(Err(e)),
                };
                futures::future::ready(item)
            })
            .boxed()
    }

    /// The workspaces that may be synchronized.
    pub async fn workspaces(&self) -> Result<Vec<RemoteWorkspace>> {
        let mut stream = self.list_raw(String::new(), false);
        let mut found = Vec::new();
        while let Some(node) = stream.next().await {
            found.extend(workspace(&node?));
        }
        Ok(found)
    }

    pub async fn workspace_stats(&self, slug: &str) -> Result<WorkspaceStats> {
        let path = RemotePath::new(slug, Default::default());
        let node = self
            .read_raw(&path, true)
            .await?
            .ok_or(CellsError::NotFound)?;
        Ok(WorkspaceStats {
            bytes: meta::number(&node.meta_store, "RecursiveChildrenSize"),
            files: meta::number(&node.meta_store, "RecursiveChildrenFiles"),
        })
    }

    /// Indexing is asynchronous: waits up to ten seconds until `path` can be read.
    async fn wait_until_readable(&self, path: &RemotePath) -> Result<Option<RemoteNode>> {
        for attempt in 0..10 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            if let Some(node) = self.stat(path).await? {
                return Ok(Some(node));
            }
        }
        Ok(None)
    }

    /// An existing folder at `path` counts as success.
    pub async fn create_folder(&self, path: &RemotePath) -> Result<RemoteNode> {
        if let Some(node) = self.stat(path).await? {
            return match node.kind {
                NodeKind::Folder => Ok(node),
                NodeKind::File => Err(CellsError::AlreadyExists),
            };
        }
        let message = pb::CreateNodeRequest {
            node: Some(pb::Node {
                path: path.server_path(),
                r#type: pb::NodeType::Collection.into(),
                ..Default::default()
            }),
            update_if_exists: false,
        };
        let created = self
            .grpc(message, CREATE_TIMEOUT, |channel, request| async move {
                NodeReceiverClient::new(channel).create_node(request).await
            })
            .await?;
        match self.wait_until_readable(path).await? {
            Some(node) => Ok(node),
            None => {
                created.node.as_ref().and_then(convert).ok_or_else(|| {
                    CellsError::server("not_indexed", "the new folder cannot be read")
                })
            }
        }
    }

    /// Renames or moves. An existing target is refused.
    pub async fn rename(&self, from: &RemotePath, to: &RemotePath) -> Result<RemoteNode> {
        let source = self
            .read_raw(from, false)
            .await?
            .ok_or(CellsError::NotFound)?;
        if let Some(existing) = self.stat(to).await?
            && existing.uuid != source.uuid
        {
            return Err(CellsError::AlreadyExists);
        }
        let mut target = source.clone();
        target.path = to.server_path();
        let message = pb::UpdateNodeRequest {
            from: Some(source),
            to: Some(target),
        };
        self.grpc(message, RENAME_TIMEOUT, |channel, request| async move {
            NodeReceiverClient::new(channel).update_node(request).await
        })
        .await?;
        self.wait_until_readable(to)
            .await?
            .ok_or_else(|| CellsError::server("not_indexed", "the moved entry cannot be read"))
    }

    /// Change events of one workspace. They are only hints that a path changed.
    ///
    /// The server answers with headers only when the first event happens, so this returns after
    /// at most a second while the request keeps running and events are buffered.
    pub async fn changes(&self, slug: &str) -> Result<BoxStream<'static, Result<RemoteChange>>> {
        let (sender, receiver) = mpsc::channel(10_000);
        let (ready, started) = oneshot::channel();
        let client = self.clone();
        let slug = slug.to_string();
        tokio::spawn(async move {
            tokio::select! {
                () = sender.closed() => {}
                () = client.forward_changes(&slug, &sender, ready) => {}
            }
        });
        // Timeout and a dropped sender both mean: carry on, errors arrive in the stream.
        let _ = tokio::time::timeout(Duration::from_secs(1), started).await;
        Ok(
            futures::stream::unfold(receiver, |mut receiver| async move {
                receiver.recv().await.map(|item| (item, receiver))
            })
            .boxed(),
        )
    }

    async fn forward_changes(
        &self,
        slug: &str,
        sender: &mpsc::Sender<Result<RemoteChange>>,
        ready: oneshot::Sender<()>,
    ) {
        let opened = async {
            let token = self.tokens.access_token().await?;
            let message = pb::StreamChangesRequest {
                root_path: slug.to_string(),
            };
            let request = self.request(message, &token)?;
            let mut client = NodeChangesStreamerClient::new(self.channel.clone());
            match client.stream_changes(request).await {
                Ok(response) => Ok(response.into_inner()),
                Err(status) => {
                    if status.code() == Code::Unauthenticated {
                        self.tokens.invalidate(&token).await;
                    }
                    Err(CellsError::from(status))
                }
            }
        }
        .await;
        let _ = ready.send(());
        let mut stream = match opened {
            Ok(stream) => stream,
            Err(e) => {
                let _ = sender.send(Err(e)).await;
                return;
            }
        };
        loop {
            let item = match stream.message().await {
                Ok(Some(event)) => match change(slug, &event) {
                    Some(change) => Ok(change),
                    None => continue,
                },
                Ok(None) => return,
                Err(status) => Err(status.into()),
            };
            let failed = item.is_err();
            if sender.send(item).await.is_err() || failed {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(path: &str, kind: pb::NodeType, etag: &str) -> pb::Node {
        pb::Node {
            path: path.into(),
            r#type: kind.into(),
            etag: etag.into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_broken_listing_ends_with_an_error() {
        let server = wiremock::MockServer::start().await;
        let client = crate::testing::client(&server, crate::testing::FakeTree::default()).await;
        let root = RemotePath::new("ws", Default::default());
        let items: Vec<_> = client.list_recursive(&root).collect().await;
        assert!(
            matches!(items.as_slice(), [Ok(_), Err(CellsError::Offline(_))]),
            "{items:?}"
        );
    }

    #[test]
    fn listing_filter() {
        for path in [
            "ws/.pydio",
            "ws/a/.pydio",
            "ws/recycle_bin",
            "ws/recycle_bin/a",
            "ws/../x",
            "",
        ] {
            assert!(
                convert(&node(path, pb::NodeType::Leaf, "")).is_none(),
                "{path}"
            );
        }
        assert!(convert(&node("ws/a/recycle_bin", pb::NodeType::Collection, "")).is_some());
    }

    #[test]
    fn temporary_files_exist_but_have_no_hash() {
        let n = convert(&node("ws/a", pb::NodeType::Leaf, "temporary")).unwrap();
        assert!(n.pending && n.hash.is_none());
    }

    #[test]
    fn moving_into_the_recycle_bin_is_a_deletion() {
        let event = pb::NodeChangeEvent {
            r#type: pb::node_change_event::EventType::UpdatePath.into(),
            source: Some(node("ws/a", pb::NodeType::Leaf, "")),
            target: Some(node("ws/recycle_bin/a", pb::NodeType::Leaf, "")),
            metadata: Default::default(),
        };
        let change = change("ws", &event).unwrap();
        assert_eq!(
            (change.kind, change.path.server_path().as_str()),
            (ChangeKind::Deleted, "ws/a")
        );
    }
}
