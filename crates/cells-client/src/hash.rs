//! The Cells block hash, protocol section 6.

use std::io::Read;
use std::path::Path;

use md5::{Digest, Md5};
use tokio_util::sync::CancellationToken;

use crate::{CellsError, Result};

pub const BLOCK_SIZE: usize = 10 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockHash([u8; 16]);

impl BlockHash {
    /// `None` unless `s` is exactly 32 hex characters.
    pub fn parse(s: &str) -> Option<Self> {
        if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut out = [0u8; 16];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(Self(out))
    }
}

impl std::fmt::Display for BlockHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

#[derive(Default)]
pub struct BlockHasher {
    current: Md5,
    current_len: usize,
    digests: Vec<u8>,
}

impl BlockHasher {
    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            // A full block is closed only once more data arrives.
            if self.current_len == BLOCK_SIZE {
                self.close_block();
            }
            let take = data.len().min(BLOCK_SIZE - self.current_len);
            self.current.update(&data[..take]);
            self.current_len += take;
            data = &data[take..];
        }
    }

    fn close_block(&mut self) {
        let digest = std::mem::take(&mut self.current).finalize();
        self.digests.extend_from_slice(digest.as_slice());
        self.current_len = 0;
    }

    pub fn finish(mut self) -> BlockHash {
        if self.current_len > 0 || self.digests.is_empty() {
            self.close_block();
        }
        let mut out = [0u8; 16];
        out.copy_from_slice(Md5::digest(&self.digests).as_slice());
        BlockHash(out)
    }
}

/// Blocking. Call from `spawn_blocking`.
pub fn hash_reader(mut reader: impl Read, cancel: &CancellationToken) -> Result<BlockHash> {
    let mut hasher = BlockHasher::default();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        if cancel.is_cancelled() {
            return Err(CellsError::from(std::io::Error::from(
                std::io::ErrorKind::Interrupted,
            )));
        }
        match reader.read(&mut buf) {
            Ok(0) => return Ok(hasher.finish()),
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
}

pub async fn hash_file(path: &Path, cancel: CancellationToken) -> Result<BlockHash> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || hash_reader(std::fs::File::open(path)?, &cancel))
        .await
        .map_err(|e| CellsError::from(std::io::Error::other(e)))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(data: &[u8], chunk: usize) -> String {
        let mut h = BlockHasher::default();
        data.chunks(chunk.max(1)).for_each(|c| h.update(c));
        h.finish().to_string()
    }

    #[test]
    fn vectors() {
        let zeros = vec![0u8; 26_214_400];
        for chunk in [usize::MAX, 65_537] {
            assert_eq!(hash(b"", chunk), "59adb24ef3cdbe0297f05b395827453f");
            assert_eq!(hash(b"hello", chunk), "62109206880d38a4010a98e11243924a");
            assert_eq!(
                hash(&zeros[..10_485_759], chunk),
                "a1c9606db496a66992ef8e38aea8fde1"
            );
            assert_eq!(
                hash(&zeros[..10_485_760], chunk),
                "9fbaeee0ccc66f9a8e3d3641dca37281"
            );
            assert_eq!(
                hash(&zeros[..10_485_761], chunk),
                "6cd9bc72037834a89584556663e1e232"
            );
            assert_eq!(hash(&zeros, chunk), "2ce8f356eec49e7cac7ea90b20f5b793");
        }
    }

    #[test]
    fn parse_rejects_storage_etags() {
        assert!(BlockHash::parse("59adb24ef3cdbe0297f05b395827453f").is_some());
        assert!(BlockHash::parse("59adb24ef3cdbe0297f05b395827453f-2").is_none());
        assert!(BlockHash::parse("temporary").is_none());
    }
}
