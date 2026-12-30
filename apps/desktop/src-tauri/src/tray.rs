//! The icon in the notification area, its menu and the popover next to it.

use std::time::{Duration, Instant};

use serde::Deserialize;
use sync_core::{Connection, StatusSnapshot, WorkspaceState};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, PhysicalPosition, Rect, Window, Wry};

use crate::{AppState, lock, quit, show_main};

const ID: &str = "main";
const WIDTH: f64 = 376.0;
const HEIGHT: f64 = 560.0;

/// Texts of the menu, set by the UI in the chosen language.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ts_rs::TS)]
pub struct TrayLabels {
    open: String,
    pause: String,
    resume: String,
    quit: String,
}

impl Default for TrayLabels {
    /// English, until the UI has said something.
    fn default() -> Self {
        let texts: serde_json::Value =
            serde_json::from_str(include_str!("../../../../locales/en.json")).unwrap_or_default();
        let text = |key: &str| texts[key].as_str().unwrap_or(key).to_string();
        Self {
            open: text("tray.open"),
            pause: text("tray.pause"),
            resume: text("tray.resume"),
            quit: text("tray.quit"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Look {
    #[default]
    Idle,
    Active,
    Paused,
    Problem,
}

#[derive(Default)]
pub struct TrayState {
    labels: TrayLabels,
    paused: bool,
    look: Look,
    /// When the popover closed because it lost the focus.
    hidden_at: Option<Instant>,
}

pub fn create(app: &AppHandle) -> tauri::Result<()> {
    let mut builder = TrayIconBuilder::with_id(ID)
        .tooltip("Better Cells")
        .menu(&menu(app, &TrayLabels::default(), false)?)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_main(app),
            "pause" => toggle_pause(app),
            "quit" => quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                rect,
                ..
            } = event
            {
                toggle_popover(tray.app_handle(), rect);
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

fn menu(app: &AppHandle, labels: &TrayLabels, paused: bool) -> tauri::Result<Menu<Wry>> {
    let pause = if paused {
        &labels.resume
    } else {
        &labels.pause
    };
    Menu::with_items(
        app,
        &[
            &MenuItem::with_id(app, "open", &labels.open, true, None::<&str>)?,
            &MenuItem::with_id(app, "pause", pause, true, None::<&str>)?,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, "quit", &labels.quit, true, None::<&str>)?,
        ],
    )
}

fn toggle_pause(app: &AppHandle) {
    let state = app.state::<AppState>();
    let engine = state.engine.clone();
    let paused = lock(&state.tray).paused;
    tauri::async_runtime::spawn(async move {
        let result = if paused {
            engine.resume(None).await
        } else {
            engine.pause(None).await
        };
        if let Err(e) = result {
            tracing::warn!("pause not changed: {e}");
        }
    });
}

pub fn set_labels(app: &AppHandle, labels: TrayLabels) {
    let paused = {
        let state = app.state::<AppState>();
        let mut tray = lock(&state.tray);
        tray.labels = labels.clone();
        tray.paused
    };
    set_menu(app, &labels, paused);
}

fn set_menu(app: &AppHandle, labels: &TrayLabels, paused: bool) {
    let Some(tray) = app.tray_by_id(ID) else {
        return;
    };
    match menu(app, labels, paused) {
        Ok(menu) => {
            let _ = tray.set_menu(Some(menu));
        }
        Err(e) => tracing::warn!("tray menu not changed: {e}"),
    }
}

fn look(snapshot: &StatusSnapshot) -> Look {
    let halted = |w: &sync_core::WorkspaceInfo| matches!(w.state, WorkspaceState::Halted { .. });
    let trouble = matches!(
        snapshot.connection,
        Connection::Offline | Connection::AuthRequired | Connection::UntrustedCertificate
    );
    if trouble
        || !snapshot.conflicts.is_empty()
        || snapshot.workspaces.iter().any(halted)
        || snapshot.notices.iter().any(|n| n.op_id.is_some())
    {
        Look::Problem
    } else if snapshot.paused {
        Look::Paused
    } else if !snapshot.active.is_empty() || !snapshot.queued.is_empty() {
        Look::Active
    } else {
        Look::Idle
    }
}

pub fn update(app: &AppHandle, snapshot: &StatusSnapshot) {
    let new_look = look(snapshot);
    let (labels, menu_changed, look_changed) = {
        let state = app.state::<AppState>();
        let mut tray = lock(&state.tray);
        let changed = (tray.paused != snapshot.paused, tray.look != new_look);
        tray.paused = snapshot.paused;
        tray.look = new_look;
        (tray.labels.clone(), changed.0, changed.1)
    };
    if menu_changed {
        set_menu(app, &labels, snapshot.paused);
    }
    if look_changed
        && let (Some(tray), Some(icon)) = (app.tray_by_id(ID), app.default_window_icon())
    {
        let _ = tray.set_icon(Some(with_dot(icon, new_look)));
    }
}

/// The application icon with a coloured dot in the lower right corner.
fn with_dot(icon: &Image<'_>, look: Look) -> Image<'static> {
    let (width, height) = (icon.width(), icon.height());
    let mut rgba = icon.rgba().to_vec();
    let colour: Option<[u8; 3]> = match look {
        Look::Idle => None,
        Look::Active => Some([0x3e, 0x82, 0xf7]),
        Look::Paused => Some([0x9b, 0xa1, 0xa6]),
        Look::Problem => Some([0xe5, 0x48, 0x4d]),
    };
    if let Some([r, g, b]) = colour {
        let radius = f64::from(width.min(height)) * 0.25;
        let (cx, cy) = (f64::from(width) - radius, f64::from(height) - radius);
        for (index, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let index = index as u32;
            let (x, y) = (f64::from(index % width), f64::from(index / width));
            if (x + 0.5 - cx).hypot(y + 0.5 - cy) <= radius {
                *pixel = [r, g, b, 0xff];
            }
        }
    }
    Image::new_owned(rgba, width, height)
}

/// Clicking the icon while the popover is open first takes its focus, which closes it. That
/// click must not open it again.
pub fn lost_focus(window: &Window) {
    if window.is_visible().unwrap_or(false) {
        let _ = window.hide();
        lock(&window.state::<AppState>().tray).hidden_at = Some(Instant::now());
    }
}

fn toggle_popover(app: &AppHandle, icon: Rect) {
    let Some(window) = app.get_webview_window("tray") else {
        return;
    };
    if window.is_visible().unwrap_or(false) {
        let _ = window.hide();
        return;
    }
    let just_closed = lock(&app.state::<AppState>().tray)
        .hidden_at
        .is_some_and(|at| at.elapsed() < Duration::from_millis(300));
    if just_closed {
        return;
    }
    // The tray reports physical pixels.
    let position = icon.position.to_physical::<i32>(1.0);
    let size = icon.size.to_physical::<i32>(1.0);
    if let Ok(Some(monitor)) = app.monitor_from_point(position.x.into(), position.y.into()) {
        let scale = monitor.scale_factor();
        let (width, height) = ((WIDTH * scale) as i32, (HEIGHT * scale) as i32);
        let area = monitor.work_area();
        let (left, top) = (area.position.x, area.position.y);
        let right = left + area.size.width as i32;
        let bottom = top + area.size.height as i32;
        // Centered on the icon, above it if the taskbar is at the bottom, inside the screen.
        let x = (position.x + size.width / 2 - width / 2)
            .min(right - width)
            .max(left);
        let y = if position.y > top + (bottom - top) / 2 {
            (bottom - height).max(top)
        } else {
            top
        };
        let _ = window.set_position(PhysicalPosition::new(x, y));
    }
    let _ = window.show();
    let _ = window.set_focus();
}
