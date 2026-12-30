use std::sync::Arc;
use std::time::Duration;

use tonic::transport::{Channel, Endpoint};
use uuid::Uuid;

use crate::oauth::TokenManager;
use crate::tls::client_config;
use crate::{CellsError, Result, ServerInfo, ServerUrl, TlsTrust, discover};

/// All server calls of one account. Cheap to clone.
#[derive(Clone)]
pub struct CellsClient {
    pub(crate) url: ServerUrl,
    pub(crate) http: reqwest::Client,
    pub(crate) channel: Channel,
    pub(crate) tokens: Arc<TokenManager>,
    pub(crate) client_uuid: Uuid,
    info: ServerInfo,
}

fn channel(url: &ServerUrl, port: u16, trust: &TlsTrust) -> Result<Channel> {
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(client_config(trust)?)
        .https_or_http()
        .enable_http2()
        .build();
    let scheme = if url.is_https() { "https" } else { "http" };
    let endpoint = Endpoint::from_shared(format!("{scheme}://{}:{port}", url.host()))
        .map_err(|e| CellsError::server("invalid_url", e.to_string()))?
        .connect_timeout(Duration::from_secs(10))
        .tcp_keepalive(Some(Duration::from_secs(60)))
        // Go servers drop clients that ping more often than every five minutes.
        .http2_keep_alive_interval(Duration::from_secs(330))
        .keep_alive_timeout(Duration::from_secs(20));
    Ok(endpoint.connect_with_connector_lazy(connector))
}

impl CellsClient {
    /// Asks the server how to reach it. Needs the server, but no sign-in.
    pub async fn connect(
        url: ServerUrl,
        trust: TlsTrust,
        tokens: Arc<TokenManager>,
        client_uuid: Uuid,
    ) -> Result<Self> {
        let info = discover(&url, &trust).await?;
        Ok(Self {
            http: crate::http::client(&trust)?,
            channel: channel(&url, info.grpc_port, &trust)?,
            url,
            tokens,
            client_uuid,
            info,
        })
    }

    /// A client whose parts point at fake servers.
    #[cfg(test)]
    pub(crate) fn for_test(
        url: ServerUrl,
        grpc_port: u16,
        tokens: Arc<TokenManager>,
    ) -> Result<Self> {
        let trust = TlsTrust::default();
        Ok(Self {
            http: crate::http::client(&trust)?,
            channel: channel(&url, grpc_port, &trust)?,
            url,
            tokens,
            client_uuid: Uuid::new_v4(),
            info: ServerInfo {
                label: "test".into(),
                grpc_port,
            },
        })
    }

    pub fn server_url(&self) -> &ServerUrl {
        &self.url
    }

    pub fn server_info(&self) -> &ServerInfo {
        &self.info
    }

    pub fn tokens(&self) -> &Arc<TokenManager> {
        &self.tokens
    }
}
