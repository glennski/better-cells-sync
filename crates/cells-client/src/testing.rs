//! Fake servers for tests: gRPC for the tree, wiremock for REST and S3.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use futures::StreamExt;
use futures::stream::BoxStream;
use tonic::{Request, Response, Status};
use wiremock::MockServer;

use crate::client::CellsClient;
use crate::oauth::{MemoryStore, Secret, TokenManager, TokenSet};
use crate::tree::pb;
use crate::{ServerUrl, TlsTrust};

/// Every node exists for the first `reads` calls. A listing breaks after one entry.
pub(crate) struct FakeTree {
    reads: AtomicU32,
}

impl Default for FakeTree {
    fn default() -> Self {
        Self::gone_after(u32::MAX)
    }
}

impl FakeTree {
    pub(crate) fn gone_after(reads: u32) -> Self {
        Self {
            reads: AtomicU32::new(reads),
        }
    }
}

fn file(path: &str) -> pb::Node {
    pb::Node {
        path: path.into(),
        r#type: pb::NodeType::Leaf.into(),
        ..Default::default()
    }
}

#[tonic::async_trait]
impl pb::node_provider_server::NodeProvider for FakeTree {
    async fn read_node(
        &self,
        request: Request<pb::ReadNodeRequest>,
    ) -> Result<Response<pb::ReadNodeResponse>, Status> {
        let left = self
            .reads
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        if left.is_err() {
            return Err(Status::not_found("gone"));
        }
        let path = request
            .into_inner()
            .node
            .map(|n| n.path)
            .unwrap_or_default();
        Ok(Response::new(pb::ReadNodeResponse {
            success: true,
            node: Some(file(&path)),
        }))
    }

    type ListNodesStream = BoxStream<'static, Result<pb::ListNodesResponse, Status>>;

    async fn list_nodes(
        &self,
        _request: Request<pb::ListNodesRequest>,
    ) -> Result<Response<Self::ListNodesStream>, Status> {
        let items = [
            Ok(pb::ListNodesResponse {
                node: Some(file("ws/a.txt")),
            }),
            Err(Status::unavailable("connection lost")),
        ];
        Ok(Response::new(futures::stream::iter(items).boxed()))
    }
}

pub(crate) async fn client(server: &MockServer, tree: FakeTree) -> CellsClient {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let incoming = futures::stream::unfold(listener, |listener| async move {
        Some((listener.accept().await.map(|(stream, _)| stream), listener))
    });
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(pb::node_provider_server::NodeProviderServer::new(tree))
            .serve_with_incoming(incoming),
    );

    let url = ServerUrl::parse(&server.uri()).unwrap();
    let store = Arc::new(MemoryStore::default());
    let tokens = TokenManager::open(&url, &TlsTrust::default(), "test", store)
        .await
        .unwrap();
    tokens
        .sign_in(TokenSet {
            access_token: Secret::new("access"),
            refresh_token: Secret::new("refresh"),
            expires_in: Duration::from_secs(3600),
        })
        .await;
    CellsClient::for_test(url, port, Arc::new(tokens)).unwrap()
}
