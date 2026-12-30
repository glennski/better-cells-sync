//! The server as the engine sees it. `CellsClient` is the real one, tests use a fake.

use std::ops::Range;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use cells_client::{
    CellsClient, MultipartState, ProgressFn, RateLimiter, RemoteChange, RemoteNode, RemotePath,
    RemoteWorkspace, Result, StateFn, UploadSource, WorkspaceStats,
};
use futures::stream::BoxStream;

/// Everything an upload needs besides the path.
pub struct Upload {
    pub source: UploadSource,
    pub resume: Option<MultipartState>,
    pub limiter: Arc<RateLimiter>,
    pub on_progress: Arc<ProgressFn>,
    pub on_state: Arc<StateFn>,
}

#[async_trait]
pub trait Remote: Send + Sync {
    async fn workspaces(&self) -> Result<Vec<RemoteWorkspace>>;
    async fn workspace_stats(&self, slug: &str) -> Result<WorkspaceStats>;
    async fn stat(&self, path: &RemotePath) -> Result<Option<RemoteNode>>;
    /// Yields `Err` as the last item if the listing was cut short.
    fn list_recursive(&self, path: &RemotePath) -> BoxStream<'static, Result<RemoteNode>>;
    async fn changes(&self, slug: &str) -> Result<BoxStream<'static, Result<RemoteChange>>>;
    async fn create_folder(&self, path: &RemotePath) -> Result<RemoteNode>;
    async fn rename(&self, from: &RemotePath, to: &RemotePath) -> Result<RemoteNode>;
    async fn delete_to_recycle_bin(&self, path: &RemotePath) -> Result<()>;
    async fn search(&self, text: &str, slugs: &[String], limit: u32) -> Result<Vec<RemoteNode>>;
    async fn download(
        &self,
        path: &RemotePath,
        range: Option<Range<u64>>,
        limiter: Arc<RateLimiter>,
    ) -> Result<BoxStream<'static, Result<Bytes>>>;
    async fn upload(&self, path: &RemotePath, upload: Upload) -> Result<RemoteNode>;
}

#[async_trait]
impl Remote for CellsClient {
    async fn workspaces(&self) -> Result<Vec<RemoteWorkspace>> {
        CellsClient::workspaces(self).await
    }

    async fn workspace_stats(&self, slug: &str) -> Result<WorkspaceStats> {
        CellsClient::workspace_stats(self, slug).await
    }

    async fn stat(&self, path: &RemotePath) -> Result<Option<RemoteNode>> {
        CellsClient::stat(self, path).await
    }

    fn list_recursive(&self, path: &RemotePath) -> BoxStream<'static, Result<RemoteNode>> {
        CellsClient::list_recursive(self, path)
    }

    async fn changes(&self, slug: &str) -> Result<BoxStream<'static, Result<RemoteChange>>> {
        CellsClient::changes(self, slug).await
    }

    async fn create_folder(&self, path: &RemotePath) -> Result<RemoteNode> {
        CellsClient::create_folder(self, path).await
    }

    async fn rename(&self, from: &RemotePath, to: &RemotePath) -> Result<RemoteNode> {
        CellsClient::rename(self, from, to).await
    }

    async fn delete_to_recycle_bin(&self, path: &RemotePath) -> Result<()> {
        CellsClient::delete_to_recycle_bin(self, path).await
    }

    async fn search(&self, text: &str, slugs: &[String], limit: u32) -> Result<Vec<RemoteNode>> {
        CellsClient::search(self, text, slugs, limit).await
    }

    async fn download(
        &self,
        path: &RemotePath,
        range: Option<Range<u64>>,
        limiter: Arc<RateLimiter>,
    ) -> Result<BoxStream<'static, Result<Bytes>>> {
        CellsClient::download(self, path, range, limiter).await
    }

    async fn upload(&self, path: &RemotePath, upload: Upload) -> Result<RemoteNode> {
        CellsClient::upload(
            self,
            path,
            upload.source,
            upload.resume,
            upload.limiter,
            upload.on_progress,
            upload.on_state,
        )
        .await
    }
}
