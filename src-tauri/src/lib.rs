mod audio;
mod clipboard;
mod groq;
mod models;
mod server;
mod settings;
mod speech;
mod state;
mod text_post;
mod transcribe;
mod tray;
mod window;

use state::{lock_or_recover, AppState, EngineStatus};
use std::time::Instant;
use tauri::{Emitter, Manager};
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut};

fn unregister_escape(app: &tauri::AppHandle) {
    if let Ok(cancel_shortcut) = "Escape".parse::<Shortcut>() {
        let _ = app.global_shortcut().unregister(cancel_shortcut);
    }
}

#[tauri::command]
fn get_server_error(state: tauri::State<'_, AppState>) -> Option<String> {
    lock_or_recover(&state.server).error.clone()
}

#[tauri::command]
async fn list_input_devices() -> Result<Vec<String>, String> {
    tokio::task::spawn_blocking(audio::list_input_devices)
        .await
        .map_err(|e| format!("Ошибка получения списка микрофонов: {}", e))
}

#[tauri::command]
async fn start_recording(app: tauri::AppHandle) -> Result<(), String> {
    // Open the microphone FIRST so a failed capture never leaves global Escape hijacked.
    let preferred_device = {
        let name = lock_or_recover(&app.state::<AppState>().settings)
            .input_device
            .clone();
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    };
    let app_for_mic = app.clone();
    tokio::task::spawn_blocking(move || {
        let state = app_for_mic.state::<AppState>();
        let mut recorder = lock_or_recover(&state.recorder);
        recorder.start(app_for_mic.clone(), preferred_device)
    })
    .await
    .map_err(|e| format!("Ошибка запуска записи: {}", e))??;

    if let Ok(cancel_shortcut) = "Escape".parse::<Shortcut>() {
        let _ = app.global_shortcut().register(cancel_shortcut);
    }

    // Warm up the Groq TLS socket in the background while the user is speaking.
    let is_groq = lock_or_recover(&app.state::<AppState>().settings).engine == "groq";
    if is_groq {
        tauri::async_runtime::spawn(groq::prewarm());
    }

    Ok(())
}

#[tauri::command]
async fn stop_recording(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<String, String> {
    unregister_escape(&app);

    let app_for_stop = app.clone();
    let recorded = tokio::task::spawn_blocking(move || {
        let state = app_for_stop.state::<AppState>();
        let mut recorder = lock_or_recover(&state.recorder);
        recorder.stop()
    })
    .await
    .map_err(|e| format!("Ошибка остановки записи: {}", e))??;

    let (engine, language, translate, prompt, groq_model) = {
        let s = lock_or_recover(&state.settings);
        let active_prompt = if s.translate_to_english {
            s.translate_prompt.clone()
        } else {
            s.prompt.clone()
        };
        (
            s.engine.clone(),
            s.language.clone(),
            s.translate_to_english,
            active_prompt,
            s.groq_model.clone(),
        )
    };

    if engine == "groq" {
        let key_opt = tokio::task::spawn_blocking(groq::read_key)
            .await
            .map_err(|e| format!("Ошибка чтения API-ключа: {}", e))?;
        let Some(key) = key_opt else {
            lock_or_recover(&state.groq).has_key = false;
            return Err("Не задан API-ключ Groq".to_string());
        };

        let started = Instant::now();
        let mut trace = groq::Trace::default();
        let result = groq::transcribe(
            recorded,
            &key,
            &groq_model,
            &language,
            &prompt,
            translate,
            &mut trace,
        )
        .await;
        let total_ms = started.elapsed().as_millis();

        let limits_to_store = trace.limits.take();
        if let Some(ref limits) = limits_to_store {
            lock_or_recover(&state.groq).limits = Some(limits.clone());
            let _ = app.emit("groq-limits", limits.clone());
        }

        let data_dir = settings::app_data_dir(&app);
        let result_for_log = result.clone();
        let _ = tokio::task::spawn_blocking(move || {
            groq::log_request(&data_dir, &trace, &result_for_log, total_ms);
            if let Some(limits) = limits_to_store {
                groq::store_limits(&data_dir, &limits);
            }
        })
        .await;

        return result;
    }

    if !lock_or_recover(&state.server).wanted {
        return Err("Модель выгружена".to_string());
    }

    // Resample, gate silence, and encode 16 kHz WAV off the async runtime threads.
    let wav_bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, String> {
        let speech_samples = speech::prepare_16k(&recorded.samples, recorded.sample_rate)
            .ok_or_else(|| speech::SILENT_CLIP.to_string())?;
        speech::encode_wav_16k(&speech_samples)
    })
    .await
    .map_err(|e| format!("Ошибка обработки аудио: {}", e))??;

    let (server_url, token) = state.server_url_and_token();
    let raw_text = transcribe::transcribe_audio(
        wav_bytes,
        &server_url,
        &token,
        &language,
        &prompt,
        translate,
    )
    .await?;

    Ok(text_post::post_process(&raw_text))
}

#[tauri::command]
async fn abort_recording(app: tauri::AppHandle) -> Result<(), String> {
    unregister_escape(&app);

    let app_for_abort = app.clone();
    tokio::task::spawn_blocking(move || {
        let state = app_for_abort.state::<AppState>();
        let mut recorder = lock_or_recover(&state.recorder);
        recorder.abort()
    })
    .await
    .map_err(|e| format!("Ошибка отмены записи: {}", e))?
}

#[tauri::command]
async fn copy_to_clipboard(text: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || clipboard::copy_to_clipboard(&text))
        .await
        .map_err(|e| format!("Ошибка буфера обмена: {}", e))?
}

#[tauri::command]
async fn type_text(text: String, press_enter: bool) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        match clipboard::type_text_to_active_field(&text, press_enter) {
            Ok(()) => Ok("typed".to_string()),
            Err(type_err) => {
                clipboard::copy_to_clipboard(&text).map_err(|clip_err| {
                    format!(
                        "Не удалось ввести текст ({}) и скопировать в буфер ({})",
                        type_err, clip_err
                    )
                })?;
                Ok("clipboard_fallback".to_string())
            }
        }
    })
    .await
    .map_err(|e| format!("Ошибка ввода текста: {}", e))?
}

#[tauri::command]
async fn check_server(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<bool, String> {
    if lock_or_recover(&state.settings).engine == "groq" {
        return Ok(lock_or_recover(&state.groq).has_key);
    }
    if !lock_or_recover(&state.server).wanted {
        return Ok(false);
    }
    if server::check_child_exited(&app) {
        return Ok(false);
    }

    let (server_url, token) = state.server_url_and_token();
    transcribe::check_health(&server_url, &token).await
}

#[tauri::command]
async fn get_server_health(
    state: tauri::State<'_, AppState>,
) -> Result<transcribe::ServerHealth, String> {
    let (server_url, token) = state.server_url_and_token();
    transcribe::get_health(&server_url, &token).await
}

#[tauri::command]
async fn get_load_progress(
    state: tauri::State<'_, AppState>,
) -> Result<transcribe::LoadProgress, String> {
    let (server_url, token) = state.server_url_and_token();
    transcribe::get_load_progress(&server_url, &token).await
}

#[tauri::command]
async fn load_model(
    state: tauri::State<'_, AppState>,
    model: String,
    device: String,
) -> Result<String, String> {
    if !models::is_allowed_model(&model) {
        return Err(format!("Неизвестная модель: {}", model));
    }
    if device != "cpu" && device != "cuda" {
        return Err(format!("Неизвестное устройство: {}", device));
    }
    let (server_url, token) = state.server_url_and_token();
    transcribe::load_model(&server_url, &token, &model, &device).await
}

#[tauri::command]
async fn delete_model(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    model: String,
) -> Result<(), String> {
    let active_local_model = {
        let active_name = lock_or_recover(&state.settings).model.clone();
        let srv = lock_or_recover(&state.server);
        if srv.wanted || srv.process.is_some() {
            Some(active_name)
        } else {
            None
        }
    };
    let data_dir = settings::app_data_dir(&app);

    tokio::task::spawn_blocking(move || {
        models::delete_model_in(&data_dir, &model, active_local_model.as_deref())
    })
    .await
    .map_err(|e| format!("Ошибка удаления модели: {}", e))?
}

#[tauri::command]
async fn is_model_downloaded(app: tauri::AppHandle, model: String) -> Result<bool, String> {
    let data_dir = settings::app_data_dir(&app);
    tokio::task::spawn_blocking(move || models::is_model_downloaded_in(&data_dir, &model))
        .await
        .map_err(|e| format!("Ошибка проверки модели: {}", e))?
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn update_settings(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    port: Option<u16>,
    language: Option<String>,
    model: Option<String>,
    device: Option<String>,
    hotkey: Option<String>,
    auto_type: Option<bool>,
    auto_copy: Option<bool>,
    auto_enter: Option<bool>,
    autostart: Option<bool>,
    prompt: Option<String>,
    translate_prompt: Option<String>,
    translate_to_english: Option<bool>,
    groq_model: Option<String>,
    input_device: Option<String>,
) -> Result<(), String> {
    // Validate every incoming field before mutating any state or unregistering shortcuts.
    if let Some(p) = port {
        if p == 0 {
            return Err("Некорректный порт: 0".to_string());
        }
    }
    if let Some(ref m) = model {
        if !models::is_allowed_model(m) {
            return Err(format!("Неизвестная модель: {}", m));
        }
    }
    if let Some(ref d) = device {
        if d != "cpu" && d != "cuda" {
            return Err(format!("Неизвестное устройство: {}", d));
        }
    }
    if let Some(ref gm) = groq_model {
        if !groq::MODELS.contains(&gm.as_str()) {
            return Err(format!("Неизвестная модель Groq: {}", gm));
        }
    }
    if let Some(ref hk) = hotkey {
        tray::parse_main_hotkey(hk)?;
    }

    let (old_hotkey, old_autostart) = {
        let s = lock_or_recover(&state.settings);
        (s.hotkey.clone(), s.autostart)
    };

    let mut hotkey_changed = false;
    if let Some(ref new_hk) = hotkey {
        let trimmed = new_hk.trim();
        if trimmed != old_hotkey {
            tray::replace_hotkey(&app, &old_hotkey, trimmed)?;
            hotkey_changed = true;
        }
    }

    if let Some(want_autostart) = autostart {
        if want_autostart != old_autostart {
            if let Err(e) = tray::sync_autostart(&app, want_autostart) {
                if hotkey_changed {
                    if let Some(ref new_hk) = hotkey {
                        let _ = tray::replace_hotkey(&app, new_hk.trim(), &old_hotkey);
                    }
                }
                return Err(e);
            }
        }
    }

    let snapshot = {
        let mut s = lock_or_recover(&state.settings);
        if let Some(p) = port {
            s.port = p;
        }
        if let Some(lang) = language {
            s.language = lang;
        }
        if let Some(m) = model {
            s.model = m;
        }
        if let Some(d) = device {
            s.device = d;
        }
        if let Some(hk) = hotkey {
            s.hotkey = hk.trim().to_string();
        }
        if let Some(at) = auto_type {
            s.auto_type = at;
        }
        if let Some(ac) = auto_copy {
            s.auto_copy = ac;
        }
        if let Some(ae) = auto_enter {
            s.auto_enter = ae;
        }
        if let Some(as_val) = autostart {
            s.autostart = as_val;
        }
        if let Some(pr) = prompt {
            s.prompt = pr;
        }
        if let Some(tp) = translate_prompt {
            s.translate_prompt = tp;
        }
        if let Some(t2e) = translate_to_english {
            s.translate_to_english = t2e;
        }
        if let Some(gm) = groq_model {
            s.groq_model = gm;
        }
        if let Some(dev) = input_device {
            s.input_device = dev.trim().to_string();
        }
        s.clone()
    };

    settings::save_to_disk(&app, &snapshot)
}

#[tauri::command]
fn get_settings(state: tauri::State<'_, AppState>) -> Result<settings::Settings, String> {
    Ok(lock_or_recover(&state.settings).clone())
}

#[tauri::command]
fn start_hidden() -> bool {
    std::env::args().any(|a| a == "--minimized")
}

#[tauri::command]
fn hide_window(app: tauri::AppHandle) -> Result<(), String> {
    window::hide_window(&app)
}

#[tauri::command]
fn show_window(app: tauri::AppHandle) -> Result<(), String> {
    window::show_window(&app)
}

#[tauri::command]
fn toggle_settings_size(app: tauri::AppHandle, expand: bool) -> Result<(), String> {
    window::toggle_settings_size(&app, expand)
}

#[tauri::command]
fn get_groq_limits(state: tauri::State<'_, AppState>) -> Option<groq::Limits> {
    lock_or_recover(&state.groq).limits.clone()
}

#[tauri::command]
fn get_engine_status(state: tauri::State<'_, AppState>) -> EngineStatus {
    state.engine_status()
}

#[tauri::command]
async fn unload_local_model(app: tauri::AppHandle) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        server::unload_local(&app);
    })
    .await
    .map_err(|e| format!("Ошибка выгрузки модели: {}", e))
}

#[tauri::command]
async fn load_local_model(app: tauri::AppHandle) -> Result<(), String> {
    let is_groq = lock_or_recover(&app.state::<AppState>().settings).engine == "groq";
    if is_groq {
        return Err("Сначала переключитесь на локальный режим".to_string());
    }
    tokio::task::spawn_blocking(move || {
        server::load_local(&app);
    })
    .await
    .map_err(|e| format!("Ошибка запуска локального сервера: {}", e))
}

#[tauri::command]
async fn set_engine(app: tauri::AppHandle, engine: String) -> Result<EngineStatus, String> {
    if engine != "local" && engine != "groq" {
        return Err(format!("Неизвестный движок: {}", engine));
    }

    tokio::task::spawn_blocking(move || -> Result<EngineStatus, String> {
        let state = app.state::<AppState>();
        let snapshot = {
            let mut s = lock_or_recover(&state.settings);
            s.engine = engine.clone();
            s.clone()
        };
        settings::save_to_disk(&app, &snapshot)?;

        if engine == "groq" {
            server::unload_local(&app);
        } else {
            server::load_local(&app);
        }
        Ok(state.engine_status())
    })
    .await
    .map_err(|e| format!("Ошибка переключения движка: {}", e))?
}

#[tauri::command]
async fn set_groq_key(app: tauri::AppHandle, key: String) -> Result<EngineStatus, String> {
    tokio::task::spawn_blocking(move || -> Result<EngineStatus, String> {
        groq::write_key(&key)?;
        let state = app.state::<AppState>();
        lock_or_recover(&state.groq).has_key = !key.trim().is_empty();
        tray::on_engine_state_changed(&app);
        Ok(state.engine_status())
    })
    .await
    .map_err(|e| format!("Ошибка сохранения API-ключа: {}", e))?
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "windows")]
    window::ensure_webview2();

    let builder = tauri::Builder::default();

    // Register single-instance FIRST so duplicate launches exit before grabbing shortcuts/tray.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
        let _ = app.emit("tray-show", ());
    }));

    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tray::build_shortcut_plugin())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .plugin(tauri_plugin_opener::init())
        .manage(AppState::new())
        .invoke_handler(tauri::generate_handler![
            start_recording,
            stop_recording,
            abort_recording,
            list_input_devices,
            copy_to_clipboard,
            type_text,
            check_server,
            get_server_health,
            get_load_progress,
            load_model,
            delete_model,
            is_model_downloaded,
            update_settings,
            get_settings,
            start_hidden,
            get_server_error,
            hide_window,
            toggle_settings_size,
            show_window,
            get_engine_status,
            unload_local_model,
            load_local_model,
            set_engine,
            set_groq_key,
            get_groq_limits,
        ])
        .setup(move |app| {
            let app_handle = app.handle().clone();
            let saved = settings::load_from_disk(&app_handle);
            let data_dir = settings::app_data_dir(&app_handle);

            {
                let state = app.state::<AppState>();
                *lock_or_recover(&state.settings) = saved.clone();
                let mut groq_rt = lock_or_recover(&state.groq);
                groq_rt.limits = groq::load_limits(&data_dir);
                groq_rt.has_key = groq::read_key().is_some();
            }

            if let Err(e) = tray::sync_autostart(&app_handle, saved.autostart) {
                eprintln!("[Sottora] Autostart sync warning: {}", e);
            }

            if let Err(e) = tray::register_hotkey(&app_handle, &saved.hotkey) {
                eprintln!("[Sottora] Initial hotkey registration failed: {}", e);
            }

            tray::setup_tray(app, &saved.hotkey)?;

            if saved.engine != "groq" {
                server::spawn_server(&app_handle);
            }
            tray::on_engine_state_changed(&app_handle);

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Sottora")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(state) = app.try_state::<AppState>() {
                    server::kill_server(&state);
                }
            }
        });
}

// `tauri-build` only links its Common Controls v6 manifest onto bin targets (`rustc-link-arg-bins`),
// so the `--lib` test harness on Windows needs the ComCtl32 v6 manifest directive to resolve
// `comctl32.dll!TaskDialogIndirect` / `SetWindowSubclass` at startup.
#[cfg(all(test, target_os = "windows", target_env = "msvc"))]
#[used]
#[link_section = ".drectve"]
static TEST_COMCTL32_MANIFEST_DIRECTIVE: [u8; 184] =
    *b" /manifest:embed /manifestdependency:\"type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'\" ";
