//! Read-only check against a real server.
//!
//! `cargo run -p cells-client --example probe -- https://cells.example.org [sha256 of a certificate]`

use std::sync::Arc;

use cells_client::oauth::{MemoryStore, TokenManager, begin_login};
use cells_client::{
    BlockHasher, CellsClient, NodeKind, RateLimiter, RemotePath, ServerUrl, TlsTrust,
};
use futures::StreamExt;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let url = ServerUrl::parse(&args.next().ok_or("usage: probe <server> [fingerprint]")?)?;
    let pinned = args
        .next()
        .map(|hex| fingerprint(&hex).ok_or("fingerprint: 64 hex digits"))
        .transpose()?;
    let trust = TlsTrust {
        pinned_sha256: pinned,
    };

    cells_client::discover(&url, &trust).await?;
    let session = begin_login(&url, &trust, "<p>You can close this window.</p>".into()).await?;
    println!("Open this address to sign in:\n{}", session.authorize_url);
    let login = session.finish().await?;
    println!("Signed in as {}", login.username);

    let tokens =
        TokenManager::open(&url, &trust, "probe", Arc::new(MemoryStore::default())).await?;
    tokens.sign_in(login.tokens).await;
    let client = CellsClient::connect(url, trust, Arc::new(tokens), uuid::Uuid::new_v4()).await?;

    let workspaces = client.workspaces().await?;
    for ws in &workspaces {
        println!(
            "workspace {} ({}), read-only: {}",
            ws.label, ws.slug, ws.readonly
        );
    }
    let first = workspaces
        .first()
        .ok_or("no workspace may be synchronized")?;
    let root = RemotePath::new(&first.slug, Default::default());
    let mut listing = client.list_recursive(&root);
    let mut small = None;
    let mut count = 0;
    while let Some(node) = listing.next().await {
        let node = node?;
        if count < 20 {
            println!("  {:?} {} {}", node.kind, node.size, node.path.rel);
        }
        count += 1;
        if small.is_none()
            && node.kind == NodeKind::File
            && node.size < 5_000_000
            && node.hash.is_some()
        {
            small = Some(node);
        }
    }
    println!("{count} entries");

    if let Some(node) = small {
        let mut content = client
            .download(&node.path, None, Arc::new(RateLimiter::new(0)))
            .await?;
        let mut hasher = BlockHasher::default();
        while let Some(chunk) = content.next().await {
            hasher.update(&chunk?);
        }
        let matches = Some(hasher.finish()) == node.hash;
        println!(
            "downloaded {}: hash {}",
            node.path.rel,
            if matches { "matches" } else { "DIFFERS" }
        );
    }
    Ok(())
}

fn fingerprint(hex: &str) -> Option<[u8; 32]> {
    let hex: String = hex.chars().filter(|c| *c != ':').collect();
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}
