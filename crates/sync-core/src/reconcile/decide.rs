//! The decision table of architecture section 5, without any input or output.

use cells_client::{BlockHash, NodeKind, RemoteNode};

use crate::store::BaseNode;

/// The local entry, already compared with the base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalState {
    pub kind: NodeKind,
    /// Its content differs from the base. Folders never change.
    pub changed: bool,
    pub hash: Option<BlockHash>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Nothing,
    /// Both sides already agree: only record it.
    Adopt,
    ApplyRemote,
    Upload,
    CreateRemoteFolder,
    CreateLocalFolder,
    DeleteRemote,
    DeleteLocal,
    ForgetBase,
    Conflict,
    /// The workspace is read-only; nothing is written to the server and the local entry stays.
    Blocked,
    /// The server is still indexing: look again later.
    Wait,
}

pub fn remote_changed(base: &BaseNode, remote: &RemoteNode) -> bool {
    if remote.kind != base.kind {
        return true;
    }
    if remote.kind == NodeKind::Folder {
        return false;
    }
    match (remote.hash, base.hash) {
        (Some(now), Some(then)) => now != then,
        // Without a hash, size and upload time of the server are all there is.
        _ => remote.size != base.size || remote.mtime != base.remote_mtime,
    }
}

fn same_content(local: &LocalState, remote: &RemoteNode) -> bool {
    local.kind == remote.kind
        && (local.kind == NodeKind::Folder || (local.hash.is_some() && local.hash == remote.hash))
}

pub fn decide(
    base: Option<&BaseNode>,
    local: Option<&LocalState>,
    remote: Option<&RemoteNode>,
    readonly: bool,
) -> Decision {
    use Decision as D;
    if remote.is_some_and(|r| r.pending) {
        return D::Wait;
    }
    // A file on one side and a folder on the other is always a conflict.
    if let (Some(l), Some(r)) = (local, remote)
        && l.kind != r.kind
    {
        return D::Conflict;
    }
    let create_remote = |kind| match kind {
        NodeKind::File => D::Upload,
        NodeKind::Folder => D::CreateRemoteFolder,
    };
    let create_local = |kind| match kind {
        NodeKind::File => D::ApplyRemote,
        NodeKind::Folder => D::CreateLocalFolder,
    };

    let decision = match (base, local, remote) {
        (Some(b), Some(l), Some(r)) => match (l.changed, remote_changed(b, r)) {
            // | yes | same    | same    | nothing
            (false, false) => D::Nothing,
            // | yes | same    | changed | apply remote
            (false, true) => create_local(r.kind),
            // | yes | changed | same    | upload
            (true, false) => D::Upload,
            // | yes | changed | changed | same hash: adopt; otherwise conflict
            (true, true) if same_content(l, r) => D::Adopt,
            (true, true) => D::Conflict,
        },
        // | yes | missing | same    | delete on server
        // | yes | missing | changed | apply remote: the edit wins
        (Some(b), None, Some(r)) if remote_changed(b, r) => create_local(r.kind),
        (Some(_), None, Some(_)) => D::DeleteRemote,
        // | yes | same    | missing | remove locally
        // | yes | changed | missing | upload: the edit wins
        (Some(b), Some(l), None) if l.changed || l.kind != b.kind => create_remote(l.kind),
        (Some(_), Some(_), None) => D::DeleteLocal,
        // | yes | missing | missing | forget base
        (Some(_), None, None) => D::ForgetBase,
        // | no  | yes     | missing | upload or create folder
        (None, Some(l), None) => create_remote(l.kind),
        // | no  | missing | yes     | apply remote or create folder
        (None, None, Some(r)) => create_local(r.kind),
        // | no  | yes     | yes     | adopt equal entries; otherwise conflict
        (None, Some(l), Some(r)) if same_content(l, r) => D::Adopt,
        (None, Some(_), Some(_)) => D::Conflict,
        (None, None, None) => D::Nothing,
    };

    match decision {
        D::Upload | D::CreateRemoteFolder | D::DeleteRemote if readonly => D::Blocked,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use cells_client::{BlockHasher, RelPath, RemotePath};

    use super::*;

    fn hash(content: &str) -> BlockHash {
        let mut hasher = BlockHasher::default();
        hasher.update(content.as_bytes());
        hasher.finish()
    }

    fn base(content: &str) -> BaseNode {
        BaseNode {
            path: RelPath::new("a").unwrap(),
            kind: NodeKind::File,
            uuid: "u".into(),
            size: 1,
            hash: Some(hash(content)),
            remote_mtime: 0,
            local: None,
        }
    }

    fn local(content: &str, changed: bool) -> LocalState {
        LocalState {
            kind: NodeKind::File,
            changed,
            hash: Some(hash(content)),
        }
    }

    fn remote(content: &str) -> RemoteNode {
        RemoteNode {
            uuid: "u".into(),
            path: RemotePath::new("ws", RelPath::new("a").unwrap()),
            kind: NodeKind::File,
            size: 1,
            mtime: 0,
            hash: Some(hash(content)),
            pending: false,
            readonly: false,
        }
    }

    fn run(b: Option<&str>, l: Option<(&str, bool)>, r: Option<&str>) -> Decision {
        let (b, l, r) = (b.map(base), l.map(|(c, ch)| local(c, ch)), r.map(remote));
        decide(b.as_ref(), l.as_ref(), r.as_ref(), false)
    }

    macro_rules! row {
        ($name:ident, $b:expr, $l:expr, $r:expr, $expected:ident) => {
            #[test]
            fn $name() {
                assert_eq!(run($b, $l, $r), Decision::$expected);
            }
        };
    }

    row!(
        unchanged_on_both_sides,
        Some("1"),
        Some(("1", false)),
        Some("1"),
        Nothing
    );
    row!(
        changed_on_the_server,
        Some("1"),
        Some(("1", false)),
        Some("2"),
        ApplyRemote
    );
    row!(
        changed_locally,
        Some("1"),
        Some(("2", true)),
        Some("1"),
        Upload
    );
    row!(
        changed_alike_on_both_sides,
        Some("1"),
        Some(("2", true)),
        Some("2"),
        Adopt
    );
    row!(
        changed_differently,
        Some("1"),
        Some(("2", true)),
        Some("3"),
        Conflict
    );
    row!(deleted_locally, Some("1"), None, Some("1"), DeleteRemote);
    row!(
        deleted_locally_but_edited_on_the_server,
        Some("1"),
        None,
        Some("2"),
        ApplyRemote
    );
    row!(
        deleted_on_the_server,
        Some("1"),
        Some(("1", false)),
        None,
        DeleteLocal
    );
    row!(
        deleted_on_the_server_but_edited_locally,
        Some("1"),
        Some(("2", true)),
        None,
        Upload
    );
    row!(deleted_on_both_sides, Some("1"), None, None, ForgetBase);
    row!(new_locally, None, Some(("1", true)), None, Upload);
    row!(new_on_the_server, None, None, Some("1"), ApplyRemote);
    row!(
        equal_entries_without_base,
        None,
        Some(("1", true)),
        Some("1"),
        Adopt
    );
    row!(
        different_entries_without_base,
        None,
        Some(("1", true)),
        Some("2"),
        Conflict
    );

    #[test]
    fn read_only_never_writes_to_the_server() {
        for (b, l) in [(Some("1"), Some(("2", true))), (None, Some(("1", true)))] {
            let (b, l) = (b.map(base), l.map(|(c, ch)| local(c, ch)));
            let r = b.as_ref().map(|_| remote("1"));
            assert_eq!(
                decide(b.as_ref(), l.as_ref(), r.as_ref(), true),
                Decision::Blocked
            );
        }
        assert_eq!(
            decide(Some(&base("1")), None, Some(&remote("1")), true),
            Decision::Blocked
        );
    }

    #[test]
    fn file_against_folder_is_a_conflict() {
        let mut folder = remote("1");
        folder.kind = NodeKind::Folder;
        assert_eq!(
            decide(
                Some(&base("1")),
                Some(&local("1", false)),
                Some(&folder),
                false
            ),
            Decision::Conflict
        );
    }

    #[test]
    fn indexing_on_the_server_is_waited_for() {
        let mut pending = remote("1");
        pending.pending = true;
        assert_eq!(
            decide(Some(&base("1")), None, Some(&pending), false),
            Decision::Wait
        );
    }
}
