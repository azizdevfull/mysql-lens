//! Keeps MySQL Lens, and with it AI access and web access, running in the tray
//! when its window is closed.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use lens_core::error::LensError;
use serde::{Deserialize, Serialize};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, State, Window, WindowEvent};
use tauri_plugin_notification::NotificationExt;

const TRAY_ID: &str = "main";
const MENU_OPEN: &str = "open";
const MENU_QUIT: &str = "quit";

/// The "still running" notice is shown once per run.
static HINT_SHOWN: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppSettings {
    /// Closing the window hides it to the tray instead of quitting.
    pub run_in_background: bool,
}

/// App-wide settings, kept in `app.json`.
pub struct Settings {
    path: PathBuf,
    current: Mutex<AppSettings>,
}

impl Settings {
    pub fn load(path: PathBuf) -> Self {
        let current = std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
        Self { path, current: Mutex::new(current) }
    }

    pub fn get(&self) -> AppSettings {
        *self.current.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, settings: AppSettings) -> Result<(), LensError> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_vec_pretty(&settings)?;
        std::fs::write(&self.path, json)?;
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = settings;
        Ok(())
    }
}

pub fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

fn add_tray(app: &AppHandle) -> tauri::Result<()> {
    if app.tray_by_id(TRAY_ID).is_some() {
        return Ok(());
    }
    let menu = Menu::with_items(
        app,
        &[
            &MenuItem::with_id(app, MENU_OPEN, "Open MySQL Lens", true, None::<&str>)?,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, MENU_QUIT, "Quit MySQL Lens", true, None::<&str>)?,
        ],
    )?;
    let mut tray = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("MySQL Lens")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            MENU_OPEN => show_main(app),
            MENU_QUIT => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

fn remove_tray(app: &AppHandle) {
    let _ = app.remove_tray_by_id(TRAY_ID);
}

/// Puts the tray icon in place when the setting is on.
pub fn setup(app: &AppHandle) {
    if app.state::<Settings>().get().run_in_background {
        if let Err(e) = add_tray(app) {
            eprintln!("mysql-lens: could not add the tray icon: {e}");
        }
    }
}

/// Hides the main window instead of closing it while the setting is on and
/// the tray icon is there to bring it back.
pub fn on_window_event(window: &Window, event: &WindowEvent) {
    let WindowEvent::CloseRequested { api, .. } = event else {
        return;
    };
    let app = window.app_handle();
    if window.label() != "main" || !app.state::<Settings>().get().run_in_background || app.tray_by_id(TRAY_ID).is_none() {
        return;
    }
    api.prevent_close();
    let _ = window.hide();
    if !HINT_SHOWN.swap(true, Ordering::Relaxed) {
        let _ = app
            .notification()
            .builder()
            .title("MySQL Lens is still running")
            .body("AI access and web access keep working. Open or quit MySQL Lens from its tray icon.")
            .show();
    }
}

#[tauri::command]
pub fn app_settings_get(s: State<'_, Settings>) -> AppSettings {
    s.get()
}

#[tauri::command]
pub fn app_settings_set(app: AppHandle, settings: AppSettings) -> Result<AppSettings, LensError> {
    let s = app.state::<Settings>();
    if settings.run_in_background {
        add_tray(&app).map_err(|e| lens_core::error::msg(format!("The system tray is not available: {e}")))?;
    }
    s.save(settings)?;
    if !settings.run_in_background {
        remove_tray(&app);
    }
    Ok(settings)
}
