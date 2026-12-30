//! What the UI can ask for, architecture section 11. Every parameter is checked here or in the
//! engine; texts are never made in Rust.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use cells_client::RelPath;
use serde::Serialize;
use sync_core::names::{self, Platform};
use sync_core::{
    AvailableWorkspace, Choice, Error, ErrorCode, Mode, PendingFile, PendingSignIn, SearchHit,
    Settings, SignInError, StatusSnapshot, TargetCheck, WorkspaceId,
};
use tauri::ipc::Invoke;
use tauri::{AppHandle, Emitter, Manager, State, Wry};
use tauri_plugin_opener::OpenerExt;
use tokio_util::sync::CancellationToken;
use ts_rs::TS;

use crate::tray::{self, TrayLabels};
use crate::update::UpdateState;
use crate::{AppState, apply_settings, lock, show_main};

/// The only error the UI sees.
#[derive(Debug, Serialize, TS)]
pub struct UiError {
    code: ErrorCode,
    #[ts(type = "Record<string, string>")]
    params: BTreeMap<String, String>,
}

impl From<ErrorCode> for UiError {
    fn from(code: ErrorCode) -> Self {
        Self {
            code,
            params: BTreeMap::new(),
        }
    }
}

impl From<Error> for UiError {
    fn from(e: Error) -> Self {
        tracing::warn!("command failed: {e}");
        e.code().into()
    }
}

impl From<SignInError> for UiError {
    fn from(e: SignInError) -> Self {
        let mut error = UiError::from(e.code);
        if let Some(fingerprint) = e.fingerprint {
            let hex = fingerprint.iter().map(|b| format!("{b:02x}")).collect();
            error.params.insert("fingerprint".into(), hex);
        }
        error
    }
}

type Reply<T> = Result<T, UiError>;

/// A workspace that could not be added.
#[derive(Debug, Serialize, TS)]
pub struct AddFailure {
    id: String,
    code: ErrorCode,
}

/// The sign-in that waits for the browser.
pub struct Attempt {
    cancel: CancellationToken,
    url: String,
}

#[cfg(debug_assertions)]
pub fn export_types(dir: &Path) -> Result<(), ts_rs::ExportError> {
    let config = ts_rs::Config::new()
        .with_out_dir(dir)
        .with_large_int("number");
    UiError::export_all(&config)?;
    AddFailure::export_all(&config)?;
    TrayLabels::export_all(&config)?;
    UpdateState::export_all(&config)
}

fn parse_fingerprint(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// The page the browser shows after the sign-in.
fn done_page(text: &str) -> String {
    let text = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        "<!DOCTYPE html><meta charset=\"utf-8\"><title>Better Cells</title>\
         <body style=\"font-family:system-ui,sans-serif;text-align:center;padding-top:20vh\">\
         <p>{text}</p>"
    )
}

/// A folder the user chose.
fn folder(path: String) -> Reply<PathBuf> {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(ErrorCode::InvalidTarget.into())
    }
}

/// A path below a workspace as the UI names it.
fn relative(path: String) -> Reply<RelPath> {
    RelPath::new(path)
        .ok()
        // Also excludes `:`, which would leave the workspace folder on Windows.
        .filter(|p| names::path_representable(p, Platform::current()))
        .ok_or_else(|| ErrorCode::NameNotSupported.into())
}

fn open_browser(app: &AppHandle, url: &str) {
    if let Err(e) = app.opener().open_url(url, None::<&str>) {
        // The UI offers to try again.
        tracing::warn!("browser not opened: {e}");
    }
}

async fn finish_sign_in(
    app: &AppHandle,
    state: &State<'_, AppState>,
    pending: PendingSignIn,
) -> Reply<()> {
    let cancel = CancellationToken::new();
    let attempt = Attempt {
        cancel: cancel.clone(),
        url: pending.authorize_url().to_string(),
    };
    let url = attempt.url.clone();
    if let Some(old) = lock(&state.sign_in).replace(attempt) {
        old.cancel.cancel();
    }
    open_browser(app, &url);
    tokio::select! {
        // The UI has asked for this and ignores the answer.
        () = cancel.cancelled() => Err(ErrorCode::LoginTimeout.into()),
        result = state.engine.finish_sign_in(pending) => Ok(result?),
    }
}

#[tauri::command]
async fn connect_server(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
    trusted_fingerprint: Option<String>,
    done_text: String,
) -> Reply<()> {
    let pinned = match trusted_fingerprint {
        Some(hex) => Some(parse_fingerprint(&hex).ok_or(ErrorCode::UntrustedCertificate)?),
        None => None,
    };
    let pending = state
        .engine
        .begin_sign_in(&url, pinned, done_page(&done_text))
        .await?;
    finish_sign_in(&app, &state, pending).await
}

#[tauri::command]
async fn reauthenticate(
    app: AppHandle,
    state: State<'_, AppState>,
    done_text: String,
) -> Reply<()> {
    let pending = state
        .engine
        .begin_reauthentication(done_page(&done_text))
        .await?;
    finish_sign_in(&app, &state, pending).await
}

#[tauri::command]
fn cancel_sign_in(state: State<'_, AppState>) {
    if let Some(attempt) = lock(&state.sign_in).take() {
        attempt.cancel.cancel();
    }
}

#[tauri::command]
fn reopen_sign_in(app: AppHandle, state: State<'_, AppState>) {
    let url = lock(&state.sign_in).as_ref().map(|a| a.url.clone());
    if let Some(url) = url {
        open_browser(&app, &url);
    }
}

#[tauri::command]
async fn sign_out(state: State<'_, AppState>, save_copies_to: Option<String>) -> Reply<()> {
    let copies = save_copies_to.map(folder).transpose()?;
    Ok(state.engine.sign_out(copies).await?)
}

#[tauri::command]
async fn list_remote_workspaces(state: State<'_, AppState>) -> Reply<Vec<AvailableWorkspace>> {
    Ok(state.engine.list_remote_workspaces().await?)
}

#[tauri::command]
async fn add_workspaces(state: State<'_, AppState>, ids: Vec<String>) -> Reply<Vec<AddFailure>> {
    let failed = state.engine.add_workspaces(ids).await?;
    Ok(failed
        .into_iter()
        .map(|(id, code)| AddFailure { id, code })
        .collect())
}

#[tauri::command]
async fn check_mirror_target(
    state: State<'_, AppState>,
    id: WorkspaceId,
    path: String,
) -> Reply<TargetCheck> {
    Ok(state.engine.check_mirror_target(id, &folder(path)?).await?)
}

#[tauri::command]
async fn set_workspace_mode(
    state: State<'_, AppState>,
    id: WorkspaceId,
    mode: Mode,
    path: Option<String>,
) -> Reply<()> {
    let path = path.map(folder).transpose()?;
    Ok(state.engine.set_workspace_mode(id, mode, path).await?)
}

#[tauri::command]
async fn pause(state: State<'_, AppState>, workspace: Option<WorkspaceId>) -> Reply<()> {
    Ok(state.engine.pause(workspace).await?)
}

#[tauri::command]
async fn resume(state: State<'_, AppState>, workspace: Option<WorkspaceId>) -> Reply<()> {
    Ok(state.engine.resume(workspace).await?)
}

#[tauri::command]
async fn pending_changes(state: State<'_, AppState>, id: WorkspaceId) -> Reply<Vec<PendingFile>> {
    Ok(state.engine.pending_changes(id).await?)
}

#[tauri::command]
async fn stop_workspace(
    state: State<'_, AppState>,
    id: WorkspaceId,
    save_copies_to: Option<String>,
) -> Reply<()> {
    let copies = save_copies_to.map(folder).transpose()?;
    Ok(state.engine.stop_workspace(id, copies).await?)
}

/// The full local path, refusing to leave the workspace through a link.
async fn local(
    state: &State<'_, AppState>,
    workspace: Option<WorkspaceId>,
    path: Option<String>,
) -> Reply<PathBuf> {
    let path = path.map(relative).transpose()?;
    let root = state.engine.local_path(workspace, None).await?;
    let Some(path) = path else {
        return Ok(root);
    };
    let found = tauri::async_runtime::spawn_blocking(move || {
        sync_core::local::locate(&root, &path).map(|found| found.map(|(full, _)| full))
    })
    .await
    .map_err(|_| ErrorCode::Internal)??;
    found.ok_or_else(|| ErrorCode::LocalRootMissing.into())
}

#[tauri::command]
async fn open_in_file_manager(
    app: AppHandle,
    state: State<'_, AppState>,
    workspace: Option<WorkspaceId>,
    path: Option<String>,
) -> Reply<()> {
    let full = local(&state, workspace, path).await?;
    let result = if full.is_dir() {
        app.opener().open_path(full.to_string_lossy(), None::<&str>)
    } else {
        app.opener().reveal_item_in_dir(&full)
    };
    result.map_err(|e| {
        tracing::warn!("file manager not opened: {e}");
        ErrorCode::Internal.into()
    })
}

/// Files that run when opened are only shown: a click in the UI must not start a program that
/// someone else put on the server.
fn runs_when_opened(path: &Path) -> bool {
    const RUNNABLE: [&str; 22] = [
        "appref-ms",
        "bat",
        "cmd",
        "com",
        "cpl",
        "exe",
        "hta",
        "jar",
        "js",
        "jse",
        "lnk",
        "msc",
        "msi",
        "pif",
        "ps1",
        "reg",
        "scr",
        "url",
        "vbe",
        "vbs",
        "wsf",
        "wsh",
    ];
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| RUNNABLE.iter().any(|r| e.eq_ignore_ascii_case(r)))
}

#[tauri::command]
async fn open_file(
    app: AppHandle,
    state: State<'_, AppState>,
    workspace: WorkspaceId,
    path: String,
) -> Reply<()> {
    let full = local(&state, Some(workspace), Some(path)).await?;
    let result = if runs_when_opened(&full) {
        app.opener().reveal_item_in_dir(&full)
    } else {
        app.opener().open_path(full.to_string_lossy(), None::<&str>)
    };
    result.map_err(|e| {
        tracing::warn!("file not opened: {e}");
        ErrorCode::Internal.into()
    })
}

#[tauri::command]
async fn open_web(app: AppHandle, state: State<'_, AppState>) -> Reply<()> {
    let url = state
        .engine
        .server_url()
        .await?
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        .ok_or(ErrorCode::NotSignedIn)?;
    open_browser(&app, &url);
    Ok(())
}

#[tauri::command]
async fn search(
    state: State<'_, AppState>,
    text: String,
    workspace: Option<WorkspaceId>,
) -> Reply<Vec<SearchHit>> {
    Ok(state.engine.search(&text, workspace).await?)
}

#[tauri::command]
async fn search_local(
    state: State<'_, AppState>,
    text: String,
    workspace: Option<WorkspaceId>,
) -> Reply<Vec<SearchHit>> {
    Ok(state.engine.search_local(&text, workspace).await?)
}

/// Free bytes where `path` is or will be.
#[tauri::command]
async fn available_space(path: String) -> Reply<u64> {
    let path = folder(path)?;
    tauri::async_runtime::spawn_blocking(move || {
        let existing = path.ancestors().find(|p| p.exists());
        existing.and_then(|p| fs4::available_space(p).ok())
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| ErrorCode::LocalRootMissing.into())
}

/// The name the local version of a conflict gets when both are kept, if it is still free.
#[tauri::command]
fn conflict_copy_name(name: String) -> String {
    names::conflict_copy_name(&name, &names::device_name(), |_| false)
}

/// From the tray popover: shows the main window on one of its views.
#[tauri::command]
fn show_main_window(app: AppHandle, view: String) {
    show_main(&app);
    let _ = app.emit_to("main", "navigate", view);
}

#[tauri::command]
async fn retry_operation(state: State<'_, AppState>, op_id: i64) -> Reply<()> {
    Ok(state.engine.retry_operation(op_id).await?)
}

#[tauri::command]
async fn resolve_conflict(
    state: State<'_, AppState>,
    id: i64,
    choice: Choice,
    seen: i64,
) -> Reply<()> {
    Ok(state.engine.resolve_conflict(id, choice, seen).await?)
}

#[tauri::command]
async fn get_settings(state: State<'_, AppState>) -> Reply<Settings> {
    Ok(state.engine.settings().await?)
}

#[tauri::command]
async fn save_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: Settings,
) -> Reply<()> {
    state.engine.save_settings(settings).await?;
    let saved = state.engine.settings().await?;
    apply_settings(&app, &saved);
    // Both windows draw themselves in the chosen language and appearance.
    let _ = app.emit("settings", saved);
    Ok(())
}

#[tauri::command]
async fn move_stream_root(state: State<'_, AppState>, path: String) -> Reply<()> {
    Ok(state.engine.move_stream_root(folder(path)?).await?)
}

#[tauri::command]
fn get_status(state: State<'_, AppState>) -> StatusSnapshot {
    state.engine.status().borrow().clone()
}

#[tauri::command]
fn set_tray_labels(app: AppHandle, labels: TrayLabels) {
    tray::set_labels(&app, labels);
}

#[tauri::command]
fn open_log_folder(app: AppHandle) -> Reply<()> {
    let dir = app.path().app_log_dir().map_err(|_| ErrorCode::Internal)?;
    app.opener()
        .open_path(dir.to_string_lossy(), None::<&str>)
        .map_err(|_| ErrorCode::Internal.into())
}

#[tauri::command]
fn app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
fn get_update_state(state: State<'_, AppState>) -> UpdateState {
    lock(&state.update).clone()
}

#[tauri::command]
fn check_for_updates(state: State<'_, AppState>) {
    state.check_update.notify_one();
}

pub fn handler() -> impl Fn(Invoke<Wry>) -> bool + Send + Sync + 'static {
    tauri::generate_handler![
        connect_server,
        reauthenticate,
        cancel_sign_in,
        reopen_sign_in,
        sign_out,
        list_remote_workspaces,
        add_workspaces,
        check_mirror_target,
        set_workspace_mode,
        pause,
        resume,
        pending_changes,
        stop_workspace,
        open_in_file_manager,
        open_file,
        open_web,
        search,
        search_local,
        available_space,
        conflict_copy_name,
        show_main_window,
        retry_operation,
        resolve_conflict,
        get_settings,
        save_settings,
        move_stream_root,
        get_status,
        set_tray_labels,
        open_log_folder,
        app_version,
        get_update_state,
        check_for_updates,
    ]
}
