//! File content over S3, protocol section 7.

mod sign;
mod transfer;

pub use transfer::{MultipartState, ProgressFn, StateFn, UploadSource};
