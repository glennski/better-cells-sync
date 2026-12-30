use std::ops::Range;

use bytes::Bytes;
use cells_client::RemotePath;
use futures::stream::BoxStream;
use notify::event::{EventKind, ModifyKind, RenameMode};
use sync_core::Mode;

use super::*;

struct Content(&'static str);

#[async_trait]
impl ContentFetcher for Content {
    async fn fetch(
        &self,
        _: &RelPath,
        _: Option<Range<u64>>,
    ) -> Result<BoxStream<'static, Result<Bytes>>> {
        Ok(futures::stream::iter([Ok(Bytes::from_static(self.0.as_bytes()))]).boxed())
    }
}

const WS: WorkspaceId = WorkspaceId(7);

fn config(root: &Path, initialized: bool) -> WorkspaceConfig {
    WorkspaceConfig {
        id: WS,
        account_id: "a".into(),
        label: "w".into(),
        slug: "w".into(),
        mode: Mode::Mirror,
        local_root: root.to_path_buf(),
        readonly: false,
        initialized,
    }
}

async fn attached(root: &Path) -> (MirrorProvider, mpsc::Receiver<LocalEvent>) {
    let provider = MirrorProvider::new();
    let (sender, receiver) = mpsc::channel(100);
    provider
        .attach(&config(root, false), sender, Arc::new(Content("")))
        .await
        .unwrap();
    (provider, receiver)
}

fn path(value: &str) -> RelPath {
    RelPath::new(value).unwrap()
}

fn remote(name: &str, content: &str) -> RemoteNode {
    let mut hasher = BlockHasher::default();
    hasher.update(content.as_bytes());
    RemoteNode {
        uuid: "u".into(),
        path: RemotePath::new("w", path(name)),
        kind: NodeKind::File,
        size: content.len() as u64,
        mtime: 1_700_000_000,
        hash: Some(hasher.finish()),
        pending: false,
        readonly: false,
    }
}

#[tokio::test]
async fn downloads_replace_only_the_expected_version() {
    let dir = tempfile::tempdir().unwrap();
    let (provider, _events) = attached(dir.path()).await;
    let first = provider
        .apply_remote_file(WS, &remote("a/b", "one"), None, &Content("one"))
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(dir.path().join("a/b")).unwrap(), "one");

    // Changed between the examination and the replacement.
    fs::write(dir.path().join("a/b"), "edited by the user").unwrap();
    let refused = provider
        .apply_remote_file(
            WS,
            &remote("a/b", "two"),
            Some(&first.version),
            &Content("two"),
        )
        .await;
    assert!(matches!(refused, Err(Error::LocalChanged)));
    assert_eq!(
        fs::read_to_string(dir.path().join("a/b")).unwrap(),
        "edited by the user"
    );
    let refused = provider
        .apply_remote_file(WS, &remote("a/b", "two"), None, &Content("two"))
        .await;
    assert!(matches!(refused, Err(Error::LocalChanged)));

    let current = provider.stat(WS, &path("a/b")).await.unwrap().unwrap();
    provider
        .apply_remote_file(
            WS,
            &remote("a/b", "two"),
            Some(&current.version),
            &Content("two"),
        )
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(dir.path().join("a/b")).unwrap(), "two");
    // Nothing is left over from downloads.
    assert_eq!(fs::read_dir(dir.path().join(TEMP_DIR)).unwrap().count(), 1);
}

#[tokio::test]
async fn wrong_content_is_never_installed() {
    let dir = tempfile::tempdir().unwrap();
    let (provider, _events) = attached(dir.path()).await;
    let result = provider
        .apply_remote_file(WS, &remote("a", "abc"), None, &Content("xyz"))
        .await;
    assert!(result.is_err());
    assert!(!dir.path().join("a").exists());
}

#[tokio::test]
async fn a_folder_without_marker_is_missing_not_empty() {
    let dir = tempfile::tempdir().unwrap();
    let (provider, _events) = attached(dir.path()).await;
    fs::remove_dir_all(dir.path().join(TEMP_DIR)).unwrap();
    assert_eq!(
        provider.scan(WS).await.unwrap_err().code(),
        ErrorCode::LocalRootMissing
    );
    assert_eq!(
        provider.stat(WS, &path("a")).await.unwrap_err().code(),
        ErrorCode::LocalRootMissing
    );
    let (sender, _receiver) = mpsc::channel(1);
    let again = MirrorProvider::new()
        .attach(&config(dir.path(), true), sender, Arc::new(Content("")))
        .await;
    assert_eq!(again.unwrap_err().code(), ErrorCode::LocalRootMissing);
}

#[tokio::test]
async fn long_paths_work() {
    let dir = tempfile::tempdir().unwrap();
    let (provider, _events) = attached(dir.path()).await;
    let long = format!("{}/{}/file", "d".repeat(200), "e".repeat(200));
    provider
        .apply_remote_file(WS, &remote(&long, "x"), None, &Content("x"))
        .await
        .unwrap();
    assert!(provider.stat(WS, &path(&long)).await.unwrap().is_some());
    assert_eq!(provider.scan(WS).await.unwrap().len(), 3);
}

#[tokio::test]
async fn folders_with_new_content_are_not_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (provider, _events) = attached(dir.path()).await;
    fs::create_dir(dir.path().join("d")).unwrap();
    fs::write(dir.path().join("d/new"), "x").unwrap();
    assert!(matches!(
        provider.remove(WS, &path("d"), None).await,
        Err(Error::LocalChanged)
    ));
}

#[test]
fn notifications_become_events() {
    let root = Path::new("/r");
    let p = |s: &str| PathBuf::from(s);
    let file = |_: &Path| Some(false);
    let gone = |_: &Path| None;
    let rename = EventKind::Modify(ModifyKind::Name(RenameMode::Both));
    assert_eq!(
        watch::translate(root, rename, &[p("/r/a"), p("/r/b")], file),
        [LocalEvent::Renamed {
            from: path("a"),
            to: path("b")
        }]
    );
    assert_eq!(
        watch::translate(root, rename, &[p("/r/a"), p("/elsewhere")], file),
        [LocalEvent::Removed(path("a"))]
    );
    let created = EventKind::Create(notify::event::CreateKind::Any);
    assert_eq!(
        watch::translate(root, created, &[p("/r/d")], |_| Some(true)),
        [LocalEvent::Changed(path("d")), LocalEvent::Rescan]
    );
    assert!(watch::translate(root, created, &[p("/r/.better-cells-tmp/x")], file).is_empty());
    let removed = EventKind::Remove(notify::event::RemoveKind::Any);
    assert_eq!(
        watch::translate(root, removed, &[p("/r")], gone),
        [LocalEvent::Lost(ErrorCode::LocalRootMissing)]
    );
}
