use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use futures::stream::BoxStream;
use futures::{StreamExt, TryStreamExt};
use reqwest::{Method, Response, StatusCode};

use super::sign::{encode, object_path, signed_headers};
use crate::client::CellsClient;
use crate::http::body_limited;
use crate::{BlockHash, CellsError, NodeKind, RateLimiter, RemoteNode, RemotePath, Result};

const MIB: u64 = 1024 * 1024;
const SINGLE_PUT_LIMIT: u64 = 50 * MIB;
const PART_SIZE: u64 = 50 * MIB;
const MAX_PARTS: u64 = 8000;
const CHUNK: usize = 64 * 1024;
/// An upload that makes no progress for this long counts as a lost connection.
const STALL: Duration = Duration::from_secs(180);

/// Called with the number of bytes transferred so far.
pub type ProgressFn = dyn Fn(u64) + Send + Sync;
/// Called after every finished part, so the caller can store the state.
pub type StateFn = dyn Fn(&MultipartState) + Send + Sync;

/// Enough to continue a multipart upload.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MultipartState {
    pub upload_id: String,
    pub part_size: u64,
    /// Part number and storage tag.
    pub parts: Vec<(u32, String)>,
}

type Opener = dyn Fn(u64) -> std::io::Result<Box<dyn Read + Send>> + Send + Sync;

/// Content that can be read from any offset, also several times at once.
#[derive(Clone)]
pub struct UploadSource {
    pub size: u64,
    /// Block hash of the content, to recognize the finished file on the server.
    pub hash: Option<BlockHash>,
    open: Arc<Opener>,
}

impl UploadSource {
    pub fn new(
        size: u64,
        open: impl Fn(u64) -> std::io::Result<Box<dyn Read + Send>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            size,
            hash: None,
            open: Arc::new(open),
        }
    }

    pub fn from_file(path: PathBuf, size: u64) -> Self {
        Self::new(size, move |offset| {
            let mut file = std::fs::File::open(&path)?;
            file.seek(SeekFrom::Start(offset))?;
            Ok(Box::new(file))
        })
    }

    pub fn from_bytes(data: Bytes) -> Self {
        Self::new(data.len() as u64, move |offset| {
            let start = usize::try_from(offset)
                .unwrap_or(usize::MAX)
                .min(data.len());
            Ok(Box::new(std::io::Cursor::new(data.slice(start..))))
        })
    }

    /// Reads the content from `offset`. Blocks.
    pub fn reader(&self, offset: u64) -> std::io::Result<Box<dyn Read + Send>> {
        (self.open)(offset)
    }

    pub fn with_hash(mut self, hash: BlockHash) -> Self {
        self.hash = Some(hash);
        self
    }
}

#[derive(Clone)]
struct Progress {
    done: Arc<AtomicU64>,
    report: Arc<ProgressFn>,
    limiter: Arc<RateLimiter>,
    last: Arc<Mutex<tokio::time::Instant>>,
}

impl Progress {
    fn add(&self, bytes: u64) {
        let total = self.done.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if let Ok(mut last) = self.last.lock() {
            *last = tokio::time::Instant::now();
        }
        (self.report)(total);
    }

    fn set(&self, total: u64) {
        self.done.store(total, Ordering::Relaxed);
        (self.report)(total);
    }

    async fn stalled(&self) {
        loop {
            let idle = self.last.lock().map(|l| l.elapsed()).unwrap_or_default();
            if idle >= STALL {
                return;
            }
            tokio::time::sleep(STALL - idle).await;
        }
    }
}

fn file_changed() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "file changed while being uploaded",
    )
}

/// A request body that reads `len` bytes at `offset` in chunks.
fn body(source: &UploadSource, offset: u64, len: u64, progress: Progress) -> reqwest::Body {
    let open = source.open.clone();
    let state = (None::<Box<dyn Read + Send>>, len);
    let stream = futures::stream::try_unfold(state, move |(reader, left)| {
        let (open, progress) = (open.clone(), progress.clone());
        async move {
            if left == 0 {
                return Ok::<_, std::io::Error>(None);
            }
            let want = left.min(CHUNK as u64) as usize;
            progress.limiter.acquire(want).await;
            let (reader, chunk) = tokio::task::spawn_blocking(move || {
                let mut reader = match reader {
                    Some(reader) => reader,
                    None => open(offset)?,
                };
                let mut chunk = vec![0u8; want];
                reader.read_exact(&mut chunk).map_err(|e| match e.kind() {
                    std::io::ErrorKind::UnexpectedEof => file_changed(),
                    _ => e,
                })?;
                Ok::<_, std::io::Error>((reader, chunk))
            })
            .await
            .map_err(std::io::Error::other)??;
            progress.add(want as u64);
            Ok(Some((
                Bytes::from(chunk),
                (Some(reader), left - want as u64),
            )))
        }
    });
    reqwest::Body::wrap_stream(stream)
}

/// 50 MiB, or the smallest multiple of 10 MiB that stays within the part limit.
fn part_size(size: u64) -> u64 {
    if size.div_ceil(PART_SIZE) <= MAX_PARTS {
        return PART_SIZE;
    }
    size.div_ceil(MAX_PARTS).div_ceil(10 * MIB) * 10 * MIB
}

fn xml_value<'a>(body: &'a str, tag: &str) -> Option<&'a str> {
    let start = body.find(&format!("<{tag}>"))? + tag.len() + 2;
    let end = body[start..].find(&format!("</{tag}>"))?;
    Some(&body[start..start + end])
}

fn s3_error(status: StatusCode, body: &str) -> CellsError {
    match xml_value(body, "Code") {
        Some("NoSuchUpload" | "NoSuchKey") => CellsError::NotFound,
        Some("AccessDenied") => CellsError::Forbidden,
        _ => CellsError::from_status(status.as_u16(), body),
    }
}

impl CellsClient {
    /// Signs and sends. `build` creates headers and body and may run twice.
    async fn s3(
        &self,
        method: Method,
        url: String,
        headers: &[(&str, &str)],
        build: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    ) -> Result<Response> {
        let uuid = self.client_uuid.to_string();
        let mut retried = false;
        loop {
            let token = self.tokens.access_token().await?;
            let mut all = vec![("X-Pydio-Client-Uuid", uuid.as_str())];
            all.extend_from_slice(headers);
            let signed = signed_headers(
                method.as_str(),
                &url,
                &all,
                token.expose(),
                SystemTime::now(),
            )?;
            let mut request = self.http.request(method.clone(), url.as_str());
            for (name, value) in all.iter().map(|(n, v)| (*n, *v)) {
                request = request.header(name, value);
            }
            for (name, value) in &signed {
                request = request.header(name.as_str(), value.as_str());
            }
            let response = build(request).send().await?;
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            let text =
                String::from_utf8_lossy(&body_limited(response, 1 << 20).await?).into_owned();
            let expired = status == StatusCode::UNAUTHORIZED
                || matches!(
                    xml_value(&text, "Code"),
                    Some("InvalidAccessKeyId" | "ExpiredToken")
                );
            if expired && !retried {
                self.tokens.invalidate(&token).await;
                retried = true;
                continue;
            }
            return Err(if expired {
                CellsError::AuthRequired
            } else {
                s3_error(status, &text)
            });
        }
    }

    fn object_url(&self, path: &RemotePath) -> String {
        self.url.join(&object_path(path))
    }

    /// The whole file, or the given byte range.
    pub async fn download(
        &self,
        path: &RemotePath,
        range: Option<Range<u64>>,
        limiter: Arc<RateLimiter>,
    ) -> Result<BoxStream<'static, Result<Bytes>>> {
        let header = match &range {
            Some(r) if r.is_empty() => return Ok(futures::stream::empty().boxed()),
            Some(r) => Some(format!("bytes={}-{}", r.start, r.end - 1)),
            None => None,
        };
        let headers: Vec<(&str, &str)> = header.iter().map(|v| ("range", v.as_str())).collect();
        let response = tokio::time::timeout(
            Duration::from_secs(60),
            self.s3(Method::GET, self.object_url(path), &headers, |r| r),
        )
        .await
        .map_err(|_| CellsError::Offline("timeout".into()))??;

        let expected_status = if range.is_some() {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        };
        if response.status() != expected_status {
            return Err(CellsError::server(
                "download",
                format!("unexpected status {}", response.status()),
            ));
        }
        let expected = response.content_length().or(range.map(|r| r.end - r.start));

        let state = (response.bytes_stream().boxed(), 0u64, limiter);
        Ok(
            futures::stream::try_unfold(state, move |(mut stream, received, limiter)| async move {
                let next = tokio::time::timeout(Duration::from_secs(120), stream.next())
                    .await
                    .map_err(|_| CellsError::Offline("timeout".into()))?;
                match next {
                    Some(chunk) => {
                        let chunk = chunk?;
                        limiter.acquire(chunk.len()).await;
                        let received = received + chunk.len() as u64;
                        Ok(Some((chunk, (stream, received, limiter))))
                    }
                    None if expected.is_some_and(|e| e != received) => {
                        Err(CellsError::Offline("download ended early".into()))
                    }
                    None => Ok(None),
                }
            })
            .boxed(),
        )
    }

    /// Uploads and returns the file as the server now knows it.
    ///
    /// Dropping the future cancels; `on_state` reported what is needed to resume.
    pub async fn upload(
        &self,
        path: &RemotePath,
        source: UploadSource,
        resume: Option<MultipartState>,
        limiter: Arc<RateLimiter>,
        on_progress: Arc<ProgressFn>,
        on_state: Arc<StateFn>,
    ) -> Result<RemoteNode> {
        let progress = Progress {
            done: Arc::new(AtomicU64::new(0)),
            report: on_progress,
            limiter,
            last: Arc::new(Mutex::new(tokio::time::Instant::now())),
        };
        let url = self.object_url(path);
        let transfer = async {
            if source.size <= SINGLE_PUT_LIMIT {
                return self.put(&url, &source, &progress).await;
            }
            let part = part_size(source.size);
            let resume = match resume {
                Some(state) if state.part_size == part => Some(state),
                Some(state) => {
                    self.abort(&url, &state.upload_id).await;
                    None
                }
                None => None,
            };
            match self
                .multipart(&url, &source, resume, part, &progress, &on_state)
                .await
            {
                // The server forgot the upload or could not assemble it: start over once.
                Err(CellsError::NotFound) | Ok(Some(_)) => {
                    progress.set(0);
                    match self
                        .multipart(&url, &source, None, part, &progress, &on_state)
                        .await?
                    {
                        Some(error) => Err(error),
                        None => Ok(()),
                    }
                }
                Ok(None) => Ok(()),
                Err(e) => Err(e),
            }
        };
        tokio::select! {
            result = transfer => result?,
            () = progress.stalled() => return Err(CellsError::Offline("upload stalled".into())),
        }
        self.wait_for_node(path, source.size, source.hash).await
    }

    async fn put(&self, url: &str, source: &UploadSource, progress: &Progress) -> Result<()> {
        let size = source.size;
        self.s3(Method::PUT, url.to_string(), &[], |request| {
            progress.set(0);
            request
                .header(reqwest::header::CONTENT_LENGTH, size)
                .body(body(source, 0, size, progress.clone()))
        })
        .await?;
        Ok(())
    }

    async fn abort(&self, url: &str, upload_id: &str) {
        let url = format!("{url}?uploadId={}", encode(upload_id));
        // Best effort, the server drops unfinished uploads on its own.
        let _ = self
            .s3(Method::DELETE, url, &[], |r| {
                r.timeout(Duration::from_secs(30))
            })
            .await;
    }

    /// `Ok(Some(error))`: all parts arrived, but the server could not assemble them.
    async fn multipart(
        &self,
        url: &str,
        source: &UploadSource,
        resume: Option<MultipartState>,
        part_size: u64,
        progress: &Progress,
        on_state: &Arc<StateFn>,
    ) -> Result<Option<CellsError>> {
        let state = match resume {
            Some(state) => state,
            None => {
                let response = self
                    .s3(Method::POST, format!("{url}?uploads="), &[], |r| {
                        r.timeout(Duration::from_secs(60))
                    })
                    .await?;
                let text =
                    String::from_utf8_lossy(&body_limited(response, 1 << 20).await?).into_owned();
                let upload_id = xml_value(&text, "UploadId")
                    .ok_or_else(|| CellsError::server("upload", "no upload id"))?;
                let upload_id = quick_xml::escape::unescape(upload_id)
                    .map_err(|_| CellsError::server("upload", "unreadable upload id"))?
                    .into_owned();
                MultipartState {
                    upload_id,
                    part_size,
                    parts: Vec::new(),
                }
            }
        };
        on_state(&state);

        let count = source.size.div_ceil(part_size) as u32;
        let length = |number: u32| part_size.min(source.size - u64::from(number - 1) * part_size);
        let have: Vec<u32> = state.parts.iter().map(|(n, _)| *n).collect();
        progress.set(
            have.iter()
                .filter(|n| **n <= count)
                .map(|n| length(*n))
                .sum(),
        );

        let upload_id = encode(&state.upload_id);
        let state = Mutex::new(state);
        let missing = (1..=count).filter(|n| !have.contains(n));
        futures::stream::iter(missing)
            .map(|number| {
                let url = format!("{url}?partNumber={number}&uploadId={upload_id}");
                let (offset, len) = (u64::from(number - 1) * part_size, length(number));
                let state = &state;
                async move {
                    let response = self
                        .s3(Method::PUT, url, &[], |request| {
                            request
                                .header(reqwest::header::CONTENT_LENGTH, len)
                                .body(body(source, offset, len, progress.clone()))
                        })
                        .await?;
                    let tag = response
                        .headers()
                        .get(reqwest::header::ETAG)
                        .and_then(|v| v.to_str().ok())
                        .ok_or_else(|| CellsError::server("upload", "part without tag"))?
                        .to_string();
                    let snapshot = state.lock().ok().map(|mut s| {
                        s.parts.push((number, tag));
                        s.clone()
                    });
                    if let Some(snapshot) = snapshot {
                        on_state(&snapshot);
                    }
                    Ok::<_, CellsError>(())
                }
            })
            .buffer_unordered(2)
            .try_collect::<Vec<()>>()
            .await?;

        let mut state = state
            .into_inner()
            .map_err(|_| CellsError::server("internal", "upload state poisoned"))?;
        state.parts.sort_unstable_by_key(|(n, _)| *n);
        state.parts.retain(|(n, _)| *n <= count);
        let xml = complete_body(&state.parts);
        let complete_url = format!("{url}?uploadId={upload_id}");
        let response = self
            .s3(Method::POST, complete_url, &[], |r| {
                r.body(xml.clone()).timeout(Duration::from_secs(600))
            })
            .await;
        let failure = match response {
            Ok(response) => {
                let text =
                    String::from_utf8_lossy(&body_limited(response, 1 << 20).await?).into_owned();
                // This call can answer 200 with an error document.
                if text.contains("CompleteMultipartUploadResult") {
                    return Ok(None);
                }
                s3_error(StatusCode::INTERNAL_SERVER_ERROR, &text)
            }
            Err(e @ (CellsError::NotFound | CellsError::Server { .. })) => e,
            Err(e) => return Err(e),
        };
        self.abort(url, &state.upload_id).await;
        Ok(Some(failure))
    }

    /// Waits up to 30 s until the server has indexed the new content.
    async fn wait_for_node(
        &self,
        path: &RemotePath,
        size: u64,
        hash: Option<BlockHash>,
    ) -> Result<RemoteNode> {
        let mut last = None;
        for _ in 0..60 {
            if let Some(node) = self.stat(path).await?
                && node.kind == NodeKind::File
                && !node.pending
            {
                let current = node.size == size
                    && (hash.is_none() || node.hash.is_none() || node.hash == hash);
                if current {
                    return Ok(node);
                }
                last = Some(node);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        // The caller compares hash and size and decides what a difference means.
        last.ok_or_else(|| CellsError::server("not_indexed", "the uploaded file cannot be read"))
    }
}

fn complete_body(parts: &[(u32, String)]) -> String {
    let parts: String = parts
        .iter()
        .map(|(number, tag)| {
            let tag = quick_xml::escape::escape(tag);
            format!("<Part><PartNumber>{number}</PartNumber><ETag>{tag}</ETag></Part>")
        })
        .collect();
    format!("<CompleteMultipartUpload>{parts}</CompleteMultipartUpload>")
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, query_param};
    use wiremock::{Mock, ResponseTemplate};

    use super::*;
    use crate::RelPath;
    use crate::testing::{FakeTree, client};

    async fn upload_51_mib(server: &wiremock::MockServer) -> Result<RemoteNode> {
        let client = client(server, FakeTree::default()).await;
        let path = RemotePath::new("ws", RelPath::new("big.bin").unwrap());
        let source = UploadSource::from_bytes(Bytes::from(vec![0u8; 51 * MIB as usize]));
        let limiter = Arc::new(RateLimiter::new(0));
        client
            .upload(
                &path,
                source,
                None,
                limiter,
                Arc::new(|_| {}),
                Arc::new(|_| {}),
            )
            .await
    }

    async fn initiate(server: &wiremock::MockServer, times: u64) {
        let xml = "<InitiateMultipartUploadResult><UploadId>u1</UploadId></InitiateMultipartUploadResult>";
        Mock::given(method("POST"))
            .and(query_param("uploads", ""))
            .respond_with(ResponseTemplate::new(200).set_body_string(xml))
            .expect(times)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_failing_part_fails_the_upload_and_keeps_it_resumable() {
        let server = wiremock::MockServer::start().await;
        initiate(&server, 1).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        assert!(matches!(
            upload_51_mib(&server).await,
            Err(CellsError::Server { .. })
        ));
    }

    #[tokio::test]
    async fn an_error_document_under_status_200_restarts_once_then_fails() {
        let server = wiremock::MockServer::start().await;
        initiate(&server, 2).await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"t\""))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(query_param("uploadId", "u1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("<Error><Code>InternalError</Code></Error>"),
            )
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(2)
            .mount(&server)
            .await;
        assert!(upload_51_mib(&server).await.is_err());
    }

    #[test]
    fn part_sizes_are_multiples_of_the_block_size() {
        assert_eq!(part_size(60 * MIB), PART_SIZE);
        assert_eq!(part_size(PART_SIZE * MAX_PARTS), PART_SIZE);
        let huge = PART_SIZE * MAX_PARTS + 1;
        let part = part_size(huge);
        assert_eq!(part % (10 * MIB), 0);
        assert!(huge.div_ceil(part) <= MAX_PARTS);
    }

    #[test]
    fn reads_error_documents() {
        let body = "<Error><Code>NoSuchUpload</Code></Error>";
        assert!(matches!(
            s3_error(StatusCode::NOT_FOUND, body),
            CellsError::NotFound
        ));
        assert_eq!(
            xml_value("<a><UploadId>x1</UploadId></a>", "UploadId"),
            Some("x1")
        );
    }

    #[test]
    fn completion_lists_parts_in_order() {
        assert_eq!(
            complete_body(&[(1, "\"a\"".into())]),
            "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>&quot;a&quot;</ETag></Part></CompleteMultipartUpload>"
        );
    }
}
