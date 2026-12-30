# Architecture

Better Cells is a desktop client for Pydio Cells, written from scratch in Rust. Files appear in the system file
manager and are loaded when they are opened, like in OneDrive or Google Drive. The operating system's own cloud file
interface does the file system work. We do not emulate it.

Server facts live in [cells-protocol.md](cells-protocol.md). The order of work lives in
[plan-0.1.0.md](plan-0.1.0.md).

## 1. Decisions

| # | Decision | Reason |
|---|---|---|
| D1 | One process: the Tauri 2 app hosts the engine. Closing the window hides it; quitting stops synchronization. | No service, no IPC protocol. |
| D2 | Windows uses the Cloud Files API through the `cloud-filter` crate. | Same mechanism as OneDrive, with Explorer states and "Always keep on this device" built in. |
| D3 | On Windows, streamed files live in **one folder** (default `%USERPROFILE%\Better Cells`), one subfolder per workspace. No drive letter and no separate cache folder in 0.1.0. | A Cloud Files sync root must be an NTFS folder, and mapping a drive letter onto one is reported to be unreliable. Windows keeps loaded content in that same folder. |
| D4 | macOS (File Provider) and Linux (FUSE) follow in 0.2.0 and 0.3.0. The engine never contains platform code. | Both need their own machine to build. |
| D5 | Two modes per workspace: **stream** (content on demand) and **mirror** (ordinary folder, everything local). | Product design. |
| D6 | State lives in one SQLite database. | Crash safety, simple queries. |
| D7 | Comparison is three-way: last synchronized state, local state, remote state. | Two-way comparison cannot tell a deletion from a creation. |
| D8 | Rust never produces user-visible text. It sends codes and parameters; the UI translates. | One catalog, `locales/*.json`. |
| D9 | UI: React, TypeScript, plain CSS with the design tokens as custom properties. | The design tool exports exactly this. |
| D10 | Only one server account in 0.1.0. Tables carry `account_id` so more can follow. | The design shows one account. |
| D11 | Updates install themselves from the first release on, and a newer setup file replaces an installation without questions. | Users never have to act. |

## 2. Layout

```text
Cargo.toml                  workspace, edition 2024
proto/cells-tree.proto
locales/en.json, de.json    shared text catalog, English is the base
crates/
  cells-client/             protocol only: no database, no file system layout, no UI
  sync-core/                engine: database, reconciler, queue, workspaces, LocalProvider trait
  provider-mirror/          LocalProvider for ordinary folders, all platforms
  provider-windows/         LocalProvider on the Cloud Files API, cfg(windows)
apps/desktop/
  src-tauri/                app shell, commands, tray, autostart
  ui/                       React app (main window and tray popover)
```

Allowed dependencies: `desktop -> provider-* -> sync-core -> cells-client`. Nothing points the other way.

## 3. Crate interfaces

Signatures may gain parameters while implementing. Their meaning must not change.

### 3.1 cells-client

```rust
pub struct ServerUrl(url::Url);                    // normalized, no trailing slash
pub struct TlsTrust { pub pinned_sha256: Option<[u8; 32]> }

pub struct CellsClient { /* cheap to clone, Send + Sync */ }

impl CellsClient {
    pub async fn connect(url: ServerUrl, trust: TlsTrust, tokens: Arc<TokenManager>, client_uuid: Uuid) -> Result<Self>;

    pub async fn workspaces(&self) -> Result<Vec<RemoteWorkspace>>;            // syncable ones only
    pub async fn workspace_stats(&self, slug: &str) -> Result<WorkspaceStats>; // bytes, files
    pub async fn stat(&self, path: &RemotePath) -> Result<Option<RemoteNode>>; // None = not found
    /// Yields Err as the last item if the listing was cut short.
    pub fn list_recursive(&self, path: &RemotePath) -> impl Stream<Item = Result<RemoteNode>>;
    pub async fn changes(&self, slug: &str) -> Result<impl Stream<Item = Result<RemoteChange>>>;

    pub async fn create_folder(&self, path: &RemotePath) -> Result<RemoteNode>;
    pub async fn rename(&self, from: &RemotePath, to: &RemotePath) -> Result<RemoteNode>;
    pub async fn delete_to_recycle_bin(&self, path: &RemotePath) -> Result<()>;
    pub async fn search(&self, text: &str, slugs: &[String], limit: u32) -> Result<Vec<RemoteNode>>;

    pub async fn download(&self, path: &RemotePath, range: Range<u64>) -> Result<impl Stream<Item = Result<Bytes>>>;
    pub async fn upload(&self, path: &RemotePath, src: UploadSource, resume: Option<MultipartState>,
                        on_progress: impl Fn(UploadProgress) + Send + Sync) -> Result<RemoteNode>;
}

pub struct RemoteNode {
    pub uuid: String, pub path: RemotePath, pub kind: NodeKind,   // File | Folder
    pub size: u64, pub mtime: i64,
    pub hash: Option<BlockHash>,                                  // None = no block hash known
    pub pending: bool,                                            // still indexed: exists, do not store
    pub readonly: bool,
}
```

`RemotePath` holds slug and relative path and is the only place that joins them.

### 3.2 LocalProvider

The engine drives every platform through this trait. All paths are relative to the workspace, separated by `/`.

```rust
#[async_trait]
pub trait LocalProvider: Send + Sync {
    /// Make the workspace visible and start reporting changes. Idempotent. `fetch` gives content
    /// of the server to providers that load it on demand.
    async fn attach(&self, ws: &WorkspaceConfig, events: mpsc::Sender<LocalEvent>,
                    fetch: Arc<dyn ContentFetcher>) -> Result<()>;
    async fn detach(&self, ws: WorkspaceId) -> Result<()>;
    /// Remove what the provider created. Works without attach.
    async fn remove_workspace(&self, ws: &WorkspaceConfig) -> Result<()>;

    /// Current local state. None = nothing there.
    async fn stat(&self, ws: WorkspaceId, path: &RelPath) -> Result<Option<LocalNode>>;
    /// Full scan. Err means "unknown", never "empty".
    async fn scan(&self, ws: WorkspaceId) -> Result<Vec<LocalNode>>;

    async fn create_folder(&self, ws: WorkspaceId, node: &RemoteNode) -> Result<()>;
    /// Stream: create or refresh the placeholder. Mirror: download, verify, swap in atomically.
    /// Creates missing parent folders. Err(LocalChanged) when the local file is not `expected`.
    async fn apply_remote_file(&self, ws: WorkspaceId, node: &RemoteNode, expected: Option<&LocalVersion>,
                               fetch: &dyn ContentFetcher) -> Result<LocalNode>;
    async fn rename(&self, ws: WorkspaceId, from: &RelPath, to: &RelPath) -> Result<()>;
    /// A file that is `expected`, or a folder that holds nothing but ignored files.
    /// Err(LocalChanged) when the entry holds changes that were never uploaded.
    async fn remove(&self, ws: WorkspaceId, path: &RelPath, expected: Option<&LocalVersion>) -> Result<()>;
    /// Delete although never uploaded, because the user chose the server version. Uses the trash.
    async fn discard(&self, ws: WorkspaceId, path: &RelPath, expected: &LocalVersion) -> Result<()>;
    /// Record that the local file now equals `node` (after an upload).
    async fn mark_synced(&self, ws: WorkspaceId, path: &RelPath, node: &RemoteNode, version: &LocalVersion) -> Result<()>;
    /// Open for upload. Err(FileInUse) if another program is writing.
    async fn open_for_upload(&self, ws: WorkspaceId, path: &RelPath) -> Result<(UploadSource, LocalVersion)>;
    /// Bytes on disk, split into pinned and evictable.
    async fn usage(&self, ws: WorkspaceId) -> Result<LocalUsage>;
}

pub struct LocalVersion { pub size: u64, pub mtime_ns: i64, pub file_id: u64, pub usn: Option<i64> }
pub enum LocalEvent { Changed(RelPath), Removed(RelPath), Renamed { from: RelPath, to: RelPath }, Rescan, Lost(ErrorCode) }
```

`LocalNode` carries path, kind, `LocalVersion`, `availability` (`OnlineOnly | Cached | Pinned | Mirrored`) and `dirty`
(the platform knows of unsynchronized local content; always false for mirror).

### 3.3 Engine

```rust
impl Engine {
    pub async fn start(db: PathBuf, providers: Providers) -> Result<Engine>;
    pub fn status(&self) -> watch::Receiver<StatusSnapshot>;   // whole state for the UI
    pub async fn shutdown(self);                               // finishes or persists running work
}
```

`StatusSnapshot` holds: connection (`SignedOut | Connecting | Online | Offline | AuthRequired`), `paused`, workspaces with
status, active and queued transfers, the 50 most recently finished ones, total rate and remaining time, notices,
conflicts and storage numbers. It serializes to JSON in camelCase and is all the UI needs to draw itself.

## 4. Database

WAL mode, foreign keys on, one writer connection. Times are Unix milliseconds.

```sql
CREATE TABLE account (
  id TEXT PRIMARY KEY, server_url TEXT NOT NULL, username TEXT NOT NULL, server_label TEXT NOT NULL,
  pinned_cert BLOB, created_at INTEGER NOT NULL);

CREATE TABLE workspace (
  id INTEGER PRIMARY KEY, account_id TEXT NOT NULL REFERENCES account(id),
  ws_uuid TEXT NOT NULL, slug TEXT NOT NULL, label TEXT NOT NULL,
  mode TEXT NOT NULL CHECK (mode IN ('stream','mirror')), local_root TEXT NOT NULL,
  paused INTEGER NOT NULL DEFAULT 0, readonly INTEGER NOT NULL DEFAULT 0,
  lifecycle TEXT NOT NULL DEFAULT 'active',      -- active | switching | removing
  halted_code TEXT,                              -- set = this workspace is stopped, see section 7
  added_at INTEGER NOT NULL, UNIQUE (account_id, ws_uuid));

-- The base: what both sides agreed on after the last successful synchronization.
CREATE TABLE node (
  id INTEGER PRIMARY KEY, workspace_id INTEGER NOT NULL REFERENCES workspace(id) ON DELETE CASCADE,
  path TEXT NOT NULL, kind TEXT NOT NULL, remote_uuid TEXT NOT NULL,
  size INTEGER NOT NULL, hash TEXT, remote_mtime INTEGER NOT NULL,
  local_size INTEGER, local_mtime_ns INTEGER, local_file_id INTEGER,
  UNIQUE (workspace_id, path));
CREATE INDEX node_uuid ON node(workspace_id, remote_uuid);

CREATE TABLE op (
  id INTEGER PRIMARY KEY, workspace_id INTEGER NOT NULL REFERENCES workspace(id) ON DELETE CASCADE,
  kind TEXT NOT NULL, path TEXT NOT NULL, target_path TEXT,
  state TEXT NOT NULL,                           -- queued | running | waiting | done | failed
  attempts INTEGER NOT NULL DEFAULT 0, next_attempt_at INTEGER, error_code TEXT,
  bytes_total INTEGER, bytes_done INTEGER NOT NULL DEFAULT 0,
  multipart TEXT,                                -- JSON: upload id, part size, etags, LocalVersion
  created_at INTEGER NOT NULL, finished_at INTEGER);
CREATE UNIQUE INDEX op_open ON op(workspace_id, path) WHERE state IN ('queued','running','waiting');

CREATE TABLE conflict (
  id INTEGER PRIMARY KEY, workspace_id INTEGER NOT NULL REFERENCES workspace(id) ON DELETE CASCADE,
  path TEXT NOT NULL, local_size INTEGER, local_mtime INTEGER, remote_size INTEGER, remote_mtime INTEGER,
  remote_hash TEXT, detected_at INTEGER NOT NULL, UNIQUE (workspace_id, path));

CREATE TABLE setting (key TEXT PRIMARY KEY, value TEXT NOT NULL);
```

The refresh token is stored in the system credential store, never in this database. The access token stays in memory.

## 5. Reconciler

Both sides only say "look at this path". The reconciler then reads base (database), local (`stat`) and remote (`stat`
or the listing) and decides. The decision is a pure function without I/O:

```rust
fn decide(base: Option<&Base>, local: Option<&LocalNode>, remote: Option<&RemoteNode>, readonly: bool) -> Decision
```

`changed` means: *remote* - the hash differs from `base.hash` (size and server time, if a hash is unknown); *local* - `dirty`, or
`LocalVersion` differs from the base **and** the recomputed block hash differs. A different mtime alone only refreshes
the stored version.

| Base | Local | Remote | Decision |
|---|---|---|---|
| yes | same | same | nothing |
| yes | same | changed | apply remote |
| yes | changed | same | upload |
| yes | changed | changed | same hash: adopt as new base; otherwise **conflict** |
| yes | missing | same | delete on server (recycle bin) |
| yes | missing | changed | apply remote: the edit wins over the deletion |
| yes | same | missing | remove locally |
| yes | changed | missing | upload: the edit wins over the deletion |
| yes | missing | missing | forget base |
| no | yes | missing | upload or create folder |
| no | missing | yes | apply remote or create folder |
| no | yes | yes | folders: adopt; files with the same hash: adopt; otherwise **conflict** |

- File against folder at the same path is always a conflict.
- Read-only workspace: every decision that would write to the server becomes `Blocked(ReadOnly)`. Local content stays.
- **Renames.** Remote: an unknown path whose `remote_uuid` exists in the base under another path that is gone remotely is a
  rename. Local: `LocalEvent::Renamed`, or during a scan the same `local_file_id` and size at a new path while the old
  one is gone. If the content changed too, rename first, then upload.
- **Order inside a workspace:** renames, folder creation (parents first), file content, deletions (children first). A
  folder delete is sent as one call once everything below it is confirmed missing locally.
- **Settling.** A path is examined two seconds after its last event. A local deletion is examined after five seconds and
  checked again right before it is sent. Office programs save by renaming and deleting; after settling this is one
  upload.

### Safety rules

These beat every other rule. A violation loses user data.

1. A failed or partial scan or listing never produces a deletion.
2. If the local root is missing or on a disconnected drive, halt the workspace. Do not report its files as deleted.
3. Never replace or delete a local file whose current `LocalVersion` differs from the one that was examined.
4. Before an upload over an existing file, `stat` the server; if the hash is not `base.hash`, reconcile again.
5. Update the base only after both sides confirmed the new state.
6. Deletions on the server use the recycle bin. Deletions in mirror folders use the system trash.
7. While `lifecycle` is not `active`, local events of the workspace are ignored.

## 6. Queue

- One actor task per workspace owns its reconciling. All workspaces share one transfer queue.
- At most four file transfers run at once, and one operation per path. Metadata operations run in a separate lane of two.
- Operations are stored before they run. After a restart `running` becomes `queued` again. Multipart uploads resume if
  the stored `LocalVersion` still matches, otherwise they are aborted and restarted.
- Retry: 5 s, doubling up to 10 min, with 20 % jitter, no limit for `Offline`, `Locked` and `FileInUse`. Other errors become
  `failed` after five attempts and show up as a notice with "try again".
- While offline or without a session, nothing is attempted and no attempt is counted.
- **Pause** stops new and running queue transfers and keeps their progress. Opening an online-only file still loads it,
  because the user asked for it. Global and per-workspace pause are independent.
- Bandwidth: one token bucket for downloads and one for uploads, shared by queue and hydration. 0 = unlimited.

## 7. States and errors

A workspace is one of `Starting | UpToDate | Syncing { uploads, downloads } | Paused | Offline | Halted(code)`.

| Code | Meaning | Affects |
|---|---|---|
| `offline` | server not reachable | everything |
| `auth_required` | session expired | everything |
| `untrusted_certificate` | certificate changed | everything |
| `workspace_forbidden` | right revoked or workspace removed | workspace halted, local data stays |
| `workspace_readonly` | uploads refused | uploads blocked, downloads continue |
| `local_root_missing` | drive or folder not there | workspace halted |
| `disk_full` | not enough local space | transfer waits |
| `quota_exceeded` | server quota used up | uploads wait |
| `file_in_use` | another program holds the file | operation waits |
| `file_locked` | locked on the server | operation waits |
| `name_not_supported` | name impossible on this system or differs only in case | entry skipped |
| `unsupported_hashing` | datasource uses an old hash format | workspace halted |
| `provider_unavailable` | Cloud Files not usable | streaming workspaces halted |
| `conflict` | both sides changed | that file only |
| `database_recreated` | the local database was damaged and replaced | notice until the next start |
| `internal` | unexpected, details in the log | that operation |

Notices are deduplicated by code and workspace. One outage is one notice.

## 8. Names

- `RelPath` is validated on construction: no empty, `.` or `..` segments, no backslash, no NUL. Everything coming from
  the server passes through it before it touches the disk.
- Never synchronized, in either direction: `.pydio`, `.DS_Store`, `Thumbs.db`, `desktop.ini`, `~$*`, `.~lock.*`,
  `*.tmp`, `.better-cells-tmp`, `.minio.sys`, and `recycle_bin` in the workspace root.
- Not representable on Windows: `< > : " | ? *`, control characters, a trailing dot or space, reserved device names
  (`CON`, `NUL`, `COM1`, ...), and entries differing only in upper and lower case. Skip with `name_not_supported`.
  Never rename anything on the server.
- Names are sent to the server in Unicode NFC. Compare in NFC.
- Conflict copies: `Name (Device name).ext`, then `Name (Device name 2).ext`.
- Do not follow symbolic links or junctions.

## 9. Windows provider

One sync root for all streaming workspaces. `Better Cells\Marketing\...` maps to workspace `Marketing`. The subfolder
name is the workspace label made valid for Windows, with ` (2)` appended on duplicates, and is stored in `local_root`.

| Setting | Value |
|---|---|
| Id | `SyncRootIdBuilder::new("BetterCells")`, current user SID, account id |
| Population | `AlwaysFull`: the engine creates all placeholders itself, so directories never wait for the network |
| Hydration | `Progressive` with `AutoDehydrationAllowed`: video plays while loading, Storage Sense may free space |
| In-sync tracking | `FileLastWriteTime`, `PreserveInSyncForSyncEngine` |
| Identity blob | JSON `{ "ws": <workspace id>, "uuid": "<remote uuid>" }`, below 4 KiB |

- **Open a file** -> `fetch_data`: read identity, `stat` on the server, compare with `base.hash`. If equal, stream the
  required range in 4 KiB aligned chunks through `WriteAt`. If the server has a newer version, fail this request, queue
  the path, and let the refreshed placeholder serve the next attempt. Map errors to `ticket.fail(...)`; a callback must
  never hang or panic.
- **Edit a file** -> `state_changed` -> settle -> upload -> `mark_in_sync` with the USN captured before hashing. A failing
  USN check means the user kept writing: examine again.
- **New file** -> plain file without placeholder -> upload -> `convert_to_placeholder` with identity, in sync.
- **Remote change** -> `Placeholder::update` with new metadata, `dehydrate`, `mark_in_sync`, `update_if_in_sync`. Load pinned
  files again right away.
- **"Always keep on this device" / "Free up space"** -> pin state changes arrive in `state_changed`: `Pinned` and partial ->
  hydrate; `Unpinned` and in sync -> dehydrate. A file that is not in sync is never dehydrated.
- **Delete / rename** -> acknowledge with `ticket.pass()`, act on `deleted` / `renamed`. A rename to a target outside the
  root is a deletion. A move between two workspaces is an upload to the new place, then a deletion in the old one.
- Files placed directly in the root, outside any workspace folder, are not synchronized and produce one notice.

## 10. Mirror provider

- Watch with `notify`, plus a full scan at start, on `Rescan` and every 30 minutes.
- Hash only files whose size, mtime or file id differ from the base.
- Download to `.better-cells-tmp/<uuid>` inside the mirror root, verify the block hash, compare `LocalVersion` again, then
  rename over the target. Clean the temp folder at start.
- A mirror root must be empty or confirmed by the user, must not be inside the stream root or another mirror root, and
  must not contain one.

## 11. Desktop app

Tauri commands, all async, returning `Result<T, UiError { code, params }>`:

```text
connect_server(url, trusted_fingerprint?)  -> opens the browser; UntrustedCertificate carries the fingerprint
reauthenticate()                 sign_out(keep_local_copies)
list_remote_workspaces()         add_workspaces(ids)
check_mirror_target(id, path)    set_workspace_mode(id, mode, path?)
pause(workspace?)                resume(workspace?)
pending_changes(id)              stop_workspace(id, save_copies_to?)
open_in_file_manager(workspace?, path?)     open_file(workspace, path)     open_web()
search(text, workspace?)
retry_operation(id)              resolve_conflict(id, keep_both | use_local | use_remote)
get_settings()                   save_settings(settings)
move_stream_root(path)           get_status()
```

Event `status` carries a `StatusSnapshot`, at most four times per second and only when it changed.

- Windows: `main` (1080 x 760, native title bar, minimum 880 x 600) and `tray` (376 x 560, borderless, hidden from the
  taskbar, closes on blur or Escape).
- The UI sends system notifications, because it owns the translations. The hidden window keeps running.
- Settings: `stream_root`, `download_limit`, `upload_limit` (bytes per second, 0 = unlimited), `autostart`, `notify`,
  `language` (`system | de | en`), `theme` (`system | light | dark`).
- Logs: daily files in the app log folder, seven days. Never log tokens, file contents or the authorization header.

## 12. Differences between design and 0.1.0

The visual design is the Reißbrett file "Better Cells · Desktop-App". Frame names below refer to it.

| Design | 0.1.0 on Windows |
|---|---|
| "Streaming-Ort · Laufwerk" and `B:\` paths | Not built. Only "Streaming-Ort · Ordner"; paths show the real folder. |
| "Cache-Ordner" and its error states | Not built. The row shows "Managed by Windows", like the frame "Speicher & Cache · macOS". |
| First connection to a server | No frame exists. Build it from existing components, see the issue. |
| "Change" for bandwidth, autostart and notifications | No frame exists. Use the dialog pattern of "App-Sprache". |
| Account menu behind the avatar | No frame exists. Use the popover pattern of "Workspace-Menü". |

## 13. Installation and updates

The installer is not code-signed. Updates are still verified: the Tauri updater checks a minisign signature over every
package, and this check cannot be turned off.

- **Key pair.** Created once with `tauri signer generate`. The public key is part of `tauri.conf.json`. The private key
  is never committed; it lives in the maintainer profile and, for CI releases, in a repository secret. Losing it means
  installed copies can no longer be updated.
- **Source.** `https://github.com/glennski/better-cells-sync/releases/latest/download/latest.json`. Drafts and
  pre-releases are not served there, so publishing a release is what rolls an update out.
- **In the app.** Check one minute after start and every six hours. Download in the background, then install as soon as no
  transfer is running, at the latest after one hour (transfers resume). Install mode `passive`: a progress bar, no
  questions. The engine shuts down first; the installer starts the app again.
- **Running a setup file.** A custom NSIS template detects an existing installation and behaves like an update: no
  wizard pages, the running app is asked to quit (`better-cells.exe --quit`), files are replaced, the app starts again.
  The same version replaces too, which allows testing new builds.
- **Uninstalling.** `better-cells.exe --unregister` copies every complete file that is not in sync to
  `Documents\Better Cells Recovery` and then removes the sync root. It needs neither database nor server. If a file
  cannot be saved, the sync root stays registered.
- **Updates keep everything.** Settings, database, credentials and the sync root stay. Uninstall steps (unregistering the
  sync root, removing autostart) run only when the user uninstalls, never during an update.
- A SmartScreen warning appears for a setup file downloaded in the browser. Packages the app downloads itself do not
  trigger it.

