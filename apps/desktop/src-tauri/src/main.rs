//! The desktop application: hosts the engine, offers it to the UI, and lives in the tray.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod tray;
mod update;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use sync_core::{Connection, Engine, Providers, StatusSnapshot};
use tauri::{AppHandle, Emitter, Manager, RunEvent, Theme, WindowEvent};
use tauri_plugin_autostart::ManagerExt as _;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};

#[cfg(windows)]
type StreamProvider = provider_windows::WindowsProvider;

pub struct AppState {
    pub engine: Engine,
    pub sign_in: Mutex<Option<commands::Attempt>>,
    pub update: Mutex<update::UpdateState>,
    pub check_update: Arc<tokio::sync::Notify>,
    pub tray: Mutex<tray::TrayState>,
    quitting: AtomicBool,
}

/// Flushes the log when the application ends.
struct LogGuard(#[allow(dead_code)] WorkerGuard);

/// A lock that a panic elsewhere does not disable.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // `cargo run -p better-cells -- --export-types`, run after changing a type of the UI.
    #[cfg(debug_assertions)]
    if std::env::args().any(|a| a == "--export-types") {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../ui/src/generated");
        sync_core::export_types(&dir)?;
        commands::export_types(&dir)?;
        return Ok(());
    }

    // For the uninstaller: no window, no engine and no hand-over to a running instance.
    #[cfg(windows)]
    if std::env::args().any(|a| a == "--unregister") {
        let documents = dirs::document_dir().ok_or("there is no documents folder")?;
        provider_windows::uninstall(&documents.join("Better Cells Recovery"))?;
        return Ok(());
    }

    tauri::Builder::default()
        // First, so that a second start ends before anything else happens.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if args.iter().any(|a| a == "--quit") {
                quit(app);
            } else {
                show_main(app);
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .args(["--hidden"])
                .build(),
        )
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(commands::handler())
        .setup(|app| {
            let handle = app.handle().clone();
            // Nothing was running that could be asked to quit.
            if std::env::args().any(|a| a == "--quit") {
                handle.exit(0);
                return Ok(());
            }
            start(&handle).inspect_err(|e| tracing::error!("start failed: {e}"))
        })
        .on_window_event(|window, event| match event {
            // Closing only hides; the application stays in the tray.
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let _ = window.hide();
            }
            WindowEvent::Focused(false) if window.label() == "tray" => {
                tray::lost_focus(window);
            }
            _ => {}
        })
        .build(tauri::generate_context!())?
        .run(|_, event| {
            // Without a window Tauri would end; only `quit` ends this application.
            if let RunEvent::ExitRequested {
                code: None, api, ..
            } = event
            {
                api.prevent_exit();
            }
        });
    Ok(())
}

fn start(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let log = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("better-cells")
        .filename_suffix("log")
        .max_log_files(7)
        .build(app.path().app_log_dir()?)?;
    let (writer, guard) = tracing_appender::non_blocking(log);
    tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .init();
    app.manage(LogGuard(guard));
    tracing::info!("Better Cells {} starts", env!("CARGO_PKG_VERSION"));

    // Local, not roaming: the state belongs to the files of this computer.
    let database = app.path().app_local_data_dir()?.join("state.db");
    let (engine, stream) = tauri::async_runtime::block_on(async {
        #[cfg(windows)]
        let stream = Some(Arc::new(StreamProvider::new()));
        #[cfg(not(windows))]
        let stream: Option<()> = None;
        let providers = Providers {
            #[cfg(windows)]
            stream: stream.clone().map(|p| p as _),
            #[cfg(not(windows))]
            stream: None,
            mirror: Arc::new(provider_mirror::MirrorProvider::new()),
        };
        Engine::start(database, providers)
            .await
            .map(|engine| (engine, stream))
    })?;

    let check_update = Arc::new(tokio::sync::Notify::new());
    app.manage(AppState {
        engine: engine.clone(),
        sign_in: Mutex::default(),
        update: Mutex::default(),
        check_update: check_update.clone(),
        tray: Mutex::default(),
        quitting: AtomicBool::new(false),
    });
    tray::create(app)?;
    // Only now: a page asks for settings and status as soon as it loads, which fails for good
    // if the state above is not there yet. Hence `"create": false` in the configuration.
    for window in &app.config().app.windows {
        tauri::WebviewWindowBuilder::from_config(app, window)?.build()?;
    }

    let settings = tauri::async_runtime::block_on(engine.settings())?;
    apply_settings(app, &settings);

    let handle = app.clone();
    let mut status = engine.status();
    tauri::async_runtime::spawn(async move {
        #[cfg(not(windows))]
        let _ = stream;
        loop {
            let snapshot: StatusSnapshot = status.borrow_and_update().clone();
            if let Err(e) = handle.emit("status", &snapshot) {
                tracing::warn!("status not sent: {e}");
            }
            tray::update(&handle, &snapshot);
            #[cfg(windows)]
            if let Some(stream) = &stream {
                let online = snapshot.connection == Connection::Online;
                let syncing = !snapshot.active.is_empty() || !snapshot.queued.is_empty();
                stream.set_status(online, syncing).await;
            }
            // At most four times per second.
            tokio::time::sleep(Duration::from_millis(250)).await;
            if status.changed().await.is_err() {
                return;
            }
        }
    });
    tauri::async_runtime::spawn(update::run(app.clone(), engine, check_update));

    if !std::env::args().any(|a| a == "--hidden") {
        show_main(app);
    }
    Ok(())
}

/// What the application itself does with the settings.
pub fn apply_settings(app: &AppHandle, settings: &sync_core::Settings) {
    let theme = match settings.theme.as_str() {
        "light" => Some(Theme::Light),
        "dark" => Some(Theme::Dark),
        _ => None,
    };
    app.set_theme(theme);
    // A development build must not register itself to start with the system.
    if !cfg!(debug_assertions) {
        let autolaunch = app.autolaunch();
        let result = match (settings.autostart, autolaunch.is_enabled()) {
            (true, _) => autolaunch.enable(),
            (false, Ok(false)) => Ok(()),
            (false, _) => autolaunch.disable(),
        };
        if let Err(e) = result {
            tracing::warn!("autostart not changed: {e}");
        }
    }
}

pub fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Ends the engine properly, then the application.
pub fn quit(app: &AppHandle) {
    let app = app.clone();
    let engine = app.try_state::<AppState>().and_then(|state| {
        (!state.quitting.swap(true, Ordering::SeqCst)).then(|| state.engine.clone())
    });
    tauri::async_runtime::spawn(async move {
        if let Some(engine) = engine {
            engine.shutdown().await;
        }
        app.exit(0);
    });
}
