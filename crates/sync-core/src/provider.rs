//! What a platform has to provide, architecture section 3.2.
//!
//! All paths are relative to the workspace. The safety rules of architecture section 5 are named
//! on the methods that have to keep them.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use cells_client::{BlockHash, NodeKind, RelPath, RemoteNode, UploadSource};
use futures::stream::BoxStream;
use serde::Serialize;
use tokio::sync::mpsc;

use crate::code::{ErrorCode, Result};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, serde::Deserialize,
)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct WorkspaceId(pub i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub enum Mode {
    Stream,
    Mirror,
}

impl Mode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Stream => "stream",
            Self::Mirror => "mirror",
        }
    }

    pub(crate) fn parse(s: &str) -> Self {
        if s == "mirror" {
            Self::Mirror
        } else {
            Self::Stream
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceConfig {
    pub id: WorkspaceId,
    pub account_id: String,
    pub label: String,
    pub slug: String,
    pub mode: Mode,
    /// The folder of this workspace. In stream mode its parent is the common sync root.
    pub local_root: PathBuf,
    pub readonly: bool,
    /// Something was synchronized before: a folder without our marker is then the wrong one.
    pub initialized: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LocalVersion {
    pub size: u64,
    pub mtime_ns: i64,
    pub file_id: u64,
    pub usn: Option<i64>,
}

impl LocalVersion {
    /// The USN is left out: attribute changes move it too.
    pub fn same(&self, other: &Self) -> bool {
        self.size == other.size && self.mtime_ns == other.mtime_ns && self.file_id == other.file_id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub enum Availability {
    OnlineOnly,
    Cached,
    Pinned,
    Mirrored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalNode {
    pub path: RelPath,
    pub kind: NodeKind,
    pub version: LocalVersion,
    pub availability: Availability,
    /// The platform knows of unsynchronized local content. Always false for mirror folders.
    pub dirty: bool,
    /// Set if the provider knows it without reading the file, for example after a download.
    pub hash: Option<BlockHash>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct LocalUsage {
    /// Bytes on disk the user asked to keep.
    pub pinned: u64,
    /// Bytes on disk the system may free.
    pub cached: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalEvent {
    Changed(RelPath),
    Removed(RelPath),
    Renamed {
        from: RelPath,
        to: RelPath,
    },
    /// Events were lost: look at everything.
    Rescan,
    /// The workspace cannot be watched any more.
    Lost(ErrorCode),
}

/// Content of the server, without knowing the server. Rate limits are applied inside.
#[async_trait]
pub trait ContentFetcher: Send + Sync {
    /// `Err` with `LocalChanged` if the server no longer has the version the placeholder shows.
    async fn fetch(
        &self,
        path: &RelPath,
        range: Option<Range<u64>>,
    ) -> Result<BoxStream<'static, Result<Bytes>>>;
}

#[async_trait]
pub trait LocalProvider: Send + Sync {
    /// Makes the workspace visible and starts reporting changes. Idempotent.
    /// A missing local root is an error, never an empty workspace (rule 2).
    async fn attach(
        &self,
        ws: &WorkspaceConfig,
        events: mpsc::Sender<LocalEvent>,
        fetch: Arc<dyn ContentFetcher>,
    ) -> Result<()>;

    /// Stops reporting. Leaves all files where they are.
    async fn detach(&self, ws: WorkspaceId) -> Result<()>;

    /// Removes what the provider created, after everything was synchronized or saved. Also works
    /// for a workspace that is not attached. Must not report these removals as events (rule 7).
    async fn remove_workspace(&self, ws: &WorkspaceConfig) -> Result<()>;

    /// `None` = nothing there. `Err` if that cannot be told (rule 1). On a file system that
    /// ignores case, `path` of the answer carries the spelling that is really there.
    async fn stat(&self, ws: WorkspaceId, path: &RelPath) -> Result<Option<LocalNode>>;

    /// Full scan. `Err` means "unknown", never "empty" (rules 1 and 2).
    /// Events may name only a folder that appeared with content; the engine then scans.
    async fn scan(&self, ws: WorkspaceId) -> Result<Vec<LocalNode>>;

    async fn create_folder(&self, ws: WorkspaceId, node: &RemoteNode) -> Result<()>;

    /// Stream: create or refresh the placeholder. Mirror: download, verify, swap in atomically.
    /// `Err(LocalChanged)` if the local file is not `expected`, where `None` means that
    /// nothing may be there (rule 3).
    async fn apply_remote_file(
        &self,
        ws: WorkspaceId,
        node: &RemoteNode,
        expected: Option<&LocalVersion>,
        fetch: &dyn ContentFetcher,
    ) -> Result<LocalNode>;

    /// `Err(LocalChanged)` if `to` is taken.
    async fn rename(&self, ws: WorkspaceId, from: &RelPath, to: &RelPath) -> Result<()>;

    /// Removes a file that is `expected`, or an empty folder. `Err(LocalChanged)` otherwise, and
    /// when the entry holds changes that were never uploaded (rule 3). Mirror folders use the
    /// system trash (rule 6).
    async fn remove(
        &self,
        ws: WorkspaceId,
        path: &RelPath,
        expected: Option<&LocalVersion>,
    ) -> Result<()>;

    /// Removes a file or folder although it was never uploaded, because the user chose the
    /// version of the server. Only if it still is `expected`. Uses the system trash.
    async fn discard(&self, ws: WorkspaceId, path: &RelPath, expected: &LocalVersion)
    -> Result<()>;

    /// Records that the local entry now equals `node`. `Err(LocalChanged)` if it is not
    /// `version` any more.
    async fn mark_synced(
        &self,
        ws: WorkspaceId,
        path: &RelPath,
        node: &RemoteNode,
        version: &LocalVersion,
    ) -> Result<()>;

    /// Opens for reading the content. `Err` with `file_in_use` if another program is writing.
    async fn open_for_upload(
        &self,
        ws: WorkspaceId,
        path: &RelPath,
    ) -> Result<(UploadSource, LocalVersion)>;

    async fn usage(&self, ws: WorkspaceId) -> Result<LocalUsage>;
}
