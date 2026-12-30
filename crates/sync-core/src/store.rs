//! All persistent state, architecture section 4. The only module that contains SQL.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use cells_client::{BlockHash, NodeKind, RelPath};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use crate::code::{Error, ErrorCode, Result};
use crate::provider::{LocalVersion, Mode, WorkspaceId};
use crate::settings::Settings;

const SCHEMA_V1: &str = "
CREATE TABLE account (
  id TEXT PRIMARY KEY, server_url TEXT NOT NULL, username TEXT NOT NULL, server_label TEXT NOT NULL,
  pinned_cert BLOB, created_at INTEGER NOT NULL);
CREATE TABLE workspace (
  id INTEGER PRIMARY KEY, account_id TEXT NOT NULL REFERENCES account(id),
  ws_uuid TEXT NOT NULL, slug TEXT NOT NULL, label TEXT NOT NULL,
  mode TEXT NOT NULL CHECK (mode IN ('stream','mirror')), local_root TEXT NOT NULL,
  paused INTEGER NOT NULL DEFAULT 0, readonly INTEGER NOT NULL DEFAULT 0,
  lifecycle TEXT NOT NULL DEFAULT 'active',
  halted_code TEXT,
  added_at INTEGER NOT NULL, UNIQUE (account_id, ws_uuid));
CREATE TABLE node (
  id INTEGER PRIMARY KEY, workspace_id INTEGER NOT NULL REFERENCES workspace(id) ON DELETE CASCADE,
  path TEXT NOT NULL, kind TEXT NOT NULL, remote_uuid TEXT NOT NULL,
  size INTEGER NOT NULL, hash TEXT, remote_mtime INTEGER NOT NULL,
  local_size INTEGER, local_mtime_ns INTEGER, local_file_id INTEGER,
  UNIQUE (workspace_id, path));
CREATE INDEX node_uuid ON node(workspace_id, remote_uuid);
CREATE INDEX node_file ON node(workspace_id, local_file_id);
CREATE TABLE op (
  id INTEGER PRIMARY KEY, workspace_id INTEGER NOT NULL REFERENCES workspace(id) ON DELETE CASCADE,
  kind TEXT NOT NULL, path TEXT NOT NULL, target_path TEXT,
  state TEXT NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0, next_attempt_at INTEGER, error_code TEXT,
  bytes_total INTEGER, bytes_done INTEGER NOT NULL DEFAULT 0,
  multipart TEXT,
  created_at INTEGER NOT NULL, finished_at INTEGER);
CREATE UNIQUE INDEX op_open ON op(workspace_id, path) WHERE state IN ('queued','running','waiting');
CREATE TABLE conflict (
  id INTEGER PRIMARY KEY, workspace_id INTEGER NOT NULL REFERENCES workspace(id) ON DELETE CASCADE,
  path TEXT NOT NULL, local_size INTEGER, local_mtime INTEGER, remote_size INTEGER, remote_mtime INTEGER,
  remote_hash TEXT, detected_at INTEGER NOT NULL, UNIQUE (workspace_id, path));
CREATE TABLE setting (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

/// Unix time in milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub server_url: String,
    pub username: String,
    pub server_label: String,
    pub pinned_cert: Option<[u8; 32]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    Active,
    Switching,
    Removing,
}

impl Lifecycle {
    fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Switching => "switching",
            Self::Removing => "removing",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "switching" => Self::Switching,
            "removing" => Self::Removing,
            _ => Self::Active,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRow {
    pub id: WorkspaceId,
    pub account_id: String,
    pub ws_uuid: String,
    pub slug: String,
    pub label: String,
    pub mode: Mode,
    pub local_root: String,
    pub paused: bool,
    pub readonly: bool,
    pub lifecycle: Lifecycle,
    pub halted: Option<ErrorCode>,
}

/// What both sides agreed on after the last successful synchronization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseNode {
    pub path: RelPath,
    pub kind: NodeKind,
    pub uuid: String,
    pub size: u64,
    pub hash: Option<BlockHash>,
    pub remote_mtime: i64,
    pub local: Option<LocalVersion>,
}

#[derive(Debug, Clone)]
pub enum BaseChange {
    Upsert(BaseNode),
    /// The entry and everything below it.
    Delete(RelPath),
    Rename(RelPath, RelPath),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpRow {
    pub id: i64,
    pub workspace_id: WorkspaceId,
    pub kind: String,
    pub path: String,
    pub target_path: Option<String>,
    pub state: String,
    pub attempts: u32,
    pub error: Option<ErrorCode>,
    pub bytes_total: Option<u64>,
    pub bytes_done: u64,
    pub multipart: Option<String>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictRow {
    pub id: i64,
    pub workspace_id: WorkspaceId,
    pub path: RelPath,
    /// `None` = the local entry is a folder.
    pub local_size: Option<u64>,
    pub local_mtime: i64,
    /// `None` = the entry on the server is a folder.
    pub remote_size: Option<u64>,
    pub remote_mtime: i64,
    pub remote_hash: Option<String>,
    pub detected_at: i64,
}

#[derive(Clone)]
pub struct Store(Arc<Mutex<Connection>>);

fn open_connection(path: &Path) -> rusqlite::Result<Connection> {
    let mut connection = Connection::open(path)?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    connection.pragma_update(None, "synchronous", "NORMAL")?;
    let check: String = connection.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if check != "ok" {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let version: i64 = connection.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 1 {
        let tx = connection.transaction()?;
        tx.execute_batch(SCHEMA_V1)?;
        tx.pragma_update(None, "user_version", 1)?;
        tx.commit()?;
    }
    // A restart: what ran is queued again, the history is kept short.
    connection.execute("UPDATE op SET state = 'queued' WHERE state = 'running'", [])?;
    connection.execute(
        "DELETE FROM op WHERE state = 'done' AND id NOT IN
         (SELECT id FROM op WHERE state = 'done' ORDER BY finished_at DESC LIMIT 500)",
        [],
    )?;
    Ok(connection)
}

/// Whether the file itself is unusable, as opposed to locked or unreadable for now.
fn is_damaged(error: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode as Code;
    // `InvalidQuery` is the failed quick check above.
    matches!(error, rusqlite::Error::InvalidQuery)
        || matches!(
            error.sqlite_error_code(),
            Some(Code::NotADatabase | Code::DatabaseCorrupt)
        )
}

fn rel(value: String) -> rusqlite::Result<RelPath> {
    RelPath::new(value).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn base_node(row: &Row<'_>) -> rusqlite::Result<BaseNode> {
    let kind: String = row.get("kind")?;
    let hash: Option<String> = row.get("hash")?;
    let local_size: Option<i64> = row.get("local_size")?;
    let local = match local_size {
        Some(size) => Some(LocalVersion {
            size: size as u64,
            mtime_ns: row
                .get::<_, Option<i64>>("local_mtime_ns")?
                .unwrap_or_default(),
            file_id: row
                .get::<_, Option<i64>>("local_file_id")?
                .unwrap_or_default() as u64,
            usn: None,
        }),
        None => None,
    };
    Ok(BaseNode {
        path: rel(row.get("path")?)?,
        kind: if kind == "folder" {
            NodeKind::Folder
        } else {
            NodeKind::File
        },
        uuid: row.get("remote_uuid")?,
        size: row.get::<_, i64>("size")? as u64,
        hash: hash.as_deref().and_then(BlockHash::parse),
        remote_mtime: row.get("remote_mtime")?,
        local,
    })
}

fn workspace_row(row: &Row<'_>) -> rusqlite::Result<WorkspaceRow> {
    Ok(WorkspaceRow {
        id: WorkspaceId(row.get("id")?),
        account_id: row.get("account_id")?,
        ws_uuid: row.get("ws_uuid")?,
        slug: row.get("slug")?,
        label: row.get("label")?,
        mode: Mode::parse(&row.get::<_, String>("mode")?),
        local_root: row.get("local_root")?,
        paused: row.get("paused")?,
        readonly: row.get("readonly")?,
        lifecycle: Lifecycle::parse(&row.get::<_, String>("lifecycle")?),
        halted: row
            .get::<_, Option<String>>("halted_code")?
            .map(|c| ErrorCode::parse(&c)),
    })
}

fn op_row(row: &Row<'_>) -> rusqlite::Result<OpRow> {
    Ok(OpRow {
        id: row.get("id")?,
        workspace_id: WorkspaceId(row.get("workspace_id")?),
        kind: row.get("kind")?,
        path: row.get("path")?,
        target_path: row.get("target_path")?,
        state: row.get("state")?,
        attempts: row.get("attempts")?,
        error: row
            .get::<_, Option<String>>("error_code")?
            .map(|c| ErrorCode::parse(&c)),
        bytes_total: row.get::<_, Option<i64>>("bytes_total")?.map(|v| v as u64),
        bytes_done: row.get::<_, i64>("bytes_done")? as u64,
        multipart: row.get("multipart")?,
        created_at: row.get("created_at")?,
        finished_at: row.get("finished_at")?,
    })
}

fn conflict_row(row: &Row<'_>) -> rusqlite::Result<ConflictRow> {
    Ok(ConflictRow {
        id: row.get("id")?,
        workspace_id: WorkspaceId(row.get("workspace_id")?),
        path: rel(row.get("path")?)?,
        local_size: row.get::<_, Option<i64>>("local_size")?.map(|v| v as u64),
        local_mtime: row
            .get::<_, Option<i64>>("local_mtime")?
            .unwrap_or_default(),
        remote_size: row.get::<_, Option<i64>>("remote_size")?.map(|v| v as u64),
        remote_mtime: row
            .get::<_, Option<i64>>("remote_mtime")?
            .unwrap_or_default(),
        remote_hash: row.get("remote_hash")?,
        detected_at: row.get("detected_at")?,
    })
}

fn rows<T>(
    connection: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    map: impl Fn(&Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    let mut statement = connection.prepare_cached(sql)?;
    statement.query_map(params, |r| map(r))?.collect()
}

/// `path = ?2` or below it. Not `LIKE`: `%` and `_` occur in file names.
const SUBTREE: &str = "(path = ?2 OR substr(path, 1, length(?2) + 1) = ?2 || '/')";

fn upsert(connection: &Connection, ws: WorkspaceId, node: &BaseNode) -> rusqlite::Result<()> {
    let kind = match node.kind {
        NodeKind::File => "file",
        NodeKind::Folder => "folder",
    };
    connection
        .prepare_cached(
            "INSERT INTO node (workspace_id, path, kind, remote_uuid, size, hash, remote_mtime,
                               local_size, local_mtime_ns, local_file_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (workspace_id, path) DO UPDATE SET kind = ?3, remote_uuid = ?4, size = ?5,
               hash = ?6, remote_mtime = ?7, local_size = ?8, local_mtime_ns = ?9, local_file_id = ?10",
        )?
        .execute(params![
            ws.0,
            node.path.as_str(),
            kind,
            node.uuid,
            node.size as i64,
            node.hash.map(|h| h.to_string()),
            node.remote_mtime,
            node.local.map(|v| v.size as i64),
            node.local.map(|v| v.mtime_ns),
            node.local.map(|v| v.file_id as i64),
        ])?;
    Ok(())
}

fn change(connection: &Connection, ws: WorkspaceId, change: &BaseChange) -> rusqlite::Result<()> {
    match change {
        BaseChange::Upsert(node) => upsert(connection, ws, node),
        BaseChange::Delete(path) => {
            // Never the whole workspace through an empty path.
            if !path.is_root() {
                connection.execute(
                    &format!("DELETE FROM node WHERE workspace_id = ?1 AND {SUBTREE}"),
                    params![ws.0, path.as_str()],
                )?;
            }
            Ok(())
        }
        BaseChange::Rename(from, to) => {
            if from.is_root() || to.is_root() || from == to {
                return Ok(());
            }
            connection.execute(
                &format!("DELETE FROM node WHERE workspace_id = ?1 AND {SUBTREE}"),
                params![ws.0, to.as_str()],
            )?;
            connection.execute(
                &format!(
                    "UPDATE node SET path = ?3 || substr(path, length(?2) + 1)
                     WHERE workspace_id = ?1 AND {SUBTREE}"
                ),
                params![ws.0, from.as_str(), to.as_str()],
            )?;
            Ok(())
        }
    }
}

impl Store {
    /// Opens or creates the database. A damaged one is set aside; the second value is then true.
    /// Nothing is lost: the next comparison adopts identical files.
    pub async fn open(path: &Path) -> Result<(Self, bool)> {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let (connection, recreated) = match open_connection(&path) {
                Ok(connection) => (connection, false),
                Err(e) if path.exists() && is_damaged(&e) => {
                    tracing::error!("database cannot be opened, starting a new one: {e}");
                    let aside = path.with_extension(format!("corrupt-{}", now_ms()));
                    std::fs::rename(&path, &aside)?;
                    for suffix in ["-wal", "-shm"] {
                        let mut name = path.as_os_str().to_owned();
                        name.push(suffix);
                        let _ = std::fs::remove_file(name);
                    }
                    (open_connection(&path)?, true)
                }
                Err(e) => return Err(e.into()),
            };
            Ok((Self(Arc::new(Mutex::new(connection))), recreated))
        })
        .await
        .map_err(Error::internal)?
    }

    async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T> {
        let connection = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut connection = connection
                .lock()
                .map_err(|_| Error::internal("database lock poisoned"))?;
            Ok(f(&mut connection)?)
        })
        .await
        .map_err(Error::internal)?
    }

    // Account

    pub async fn account(&self) -> Result<Option<Account>> {
        self.call(|c| {
            c.query_row(
                "SELECT id, server_url, username, server_label, pinned_cert FROM account LIMIT 1",
                [],
                |r| {
                    let pin: Option<Vec<u8>> = r.get(4)?;
                    Ok(Account {
                        id: r.get(0)?,
                        server_url: r.get(1)?,
                        username: r.get(2)?,
                        server_label: r.get(3)?,
                        pinned_cert: pin.and_then(|p| p.try_into().ok()),
                    })
                },
            )
            .optional()
        })
        .await
    }

    pub async fn save_account(&self, account: Account) -> Result<()> {
        self.call(move |c| {
            c.execute(
                "INSERT INTO account (id, server_url, username, server_label, pinned_cert, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (id) DO UPDATE SET server_url = ?2, username = ?3, server_label = ?4,
                   pinned_cert = ?5",
                params![
                    account.id,
                    account.server_url,
                    account.username,
                    account.server_label,
                    account.pinned_cert.map(|p| p.to_vec()),
                    now_ms()
                ],
            )
        })
        .await?;
        Ok(())
    }

    /// Removes the account with all its workspaces.
    pub async fn delete_account(&self) -> Result<()> {
        self.call(|c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("DELETE FROM workspace", [])?;
            tx.execute("DELETE FROM account", [])?;
            tx.commit()
        })
        .await
    }

    // Workspaces

    pub async fn workspaces(&self) -> Result<Vec<WorkspaceRow>> {
        self.call(|c| {
            rows(
                c,
                "SELECT * FROM workspace ORDER BY added_at, id",
                [],
                workspace_row,
            )
        })
        .await
    }

    pub async fn workspace(&self, id: WorkspaceId) -> Result<Option<WorkspaceRow>> {
        self.call(move |c| {
            c.query_row(
                "SELECT * FROM workspace WHERE id = ?1",
                [id.0],
                workspace_row,
            )
            .optional()
        })
        .await
    }

    /// The `id` of `row` is ignored.
    pub async fn insert_workspace(&self, row: WorkspaceRow) -> Result<WorkspaceId> {
        self.call(move |c| {
            c.execute(
                "INSERT INTO workspace (account_id, ws_uuid, slug, label, mode, local_root, readonly, added_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    row.account_id,
                    row.ws_uuid,
                    row.slug,
                    row.label,
                    row.mode.as_str(),
                    row.local_root,
                    row.readonly,
                    now_ms()
                ],
            )?;
            Ok(WorkspaceId(c.last_insert_rowid()))
        })
        .await
    }

    pub async fn update_workspace(&self, row: WorkspaceRow) -> Result<()> {
        self.call(move |c| {
            c.execute(
                "UPDATE workspace SET slug = ?2, label = ?3, mode = ?4, local_root = ?5, paused = ?6,
                   readonly = ?7, lifecycle = ?8, halted_code = ?9 WHERE id = ?1",
                params![
                    row.id.0,
                    row.slug,
                    row.label,
                    row.mode.as_str(),
                    row.local_root,
                    row.paused,
                    row.readonly,
                    row.lifecycle.as_str(),
                    row.halted.map(ErrorCode::as_str)
                ],
            )
        })
        .await?;
        Ok(())
    }

    pub async fn set_halted(&self, id: WorkspaceId, code: Option<ErrorCode>) -> Result<()> {
        self.call(move |c| {
            c.execute(
                "UPDATE workspace SET halted_code = ?2 WHERE id = ?1",
                params![id.0, code.map(ErrorCode::as_str)],
            )
        })
        .await?;
        Ok(())
    }

    pub async fn set_paused(&self, id: WorkspaceId, paused: bool) -> Result<()> {
        self.call(move |c| {
            c.execute(
                "UPDATE workspace SET paused = ?2 WHERE id = ?1",
                params![id.0, paused],
            )
        })
        .await?;
        Ok(())
    }

    pub async fn delete_workspace(&self, id: WorkspaceId) -> Result<()> {
        self.call(move |c| c.execute("DELETE FROM workspace WHERE id = ?1", [id.0]))
            .await?;
        Ok(())
    }

    // Base nodes

    pub async fn node(&self, ws: WorkspaceId, path: &RelPath) -> Result<Option<BaseNode>> {
        let path = path.clone();
        self.call(move |c| {
            c.prepare_cached("SELECT * FROM node WHERE workspace_id = ?1 AND path = ?2")?
                .query_row(params![ws.0, path.as_str()], base_node)
                .optional()
        })
        .await
    }

    pub async fn nodes(&self, ws: WorkspaceId) -> Result<Vec<BaseNode>> {
        self.call(move |c| {
            rows(
                c,
                "SELECT * FROM node WHERE workspace_id = ?1 ORDER BY path",
                [ws.0],
                base_node,
            )
        })
        .await
    }

    /// The entry itself and everything below it.
    pub async fn subtree(&self, ws: WorkspaceId, path: &RelPath) -> Result<Vec<BaseNode>> {
        let path = path.clone();
        self.call(move |c| {
            rows(
                c,
                &format!("SELECT * FROM node WHERE workspace_id = ?1 AND {SUBTREE} ORDER BY path"),
                params![ws.0, path.as_str()],
                base_node,
            )
        })
        .await
    }

    pub async fn nodes_by_uuid(&self, ws: WorkspaceId, uuid: &str) -> Result<Vec<BaseNode>> {
        let uuid = uuid.to_string();
        self.call(move |c| {
            rows(
                c,
                "SELECT * FROM node WHERE workspace_id = ?1 AND remote_uuid = ?2",
                params![ws.0, uuid],
                base_node,
            )
        })
        .await
    }

    pub async fn nodes_by_file_id(&self, ws: WorkspaceId, file_id: u64) -> Result<Vec<BaseNode>> {
        self.call(move |c| {
            rows(
                c,
                "SELECT * FROM node WHERE workspace_id = ?1 AND local_file_id = ?2",
                params![ws.0, file_id as i64],
                base_node,
            )
        })
        .await
    }

    /// Number of files and their size.
    pub async fn file_totals(&self, ws: WorkspaceId) -> Result<(u64, u64)> {
        self.call(move |c| {
            c.query_row(
                "SELECT count(*), coalesce(sum(size), 0) FROM node WHERE workspace_id = ?1 AND kind = 'file'",
                [ws.0],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
            )
        })
        .await
    }

    /// Entries whose name contains `text`. Upper and lower case match for ASCII letters only.
    pub async fn find(&self, ws: WorkspaceId, text: &str, limit: usize) -> Result<Vec<BaseNode>> {
        let needle = text.to_lowercase();
        let escaped = text
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        self.call(move |c| {
            let mut statement = c.prepare(
                "SELECT * FROM node WHERE workspace_id = ?1 AND path LIKE ?2 ESCAPE '\\'
                 ORDER BY path",
            )?;
            statement
                .query_map(params![ws.0, format!("%{escaped}%")], base_node)?
                .filter(|n| {
                    n.as_ref().map_or(true, |n| {
                        n.path.file_name().to_lowercase().contains(&needle)
                    })
                })
                .take(limit)
                .collect()
        })
        .await
    }

    /// Whether anything of this workspace was ever synchronized, folders included.
    pub async fn has_nodes(&self, ws: WorkspaceId) -> Result<bool> {
        self.call(move |c| {
            c.query_row(
                "SELECT EXISTS (SELECT 1 FROM node WHERE workspace_id = ?1)",
                [ws.0],
                |r| r.get(0),
            )
        })
        .await
    }

    pub async fn clear_nodes(&self, ws: WorkspaceId) -> Result<()> {
        self.call(move |c| c.execute("DELETE FROM node WHERE workspace_id = ?1", [ws.0]))
            .await?;
        Ok(())
    }

    /// Changes the base and, in the same transaction, marks the operation that caused it done.
    pub async fn apply(
        &self,
        ws: WorkspaceId,
        op: Option<i64>,
        changes: Vec<BaseChange>,
    ) -> Result<()> {
        self.call(move |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for item in &changes {
                change(&tx, ws, item)?;
            }
            if let Some(id) = op {
                tx.execute(
                    "UPDATE op SET state = 'done', error_code = NULL, multipart = NULL,
                       bytes_done = coalesce(bytes_total, 0), finished_at = ?2 WHERE id = ?1",
                    params![id, now_ms()],
                )?;
            }
            tx.commit()
        })
        .await
    }

    // Operations

    /// Creates the open operation of a path, or takes it over. A stored multipart state survives
    /// if the operation stays the same.
    pub async fn plan_op(
        &self,
        ws: WorkspaceId,
        kind: &'static str,
        path: &RelPath,
        target: Option<&RelPath>,
        bytes: Option<u64>,
    ) -> Result<OpRow> {
        let (path, target) = (path.clone(), target.map(|t| t.as_str().to_string()));
        self.call(move |c| {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO op (workspace_id, kind, path, target_path, state, bytes_total, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?6)
                 ON CONFLICT (workspace_id, path) WHERE state IN ('queued','running','waiting')
                 DO UPDATE SET multipart = iif(kind = ?2, multipart, NULL), kind = ?2, target_path = ?4,
                   bytes_total = ?5, state = 'queued'",
                params![ws.0, kind, path.as_str(), target, bytes.map(|b| b as i64), now_ms()],
            )?;
            let row = tx.query_row(
                "SELECT * FROM op WHERE workspace_id = ?1 AND path = ?2
                 AND state IN ('queued','running','waiting')",
                params![ws.0, path.as_str()],
                op_row,
            )?;
            // An earlier failure of the same path is history now.
            tx.execute(
                "DELETE FROM op WHERE workspace_id = ?1 AND path = ?2 AND state = 'failed'",
                params![ws.0, path.as_str()],
            )?;
            tx.commit()?;
            Ok(row)
        })
        .await
    }

    pub async fn set_op_state(
        &self,
        id: i64,
        state: &'static str,
        attempts: u32,
        next_attempt_at: Option<i64>,
        error: Option<ErrorCode>,
    ) -> Result<()> {
        self.call(move |c| {
            c.execute(
                "UPDATE op SET state = ?2, attempts = ?3, next_attempt_at = ?4, error_code = ?5,
                   finished_at = iif(?2 = 'failed', ?6, NULL) WHERE id = ?1",
                params![
                    id,
                    state,
                    attempts,
                    next_attempt_at,
                    error.map(ErrorCode::as_str),
                    now_ms()
                ],
            )
        })
        .await?;
        Ok(())
    }

    pub async fn set_op_progress(&self, id: i64, done: u64) -> Result<()> {
        self.call(move |c| {
            c.execute(
                "UPDATE op SET bytes_done = ?2 WHERE id = ?1",
                params![id, done as i64],
            )
        })
        .await?;
        Ok(())
    }

    pub async fn set_op_multipart(&self, id: i64, multipart: String) -> Result<()> {
        self.call(move |c| {
            c.execute(
                "UPDATE op SET multipart = ?2 WHERE id = ?1",
                params![id, multipart],
            )
        })
        .await?;
        Ok(())
    }

    pub async fn delete_op(&self, id: i64) -> Result<()> {
        self.call(move |c| c.execute("DELETE FROM op WHERE id = ?1", [id]))
            .await?;
        Ok(())
    }

    /// At start the comparison plans again. Only uploads that can resume are worth keeping.
    pub async fn drop_stale_ops(&self, ws: WorkspaceId) -> Result<()> {
        self.call(move |c| {
            c.execute(
                "DELETE FROM op WHERE workspace_id = ?1 AND state IN ('queued','waiting') AND multipart IS NULL",
                [ws.0],
            )
        })
        .await?;
        Ok(())
    }

    pub async fn op(&self, id: i64) -> Result<Option<OpRow>> {
        self.call(move |c| {
            c.query_row("SELECT * FROM op WHERE id = ?1", [id], op_row)
                .optional()
        })
        .await
    }

    /// Finished operations, newest first.
    pub async fn recent_ops(&self, limit: u32) -> Result<Vec<OpRow>> {
        self.call(move |c| {
            rows(
                c,
                "SELECT * FROM op WHERE state IN ('done','failed') ORDER BY finished_at DESC, id DESC LIMIT ?1",
                [limit],
                op_row,
            )
        })
        .await
    }

    pub async fn failed_ops(&self) -> Result<Vec<OpRow>> {
        self.call(|c| {
            rows(
                c,
                "SELECT * FROM op WHERE state = 'failed' ORDER BY id",
                [],
                op_row,
            )
        })
        .await
    }

    // Conflicts

    pub async fn conflicts(&self) -> Result<Vec<ConflictRow>> {
        self.call(|c| {
            rows(
                c,
                "SELECT * FROM conflict ORDER BY detected_at, id",
                [],
                conflict_row,
            )
        })
        .await
    }

    pub async fn conflict(&self, id: i64) -> Result<Option<ConflictRow>> {
        self.call(move |c| {
            c.query_row("SELECT * FROM conflict WHERE id = ?1", [id], conflict_row)
                .optional()
        })
        .await
    }

    /// `id` and `detected_at` of `row` are ignored; an existing conflict keeps both.
    pub async fn put_conflict(&self, row: ConflictRow) -> Result<()> {
        self.call(move |c| {
            c.execute(
                "INSERT INTO conflict (workspace_id, path, local_size, local_mtime, remote_size,
                                       remote_mtime, remote_hash, detected_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (workspace_id, path) DO UPDATE SET
                   detected_at = CASE
                     WHEN local_size IS ?3 AND local_mtime IS ?4 AND remote_size IS ?5
                       AND remote_mtime IS ?6 AND remote_hash IS ?7 THEN detected_at
                     ELSE max(?8, detected_at + 1) END,
                   local_size = ?3, local_mtime = ?4,
                   remote_size = ?5, remote_mtime = ?6, remote_hash = ?7",
                params![
                    row.workspace_id.0,
                    row.path.as_str(),
                    row.local_size.map(|v| v as i64),
                    row.local_mtime,
                    row.remote_size.map(|v| v as i64),
                    row.remote_mtime,
                    row.remote_hash,
                    now_ms()
                ],
            )
        })
        .await?;
        Ok(())
    }

    pub async fn delete_conflict(&self, ws: WorkspaceId, path: &RelPath) -> Result<()> {
        let path = path.clone();
        self.call(move |c| {
            c.execute(
                "DELETE FROM conflict WHERE workspace_id = ?1 AND path = ?2",
                params![ws.0, path.as_str()],
            )
        })
        .await?;
        Ok(())
    }

    // Settings

    pub async fn value(&self, key: &str) -> Result<Option<String>> {
        let key = key.to_string();
        self.call(move |c| {
            c.query_row("SELECT value FROM setting WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()
        })
        .await
    }

    pub async fn set_value(&self, key: &str, value: Option<String>) -> Result<()> {
        let key = key.to_string();
        self.call(move |c| match value {
            Some(value) => c.execute(
                "INSERT INTO setting (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = ?2",
                params![key, value],
            ),
            None => c.execute("DELETE FROM setting WHERE key = ?1", [key]),
        })
        .await?;
        Ok(())
    }

    pub async fn settings(&self) -> Result<Settings> {
        let stored = self.value("settings").await?;
        Ok(stored.map_or_else(Settings::default, |s| Settings::read(&s)))
    }

    pub async fn save_settings(&self, settings: &Settings) -> Result<()> {
        let json = serde_json::to_string(settings).map_err(Error::internal)?;
        self.set_value("settings", Some(json)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> RelPath {
        RelPath::new(s).unwrap()
    }

    fn node(path: &str) -> BaseNode {
        BaseNode {
            path: p(path),
            kind: NodeKind::File,
            uuid: path.into(),
            size: 1,
            hash: None,
            remote_mtime: 0,
            local: None,
        }
    }

    async fn store(dir: &Path) -> (Store, WorkspaceId) {
        let (store, _) = Store::open(&dir.join("db")).await.unwrap();
        store
            .save_account(Account {
                id: "a".into(),
                server_url: "https://x".into(),
                username: "u".into(),
                server_label: "x".into(),
                pinned_cert: None,
            })
            .await
            .unwrap();
        let ws = store
            .insert_workspace(WorkspaceRow {
                id: WorkspaceId(0),
                account_id: "a".into(),
                ws_uuid: "w".into(),
                slug: "w".into(),
                label: "W".into(),
                mode: Mode::Stream,
                local_root: "r".into(),
                paused: false,
                readonly: false,
                lifecycle: Lifecycle::Active,
                halted: None,
            })
            .await
            .unwrap();
        (store, ws)
    }

    #[tokio::test]
    async fn subtree_rename_and_delete_ignore_similar_names() {
        let dir = tempfile::tempdir().unwrap();
        let (store, ws) = store(dir.path()).await;
        let changes = ["a/b", "a/b/c%_", "a/bc", "a/b%"].map(|s| BaseChange::Upsert(node(s)));
        store.apply(ws, None, changes.to_vec()).await.unwrap();
        store
            .apply(ws, None, vec![BaseChange::Rename(p("a/b"), p("z"))])
            .await
            .unwrap();
        let paths: Vec<String> = store
            .nodes(ws)
            .await
            .unwrap()
            .iter()
            .map(|n| n.path.to_string())
            .collect();
        assert_eq!(paths, ["a/b%", "a/bc", "z", "z/c%_"]);
        store
            .apply(ws, None, vec![BaseChange::Delete(p("z"))])
            .await
            .unwrap();
        assert_eq!(store.nodes(ws).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_path_has_one_open_operation_and_restart_requeues_it() {
        let dir = tempfile::tempdir().unwrap();
        let (store, ws) = store(dir.path()).await;
        let first = store
            .plan_op(ws, "upload", &p("a"), None, Some(1))
            .await
            .unwrap();
        store.set_op_multipart(first.id, "{}".into()).await.unwrap();
        let second = store
            .plan_op(ws, "upload", &p("a"), None, Some(2))
            .await
            .unwrap();
        assert_eq!(first.id, second.id);
        assert!(second.multipart.is_some());
        store
            .set_op_state(first.id, "running", 0, None, None)
            .await
            .unwrap();
        drop(store);
        let (store, recreated) = Store::open(&dir.path().join("db")).await.unwrap();
        assert!(!recreated);
        assert_eq!(store.op(first.id).await.unwrap().unwrap().state, "queued");
    }

    #[tokio::test]
    async fn a_damaged_database_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("db"),
            b"this is not a database, not even close",
        )
        .unwrap();
        let (store, recreated) = Store::open(&dir.path().join("db")).await.unwrap();
        assert!(recreated);
        assert!(store.account().await.unwrap().is_none());
        assert_eq!(store.settings().await.unwrap(), Settings::default());
    }
}
