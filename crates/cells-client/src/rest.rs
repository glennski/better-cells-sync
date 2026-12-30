//! Search and recycle bin, protocol section 8.

use std::time::Duration;

use reqwest::StatusCode;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use crate::client::CellsClient;
use crate::http::body_limited;
use crate::tree::{convert, pb};
use crate::{CellsError, RemoteNode, RemotePath, Result};

/// 64-bit numbers may arrive as JSON strings.
fn lenient_i64<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<i64, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::Number(n) => n.as_i64().unwrap_or_default(),
        Value::String(s) => s.parse().unwrap_or_default(),
        _ => 0,
    })
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct SearchNode {
    uuid: String,
    path: String,
    r#type: Value,
    #[serde(deserialize_with = "lenient_i64")]
    size: i64,
    #[serde(rename = "MTime", deserialize_with = "lenient_i64")]
    m_time: i64,
    etag: String,
    meta_store: std::collections::HashMap<String, String>,
}

impl SearchNode {
    fn into_node(self) -> pb::Node {
        let kind = match &self.r#type {
            Value::String(s) if s == "LEAF" => pb::NodeType::Leaf,
            Value::String(s) if s == "COLLECTION" => pb::NodeType::Collection,
            Value::Number(n) if n.as_i64() == Some(1) => pb::NodeType::Leaf,
            Value::Number(n) if n.as_i64() == Some(2) => pb::NodeType::Collection,
            _ => pb::NodeType::Unknown,
        };
        pb::Node {
            uuid: self.uuid,
            path: self.path,
            r#type: kind.into(),
            size: self.size,
            m_time: self.m_time,
            etag: self.etag,
            meta_store: self.meta_store,
            mode: 0,
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct SearchAnswer {
    results: Option<Vec<SearchNode>>,
}

impl CellsClient {
    /// A JSON call, repeated once if the token was refused.
    async fn rest(&self, path: &str, body: &Value) -> Result<Vec<u8>> {
        let mut retried = false;
        loop {
            let token = self.tokens.access_token().await?;
            let response = self
                .http
                .post(self.url.join(path))
                .bearer_auth(token.expose())
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_string())
                .timeout(Duration::from_secs(30))
                .send()
                .await?;
            let status = response.status();
            if status == StatusCode::UNAUTHORIZED && !retried {
                self.tokens.invalidate(&token).await;
                retried = true;
                continue;
            }
            let answer = body_limited(response, 10 << 20).await?;
            if !status.is_success() {
                return Err(CellsError::from_status(
                    status.as_u16(),
                    &String::from_utf8_lossy(&answer),
                ));
            }
            return Ok(answer);
        }
    }

    /// Moves to the recycle bin and waits until the entry is gone. Already gone is success.
    pub async fn delete_to_recycle_bin(&self, path: &RemotePath) -> Result<()> {
        // A workspace root must never be deleted.
        if path.rel.is_root() {
            return Err(CellsError::Forbidden);
        }
        if self.read_raw(path, false).await?.is_none() {
            return Ok(());
        }
        let body = json!({
            "Nodes": [{ "Path": path.server_path() }],
            "Recursive": true,
            "RemovePermanently": false,
        });
        match self.rest("/a/tree/delete", &body).await {
            Ok(_) | Err(CellsError::NotFound) => {}
            Err(e) => return Err(e),
        }
        for _ in 0..60 {
            if self.read_raw(path, false).await?.is_none() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err(CellsError::server(
            "delete_timeout",
            "the server did not finish deleting",
        ))
    }

    pub async fn search(
        &self,
        text: &str,
        slugs: &[String],
        limit: u32,
    ) -> Result<Vec<RemoteNode>> {
        if slugs.is_empty() || text.trim().is_empty() {
            return Ok(Vec::new());
        }
        let body = json!({
            "Query": { "FileName": text, "PathPrefix": slugs },
            "Size": limit,
            "From": 0,
        });
        let answer = self.rest("/a/search/nodes", &body).await?;
        parse_search(&answer, slugs)
    }
}

fn parse_search(answer: &[u8], slugs: &[String]) -> Result<Vec<RemoteNode>> {
    let answer: SearchAnswer = serde_json::from_slice(answer)
        .map_err(|_| CellsError::server("search", "unreadable search answer"))?;
    Ok(answer
        .results
        .unwrap_or_default()
        .into_iter()
        .filter_map(|node| convert(&node.into_node()))
        .filter(|node| slugs.contains(&node.path.slug))
        .collect())
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::RelPath;
    use crate::testing::{FakeTree, client};

    async fn delete_with(reads_before_gone: u32, expected_deletes: u64) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/a/tree/delete"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(expected_deletes)
            .mount(&server)
            .await;
        let client = client(&server, FakeTree::gone_after(reads_before_gone)).await;
        let path = RemotePath::new("ws", RelPath::new("a.txt").unwrap());
        client.delete_to_recycle_bin(&path).await.unwrap();
    }

    #[tokio::test]
    async fn delete_waits_until_the_entry_is_gone() {
        delete_with(3, 1).await;
    }

    #[tokio::test]
    async fn deleting_what_is_already_gone_succeeds_without_a_call() {
        delete_with(0, 0).await;
    }

    #[test]
    fn search_answer_with_string_numbers_and_missing_fields() {
        let answer = br#"{"Results":[
            {"Path":"ws/a.txt","Type":"LEAF","Size":"42","MTime":"7"},
            {"Path":"other/b","Type":"LEAF"},
            {"Uuid":"x"}
        ],"Total":3}"#;
        let found = parse_search(answer, &["ws".to_string()]).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].size, found[0].mtime), (42, 7));
        assert!(parse_search(b"{}", &["ws".to_string()]).unwrap().is_empty());
    }
}
