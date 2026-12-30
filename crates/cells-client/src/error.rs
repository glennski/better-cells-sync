use std::sync::Arc;

pub type Result<T> = std::result::Result<T, CellsError>;

/// Every failure the server side can produce, see protocol section 9.
#[derive(Debug, Clone, thiserror::Error)]
pub enum CellsError {
    #[error("server not reachable: {0}")]
    Offline(String),
    #[error("certificate is not trusted")]
    UntrustedCertificate { fingerprint: Option<[u8; 32]> },
    #[error("sign-in required")]
    AuthRequired,
    #[error("access denied")]
    Forbidden,
    #[error("not found")]
    NotFound,
    #[error("already exists")]
    AlreadyExists,
    #[error("locked on the server")]
    Locked,
    #[error("the datasource uses an unsupported hash format")]
    UnsupportedHashing,
    #[error("server quota exceeded")]
    QuotaExceeded,
    #[error("server error {code}: {message}")]
    Server { code: String, message: String },
    /// A local file could not be read or written.
    #[error("local file error: {0}")]
    Io(#[source] Arc<std::io::Error>),
}

impl CellsError {
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Offline(_) | Self::Locked)
    }

    pub(crate) fn server(code: impl ToString, message: impl Into<String>) -> Self {
        let message: String = message.into();
        Self::Server {
            code: code.to_string(),
            message: message.chars().take(500).collect(),
        }
    }

    /// Maps an HTTP status and response body.
    pub(crate) fn from_status(status: u16, body: &str) -> Self {
        if status == 507 || body.to_ascii_lowercase().contains("quota") {
            return Self::QuotaExceeded;
        }
        match status {
            401 => Self::AuthRequired,
            403 => Self::Forbidden,
            404 => Self::NotFound,
            409 => Self::AlreadyExists,
            423 => Self::Locked,
            502..=504 => Self::Offline(format!("HTTP {status}")),
            _ => Self::server(status, body),
        }
    }
}

fn is_certificate_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(err);
    while let Some(e) = current {
        if matches!(
            e.downcast_ref::<rustls::Error>(),
            Some(rustls::Error::InvalidCertificate(_))
        ) {
            return true;
        }
        // `io::Error::source` skips the wrapped error itself, so look inside explicitly.
        current = match e
            .downcast_ref::<std::io::Error>()
            .and_then(|io| io.get_ref())
        {
            Some(inner) => Some(inner),
            None => e.source(),
        };
    }
    false
}

impl From<reqwest::Error> for CellsError {
    fn from(e: reqwest::Error) -> Self {
        if is_certificate_error(&e) {
            return Self::UntrustedCertificate { fingerprint: None };
        }
        // Never include the URL, it may carry query parameters.
        let e = e.without_url();
        if e.is_connect() || e.is_timeout() || e.is_body() || e.is_request() {
            Self::Offline(e.to_string())
        } else {
            Self::server("http", e.to_string())
        }
    }
}

impl From<tonic::Status> for CellsError {
    fn from(s: tonic::Status) -> Self {
        use tonic::Code;
        if is_certificate_error(&s) {
            return Self::UntrustedCertificate { fingerprint: None };
        }
        let message = s.message();
        if message.contains("hashing formats differ") {
            return Self::UnsupportedHashing;
        }
        if message.to_ascii_lowercase().contains("quota") {
            return Self::QuotaExceeded;
        }
        match s.code() {
            Code::Unavailable | Code::DeadlineExceeded | Code::Cancelled => {
                Self::Offline(message.into())
            }
            Code::Unauthenticated => Self::AuthRequired,
            Code::PermissionDenied => Self::Forbidden,
            Code::NotFound => Self::NotFound,
            Code::AlreadyExists => Self::AlreadyExists,
            // A broken connection surfaces as Unknown with a transport source.
            Code::Unknown if std::error::Error::source(&s).is_some() => {
                Self::Offline(message.into())
            }
            code => Self::server(format!("grpc {code:?}"), message),
        }
    }
}

impl From<std::io::Error> for CellsError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(Arc::new(e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_mapping() {
        assert!(matches!(
            CellsError::from_status(401, ""),
            CellsError::AuthRequired
        ));
        assert!(matches!(
            CellsError::from_status(503, ""),
            CellsError::Offline(_)
        ));
        assert!(matches!(
            CellsError::from_status(500, "Quota exceeded"),
            CellsError::QuotaExceeded
        ));
        assert!(matches!(
            CellsError::from(tonic::Status::failed_precondition("hashing formats differ")),
            CellsError::UnsupportedHashing
        ));
    }
}
