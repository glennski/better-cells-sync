//! Error codes, architecture section 7. The UI translates them; Rust never writes user text.

use cells_client::CellsError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub enum ErrorCode {
    Offline,
    AuthRequired,
    UntrustedCertificate,
    WorkspaceForbidden,
    WorkspaceReadonly,
    LocalRootMissing,
    DiskFull,
    QuotaExceeded,
    FileInUse,
    FileLocked,
    NameNotSupported,
    UnsupportedHashing,
    ProviderUnavailable,
    Conflict,
    DatabaseRecreated,
    Internal,
    // Answers to commands of the user.
    AlreadyAdded,
    ConflictChanged,
    CredentialStore,
    DifferentUser,
    InvalidTarget,
    InvalidUrl,
    LoginTimeout,
    NoFreePort,
    NotCells,
    NotSignedIn,
    PendingChanges,
}

impl ErrorCode {
    pub fn as_str(self) -> String {
        match serde_json::to_value(self) {
            Ok(serde_json::Value::String(s)) => s,
            _ => "internal".into(),
        }
    }

    pub fn parse(value: &str) -> Self {
        serde_json::from_value(serde_json::Value::String(value.into())).unwrap_or(Self::Internal)
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    /// The local entry is not the one that was examined, or holds changes that were never uploaded.
    #[error("the local entry changed")]
    LocalChanged,
    #[error("{code:?}: {detail}")]
    Coded { code: ErrorCode, detail: String },
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(code: ErrorCode, detail: impl ToString) -> Self {
        Self::Coded {
            code,
            detail: detail.to_string(),
        }
    }

    pub fn internal(detail: impl ToString) -> Self {
        Self::new(ErrorCode::Internal, detail)
    }

    pub fn code(&self) -> ErrorCode {
        match self {
            Self::LocalChanged => ErrorCode::FileInUse,
            Self::Coded { code, .. } => *code,
        }
    }

    /// Waiting helps, without a limit on attempts.
    pub fn is_transient(&self) -> bool {
        matches!(
            self.code(),
            ErrorCode::Offline | ErrorCode::FileLocked | ErrorCode::FileInUse
        )
    }
}

impl From<CellsError> for Error {
    fn from(e: CellsError) -> Self {
        use ErrorCode as C;
        let code = match &e {
            CellsError::Offline(_) => C::Offline,
            CellsError::UntrustedCertificate { .. } => C::UntrustedCertificate,
            CellsError::AuthRequired => C::AuthRequired,
            CellsError::Forbidden => C::WorkspaceForbidden,
            CellsError::Locked => C::FileLocked,
            CellsError::UnsupportedHashing => C::UnsupportedHashing,
            CellsError::QuotaExceeded => C::QuotaExceeded,
            CellsError::Io(io) => io_code(io),
            CellsError::Server { code, .. } => match code.as_str() {
                "not_cells" => C::NotCells,
                "login_timeout" => C::LoginTimeout,
                "no_free_port" => C::NoFreePort,
                "invalid_url" => C::InvalidUrl,
                "credential_store" => C::CredentialStore,
                _ => C::Internal,
            },
            CellsError::NotFound | CellsError::AlreadyExists => C::Internal,
        };
        Self::new(code, e)
    }
}

fn io_code(e: &std::io::Error) -> ErrorCode {
    // Windows reports these as numbers that `ErrorKind` does not distinguish.
    #[cfg(windows)]
    match e.raw_os_error() {
        Some(32 | 33) => return ErrorCode::FileInUse,
        Some(39 | 112) => return ErrorCode::DiskFull,
        Some(21 | 53 | 1167) => return ErrorCode::LocalRootMissing,
        _ => {}
    }
    match e.kind() {
        std::io::ErrorKind::StorageFull => ErrorCode::DiskFull,
        std::io::ErrorKind::PermissionDenied => ErrorCode::FileInUse,
        _ => ErrorCode::Internal,
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::new(io_code(&e), e)
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::internal(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_snake_case_and_round_trip() {
        assert_eq!(ErrorCode::LocalRootMissing.as_str(), "local_root_missing");
        assert_eq!(ErrorCode::parse("disk_full"), ErrorCode::DiskFull);
        assert_eq!(ErrorCode::parse("nonsense"), ErrorCode::Internal);
    }

    #[test]
    fn server_and_io_errors_map_to_codes() {
        assert_eq!(
            Error::from(CellsError::Locked).code(),
            ErrorCode::FileLocked
        );
        let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
        assert_eq!(Error::from(full).code(), ErrorCode::DiskFull);
        #[cfg(windows)]
        assert_eq!(
            Error::from(std::io::Error::from_raw_os_error(32)).code(),
            ErrorCode::FileInUse
        );
    }
}
