//! Everything the UI needs to draw itself.

use std::collections::VecDeque;
use std::time::Duration;

use cells_client::{NodeKind, RelPath};
use serde::Serialize;
use tokio::time::Instant;

use crate::code::ErrorCode;
use crate::provider::{LocalUsage, Mode, WorkspaceId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub enum Connection {
    #[default]
    SignedOut,
    Connecting,
    Online,
    Offline,
    AuthRequired,
    UntrustedCertificate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case", tag = "type")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub enum WorkspaceState {
    #[default]
    Starting,
    UpToDate,
    Syncing {
        uploads: u32,
        downloads: u32,
    },
    Paused,
    Offline,
    Halted {
        code: ErrorCode,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct AccountInfo {
    pub server_url: String,
    pub username: String,
    pub server_label: String,
    pub plain_http: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct WorkspaceInfo {
    pub id: WorkspaceId,
    pub ws_uuid: String,
    pub label: String,
    pub slug: String,
    pub mode: Mode,
    pub local_path: String,
    pub paused: bool,
    pub readonly: bool,
    pub state: WorkspaceState,
    pub file_count: u64,
    pub size_bytes: u64,
    pub usage: LocalUsage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub enum Direction {
    Up,
    Down,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Transfer {
    pub op_id: i64,
    pub workspace_id: WorkspaceId,
    #[cfg_attr(feature = "ts", ts(type = "string"))]
    pub path: RelPath,
    pub direction: Direction,
    pub bytes_done: u64,
    pub bytes_total: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Finished {
    pub op_id: i64,
    pub workspace_id: WorkspaceId,
    pub path: String,
    /// Operation kind, for example `upload` or `delete_remote`.
    pub kind: String,
    pub finished_at: i64,
    pub bytes: Option<u64>,
    pub error: Option<ErrorCode>,
}

/// One per code and workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Notice {
    pub code: ErrorCode,
    pub workspace_id: Option<WorkspaceId>,
    pub count: u64,
    /// Up to five affected names.
    pub names: Vec<String>,
    /// Set if "try again" is possible.
    pub op_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ConflictInfo {
    pub id: i64,
    pub workspace_id: WorkspaceId,
    #[cfg_attr(feature = "ts", ts(type = "string"))]
    pub path: RelPath,
    #[cfg_attr(feature = "ts", ts(type = "'file' | 'folder'"))]
    pub kind: NodeKind,
    pub local_size: Option<u64>,
    pub local_mtime: i64,
    pub remote_size: Option<u64>,
    pub remote_mtime: i64,
    pub detected_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct StatusSnapshot {
    pub connection: Connection,
    pub account: Option<AccountInfo>,
    pub paused: bool,
    pub workspaces: Vec<WorkspaceInfo>,
    pub active: Vec<Transfer>,
    /// The first hundred waiting transfers.
    pub queued: Vec<Transfer>,
    pub queued_count: u64,
    pub recent: Vec<Finished>,
    /// Bytes per second over the last ten seconds.
    pub rate: u64,
    /// `None` = unknown.
    pub remaining_seconds: Option<u64>,
    pub notices: Vec<Notice>,
    pub conflicts: Vec<ConflictInfo>,
}

/// Bytes of the last ten seconds.
#[derive(Default)]
pub struct Rate(VecDeque<(Instant, u64)>);

const WINDOW: Duration = Duration::from_secs(10);

impl Rate {
    pub fn add(&mut self, bytes: u64) {
        self.trim();
        let now = Instant::now();
        // Buckets of a quarter second keep the list short.
        match self.0.back_mut() {
            Some((at, sum)) if now - *at < Duration::from_millis(250) => *sum += bytes,
            _ => self.0.push_back((now, bytes)),
        }
    }

    fn trim(&mut self) {
        while self.0.front().is_some_and(|(at, _)| at.elapsed() > WINDOW) {
            self.0.pop_front();
        }
    }

    /// Bytes per second, and whether there is enough history to estimate with.
    pub fn per_second(&mut self) -> (u64, bool) {
        self.trim();
        let Some((first, _)) = self.0.front() else {
            return (0, false);
        };
        let span = first.elapsed().max(Duration::from_secs(1));
        let sum: u64 = self.0.iter().map(|(_, b)| b).sum();
        (
            (sum as f64 / span.as_secs_f64()) as u64,
            span >= Duration::from_secs(3),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_rate_forgets_old_bytes() {
        let mut rate = Rate::default();
        for _ in 0..5 {
            rate.add(1000);
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        assert_eq!(rate.per_second(), (1000, true));
        tokio::time::advance(Duration::from_secs(20)).await;
        assert_eq!(rate.per_second(), (0, false));
    }
}
