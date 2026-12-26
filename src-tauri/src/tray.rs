//! System tray icon, unified global shortcut registration, and Windows autostart registry sync.

use crate::server;
use crate::state::{lock_or_recover, AppState};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{
    menu::{MenuBuilder, MenuEvent, MenuItem, MenuItemBuilder},
    tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager,
};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

/// Managed handle keeping the tray icon alive and allowing live tooltip/menu updates.
pub struct TrayHandle {
    pub tray: TrayIcon<tauri::Wry>,
    pub model_item: MenuItem<tauri::Wry>,
}

static LAST_HOTKEY_TIME: Mutex<Option<Instant>> = Mutex::new(None);

/// Single global-shortcut handler used for both startup and dynamically updated shortcuts.
/// Never use `on_shortcut` alongside `with_handler` to prevent double-firing.
pub fn build_shortcut_plugin() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    tauri_plugin_global_shortcut::Builder::new()
        .with_handler(|app, shortcut, event| {
            if event.state() != ShortcutState::Pressed {
                return;
            }
            if let Ok(escape) = "Escape".parse::<Shortcut>() {
                if shortcut == &escape {
                    let _ = app.emit("abort-pressed", ());
                    return;
                }
            }

            // Debounce OS key auto-repeat when the user holds the shortcut briefly.
            let mut last_time = lock_or_recover(&LAST_HOTKEY_TIME);
            let now = Instant::now();
            if let Some(prev) = *last_time {
                if now.duration_since(prev) < Duration::from_millis(500) {
                    return;
                }
            }
            *last_time = Some(now);
            let _ = app.emit("hotkey-pressed", ());
        })
        .build()
}

/// Validate a main recording shortcut, rejecting empty strings and the reserved `Escape` key.
pub fn parse_main_hotkey(hk: &str) -> Result<Shortcut, String> {
    let trimmed = hk.trim();
    if trimmed.is_empty() {
        return Err("Горячая клавиша не может быть пустой".to_string());
    }
    let sc = trimmed
        .parse::<Shortcut>()
        .map_err(|_| format!("Неверный формат горячей клавиши: {}", trimmed))?;
    if let Ok(escape) = "Escape".parse::<Shortcut>() {
        if sc == escape {
            return Err("Клавиша Escape зарезервирована для отмены записи".to_string());
        }
    }
    Ok(sc)
}

pub fn register_hotkey(app: &tauri::AppHandle, hk: &str) -> Result<(), String> {
    let sc = parse_main_hotkey(hk)?;
    app.global_shortcut()
        .register(sc)
        .map_err(|e| format!("Не удалось зарегистрировать горячую клавишу: {}", e))
}

/// Atomically swap the global recording shortcut: validates `new_hk` before touching the old
/// shortcut, rolls back on failure, and keeps the tray tooltip in sync.
pub fn replace_hotkey(app: &tauri::AppHandle, old_hk: &str, new_hk: &str) -> Result<(), String> {
    let new_sc = parse_main_hotkey(new_hk)?;
    let old_sc = old_hk.trim().parse::<Shortcut>().ok();

    if old_sc == Some(new_sc) {
        update_tooltip(app, new_hk.trim());
        return Ok(());
    }

    if let Some(old) = old_sc {
        let _ = app.global_shortcut().unregister(old);
    }

    if let Err(e) = app.global_shortcut().register(new_sc) {
        if let Some(old) = old_sc {
            let _ = app.global_shortcut().register(old);
        }
        return Err(format!(
            "Не удалось зарегистрировать горячую клавишу: {}",
            e
        ));
    }

    update_tooltip(app, new_hk.trim());
    Ok(())
}

pub fn update_tooltip(app: &tauri::AppHandle, hotkey: &str) {
    if let Some(handle) = app.try_state::<TrayHandle>() {
        let _ = handle
            .tray
            .set_tooltip(Some(format!("Sottora — {}", hotkey)));
    }
}

/// Sync the tray menu's model toggle label and notify the UI that engine state changed.
pub fn on_engine_state_changed(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let is_groq = lock_or_recover(&state.settings).engine == "groq";
    let loaded = lock_or_recover(&state.server).wanted;

    if let Some(handle) = app.try_state::<TrayHandle>() {
        let label = if is_groq {
            "☁️ Режим Groq API"
        } else if loaded {
            "⏏️ Выгрузить модель"
        } else {
            "📥 Загрузить модель"
        };
        let _ = handle.model_item.set_text(label);
        let _ = handle.model_item.set_enabled(!is_groq);
    }
    let _ = app.emit("engine-changed", ());
}

/// Format the quoted Windows Run-key command so spaces in user paths work reliably.
pub fn format_autostart_command(exe_path: &Path) -> String {
    format!("\"{}\" --minimized", exe_path.display())
}

/// Reconcile OS autostart with `want`, self-healing unquoted or stale moved binary paths in
/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Sottora`.
pub fn sync_autostart(app: &tauri::AppHandle, want: bool) -> Result<(), String> {
    let actual = app
        .autolaunch()
        .is_enabled()
        .map_err(|e| format!("Не удалось проверить состояние автозапуска: {}", e))?;

    if want {
        if !actual {
            app.autolaunch()
                .enable()
                .map_err(|e| format!("Не удалось включить автозапуск: {}", e))?;
        }
        #[cfg(target_os = "windows")]
        if let Err(e) = ensure_quoted_autostart_registry() {
            eprintln!("[Sottora] Autostart registry self-heal warning: {}", e);
        }
    } else if actual {
        app.autolaunch()
            .disable()
            .map_err(|e| format!("Не удалось отключить автозапуск: {}", e))?;
    }

    Ok(())
}

#[cfg(target_os = "windows")]
fn ensure_quoted_autostart_registry() -> Result<(), String> {
    use windows::core::w;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_READ, KEY_WRITE, REG_SZ, REG_VALUE_TYPE,
    };

    struct RegKeyGuard(HKEY);
    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let expected = format_autostart_command(&exe);

    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
            Some(0),
            KEY_READ | KEY_WRITE,
            &mut hkey,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!("RegOpenKeyExW failed: {:?}", status));
    }
    let key_guard = RegKeyGuard(hkey);

    // Check current value; rewrite only when missing, unquoted, or pointing to an old exe path.
    let mut reg_type = REG_VALUE_TYPE(0);
    let mut byte_len: u32 = 0;
    let current = unsafe {
        let q1 = RegQueryValueExW(
            key_guard.0,
            w!("Sottora"),
            None,
            Some(&mut reg_type),
            None,
            Some(&mut byte_len),
        );
        if q1 == ERROR_SUCCESS && reg_type == REG_SZ && byte_len >= 2 {
            let mut raw = vec![0u8; byte_len as usize];
            let q2 = RegQueryValueExW(
                key_guard.0,
                w!("Sottora"),
                None,
                Some(&mut reg_type),
                Some(raw.as_mut_ptr()),
                Some(&mut byte_len),
            );
            if q2 == ERROR_SUCCESS {
                let wide: Vec<u16> = raw[..byte_len as usize]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let trimmed = wide.split(|&c| c == 0).next().unwrap_or(&[]);
                Some(String::from_utf16_lossy(trimmed))
            } else {
                None
            }
        } else {
            None
        }
    };

    if current.as_deref() == Some(expected.as_str()) {
        return Ok(());
    }

    let wide: Vec<u16> = expected.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes: Vec<u8> = wide.iter().flat_map(|u| u.to_le_bytes()).collect();
    let write_status =
        unsafe { RegSetValueExW(key_guard.0, w!("Sottora"), Some(0), REG_SZ, Some(&bytes)) };
    if write_status != ERROR_SUCCESS {
        return Err(format!("RegSetValueExW failed: {:?}", write_status));
    }

    Ok(())
}

/// Build the system tray icon & menu and store its `TrayHandle` in app state.
pub fn setup_tray(app: &mut tauri::App, initial_hotkey: &str) -> tauri::Result<()> {
    let icon = app
        .default_window_icon()
        .cloned()
        .expect("No default icon found.");

    let toggle_item = MenuItemBuilder::with_id("toggle", "🎙️ Запись").build(app)?;
    let settings_item = MenuItemBuilder::with_id("settings", "⚙️ Настройки").build(app)?;
    let restart_item = MenuItemBuilder::with_id("restart", "🔄 Перезапустить сервер").build(app)?;
    let model_item = MenuItemBuilder::with_id("model", "⏏️ Выгрузить модель").build(app)?;
    let quit_item = MenuItemBuilder::with_id("quit", "Выход").build(app)?;

    let menu = MenuBuilder::new(app)
        .item(&toggle_item)
        .separator()
        .item(&settings_item)
        .item(&model_item)
        .item(&restart_item)
        .separator()
        .item(&quit_item)
        .build()?;

    let tooltip = format!("Sottora — {}", initial_hotkey);

    let tray = TrayIconBuilder::new()
        .icon(icon)
        .tooltip(&tooltip)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(
            |app: &tauri::AppHandle, event: MenuEvent| match event.id().as_ref() {
                // Emit events only; the frontend invokes `show_window` so positioning stays uniform.
                "toggle" => {
                    let _ = app.emit("hotkey-pressed", ());
                }
                "settings" => {
                    let _ = app.emit("open-settings", ());
                }
                "restart" => {
                    let is_local =
                        lock_or_recover(&app.state::<AppState>().settings).engine == "local";
                    if is_local {
                        let _ = app.emit("restart-server", ());
                        let app_clone = app.clone();
                        std::thread::spawn(move || {
                            server::spawn_server(&app_clone);
                            on_engine_state_changed(&app_clone);
                        });
                    }
                }
                "model" => {
                    let app_clone = app.clone();
                    std::thread::spawn(move || {
                        let state = app_clone.state::<AppState>();
                        let is_local = lock_or_recover(&state.settings).engine == "local";
                        if !is_local {
                            return;
                        }
                        let loaded = lock_or_recover(&state.server).wanted;
                        if loaded {
                            server::unload_local(&app_clone);
                        } else {
                            server::load_local(&app_clone);
                        }
                    });
                }
                "quit" => {
                    if let Some(state) = app.try_state::<AppState>() {
                        server::kill_server(&state);
                    }
                    app.exit(0);
                }
                _ => {}
            },
        )
        .on_tray_icon_event(|tray: &TrayIcon, event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle();
                if let Some(window) = app.get_webview_window("main") {
                    if window.is_visible().unwrap_or(false) {
                        let _ = app.emit("tray-hide", ());
                    } else {
                        let _ = app.emit("tray-show", ());
                    }
                }
            }
        })
        .build(app)?;

    app.manage(TrayHandle { tray, model_item });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn rejects_escape_and_blank_main_hotkeys() {
        assert!(parse_main_hotkey("").is_err());
        assert!(parse_main_hotkey("   ").is_err());
        assert!(parse_main_hotkey("Escape").is_err());
        assert!(parse_main_hotkey("escape").is_err());
        assert!(parse_main_hotkey("Ctrl+Shift+Space").is_ok());
    }

    #[test]
    fn quotes_autostart_path_with_spaces() {
        let p = PathBuf::from(r"C:\Users\Ivan Ivanov\AppData\Local\Sottora\Sottora.exe");
        assert_eq!(
            format_autostart_command(&p),
            "\"C:\\Users\\Ivan Ivanov\\AppData\\Local\\Sottora\\Sottora.exe\" --minimized"
        );
    }
}
