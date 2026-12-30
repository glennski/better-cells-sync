//! The whole engine against the fake server and the fake folder. Time is paused, so settling
//! and retries cost nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::testing::{FakeProvider, FakeRemote};
use crate::{Choice, Connection, Engine, ErrorCode, Mode, Providers, WorkspaceId, WorkspaceState};

struct Setup {
    dir: tempfile::TempDir,
    engine: Engine,
    remote: FakeRemote,
    disk: FakeProvider,
    ws: WorkspaceId,
}

fn providers(disk: &FakeProvider) -> Providers {
    Providers {
        stream: Some(Arc::new(disk.clone())),
        mirror: Arc::new(disk.clone()),
    }
}

async fn start(db: &Path, remote: &FakeRemote, disk: &FakeProvider) -> Engine {
    Engine::start_with_remote(db.to_path_buf(), providers(disk), Arc::new(remote.clone()))
        .await
        .unwrap()
}

async fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let remote = FakeRemote::new(&["ws"]);
    let disk = FakeProvider::default();
    let engine = start(&dir.path().join("db"), &remote, &disk).await;
    let mut settings = engine.settings().await.unwrap();
    settings.stream_root = dir.path().join("root").to_string_lossy().into_owned();
    engine.save_settings(settings).await.unwrap();
    assert!(
        engine
            .add_workspaces(vec!["ws".into()])
            .await
            .unwrap()
            .is_empty()
    );
    let ws = WorkspaceId(1);
    let setup = Setup {
        dir,
        engine,
        remote,
        disk,
        ws,
    };
    idle(&setup.engine).await;
    setup
}

/// Waits until nothing has happened for a while.
async fn idle(engine: &Engine) {
    let status = engine.status();
    let mut quiet = 0;
    for _ in 0..2000 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let now = status.borrow().clone();
        let done = !now.workspaces.is_empty()
            && now
                .workspaces
                .iter()
                .all(|w| w.state == WorkspaceState::UpToDate);
        quiet = if done { quiet + 1 } else { 0 };
        if quiet >= 8 {
            return;
        }
    }
    panic!(
        "the engine does not come to rest: {:?}",
        engine.status().borrow()
    );
}

fn map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Server files without the workspace prefix.
fn server(remote: &FakeRemote) -> BTreeMap<String, String> {
    remote
        .files()
        .into_iter()
        .map(|(k, v)| (k.trim_start_matches("ws/").to_string(), v))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn both_directions() {
    let s = setup().await;
    s.remote.put("ws/a/server.txt", "from server");
    s.disk.write(s.ws, "b/local.txt", "from disk");
    idle(&s.engine).await;
    let expected = map(&[
        ("a/server.txt", "from server"),
        ("b/local.txt", "from disk"),
    ]);
    assert_eq!(server(&s.remote), expected);
    assert_eq!(s.disk.files(s.ws), expected);

    s.disk.delete(s.ws, "a");
    s.remote.delete("ws/b");
    idle(&s.engine).await;
    assert!(server(&s.remote).is_empty() && s.disk.files(s.ws).is_empty());
    assert!(s.remote.recycled().contains(&"from server".to_string()));
}

#[tokio::test(start_paused = true)]
async fn renames_move_without_transfer() {
    let s = setup().await;
    s.disk.write(s.ws, "dir/a", "content a");
    s.remote.put("ws/other/b", "content b");
    idle(&s.engine).await;
    let uploads = s.remote.uploads();

    s.disk.move_entry(s.ws, "dir", "moved");
    s.remote.move_entry("ws/other", "ws/elsewhere");
    idle(&s.engine).await;
    let expected = map(&[("elsewhere/b", "content b"), ("moved/a", "content a")]);
    assert_eq!(server(&s.remote), expected);
    assert_eq!(s.disk.files(s.ws), expected);
    assert_eq!((s.remote.uploads(), s.remote.deletes()), (uploads, 0));
}

#[tokio::test(start_paused = true)]
async fn the_office_save_pattern_is_one_upload() {
    let s = setup().await;
    s.disk.write(s.ws, "report.docx", "version one");
    idle(&s.engine).await;
    let uploads = s.remote.uploads();

    s.disk.write(s.ws, "new-content", "version two");
    s.disk.move_entry(s.ws, "report.docx", "old-content");
    s.disk.move_entry(s.ws, "new-content", "report.docx");
    s.disk.delete(s.ws, "old-content");
    idle(&s.engine).await;
    assert_eq!(server(&s.remote), map(&[("report.docx", "version two")]));
    assert_eq!((s.remote.uploads(), s.remote.deletes()), (uploads + 1, 0));
}

#[tokio::test(start_paused = true)]
async fn keeping_both_versions_of_a_conflict() {
    let s = setup().await;
    s.disk.write(s.ws, "a.txt", "base");
    idle(&s.engine).await;
    s.engine.pause(None).await.unwrap();
    s.disk.write(s.ws, "a.txt", "mine");
    s.remote.put("ws/a.txt", "theirs");
    tokio::time::sleep(Duration::from_secs(20)).await;
    s.engine.resume(None).await.unwrap();
    tokio::time::sleep(Duration::from_secs(20)).await;

    let conflicts = s.engine.status().borrow().conflicts.clone();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(s.disk.files(s.ws), map(&[("a.txt", "mine")]));
    assert_eq!(server(&s.remote), map(&[("a.txt", "theirs")]));

    s.engine
        .resolve_conflict(conflicts[0].id, Choice::KeepBoth, conflicts[0].detected_at)
        .await
        .unwrap();
    idle(&s.engine).await;
    let files = server(&s.remote);
    assert_eq!(files, s.disk.files(s.ws));
    assert_eq!(files.len(), 2);
    assert_eq!(files["a.txt"], "theirs");
    assert!(files.values().any(|v| v == "mine"));
}

#[tokio::test(start_paused = true)]
async fn a_broken_listing_or_a_revoked_right_deletes_nothing() {
    let s = setup().await;
    for i in 0..6 {
        s.remote.put(&format!("ws/f{i}"), "x");
    }
    idle(&s.engine).await;
    s.engine.shutdown().await;

    s.remote.set_broken_listing(true);
    let engine = start(&s.dir.path().join("db"), &s.remote, &s.disk).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(s.disk.files(s.ws).len(), 6);
    engine.shutdown().await;

    s.remote.set_broken_listing(false);
    s.remote.revoke("ws");
    let engine = start(&s.dir.path().join("db"), &s.remote, &s.disk).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    let state = engine.status().borrow().workspaces[0].state;
    assert_eq!(
        state,
        WorkspaceState::Halted {
            code: ErrorCode::WorkspaceForbidden
        }
    );
    assert_eq!(s.disk.files(s.ws).len(), 6);
    assert_eq!(s.remote.deletes(), 0);
}

#[tokio::test(start_paused = true)]
async fn offline_changes_arrive_later() {
    let s = setup().await;
    s.remote.set_offline(true);
    s.engine.set_connection(Connection::Offline);
    s.disk.write(s.ws, "a", "written offline");
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert!(server(&s.remote).is_empty());
    s.remote.set_offline(false);
    s.engine.set_connection(Connection::Online);
    idle(&s.engine).await;
    assert_eq!(server(&s.remote), map(&[("a", "written offline")]));
}

#[tokio::test(start_paused = true)]
async fn switching_modes_and_stopping_delete_nothing_on_the_server() {
    let s = setup().await;
    s.remote.put("ws/dir/a", "one");
    s.disk.write(s.ws, "b", "two");
    idle(&s.engine).await;
    let expected = server(&s.remote);

    let mirror = s.dir.path().join("mirror");
    s.engine
        .set_workspace_mode(s.ws, Mode::Mirror, Some(mirror))
        .await
        .unwrap();
    idle(&s.engine).await;
    assert_eq!(s.disk.files(s.ws), expected);
    s.engine
        .set_workspace_mode(s.ws, Mode::Stream, None)
        .await
        .unwrap();
    idle(&s.engine).await;
    assert_eq!(s.disk.files(s.ws), expected);

    s.engine.stop_workspace(s.ws, None).await.unwrap();
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(server(&s.remote), expected);
    assert_eq!(s.remote.deletes(), 0);
}

#[tokio::test(start_paused = true)]
async fn stopping_is_refused_while_something_is_not_uploaded() {
    let s = setup().await;
    s.engine.pause(None).await.unwrap();
    s.disk.write(s.ws, "a", "only here");
    let error = s.engine.stop_workspace(s.ws, None).await.unwrap_err();
    assert_eq!(error.code(), ErrorCode::PendingChanges);
    let copies = s.dir.path().join("copies");
    s.engine
        .stop_workspace(s.ws, Some(copies.clone()))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(copies.join("a")).unwrap(),
        "only here"
    );
}

/// Random edits on both sides while paused, then everything runs. Nothing that was written may
/// vanish, and both sides agree apart from conflicts.
#[tokio::test(start_paused = true)]
async fn random_edits_lose_nothing() {
    let paths = ["a", "b", "c", "d/e", "d/f", "g/h"];
    for seed in 1..6u64 {
        let s = setup().await;
        let mut state = seed;
        let mut random = move |n: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % n
        };
        for path in &paths[..4] {
            s.remote.put(&format!("ws/{path}"), &format!("base {path}"));
        }
        idle(&s.engine).await;
        s.engine.pause(None).await.unwrap();
        for step in 0..12 {
            let path = paths[random(paths.len() as u64) as usize];
            match random(4) {
                0 => s.disk.write(s.ws, path, &format!("disk {step}")),
                1 => s
                    .remote
                    .put(&format!("ws/{path}"), &format!("server {step}")),
                2 => s.disk.delete(s.ws, path),
                _ => s.remote.delete(&format!("ws/{path}")),
            }
        }
        let written: BTreeSet<String> = s
            .disk
            .files(s.ws)
            .into_values()
            .chain(server(&s.remote).into_values())
            .filter(|v| !v.starts_with("base"))
            .collect();
        s.engine.resume(None).await.unwrap();
        tokio::time::sleep(Duration::from_secs(120)).await;

        let (local, remote) = (s.disk.files(s.ws), server(&s.remote));
        for value in &written {
            assert!(
                local.values().chain(remote.values()).any(|v| v == value),
                "seed {seed}: {value:?} is gone"
            );
        }
        let conflicted: BTreeSet<String> = s
            .engine
            .status()
            .borrow()
            .conflicts
            .iter()
            .map(|c| c.path.to_string())
            .collect();
        for path in paths.iter().filter(|p| !conflicted.contains(**p)) {
            assert_eq!(local.get(*path), remote.get(*path), "seed {seed}: {path}");
        }
        s.engine.shutdown().await;
    }
}

/// Both sides change `a.txt` while paused.
async fn conflict(s: &Setup) -> i64 {
    s.disk.write(s.ws, "a.txt", "base");
    idle(&s.engine).await;
    s.engine.pause(None).await.unwrap();
    s.disk.write(s.ws, "a.txt", "mine");
    s.remote.put("ws/a.txt", "theirs");
    tokio::time::sleep(Duration::from_secs(20)).await;
    s.engine.resume(None).await.unwrap();
    tokio::time::sleep(Duration::from_secs(20)).await;
    s.engine.status().borrow().conflicts[0].id
}

fn seen(s: &Setup) -> i64 {
    s.engine.status().borrow().conflicts[0].detected_at
}

#[tokio::test(start_paused = true)]
async fn using_the_local_version_needs_the_server_version_that_was_seen() {
    let s = setup().await;
    let id = conflict(&s).await;
    s.remote.put("ws/a.txt", "theirs, newer");
    let error = s
        .engine
        .resolve_conflict(id, Choice::UseLocal, seen(&s))
        .await
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::ConflictChanged);
    idle(&s.engine).await;
    s.engine
        .resolve_conflict(id, Choice::UseLocal, seen(&s))
        .await
        .unwrap();
    idle(&s.engine).await;
    assert_eq!(server(&s.remote), map(&[("a.txt", "mine")]));
    assert!(s.engine.status().borrow().conflicts.is_empty());
}

#[tokio::test(start_paused = true)]
async fn using_the_server_version_keeps_the_local_one_in_the_trash() {
    let s = setup().await;
    let id = conflict(&s).await;
    s.engine
        .resolve_conflict(id, Choice::UseRemote, seen(&s))
        .await
        .unwrap();
    idle(&s.engine).await;
    assert_eq!(s.disk.files(s.ws), map(&[("a.txt", "theirs")]));
    assert!(s.disk.trash().contains(&"mine".to_string()));
}

#[tokio::test(start_paused = true)]
async fn a_file_changed_during_its_upload_is_uploaded_again() {
    let s = setup().await;
    let (disk, ws) = (s.disk.clone(), s.ws);
    s.remote
        .during_next_upload(move || disk.write(ws, "a", "second"));
    s.disk.write(s.ws, "a", "first");
    idle(&s.engine).await;
    assert_eq!(server(&s.remote), map(&[("a", "second")]));
    assert!(s.engine.status().borrow().conflicts.is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_interrupted_upload_continues_with_its_parts() {
    let s = setup().await;
    s.remote.break_next_upload();
    s.disk.write(s.ws, "a", "content");
    tokio::time::sleep(Duration::from_secs(10)).await;
    s.engine.set_connection(Connection::Online);
    idle(&s.engine).await;
    assert_eq!(server(&s.remote), map(&[("a", "content")]));
    assert_eq!(s.remote.resumed().map(|r| r.parts.len()), Some(1));
}

#[tokio::test(start_paused = true)]
async fn a_change_during_the_listing_is_not_lost() {
    let s = setup().await;
    s.engine.shutdown().await;
    let remote = s.remote.clone();
    s.remote
        .during_next_listing(move || remote.put("ws/late", "arrived during the listing"));
    let engine = start(&s.dir.path().join("db"), &s.remote, &s.disk).await;
    idle(&engine).await;
    assert_eq!(
        s.disk.files(s.ws),
        map(&[("late", "arrived during the listing")])
    );
}

#[tokio::test(start_paused = true)]
async fn a_failing_scan_deletes_nothing() {
    let s = setup().await;
    s.disk.write(s.ws, "a", "x");
    idle(&s.engine).await;
    s.engine.shutdown().await;
    s.disk.fail_next("scan");
    let engine = start(&s.dir.path().join("db"), &s.remote, &s.disk).await;
    idle(&engine).await;
    assert_eq!(server(&s.remote), map(&[("a", "x")]));
    assert_eq!(s.remote.deletes(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_failed_switch_is_rolled_back_and_a_failed_removal_finished() {
    for switching in [true, false] {
        let s = setup().await;
        s.disk.write(s.ws, "a", "x");
        idle(&s.engine).await;
        s.disk.fail_next("remove_workspace");
        let mirror = s.dir.path().join("mirror");
        let interrupted = match switching {
            true => {
                s.engine
                    .set_workspace_mode(s.ws, Mode::Mirror, Some(mirror))
                    .await
            }
            false => s.engine.stop_workspace(s.ws, None).await,
        };
        assert!(interrupted.is_err());
        s.engine.shutdown().await;

        let engine = start(&s.dir.path().join("db"), &s.remote, &s.disk).await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        let workspaces = engine.status().borrow().workspaces.clone();
        match switching {
            true => assert_eq!(workspaces[0].mode, Mode::Stream),
            false => assert!(workspaces.is_empty()),
        }
        assert_eq!(server(&s.remote), map(&[("a", "x")]));
        assert_eq!(s.remote.deletes(), 0);
        engine.shutdown().await;
    }
}
