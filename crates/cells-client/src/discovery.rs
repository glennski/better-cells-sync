//! Protocol section 3.

use std::time::Duration;

use serde_json::Value;

use crate::http::body_limited;
use crate::{CellsError, Result, ServerUrl, TlsTrust, probe_certificate};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    /// Display name of the server, the host name if it has none.
    pub label: String,
    pub grpc_port: u16,
}

async fn get_json(http: &reqwest::Client, url: String) -> Result<Value> {
    let response = http
        .get(url)
        .timeout(Duration::from_secs(15))
        .send()
        .await?;
    let status = response.status().as_u16();
    let body = body_limited(response, 1 << 20).await?;
    if status != 200 {
        return Err(CellsError::from_status(
            status,
            &String::from_utf8_lossy(&body),
        ));
    }
    serde_json::from_slice(&body)
        .map_err(|_| CellsError::server("not_cells", "not a Pydio Cells server"))
}

fn grpc_port(discovery: &Value, fallback: u16) -> u16 {
    let first = match &discovery["Endpoints"]["grpc"] {
        Value::String(s) => s.split(',').next().unwrap_or_default().trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => return fallback,
    };
    first
        .rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or(fallback)
}

pub async fn discover(url: &ServerUrl, trust: &TlsTrust) -> Result<ServerInfo> {
    let http = crate::http::client(trust)?;
    let discovery = match get_json(&http, url.join("/a/config/discovery")).await {
        Ok(value) => value,
        Err(CellsError::UntrustedCertificate { .. }) => {
            let fingerprint = probe_certificate(url).await.ok();
            return Err(CellsError::UntrustedCertificate { fingerprint });
        }
        Err(CellsError::NotFound) => {
            return Err(CellsError::server("not_cells", "not a Pydio Cells server"));
        }
        Err(e) => return Err(e),
    };
    let label = get_json(&http, url.join("/a/frontend/bootconf"))
        .await
        .ok()
        .and_then(|v| v["customWording"]["title"].as_str().map(str::to_string))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| url.host().to_string());
    Ok(ServerInfo {
        label,
        grpc_port: grpc_port(&discovery, url.port()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grpc_port_forms() {
        let v = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        assert_eq!(
            grpc_port(&v(r#"{"Endpoints":{"grpc":"33060,33061"}}"#), 443),
            33060
        );
        assert_eq!(
            grpc_port(&v(r#"{"Endpoints":{"grpc":"host:33060"}}"#), 443),
            33060
        );
        assert_eq!(grpc_port(&v(r#"{"Endpoints":{}}"#), 443), 443);
    }
}
