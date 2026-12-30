//! Protocol client for Pydio Cells servers, see `docs/cells-protocol.md`.

mod client;
mod discovery;
mod error;
mod hash;
mod http;
mod limiter;
mod meta;
pub mod oauth;
mod path;
mod rest;
mod s3;
mod server_url;
#[cfg(test)]
mod testing;
mod tls;
mod tree;

pub use client::CellsClient;
pub use discovery::{ServerInfo, discover};
pub use error::{CellsError, Result};
pub use hash::{BLOCK_SIZE, BlockHash, BlockHasher, hash_file, hash_reader};
pub use limiter::RateLimiter;
pub use path::{PathError, RelPath, RemotePath};
pub use s3::{MultipartState, ProgressFn, StateFn, UploadSource};
pub use server_url::ServerUrl;
pub use tls::{TlsTrust, probe_certificate};
pub use tree::{ChangeKind, NodeKind, RemoteChange, RemoteNode, RemoteWorkspace, WorkspaceStats};
