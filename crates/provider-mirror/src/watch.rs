//! Translates file system notifications into events of the engine.

use std::path::{Path, PathBuf};
use std::time::Duration;

use cells_client::RelPath;
use notify::event::{EventKind, ModifyKind, RenameMode};
use notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{DebounceEventResult, Debouncer, RecommendedCache, new_debouncer};
use sync_core::names::{TEMP_DIR, to_nfc};
use sync_core::{Error, ErrorCode, LocalEvent, Result};
use tokio::sync::mpsc;

pub type Watcher = Debouncer<RecommendedWatcher, RecommendedCache>;

fn relative(root: &Path, path: &Path) -> Option<RelPath> {
    let rest = path.strip_prefix(root).ok()?;
    let parts: Vec<String> = rest
        .components()
        .map(|c| to_nfc(&c.as_os_str().to_string_lossy()))
        .collect();
    RelPath::new(parts.join("/")).ok()
}

/// What one notification means. `is_dir` tells what is at a path now.
pub(crate) fn translate(
    root: &Path,
    kind: EventKind,
    paths: &[PathBuf],
    exists: impl Fn(&Path) -> Option<bool>,
) -> Vec<LocalEvent> {
    let inside = |path: &PathBuf| {
        let rel = relative(root, path)?;
        (!rel.is_root() && rel.segments().next() != Some(TEMP_DIR)).then_some(rel)
    };
    let gone_root = |path: &PathBuf| path == root && exists(path).is_none();
    if paths.iter().any(gone_root) {
        return vec![LocalEvent::Lost(ErrorCode::LocalRootMissing)];
    }
    // Content of a folder that appears is not announced file by file.
    let appeared = |path: &PathBuf| {
        let mut events: Vec<LocalEvent> =
            inside(path).map(LocalEvent::Changed).into_iter().collect();
        if !events.is_empty() && exists(path) == Some(true) {
            events.push(LocalEvent::Rescan);
        }
        events
    };
    let removed = |path: &PathBuf| inside(path).map(LocalEvent::Removed).into_iter().collect();

    match (kind, paths) {
        (EventKind::Modify(ModifyKind::Name(RenameMode::Both)), [from, to]) => {
            match (inside(from), inside(to)) {
                (Some(from), Some(to)) => vec![LocalEvent::Renamed { from, to }],
                _ => {
                    let mut events: Vec<LocalEvent> = removed(from);
                    events.extend(appeared(to));
                    events
                }
            }
        }
        (
            EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(RenameMode::To)),
            [path, ..],
        ) => appeared(path),
        (
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From)),
            [path, ..],
        ) => removed(path),
        (EventKind::Modify(ModifyKind::Name(_)), [path, ..]) => match exists(path) {
            Some(_) => appeared(path),
            None => removed(path),
        },
        // A folder is "modified" whenever something in it changes.
        (EventKind::Modify(_), [path, ..]) if exists(path) != Some(true) => {
            inside(path).map(LocalEvent::Changed).into_iter().collect()
        }
        _ => Vec::new(),
    }
}

pub fn start(root: &Path, events: mpsc::Sender<LocalEvent>) -> Result<Watcher> {
    let base = root.to_path_buf();
    let handler = move |result: DebounceEventResult| {
        let translated: Vec<LocalEvent> = match result {
            Ok(batch) => batch
                .iter()
                .flat_map(|event| {
                    if event.need_rescan() {
                        return vec![LocalEvent::Rescan];
                    }
                    translate(&base, event.kind, &event.paths, |p| {
                        std::fs::symlink_metadata(p).ok().map(|m| m.is_dir())
                    })
                })
                .collect(),
            Err(errors) => {
                tracing::warn!("watching failed: {errors:?}");
                vec![LocalEvent::Rescan]
            }
        };
        for event in translated {
            // This is the thread of the watcher, not of the runtime.
            if events.blocking_send(event).is_err() {
                return;
            }
        }
    };
    let mut watcher =
        new_debouncer(Duration::from_millis(500), None, handler).map_err(Error::internal)?;
    watcher
        .watch(root, RecursiveMode::Recursive)
        .map_err(Error::internal)?;
    Ok(watcher)
}
