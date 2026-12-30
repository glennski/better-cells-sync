use std::time::Duration;

use crate::tls::client_config;
use crate::{CellsError, Result, TlsTrust};

/// Redirects are followed only within the same origin: a signed request or a request carrying a
/// token must reach exactly the server the user chose.
fn same_origin_only() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let same = attempt
            .previous()
            .first()
            .is_some_and(|first| first.origin() == attempt.url().origin());
        if same && attempt.previous().len() < 5 {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// One HTTP client for REST, sign-in and S3. No overall or read timeout, transfers are long;
/// every request sets its own limit.
pub(crate) fn client(trust: &TlsTrust) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .use_preconfigured_tls(client_config(trust)?)
        .connect_timeout(Duration::from_secs(10))
        .redirect(same_origin_only())
        .user_agent(concat!("better-cells/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(CellsError::from)
}

/// Reads at most `limit` bytes of a response body.
pub(crate) async fn body_limited(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > limit {
            return Err(CellsError::server(
                "response_too_large",
                "answer of the server is too large",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
