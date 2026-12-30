use crate::{CellsError, Result};

/// Normalized base URL: scheme, host and optional port, without a trailing slash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerUrl {
    base: String,
    https: bool,
    host: String,
    port: u16,
}

impl ServerUrl {
    pub fn parse(input: &str) -> Result<Self> {
        let invalid = || CellsError::server("invalid_url", "not a server address");
        let input = input.trim();
        let with_scheme = if input.contains("://") {
            input.to_string()
        } else {
            format!("https://{input}")
        };
        let url = url::Url::parse(&with_scheme).map_err(|_| invalid())?;
        let https = match url.scheme() {
            "https" => true,
            "http" => false,
            _ => return Err(invalid()),
        };
        let host = url
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(invalid)?
            .to_string();
        let port = url.port_or_known_default().ok_or_else(invalid)?;
        let base = match url.port() {
            Some(p) => format!("{}://{host}:{p}", url.scheme()),
            None => format!("{}://{host}", url.scheme()),
        };
        Ok(Self {
            base,
            https,
            host,
            port,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.base
    }

    /// Host name; IPv6 addresses keep their brackets.
    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn is_https(&self) -> bool {
        self.https
    }

    /// The UI warns before signing in over an unencrypted connection.
    pub fn is_plain_http(&self) -> bool {
        !self.https
    }

    /// `path` must start with a slash.
    pub fn join(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }
}

impl std::fmt::Display for ServerUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes() {
        for (input, expected) in [
            ("cells.example.org", "https://cells.example.org"),
            (
                " https://cells.example.org/ws/x?a=1 ",
                "https://cells.example.org",
            ),
            ("http://10.0.0.2:8080/", "http://10.0.0.2:8080"),
            ("https://cells.example.org:443", "https://cells.example.org"),
            ("[::1]:8443", "https://[::1]:8443"),
        ] {
            assert_eq!(
                ServerUrl::parse(input).unwrap().as_str(),
                expected,
                "{input}"
            );
        }
        assert!(ServerUrl::parse("ftp://x").is_err());
        assert!(ServerUrl::parse("").is_err());
    }
}
