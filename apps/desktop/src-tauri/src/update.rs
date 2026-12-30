//! Updates without questions, architecture section 13.

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use sync_core::Engine;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::UpdaterExt;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::{AppState, lock};

const FIRST_CHECK: Duration = Duration::from_secs(60);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// Running transfers delay the installation by at most this long; they resume afterwards.
const WAIT_FOR_IDLE: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, Default, Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Downloading {
        version: String,
    },
    /// Waits until no file is being transferred.
    Ready {
        version: String,
    },
    Installing {
        version: String,
    },
    Failed,
}

fn set(app: &AppHandle, state: UpdateState) {
    *lock(&app.state::<AppState>().update) = state.clone();
    let _ = app.emit("update", state);
}

pub async fn run(app: AppHandle, engine: Engine, check_now: Arc<Notify>) {
    let mut wait = FIRST_CHECK;
    loop {
        let asked = tokio::select! {
            () = tokio::time::sleep(wait) => false,
            () = check_now.notified() => true,
        };
        wait = CHECK_EVERY;
        // A development build is not replaced by a released one.
        if cfg!(debug_assertions) && !asked {
            continue;
        }
        if let Err(e) = update(&app, &engine).await {
            tracing::warn!("update failed: {e}");
            set(&app, UpdateState::Failed);
        }
    }
}

async fn update(app: &AppHandle, engine: &Engine) -> tauri_plugin_updater::Result<()> {
    set(app, UpdateState::Checking);
    let Some(update) = app.updater()?.check().await? else {
        set(app, UpdateState::UpToDate);
        return Ok(());
    };
    let version = update.version.clone();
    tracing::info!("update to {version} found");
    set(
        app,
        UpdateState::Downloading {
            version: version.clone(),
        },
    );
    // The signature is checked here; an unsigned or altered package never reaches the disk
    // as a program.
    let package = update.download(|_, _| {}, || {}).await?;

    set(
        app,
        UpdateState::Ready {
            version: version.clone(),
        },
    );
    let latest = Instant::now() + WAIT_FOR_IDLE;
    let status = engine.status();
    while !status.borrow().active.is_empty() && Instant::now() < latest {
        tokio::time::sleep(Duration::from_secs(5)).await;
    }

    set(app, UpdateState::Installing { version });
    engine.shutdown().await;
    // On Windows this ends the process; the installer starts the new version.
    if let Err(e) = update.install(package) {
        tracing::error!("installation failed: {e}");
    }
    // The engine is stopped: only a new start brings it back.
    app.restart()
}
