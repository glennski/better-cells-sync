//! Takes over what the callbacks saw, in their order, on the runtime.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use sync_core::{ErrorCode, LocalEvent};
use tokio::sync::{Semaphore, mpsc};

use crate::entry::{self, Entry};
use crate::{Message, Session, SessionSlot, Shared};

/// Files loaded at once for "always keep on this device".
const PINNED_AT_ONCE: usize = 2;
const RETRY: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
];

pub(crate) async fn run(
    shared: Weak<Shared>,
    session: Weak<SessionSlot>,
    mut messages: mpsc::UnboundedReceiver<Message>,
) {
    let loading = Arc::new(Semaphore::new(PINNED_AT_ONCE));
    while let Some(message) = messages.recv().await {
        let Some(shared) = shared.upgrade() else {
            return;
        };
        match message {
            Message::Event(id, event) => shared.send(id, event).await,
            Message::Changed(paths) => {
                let inner = shared.clone();
                let found = tokio::task::spawn_blocking(move || {
                    paths
                        .iter()
                        .filter_map(|p| examine(&inner, p))
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
                for action in found {
                    match action {
                        Action::Report(id, event) => shared.send(id, event).await,
                        Action::Load(path) => load(&shared, &loading, path),
                        Action::Free(path) => {
                            let _ = tokio::task::spawn_blocking(move || {
                                if let Err(e) = entry::dehydrate(&path) {
                                    tracing::info!("a file was not freed: {e}");
                                }
                            })
                            .await;
                        }
                    }
                }
            }
            Message::Pins(folder) => {
                let found = tokio::task::spawn_blocking(move || {
                    entry::walk(&folder)
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|(path, e)| pin_action(path, &e))
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
                for action in found {
                    match action {
                        Action::Load(path) => load(&shared, &loading, path),
                        Action::Free(path) => {
                            let _ =
                                tokio::task::spawn_blocking(move || entry::dehydrate(&path)).await;
                        }
                        Action::Report(..) => {}
                    }
                }
            }
            // A file that is opened again is an ordinary cached file from now on. The next "free
            // up space" then shows up as a change again.
            Message::Opening(path) => {
                let _ = tokio::task::spawn_blocking(move || {
                    if entry::read(&path).is_ok_and(|e| e.is_some_and(|e| e.unpinned())) {
                        let _ = entry::set_pinned(&path, false);
                    }
                })
                .await;
            }
            // Moved in from another workspace: Windows must not free it before it is uploaded.
            Message::Unsync(path) => {
                let _ = tokio::task::spawn_blocking(move || unsync(&path)).await;
            }
            Message::Reconnect => {
                if let Some(session) = session.upgrade() {
                    Session::reconnect(&session, &shared).await;
                }
                shared.rescan().await;
            }
        }
    }
}

enum Action {
    Report(sync_core::WorkspaceId, LocalEvent),
    Load(PathBuf),
    Free(PathBuf),
}

/// What a changed path means. Our own changes leave entries in sync and report nothing.
fn examine(shared: &Shared, path: &Path) -> Option<Action> {
    let found = shared.find(path)?;
    let entry = match entry::read(path) {
        Ok(entry) => entry,
        Err(e) => {
            tracing::debug!("a changed entry could not be read: {e}");
            return None;
        }
    };
    match entry {
        None if found.rel.is_root() => Some(Action::Report(
            found.id,
            LocalEvent::Lost(ErrorCode::LocalRootMissing),
        )),
        None => Some(Action::Report(found.id, LocalEvent::Removed(found.rel))),
        Some(_) if found.rel.is_root() => None,
        Some(e) if e.dirty() => Some(Action::Report(found.id, LocalEvent::Changed(found.rel))),
        Some(e) => pin_action(path.to_path_buf(), &e),
    }
}

fn pin_action(path: PathBuf, e: &Entry) -> Option<Action> {
    if e.folder || e.in_sync != Some(true) {
        None
    } else if e.pinned() && !e.complete() {
        Some(Action::Load(path))
    } else if e.unpinned() && e.complete() {
        Some(Action::Free(path))
    } else {
        None
    }
}

fn unsync(path: &Path) {
    let inside = entry::walk(path).unwrap_or_default();
    let all = std::iter::once(path.to_path_buf()).chain(inside.into_iter().map(|(p, _)| p));
    for path in all {
        if entry::read(&path).is_ok_and(|e| e.is_some_and(|e| !e.folder && e.in_sync.is_some()))
            && let Err(e) = entry::mark_not_in_sync(&path)
        {
            tracing::warn!("a moved file stays marked as synchronized: {e}");
        }
    }
}

/// Loads a pinned file in the background, once per file at a time.
fn load(shared: &Arc<Shared>, loading: &Arc<Semaphore>, path: PathBuf) {
    if !shared.claim_load(&path) {
        return;
    }
    let (shared, loading) = (shared.clone(), loading.clone());
    tokio::spawn(async move {
        let _slot = loading.acquire().await;
        for delay in RETRY {
            // The engine records a new server version just after the placeholder shows it.
            tokio::time::sleep(delay).await;
            let target = path.clone();
            match tokio::task::spawn_blocking(move || entry::hydrate(&target)).await {
                Ok(Err(e)) => tracing::info!("a pinned file was not loaded: {e}"),
                _ => break,
            }
        }
        shared.release_load(&path);
    });
}
