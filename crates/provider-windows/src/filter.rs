//! The callbacks of Windows. They run on threads of the system, not of the runtime.
//!
//! Every request gets an answer: success, or an error that reaches the program that asked.
//! `cloud-filter` turns a panic in a callback into a failed request.

use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use bytes::BytesMut;
use cells_client::RelPath;
use cloud_filter::error::{CResult, CloudErrorKind};
use cloud_filter::filter::{Request, StateWatchEvent, SyncFilter, info, ticket};
use cloud_filter::utility::WriteAt;
use futures::StreamExt;
use sync_core::names::is_ignored;
use sync_core::{Error, ErrorCode, LocalEvent, Result};

use crate::entry::{self, cf_error};
use crate::{Found, Message, Shared};

/// Windows wants ranges that start and end on this boundary, except at the end of the file.
const ALIGNMENT: u64 = 4096;
/// Bytes handed to Windows at once.
const CHUNK: usize = 1024 * 1024;

/// The part of a file to load for a request for `required`.
pub(crate) fn aligned(required: Range<u64>, size: u64) -> Range<u64> {
    let start = required.start.min(size) / ALIGNMENT * ALIGNMENT;
    // A length of -1 means "to the end" and leaves a meaningless upper bound.
    let end = if required.end <= required.start || required.end > size {
        size
    } else {
        required.end.div_ceil(ALIGNMENT) * ALIGNMENT
    };
    start..end.min(size)
}

pub(crate) struct Filter(pub Arc<Shared>);

/// Our own changes must not be refused or reported as actions of the user.
fn own(request: &Request) -> bool {
    request
        .process()
        .is_some_and(|p| p.id() == std::process::id())
}

fn failure(error: &Error) -> CloudErrorKind {
    match error.code() {
        ErrorCode::Offline => CloudErrorKind::NetworkUnavailable,
        ErrorCode::AuthRequired | ErrorCode::UntrustedCertificate => {
            CloudErrorKind::AuthenticationFailed
        }
        _ => CloudErrorKind::Unsuccessful,
    }
}

async fn transfer(found: &Found, range: Range<u64>, ticket: &ticket::FetchData) -> Result<()> {
    let mut stream = found
        .workspace
        .fetch
        .fetch(&found.rel, Some(range.clone()))
        .await?;
    let mut buffer = BytesMut::with_capacity(CHUNK);
    let mut offset = range.start;
    loop {
        let chunk = stream.next().await.transpose()?;
        let last = chunk.is_none();
        if let Some(chunk) = chunk {
            buffer.extend_from_slice(&chunk);
        }
        while buffer.len() >= CHUNK || (last && !buffer.is_empty()) {
            let block = buffer.split_to(buffer.len().min(CHUNK));
            if offset + block.len() as u64 > range.end {
                return Err(Error::internal("the server sent too much"));
            }
            ticket.write_at(&block, offset).map_err(cf_error)?;
            offset += block.len() as u64;
            // Also restarts the time limit of Windows.
            let _ = ticket.report_progress(range.end - range.start, offset - range.start);
        }
        if last {
            break;
        }
    }
    if offset == range.end {
        Ok(())
    } else {
        Err(Error::internal("the download ended early"))
    }
}

impl SyncFilter for Filter {
    fn fetch_data(
        &self,
        request: Request,
        ticket: ticket::FetchData,
        info: info::FetchData,
    ) -> CResult<()> {
        let path = request.path();
        let Some(found) = self.0.find(&path) else {
            return Err(CloudErrorKind::NotUnderSyncRoot);
        };
        // Before the first byte: afterwards the file must not count as "to be freed".
        self.0.post(Message::Opening(path));
        let range = aligned(info.required_file_range(), request.file_size());
        if range.is_empty() {
            return Err(CloudErrorKind::InvalidRequest);
        }
        let file = request.file_id();
        let cancel = self.0.start_download(file, range.clone());
        let result = self.0.runtime.block_on(async {
            tokio::select! {
                // Windows has already given up on a cancelled request.
                _ = cancel.cancelled() => Ok(()),
                result = transfer(&found, range.clone(), &ticket) => result,
            }
        });
        self.0.end_download(file, &range);
        result.map_err(|e| {
            tracing::warn!("loading a file failed: {e}");
            failure(&e)
        })
    }

    fn cancel_fetch_data(&self, request: Request, info: info::CancelFetchData) {
        self.0
            .cancel_downloads(request.file_id(), &info.file_range());
    }

    fn dehydrate(
        &self,
        request: Request,
        ticket: ticket::Dehydrate,
        _info: info::Dehydrate,
    ) -> CResult<()> {
        match entry::read(&request.path()) {
            Ok(Some(e)) if e.in_sync == Some(true) => {
                ticket.pass().map_err(|_| CloudErrorKind::Unsuccessful)
            }
            _ => Err(CloudErrorKind::NotInSync),
        }
    }

    fn delete(&self, request: Request, ticket: ticket::Delete, _info: info::Delete) -> CResult<()> {
        if !own(&request)
            && let Some(found) = self.0.find(&request.path())
            // The folder of a workspace is removed in the application, not in Explorer.
            && (found.rel.is_root() || protected(&found, &request.path()))
        {
            return Err(CloudErrorKind::AccessDenied);
        }
        ticket.pass().map_err(|_| CloudErrorKind::Unsuccessful)
    }

    fn deleted(&self, request: Request, _info: info::Deleted) {
        if !own(&request)
            && let Some(found) = self.0.find(&request.path())
            && !found.rel.is_root()
        {
            self.0
                .post(Message::Event(found.id, LocalEvent::Removed(found.rel)));
        }
    }

    fn rename(&self, request: Request, ticket: ticket::Rename, info: info::Rename) -> CResult<()> {
        if !own(&request)
            && let Some(source) = self.0.find(&request.path())
        {
            if source.rel.is_root() || protected(&source, &request.path()) {
                return Err(CloudErrorKind::AccessDenied);
            }
            // Content that is not here cannot be uploaded to another workspace.
            if self
                .0
                .find(&info.target_path())
                .is_some_and(|target| target.id != source.id)
                && entry::has_missing_content(&request.path()).unwrap_or(true)
            {
                return Err(CloudErrorKind::NotSupported);
            }
        }
        ticket.pass().map_err(|_| CloudErrorKind::Unsuccessful)
    }

    fn renamed(&self, request: Request, info: info::Renamed) {
        if own(&request) {
            return;
        }
        let target = request.path();
        let from = self
            .0
            .find(&info.source_path())
            .filter(|f| !f.rel.is_root());
        let to = self.0.find(&target).filter(|f| !f.rel.is_root());
        match (from, to) {
            (Some(from), Some(to)) if from.id == to.id => {
                self.0.post(Message::Event(
                    from.id,
                    LocalEvent::Renamed {
                        from: from.rel,
                        to: to.rel,
                    },
                ));
            }
            (from, to) => {
                let moved_between = from.is_some() && to.is_some();
                if let Some(from) = from {
                    self.0
                        .post(Message::Event(from.id, LocalEvent::Removed(from.rel)));
                }
                if let Some(to) = to {
                    if moved_between {
                        self.0.post(Message::Unsync(target));
                    }
                    self.0
                        .post(Message::Event(to.id, LocalEvent::Changed(to.rel)));
                }
            }
        }
    }

    fn closed(&self, request: Request, info: info::Closed) {
        if !own(&request) && !info.deleted() {
            self.0.post(Message::Changed(vec![request.path()]));
        }
    }

    fn state_changed(&self, event: StateWatchEvent) {
        match event {
            StateWatchEvent::Changed(paths) => self.0.post(Message::Changed(paths)),
            StateWatchEvent::Stopped(e) => {
                tracing::warn!("watching the folder stopped: {e}");
                self.0.post(Message::Reconnect);
            }
        }
    }
}

/// In a read-only workspace what came from the server stays where it is.
fn protected(found: &Found, path: &Path) -> bool {
    found.workspace.readonly
        && !ignored(&found.rel)
        && entry::read(path).is_ok_and(|e| e.is_some_and(|e| e.in_sync.is_some()))
}

fn ignored(rel: &RelPath) -> bool {
    !rel.is_root() && is_ignored(rel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_aligned_and_stay_in_the_file() {
        assert_eq!(aligned(0..100, 100), 0..100);
        assert_eq!(aligned(5000..6000, 100_000), 4096..8192);
        assert_eq!(aligned(4096..8192, 100_000), 4096..8192);
        assert_eq!(aligned(98_000..100_000, 100_000), 94_208..100_000);
        assert_eq!(aligned(0..u64::MAX, 10), 0..10);
        let to_the_end = Range {
            start: 8192,
            end: 8191,
        };
        assert_eq!(aligned(to_the_end, 10_000), 8192..10_000);
        assert!(aligned(0..0, 0).is_empty());
    }
}
