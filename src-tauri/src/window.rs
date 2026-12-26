//! Window visibility, monitor work-area positioning, settings drawer animation, and WebView2 check.

use crate::state::AppState;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};
use tauri::Manager;

pub const PANEL_WIDTH: f64 = 410.0;
pub const PANEL_HEIGHT: f64 = 68.0;
pub const MAX_SETTINGS_HEIGHT: f64 = 530.0;
const WORK_AREA_MARGIN: f64 = 24.0;

fn active_monitor(window: &tauri::WebviewWindow) -> Option<tauri::Monitor> {
    window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| window.primary_monitor().ok().flatten())
}

fn work_area_logical(monitor: &tauri::Monitor) -> (f64, f64, f64, f64, f64) {
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    (
        area.position.x as f64 / scale,
        area.position.y as f64 / scale,
        area.size.width as f64 / scale,
        area.size.height as f64 / scale,
        scale,
    )
}

/// Bottom-center placement strictly inside the monitor's usable work area (above the taskbar).
pub fn compute_show_position(
    work_x: f64,
    work_y: f64,
    work_w: f64,
    work_h: f64,
    win_w: f64,
    win_h: f64,
) -> (f64, f64) {
    let x = work_x + ((work_w - win_w) / 2.0).max(0.0);
    let max_y = (work_y + work_h - win_h).max(work_y);
    let y = (work_y + work_h - win_h - WORK_AREA_MARGIN).clamp(work_y, max_y);
    (x, y)
}

/// Compute clamped `(target_y, target_height)` for expanding/collapsing the settings drawer
/// upward from the panel's bottom edge without ever clipping off-screen on high-DPI laptops.
pub fn compute_settings_bounds(
    work_y: f64,
    work_h: f64,
    start_y: f64,
    start_h: f64,
    expand: bool,
) -> (f64, f64) {
    let target_height = if expand {
        (work_h - WORK_AREA_MARGIN).clamp(PANEL_HEIGHT, MAX_SETTINGS_HEIGHT)
    } else {
        PANEL_HEIGHT
    };
    let bottom_edge_y = start_y + start_h;
    let max_y = (work_y + work_h - target_height).max(work_y);
    let target_y = (bottom_edge_y - target_height).clamp(work_y, max_y);
    (target_y, target_height)
}

/// Hide the window after the 260 ms CSS shrink animation unless a newer `show_window` invalidated
/// this hide generation.
pub fn hide_window(app: &tauri::AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let gen = state.hide_gen.fetch_add(1, Ordering::SeqCst) + 1;
    state.resize_gen.fetch_add(1, Ordering::SeqCst);

    if let Some(window) = app.get_webview_window("main") {
        let app_clone = app.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(260));
            if app_clone
                .state::<AppState>()
                .hide_gen
                .load(Ordering::SeqCst)
                != gen
            {
                return;
            }
            let _ = window.hide();
            let _ = window.set_size(tauri::Size::Logical(tauri::LogicalSize::new(
                PANEL_WIDTH,
                PANEL_HEIGHT,
            )));
        });
    }
    Ok(())
}

/// Show and focus the floating panel cleanly at bottom-center within the active monitor work area.
pub fn show_window(app: &tauri::AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    state.hide_gen.fetch_add(1, Ordering::SeqCst);
    state.resize_gen.fetch_add(1, Ordering::SeqCst);

    if let Some(window) = app.get_webview_window("main") {
        if !window.is_visible().unwrap_or(true) {
            if let Some(monitor) = active_monitor(&window) {
                let (work_x, work_y, work_w, work_h, scale) = work_area_logical(&monitor);
                let size = window.inner_size().unwrap_or(tauri::PhysicalSize::new(
                    (PANEL_WIDTH * scale) as u32,
                    (PANEL_HEIGHT * scale) as u32,
                ));
                let win_h = (size.height as f64 / scale).max(PANEL_HEIGHT);
                let (x, y) =
                    compute_show_position(work_x, work_y, work_w, work_h, PANEL_WIDTH, win_h);
                let _ =
                    window.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
                        (x * scale).round() as i32,
                        (y * scale).round() as i32,
                    )));
            }
            let _ = window.show();
        }
        let _ = window.set_focus();
    }
    Ok(())
}

/// Smoothly expand or collapse the settings drawer while clamping inside the monitor work area.
pub fn toggle_settings_size(app: &tauri::AppHandle, expand: bool) -> Result<(), String> {
    let state = app.state::<AppState>();
    let gen = state.resize_gen.fetch_add(1, Ordering::SeqCst) + 1;

    let Some(window) = app.get_webview_window("main") else {
        return Ok(());
    };
    let Some(monitor) = active_monitor(&window) else {
        return Ok(());
    };

    let (work_x, work_y, work_w, work_h, scale) = work_area_logical(&monitor);
    let start_size = window.inner_size().unwrap_or(tauri::PhysicalSize::new(
        (PANEL_WIDTH * scale) as u32,
        (PANEL_HEIGHT * scale) as u32,
    ));
    let start_pos = window
        .outer_position()
        .unwrap_or(tauri::PhysicalPosition::new(0, 0));

    let start_height = start_size.height as f64 / scale;
    let start_y = start_pos.y as f64 / scale;
    let max_x = (work_x + work_w - PANEL_WIDTH).max(work_x);
    let x = (start_pos.x as f64 / scale).clamp(work_x, max_x);

    let (target_y, target_height) =
        compute_settings_bounds(work_y, work_h, start_y, start_height, expand);

    let app_clone = app.clone();
    thread::spawn(move || {
        let duration = Duration::from_millis(300);
        let start_time = Instant::now();
        let step_delay = Duration::from_millis(4);

        loop {
            if app_clone
                .state::<AppState>()
                .resize_gen
                .load(Ordering::SeqCst)
                != gen
            {
                return;
            }
            let elapsed = start_time.elapsed();
            if elapsed >= duration {
                break;
            }
            let t = elapsed.as_secs_f64() / duration.as_secs_f64();
            let eased = 1.0 - (1.0 - t).powi(3);
            let current_height = start_height + (target_height - start_height) * eased;
            let current_y = start_y + (target_y - start_y) * eased;

            apply_window_bounds(&window, x, current_y, PANEL_WIDTH, current_height, scale);
            thread::sleep(step_delay);
        }

        if app_clone
            .state::<AppState>()
            .resize_gen
            .load(Ordering::SeqCst)
            == gen
        {
            apply_window_bounds(&window, x, target_y, PANEL_WIDTH, target_height, scale);
        }
    });

    Ok(())
}

fn apply_window_bounds(window: &tauri::WebviewWindow, x: f64, y: f64, w: f64, h: f64, scale: f64) {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER};

        if let Ok(hwnd_ptr) = window.hwnd() {
            let hwnd = HWND(hwnd_ptr.0 as _);
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    (x * scale).round() as i32,
                    (y * scale).round() as i32,
                    (w * scale).round() as i32,
                    (h * scale).round() as i32,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = window.set_size(tauri::Size::Logical(tauri::LogicalSize::new(w, h)));
        let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
            (x * scale).round() as i32,
            (y * scale).round() as i32,
        )));
    }
}

/// Show a native message box before Tauri is initialized.
#[cfg(target_os = "windows")]
pub fn native_error_box(title: &str, text: &str) {
    use windows::core::HSTRING;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from(title),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// Portable builds ship no WebView2 bootstrapper; inform the user instead of exiting silently.
#[cfg(target_os = "windows")]
pub fn ensure_webview2() {
    if tauri::webview_version().is_ok() {
        return;
    }
    native_error_box(
        "Sottora: не хватает компонента Windows",
        "Не установлен Microsoft Edge WebView2 Runtime — без него приложение не может \
         открыть своё окно.\n\n\
         Скачайте его бесплатно с сайта Microsoft (запрос \"WebView2 Runtime\"), \
         либо установите Sottora через установщик — он ставит этот компонент сам.",
    );
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_position_centers_within_work_area() {
        // Multi-monitor secondary monitor starting at x=1920, y=100
        let (x, y) = compute_show_position(1920.0, 100.0, 1920.0, 1040.0, 410.0, 68.0);
        assert!((x - (1920.0 + (1920.0 - 410.0) / 2.0)).abs() < 1e-6);
        assert!((y - (100.0 + 1040.0 - 68.0 - 24.0)).abs() < 1e-6);
    }

    #[test]
    fn settings_drawer_clamps_on_1080p_at_200_percent_scaling() {
        // 1920x1080 @ 200% scaling with 40 logical px taskbar -> work_h = 500
        let (target_y, target_h) = compute_settings_bounds(0.0, 500.0, 408.0, 68.0, true);
        assert_eq!(target_h, 476.0);
        assert!(
            target_y >= 0.0,
            "settings must never fly above work area top"
        );
        assert!(target_y + target_h <= 500.0);
    }

    #[test]
    fn settings_drawer_uses_full_530_height_on_large_display() {
        let (target_y, target_h) = compute_settings_bounds(0.0, 1040.0, 948.0, 68.0, true);
        assert_eq!(target_h, MAX_SETTINGS_HEIGHT);
        assert_eq!(target_y, 948.0 + 68.0 - MAX_SETTINGS_HEIGHT);
    }

    #[test]
    fn settings_collapse_returns_to_panel_height() {
        let (target_y, target_h) = compute_settings_bounds(0.0, 1040.0, 486.0, 530.0, false);
        assert_eq!(target_h, PANEL_HEIGHT);
        assert_eq!(target_y, 486.0 + 530.0 - PANEL_HEIGHT);
    }
}
