mod audio;
mod clipboard;
mod groq;
mod speech;
mod transcribe;

use audio::AudioRecorder;
use std::fs;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use tauri::{
    menu::{MenuBuilder, MenuEvent, MenuItemBuilder},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager,
};
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(default)] // Ensure missing fields in legacy JSON configs are loaded from Default
struct Settings {
    port: u16,
    language: String,
    model: String,
    device: String,
    hotkey: String,
    auto_type: bool,
    auto_copy: bool,
    auto_enter: bool,
    autostart: bool,
    prompt: String,
    translate_prompt: String,
    translate_to_english: bool,
    /// "local" (faster-whisper server) or "groq" (cloud API).
    engine: String,
    /// Groq model for transcription (translation always uses whisper-large-v3).
    groq_model: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            port: 41215,
            language: "ru".to_string(),
            model: "medium".to_string(),
            device: "cpu".to_string(),
            hotkey: "Ctrl+Shift+Space".to_string(),
            auto_type: true,
            auto_copy: false,
            auto_enter: false,
            autostart: false,
            prompt: "".to_string(),
            translate_prompt: "".to_string(),
            translate_to_english: false,
            engine: "local".to_string(),
            groq_model: groq::DEFAULT_MODEL.to_string(),
        }
    }
}

fn get_app_data_dir(app: &tauri::AppHandle) -> PathBuf {
    let path = app
        .path()
        .app_local_data_dir()
        .unwrap_or_else(|_| PathBuf::from("."));
    let _ = fs::create_dir_all(&path);
    path
}

fn get_settings_path(app: &tauri::AppHandle) -> PathBuf {
    let mut path = get_app_data_dir(app);
    path.push("settings.json");
    path
}

fn load_settings_from_disk(app: &tauri::AppHandle) -> Settings {
    let path = get_settings_path(app);
    if let Ok(data) = fs::read_to_string(&path) {
        if let Ok(mut s) = serde_json::from_str::<Settings>(&data) {
            if s.port == 8080 {
                s.port = 41215;
            }
            return s;
        }
    }
    Settings::default()
}

fn save_settings_to_disk(app: &tauri::AppHandle, settings: &Settings) {
    let path = get_settings_path(app);
    if let Ok(data) = serde_json::to_string_pretty(settings) {
        let _ = fs::write(path, data);
    }
}

/// Read the whole settings block out of the shared state into a Settings struct.
fn snapshot_settings(state: &AppState) -> Settings {
    Settings {
        port: *state.port.lock().unwrap(),
        language: state.language.lock().unwrap().clone(),
        model: state.model.lock().unwrap().clone(),
        device: state.device.lock().unwrap().clone(),
        hotkey: state.hotkey.lock().unwrap().clone(),
        auto_type: *state.auto_type.lock().unwrap(),
        auto_copy: *state.auto_copy.lock().unwrap(),
        auto_enter: *state.auto_enter.lock().unwrap(),
        autostart: *state.autostart.lock().unwrap(),
        prompt: state.prompt.lock().unwrap().clone(),
        translate_prompt: state.translate_prompt.lock().unwrap().clone(),
        translate_to_english: *state.translate_to_english.lock().unwrap(),
        engine: state.engine.lock().unwrap().clone(),
        groq_model: state.groq_model.lock().unwrap().clone(),
    }
}

/// Locate the frozen transcription server next to the app.
///
/// Several layouts have to work: the NSIS/MSI bundle nests bundled resources under `_up_`,
/// while a portable unzip just has `server\` sitting beside `Sottora.exe`.
fn find_server_exe(app: &tauri::AppHandle) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Ok(res) = app.path().resource_dir() {
        candidates.push(
            res.join("_up_")
                .join("dist")
                .join("server")
                .join("server.exe"),
        );
        candidates.push(res.join("dist").join("server").join("server.exe"));
        candidates.push(res.join("server").join("server.exe"));
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("server").join("server.exe"));
            candidates.push(dir.join("dist").join("server").join("server.exe"));
        }
    }

    candidates.into_iter().find(|p| p.is_file())
}

/// Walk up from the executable looking for an unfrozen `server.py` — development runs only.
fn find_dev_script() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let mut dir = exe.parent()?.to_path_buf();
    loop {
        let candidate = dir.join("server.py");
        if candidate.is_file() {
            return Some(candidate);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// Where the transcription server's stdout and stderr are written.
fn server_log_path(app: &tauri::AppHandle) -> PathBuf {
    let mut path = get_app_data_dir(app);
    path.push("server.log");
    path
}

/// Last non-empty lines of that log, so a failure can be shown instead of guessed at.
fn server_log_tail(app: &tauri::AppHandle, lines: usize) -> String {
    let Ok(text) = fs::read_to_string(server_log_path(app)) else {
        return String::new();
    };
    let all: Vec<&str> = text.lines().map(str::trim_end).filter(|l| !l.is_empty()).collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

fn get_server_command(
    app: &tauri::AppHandle,
    port: u16,
    model_str: &str,
    device_str: &str,
) -> Result<Command, String> {
    let mut cmd = if let Some(exe) = find_server_exe(app) {
        Command::new(&exe)
    } else if let Some(script) = find_dev_script() {
        // Development only: run the unfrozen server with the system Python.
        let mut c = Command::new("python");
        c.arg(&script);
        c
    } else {
        return Err("Не найден компонент распознавания речи (server.exe).\n\n\
             Похоже, приложение запущено без сопутствующих файлов. \
             Установите его через установщик или распакуйте портативный архив целиком, \
             не вынимая Sottora.exe из папки."
            .to_string());
    };

    let data_dir = get_app_data_dir(app).to_string_lossy().to_string();
    cmd.arg("--port")
        .arg(port.to_string())
        .arg("--data-dir")
        .arg(&data_dir)
        .env("WHISPER_MODEL", model_str)
        .env("WHISPER_DEVICE", device_str);

    // Send the server's output to a log file. It used to be inherited, but a windowed app has
    // no console attached, so every Python traceback went nowhere and a dead server left no
    // trace of why it died.
    match std::fs::File::create(server_log_path(app)) {
        Ok(log) => {
            let err = log.try_clone();
            cmd.stdout(std::process::Stdio::from(log));
            match err {
                Ok(e) => cmd.stderr(std::process::Stdio::from(e)),
                Err(_) => cmd.stderr(std::process::Stdio::null()),
            };
        }
        Err(_) => {
            cmd.stdout(std::process::Stdio::null());
            cmd.stderr(std::process::Stdio::null());
        }
    }

    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    Ok(cmd)
}

/// Windows Job Object for server process lifecycle to force-kill Python server process when main app closes.
#[cfg(target_os = "windows")]
mod winjob {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

    pub struct Job(HANDLE);
    // Job object handles are usable from any thread; we only ever touch it through Win32 calls.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    pub fn create() -> Option<Job> {
        unsafe {
            let handle = CreateJobObjectW(None, None).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .ok()?;
            Some(Job(handle))
        }
    }

    pub fn assign(job: &Job, pid: u32) {
        unsafe {
            if let Ok(proc) = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid) {
                let _ = AssignProcessToJobObject(job.0, proc);
                let _ = CloseHandle(proc);
            }
        }
    }
}

#[cfg(target_os = "windows")]
lazy_static::lazy_static! {
    static ref SERVER_JOB: Option<winjob::Job> = winjob::create();
}

struct AppState {
    recorder: Mutex<AudioRecorder>,
    port: Mutex<u16>,
    language: Mutex<String>,
    model: Mutex<String>,
    device: Mutex<String>,
    hotkey: Mutex<String>,
    auto_type: Mutex<bool>,
    auto_copy: Mutex<bool>,
    auto_enter: Mutex<bool>,
    autostart: Mutex<bool>,
    prompt: Mutex<String>,
    translate_prompt: Mutex<String>,
    translate_to_english: Mutex<bool>,
    engine: Mutex<String>,
    groq_model: Mutex<String>,
    /// Quota from the latest Groq response; also kept on disk so it survives a restart.
    groq_limits: Mutex<Option<groq::Limits>>,
    /// False after the user unloads the local model (or switches to Groq): the server is
    /// stopped on purpose and must not be reported as crashed or restarted behind their back.
    server_wanted: Mutex<bool>,
    server_process: Mutex<Option<Child>>,
    /// Why the transcription server could not be started, if it could not be.
    /// Surfaced to the UI so a broken install reports itself instead of looking like a slow one.
    server_error: Mutex<Option<String>>,
}

/// Tray menu entry that unloads or loads the local model; its label follows the state.
struct TrayModelItem(tauri::menu::MenuItem<tauri::Wry>);

lazy_static::lazy_static! {
    static ref LAST_HOTKEY_TIME: Mutex<Option<Instant>> = Mutex::new(None);
}

fn build_url(port: u16) -> String {
    format!("http://127.0.0.1:{}", port)
}

/// Kill the Python server and reap it. `kill()` alone leaves the child handle unwaited,
/// so the OS keeps the process entry around as a zombie.
fn kill_server(state: &AppState) {
    if let Ok(mut slot) = state.server_process.lock() {
        if let Some(mut child) = slot.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Stop any running server and start a fresh one bound to the kill-on-close job object.
/// Both the boot path and the tray "restart" item go through here, so they can't drift apart.
fn spawn_server(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();

    // Reap the previous child first, otherwise the new one fights it for the same port
    kill_server(&state);
    *state.server_wanted.lock().unwrap() = true;

    let (port, model_str, device_str) = (
        *state.port.lock().unwrap(),
        state.model.lock().unwrap().clone(),
        state.device.lock().unwrap().clone(),
    );

    let mut cmd = match get_server_command(app, port, &model_str, &device_str) {
        Ok(cmd) => cmd,
        Err(e) => {
            eprintln!("[Sottora] {}", e);
            *state.server_error.lock().unwrap() = Some(e);
            return;
        }
    };

    match cmd.spawn() {
        Ok(child) => {
            #[cfg(target_os = "windows")]
            {
                if let Some(job) = SERVER_JOB.as_ref() {
                    winjob::assign(job, child.id());
                }
            }
            *state.server_process.lock().unwrap() = Some(child);
            *state.server_error.lock().unwrap() = None;
        }
        Err(e) => {
            let msg = format!(
                "Не удалось запустить компонент распознавания речи.\n\nПодробности: {}",
                e
            );
            eprintln!("[Sottora] {}", msg);
            *state.server_error.lock().unwrap() = Some(msg);
        }
    }
}

/// Returns the reason the server could not start, or null when everything is fine.
#[tauri::command]
fn get_server_error(state: tauri::State<'_, AppState>) -> Option<String> {
    state.server_error.lock().ok().and_then(|e| e.clone())
}

#[tauri::command]
fn start_recording(app: tauri::AppHandle, state: tauri::State<'_, AppState>) -> Result<(), String> {
    // Register global Escape key to abort recording
    if let Ok(cancel_shortcut) = "Escape".parse::<Shortcut>() {
        let _ = app.global_shortcut().register(cancel_shortcut);
    }

    // Open the connection to Groq while the user talks, so the upload doesn't also have to
    // wait for a TCP + TLS handshake once they stop.
    if state.engine.lock().map_err(|e| e.to_string())?.as_str() == "groq" {
        tauri::async_runtime::spawn(groq::prewarm());
    }

    let mut recorder = state.recorder.lock().map_err(|e| e.to_string())?;
    recorder.start(app)
}

#[tauri::command]
async fn stop_recording(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<String, String> {
    // Unregister global Escape key
    if let Ok(cancel_shortcut) = "Escape".parse::<Shortcut>() {
        let _ = app.global_shortcut().unregister(cancel_shortcut);
    }

    let wav_bytes = {
        let mut recorder = state.recorder.lock().map_err(|e| e.to_string())?;
        recorder.stop()?
    };
    let port = *state.port.lock().map_err(|e| e.to_string())?;
    let server_url = build_url(port);
    let language = state.language.lock().map_err(|e| e.to_string())?.clone();
    let translate = *state
        .translate_to_english
        .lock()
        .map_err(|e| e.to_string())?;
    let prompt = if translate {
        state
            .translate_prompt
            .lock()
            .map_err(|e| e.to_string())?
            .clone()
    } else {
        state.prompt.lock().map_err(|e| e.to_string())?.clone()
    };

    let engine = state.engine.lock().map_err(|e| e.to_string())?.clone();
    if engine == "groq" {
        let key = groq::read_key().ok_or_else(|| "Не задан API-ключ Groq".to_string())?;
        let model = state.groq_model.lock().map_err(|e| e.to_string())?.clone();
        // groq::transcribe runs the speech gate itself and also trims the clip to the speech.
        let started = Instant::now();
        let mut trace = groq::Trace::default();
        let result =
            groq::transcribe(wav_bytes, &key, &model, &language, &prompt, translate, &mut trace)
                .await;
        log_groq_request(&app, &trace, &result, started.elapsed().as_millis());
        if let Some(limits) = trace.limits.take() {
            store_groq_limits(&app, limits);
        }
        return result;
    }
    if !*state.server_wanted.lock().map_err(|e| e.to_string())? {
        return Err("Модель выгружена".to_string());
    }

    // Same gate for the local model: an empty clip shouldn't wake the GPU or risk a
    // hallucination slipping past the server's own VAD. The server still gets the full clip.
    if speech::speech_16k(&wav_bytes)?.is_none() {
        return Err(speech::SILENT_CLIP.to_string());
    }

    transcribe::transcribe_audio(wav_bytes, &server_url, &language, &prompt, translate).await
}

#[tauri::command]
fn abort_recording(app: tauri::AppHandle, state: tauri::State<'_, AppState>) -> Result<(), String> {
    // Unregister global Escape key
    if let Ok(cancel_shortcut) = "Escape".parse::<Shortcut>() {
        let _ = app.global_shortcut().unregister(cancel_shortcut);
    }

    let mut recorder = state.recorder.lock().map_err(|e| e.to_string())?;
    // Stop recording and discard the bytes silently
    let _ = recorder.stop();
    Ok(())
}

#[tauri::command]
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    clipboard::copy_to_clipboard(text)
}

/// Type text directly into the currently focused input field (Telegram, Discord, etc.)
#[tauri::command]
fn type_text(text: String, press_enter: bool) -> Result<(), String> {
    clipboard::type_text_to_active_field(&text, press_enter)
}

#[tauri::command]
async fn check_server(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<bool, String> {
    // In cloud mode "ready" means "we have a key"; whether Groq is reachable shows on first use.
    if state.engine.lock().map_err(|e| e.to_string())?.as_str() == "groq" {
        return Ok(groq::read_key().is_some());
    }
    // Unloaded on purpose: not ready, but also not an error to report.
    if !*state.server_wanted.lock().map_err(|e| e.to_string())? {
        return Ok(false);
    }

    // A server that spawned and then crashed used to be indistinguishable from a slow one:
    // the UI sat on "still starting" forever with nothing to act on. Notice the exit and
    // surface the reason, which is what someone on another machine actually needs.
    let exit_code = {
        let mut slot = state.server_process.lock().map_err(|e| e.to_string())?;
        match slot.as_mut().map(|c| c.try_wait()) {
            Some(Ok(Some(status))) => {
                *slot = None;
                Some(status.code().unwrap_or(-1))
            }
            _ => None,
        }
    };

    if let Some(code) = exit_code {
        let mut message = format!(
            "Компонент распознавания речи неожиданно завершился (код {}).\n\n\
             Обычно это блокировка антивирусом или неполная распаковка архива — \
             распакуйте его целиком, не перетаскивая отдельные файлы.",
            code
        );
        let tail = server_log_tail(&app, 12);
        if !tail.is_empty() {
            message.push_str("\n\nПоследние строки журнала:\n");
            message.push_str(&tail);
        }
        *state.server_error.lock().map_err(|e| e.to_string())? = Some(message);
        return Ok(false);
    }

    let port = *state.port.lock().map_err(|e| e.to_string())?;
    let url = build_url(port);
    transcribe::check_health(&url).await
}

/// Find every Hugging Face cache directory belonging to `model`.
///
/// Repo dirs look like `models--Systran--faster-whisper-large-v3`, so we match on the suffix.
/// The `-{model}` form is checked first so that asking for `large-v3` never matches the
/// separate `...-large-v3-turbo` repo.
fn find_model_dirs(app: &tauri::AppHandle, model: &str) -> Vec<PathBuf> {
    let mut models_dir = get_app_data_dir(app);
    models_dir.push("models");

    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(&models_dir) else {
        return found;
    };

    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(&format!("-{}", model)) || name.ends_with(model) {
            found.push(entry.path());
        }
    }
    found
}

/// A repo dir counts as installed only when a snapshot holds a non-empty `model.bin`.
fn model_dir_has_weights(repo_dir: &Path) -> bool {
    let snapshots = repo_dir.join("snapshots");
    let Ok(entries) = std::fs::read_dir(&snapshots) else {
        return false;
    };

    for snap in entries.flatten() {
        let bin = snap.path().join("model.bin");
        if let Ok(meta) = std::fs::metadata(&bin) {
            if meta.is_file() && meta.len() > 0 {
                return true;
            }
        }
    }
    false
}

#[tauri::command]
fn delete_model(app: tauri::AppHandle, model: String) -> Result<(), String> {
    let dirs = find_model_dirs(&app, &model);
    if dirs.is_empty() {
        return Err("Модель не найдена на диске.".to_string());
    }

    // Try every matching directory instead of bailing out on the first failure, so a partial
    // delete can't leave the model half-present and reported as installed.
    let mut deleted = false;
    let mut last_err = None;
    for dir in dirs {
        match std::fs::remove_dir_all(&dir) {
            Ok(_) => deleted = true,
            Err(e) => last_err = Some(e),
        }
    }

    match (deleted, last_err) {
        (true, _) => Ok(()),
        (false, Some(e)) => Err(format!(
            "Файлы используются. Переключитесь на другую модель перед удалением этой. \nПодробности: {}",
            e
        )),
        (false, None) => Err("Модель не найдена на диске.".to_string()),
    }
}

#[tauri::command]
async fn load_model(
    state: tauri::State<'_, AppState>,
    model: String,
    device: String,
) -> Result<String, String> {
    let port = *state.port.lock().map_err(|e| e.to_string())?;
    transcribe::load_model(&build_url(port), &model, &device).await
}

#[tauri::command]
async fn is_model_downloaded(app: tauri::AppHandle, model: String) -> Result<bool, String> {
    Ok(find_model_dirs(&app, &model)
        .iter()
        .any(|p| model_dir_has_weights(p)))
}

#[tauri::command]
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
) -> Result<(), String> {
    if let Some(gm) = groq_model {
        if !groq::MODELS.contains(&gm.as_str()) {
            return Err(format!("Unknown Groq model: {}", gm));
        }
        *state.groq_model.lock().map_err(|e| e.to_string())? = gm;
    }
    if let Some(p) = port {
        *state.port.lock().map_err(|e| e.to_string())? = p;
    }
    if let Some(lang) = language {
        *state.language.lock().map_err(|e| e.to_string())? = lang;
    }
    if let Some(m) = model {
        *state.model.lock().map_err(|e| e.to_string())? = m;
    }
    if let Some(d) = device {
        *state.device.lock().map_err(|e| e.to_string())? = d;
    }
    if let Some(at) = auto_type {
        *state.auto_type.lock().map_err(|e| e.to_string())? = at;
    }
    if let Some(ac) = auto_copy {
        *state.auto_copy.lock().map_err(|e| e.to_string())? = ac;
    }
    if let Some(ae) = auto_enter {
        *state.auto_enter.lock().map_err(|e| e.to_string())? = ae;
    }
    if let Some(as_val) = autostart {
        let mut as_lock = state.autostart.lock().map_err(|e| e.to_string())?;
        if as_val != *as_lock {
            if as_val {
                let _ = app.autolaunch().enable();
            } else {
                let _ = app.autolaunch().disable();
            }
            *as_lock = as_val;
        }
    }
    if let Some(pr) = prompt {
        *state.prompt.lock().map_err(|e| e.to_string())? = pr;
    }
    if let Some(new_hk) = hotkey {
        let mut hk_lock = state.hotkey.lock().map_err(|e| e.to_string())?;
        if new_hk != *hk_lock {
            if let Ok(old_sc) = hk_lock.parse::<Shortcut>() {
                let _ = app.global_shortcut().unregister(old_sc);
            }
            if let Ok(new_sc) = new_hk.parse::<Shortcut>() {
                let app_clone = app.app_handle().clone();
                if let Err(e) =
                    app.global_shortcut()
                        .on_shortcut(new_sc, move |_app, _shortcut, event| {
                            if event.state() == ShortcutState::Pressed {
                                let mut last_time = LAST_HOTKEY_TIME.lock().unwrap();
                                let now = Instant::now();
                                if let Some(time) = *last_time {
                                    if now.duration_since(time) < Duration::from_millis(500) {
                                        return;
                                    }
                                }
                                *last_time = Some(now);
                                let _ = app_clone.emit("hotkey-pressed", ());
                            }
                        })
                {
                    eprintln!("Failed to register new hotkey: {}", e);
                    return Err(format!("Failed to register hotkey: {}", e));
                }
                *hk_lock = new_hk;
            } else {
                return Err("Invalid hotkey format".to_string());
            }
        }
    }
    if let Some(t2e) = translate_to_english {
        *state
            .translate_to_english
            .lock()
            .map_err(|e| e.to_string())? = t2e;
    }
    if let Some(tp) = translate_prompt {
        *state.translate_prompt.lock().map_err(|e| e.to_string())? = tp;
    }

    // Save updated settings to disk
    save_settings_to_disk(&app, &snapshot_settings(&state));

    Ok(())
}

fn groq_limits_path(app: &tauri::AppHandle) -> PathBuf {
    get_app_data_dir(app).join("groq_limits.json")
}

fn load_groq_limits(app: &tauri::AppHandle) -> Option<groq::Limits> {
    serde_json::from_str(&fs::read_to_string(groq_limits_path(app)).ok()?).ok()
}

/// Remember the latest quota, persist it, and push it to the UI.
fn store_groq_limits(app: &tauri::AppHandle, limits: groq::Limits) {
    if let Ok(json) = serde_json::to_string_pretty(&limits) {
        let _ = fs::write(groq_limits_path(app), json);
    }
    *app.state::<AppState>().groq_limits.lock().unwrap() = Some(limits.clone());
    let _ = app.emit("groq-limits", limits);
}

/// "2026-11-14 16:05:28 UTC" from a Unix time, without pulling in a date crate.
fn utc_timestamp(unix: u64) -> String {
    let (days, secs) = ((unix / 86_400) as i64, unix % 86_400);
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        year,
        month,
        day,
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// One line per Groq dictation in groq.log: timings and sizes only, never the text, so a
/// slow request can be traced to the network, Groq, or our own processing.
fn log_groq_request(
    app: &tauri::AppHandle,
    trace: &groq::Trace,
    result: &Result<String, String>,
    total_ms: u128,
) {
    use std::io::Write;
    let path = get_app_data_dir(app).join("groq.log");
    // Keep it small: roll over to groq.log.old past 256 KB.
    if fs::metadata(&path).map(|m| m.len() > 256 * 1024).unwrap_or(false) {
        let _ = fs::rename(&path, path.with_extension("log.old"));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let attempts = trace
        .attempts
        .iter()
        .map(|(ms, how)| format!("{} ms ({})", ms, how))
        .collect::<Vec<_>>()
        .join(", then ");
    let outcome = match result {
        Ok(text) => format!("ok, {} chars", text.chars().count()),
        Err(e) => e.clone(),
    };
    let line = format!(
        "{} | {} | speech {:.1} s, upload {} KB, prepare {} ms | request: {} | total {} ms | {}\n",
        utc_timestamp(now),
        if trace.model.is_empty() { "-" } else { trace.model },
        trace.speech_seconds,
        trace.upload_bytes / 1024,
        trace.prepare_ms,
        if attempts.is_empty() { "not sent".to_string() } else { attempts },
        total_ms,
        outcome
    );
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(line.as_bytes());
    }
}

#[tauri::command]
fn get_groq_limits(state: tauri::State<'_, AppState>) -> Option<groq::Limits> {
    state.groq_limits.lock().ok().and_then(|l| l.clone())
}

#[derive(serde::Serialize)]
struct EngineStatus {
    engine: String,
    /// The local server is running or starting (i.e. not unloaded on purpose).
    local_loaded: bool,
    has_groq_key: bool,
}

fn engine_status(state: &AppState) -> EngineStatus {
    EngineStatus {
        engine: state.engine.lock().unwrap().clone(),
        local_loaded: *state.server_wanted.lock().unwrap(),
        has_groq_key: groq::read_key().is_some(),
    }
}

/// Keep the tray item's label in step with the model state and tell the UI to refresh.
fn on_engine_state_changed(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let is_groq = state.engine.lock().unwrap().as_str() == "groq";
    let loaded = *state.server_wanted.lock().unwrap();
    if let Some(item) = app.try_state::<TrayModelItem>() {
        let label = if is_groq {
            "☁️ Режим Groq API"
        } else if loaded {
            "⏏️ Выгрузить модель"
        } else {
            "📥 Загрузить модель"
        };
        let _ = item.0.set_text(label);
        let _ = item.0.set_enabled(!is_groq);
    }
    let _ = app.emit("engine-changed", ());
}

/// Stop the local server entirely: frees all VRAM (including the CUDA context), RAM and CPU.
fn unload_local(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    *state.server_wanted.lock().unwrap() = false;
    kill_server(&state);
    *state.server_error.lock().unwrap() = None;
    on_engine_state_changed(app);
}

/// Start the local server unless it is already running or starting.
fn load_local(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let running = *state.server_wanted.lock().unwrap()
        && state.server_process.lock().unwrap().is_some();
    if !running {
        spawn_server(app);
    }
    on_engine_state_changed(app);
}

#[tauri::command]
fn get_engine_status(state: tauri::State<'_, AppState>) -> EngineStatus {
    engine_status(&state)
}

#[tauri::command]
fn unload_local_model(app: tauri::AppHandle) {
    unload_local(&app);
}

#[tauri::command]
fn load_local_model(app: tauri::AppHandle) -> Result<(), String> {
    if app.state::<AppState>().engine.lock().unwrap().as_str() == "groq" {
        return Err("Сначала переключитесь на локальный режим".to_string());
    }
    load_local(&app);
    Ok(())
}

/// Switch between the local model and the Groq API. Going to Groq unloads the local model,
/// which is the whole point of the cloud mode; coming back loads it again.
#[tauri::command]
fn set_engine(app: tauri::AppHandle, engine: String) -> Result<EngineStatus, String> {
    if engine != "local" && engine != "groq" {
        return Err(format!("Unknown engine: {}", engine));
    }
    let state = app.state::<AppState>();
    *state.engine.lock().map_err(|e| e.to_string())? = engine.clone();
    save_settings_to_disk(&app, &snapshot_settings(&state));

    if engine == "groq" {
        unload_local(&app);
    } else {
        load_local(&app);
    }
    Ok(engine_status(&state))
}

/// Save the Groq key to Windows Credential Manager (blank removes it).
#[tauri::command]
fn set_groq_key(app: tauri::AppHandle, key: String) -> Result<EngineStatus, String> {
    groq::write_key(&key)?;
    on_engine_state_changed(&app);
    Ok(engine_status(&app.state::<AppState>()))
}

#[tauri::command]
fn get_settings(state: tauri::State<'_, AppState>) -> Result<Settings, String> {
    Ok(snapshot_settings(&state))
}

/// True when the app was launched by the autostart plugin with `--minimized`.
/// The frontend uses this to stay dormant on login instead of popping the always-on-top
/// panel over whatever the user is doing.
#[tauri::command]
fn start_hidden() -> bool {
    std::env::args().any(|a| a == "--minimized")
}

#[tauri::command]
fn hide_window(app: tauri::AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("main") {
        let window_clone = window.clone();
        thread::spawn(move || {
            // Give JS/CSS 260ms to play the incredibly smooth GPU-accelerated horizontal shrinking animation
            thread::sleep(Duration::from_millis(260));
            // Instantly hide the transparent OS bounding box once the animation finishes
            let _ = window_clone.hide();
            // Instantly restore back to full 410x68 width so it's intact for the next appearance
            if let Ok(Some(_monitor)) = window_clone.primary_monitor() {
                let _ = window_clone
                    .set_size(tauri::Size::Logical(tauri::LogicalSize::new(410.0, 68.0)));
            }
        });
    }
    let _ = app.emit("settings-closed", ());
    Ok(())
}

#[tauri::command]
fn show_window(app: tauri::AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("main") {
        if !window.is_visible().unwrap_or(true) {
            if let Ok(Some(monitor)) = window.primary_monitor() {
                let scale = monitor.scale_factor();

                // Hack: Teleport the window far off-screen to bypass Windows 11's un-hide DWM slide/scale animations
                let _ = window.set_position(tauri::PhysicalPosition::new(0, -10000));
                let _ = window.show();

                // Pull its exact dimensions
                let win_width = 410.0;
                let start_size = window.inner_size().unwrap_or(tauri::PhysicalSize::new(
                    (410.0 * scale) as u32,
                    (68.0 * scale) as u32,
                ));
                let win_height = start_size.height as f64 / scale;

                // Calculate pristine bottom center position
                let x = (monitor.size().width as f64 / scale - win_width) / 2.0;
                let y = monitor.size().height as f64 / scale - win_height - 60.0;

                // Instantly teleport it to its active placement—no OS animation tearing intercepts this!
                let _ = window.set_position(tauri::PhysicalPosition::new(
                    (x * scale) as i32,
                    (y * scale) as i32,
                ));
            } else {
                let _ = window.show();
            }
        }
        let _ = window.set_focus();
    }
    Ok(())
}

#[tauri::command]
fn toggle_settings_size(app: tauri::AppHandle, expand: bool) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("main") {
        if let Ok(Some(monitor)) = window.primary_monitor() {
            let scale = monitor.scale_factor();

            let win_width = 410.0;
            let target_height = if expand { 530.0 } else { 68.0 };

            let start_size = window.inner_size().unwrap_or(tauri::PhysicalSize::new(
                (win_width * scale) as u32,
                (68.0 * scale) as u32,
            ));
            let start_pos = window
                .outer_position()
                .unwrap_or(tauri::PhysicalPosition::new(0, 0));

            let start_height = start_size.height as f64 / scale;
            let start_y = start_pos.y as f64 / scale;
            let x = start_pos.x as f64 / scale;

            // Anchor the bottom edge so it expands upwards (like a drawer)
            let bottom_edge_y = start_y + start_height;
            let target_y = bottom_edge_y - target_height;

            let window_clone = window.clone();
            thread::spawn(move || {
                let duration = Duration::from_millis(300);
                let start_time = std::time::Instant::now();
                let step_delay = Duration::from_millis(4);

                loop {
                    let elapsed = start_time.elapsed();
                    if elapsed >= duration {
                        break;
                    }
                    let t = elapsed.as_secs_f64() / duration.as_secs_f64();

                    // Ease-out cubic: f(t) = 1 - (1 - t)^3
                    let eased = 1.0 - (1.0 - t).powi(3);

                    let current_height = start_height + (target_height - start_height) * eased;
                    let current_y = start_y + (target_y - start_y) * eased;

                    #[cfg(target_os = "windows")]
                    {
                        use windows::Win32::Foundation::HWND;
                        use windows::Win32::UI::WindowsAndMessaging::{
                            SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER,
                        };

                        if let Ok(hwnd_ptr) = window_clone.hwnd() {
                            let hwnd = HWND(hwnd_ptr.0 as _);
                            unsafe {
                                let _ = SetWindowPos(
                                    hwnd,
                                    HWND::default(),
                                    (x * scale) as i32,
                                    (current_y * scale) as i32,
                                    (win_width * scale) as i32,
                                    (current_height * scale) as i32,
                                    SWP_NOZORDER | SWP_NOACTIVATE,
                                );
                            }
                        }
                    }

                    #[cfg(not(target_os = "windows"))]
                    {
                        let _ = window_clone.set_size(tauri::Size::Logical(
                            tauri::LogicalSize::new(win_width, current_height),
                        ));
                        let _ = window_clone.set_position(tauri::Position::Physical(
                            tauri::PhysicalPosition::new(
                                (x * scale) as i32,
                                (current_y * scale) as i32,
                            ),
                        ));
                    }

                    thread::sleep(step_delay);
                }

                // Snap to final exact dimensions
                #[cfg(target_os = "windows")]
                {
                    use windows::Win32::Foundation::HWND;
                    use windows::Win32::UI::WindowsAndMessaging::{
                        SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER,
                    };

                    if let Ok(hwnd_ptr) = window_clone.hwnd() {
                        let hwnd = HWND(hwnd_ptr.0 as _);
                        unsafe {
                            let _ = SetWindowPos(
                                hwnd,
                                HWND::default(),
                                (x * scale) as i32,
                                (target_y * scale) as i32,
                                (win_width * scale) as i32,
                                (target_height * scale) as i32,
                                SWP_NOZORDER | SWP_NOACTIVATE,
                            );
                        }
                    }
                }

                #[cfg(not(target_os = "windows"))]
                {
                    let _ = window_clone.set_size(tauri::Size::Logical(tauri::LogicalSize::new(
                        win_width,
                        target_height,
                    )));
                    let _ = window_clone.set_position(tauri::Position::Physical(
                        tauri::PhysicalPosition::new((x * scale) as i32, (target_y * scale) as i32),
                    ));
                }
            });
        }
    }
    Ok(())
}

/// Show a native message box. Used before Tauri exists, so it cannot go through the dialog plugin.
#[cfg(target_os = "windows")]
fn native_error_box(title: &str, text: &str) {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    unsafe {
        MessageBoxW(
            HWND::default(),
            &HSTRING::from(text),
            &HSTRING::from(title),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// The portable build ships no WebView2 bootstrapper, unlike the installer. Without the runtime
/// Tauri cannot create a window at all, and the app would simply vanish on launch.
#[cfg(target_os = "windows")]
fn ensure_webview2() {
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

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "windows")]
    ensure_webview2();

    let plugin_builder = tauri_plugin_global_shortcut::Builder::new();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            plugin_builder
                .with_handler(move |app, shortcut, event| {
                    if event.state() == ShortcutState::Pressed {
                        // Check if it's the Escape hotkey doing an Abort
                        if let Ok(escape) = "Escape".parse::<Shortcut>() {
                            if shortcut == &escape {
                                let _ = app.emit("abort-pressed", ());
                                return;
                            }
                        }

                        // Otherwise, it's the main recording hotkey
                        // Debounce OS auto-repeat in Rust
                        let mut last_time = LAST_HOTKEY_TIME.lock().unwrap();
                        let now = Instant::now();
                        if let Some(time) = *last_time {
                            if now.duration_since(time) < Duration::from_millis(500) {
                                return; // Ignore rapid events
                            }
                        }
                        *last_time = Some(now);

                        let _ = app.emit("hotkey-pressed", ());
                    }
                })
                .build(),
        )
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .plugin(tauri_plugin_opener::init())
        .manage(AppState {
            recorder: Mutex::new(AudioRecorder::new()),
            port: Mutex::new(41215), // defaults, overwritten in setup
            language: Mutex::new("ru".to_string()),
            model: Mutex::new("medium".to_string()),
            device: Mutex::new("cpu".to_string()),
            hotkey: Mutex::new("Ctrl+Shift+Space".to_string()),
            auto_type: Mutex::new(true),
            auto_copy: Mutex::new(false),
            auto_enter: Mutex::new(false),
            autostart: Mutex::new(false),
            prompt: Mutex::new("".to_string()),
            translate_prompt: Mutex::new("".to_string()),
            translate_to_english: Mutex::new(false),
            engine: Mutex::new("local".to_string()),
            groq_model: Mutex::new(groq::DEFAULT_MODEL.to_string()),
            groq_limits: Mutex::new(None),
            server_wanted: Mutex::new(false),
            server_process: Mutex::new(None),
            server_error: Mutex::new(None),
        })
        .invoke_handler(tauri::generate_handler![
            start_recording,
            stop_recording,
            abort_recording,
            copy_to_clipboard,
            type_text,
            check_server,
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
            let saved = load_settings_from_disk(&app_handle);

            // Populate state with saved settings
            {
                let state = app.state::<AppState>();
                *state.port.lock().unwrap() = saved.port;
                *state.language.lock().unwrap() = saved.language;
                *state.model.lock().unwrap() = saved.model;
                *state.device.lock().unwrap() = saved.device;
                *state.hotkey.lock().unwrap() = saved.hotkey.clone();
                *state.auto_type.lock().unwrap() = saved.auto_type;
                *state.auto_copy.lock().unwrap() = saved.auto_copy;
                *state.auto_enter.lock().unwrap() = saved.auto_enter;
                *state.autostart.lock().unwrap() = saved.autostart;
                *state.prompt.lock().unwrap() = saved.prompt.clone();
                *state.translate_prompt.lock().unwrap() = saved.translate_prompt.clone();
                *state.translate_to_english.lock().unwrap() = saved.translate_to_english;
                *state.engine.lock().unwrap() = saved.engine.clone();
                // A model Groq has since retired falls back to the default instead of failing.
                *state.groq_model.lock().unwrap() =
                    groq::effective_model(&saved.groq_model, false).to_string();
                *state.groq_limits.lock().unwrap() = load_groq_limits(&app_handle);
            }

            // Reconcile saved autostart setting with current OS autostart registration state.
            {
                let want = saved.autostart;
                match app.autolaunch().is_enabled() {
                    Ok(actual) if actual != want => {
                        let result = if want {
                            app.autolaunch().enable()
                        } else {
                            app.autolaunch().disable()
                        };
                        match result {
                            Ok(_) => eprintln!("[Sottora] Autostart re-synced to {}", want),
                            Err(e) => eprintln!("[Sottora] Could not set autostart: {}", e),
                        }
                    }
                    Err(e) => eprintln!("[Sottora] Could not read autostart state: {}", e),
                    _ => {}
                }
            }

            let initial_hotkey = saved.hotkey;
            if let Ok(shortcut) = initial_hotkey.parse::<Shortcut>() {
                let _ = app.global_shortcut().register(shortcut);
            }

            let icon = app
                .default_window_icon()
                .cloned()
                .expect("No default icon found.");

            let toggle_item = MenuItemBuilder::with_id("toggle", "🎙️ Запись").build(app)?;
            let settings_item = MenuItemBuilder::with_id("settings", "⚙️ Настройки").build(app)?;
            let restart_item =
                MenuItemBuilder::with_id("restart", "🔄 Перезапустить сервер").build(app)?;
            let model_item =
                MenuItemBuilder::with_id("model", "⏏️ Выгрузить модель").build(app)?;
            app.manage(TrayModelItem(model_item.clone()));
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

            let _tray = TrayIconBuilder::new()
                .icon(icon)
                .tooltip("Sottora — Ctrl+Shift+Space")
                .menu(&menu)
                .show_menu_on_left_click(false) // Left click toggles window, Right click shows menu
                .on_menu_event(|app: &tauri::AppHandle, event: MenuEvent| {
                    match event.id().as_ref() {
                        "toggle" => {
                            let _ = app.emit("hotkey-pressed", ());
                            if let Some(window) = app.get_webview_window("main") {
                                if !window.is_visible().unwrap_or(true) {
                                    let _ = window.show();
                                    let _ = window.set_focus();
                                }
                            }
                        }
                        "settings" => {
                            let _ = app.emit("open-settings", ());
                            if let Some(window) = app.get_webview_window("main") {
                                if !window.is_visible().unwrap_or(true) {
                                    let _ = window.show();
                                    let _ = window.set_focus();
                                }
                            }
                        }
                        "restart" => {
                            // Restarting loads the model again, which would defeat cloud mode
                            let is_local =
                                app.state::<AppState>().engine.lock().unwrap().as_str() == "local";
                            if is_local {
                                let _ = app.emit("restart-server", ());
                                spawn_server(app);
                                on_engine_state_changed(app);
                            }
                        }
                        "model" => {
                            let state = app.state::<AppState>();
                            let is_local = state.engine.lock().unwrap().as_str() == "local";
                            let loaded = *state.server_wanted.lock().unwrap();
                            if is_local && loaded {
                                unload_local(app);
                            } else if is_local {
                                load_local(app);
                            }
                        }
                        "quit" => {
                            // Kill the Python server before exiting
                            if let Some(state) = app.try_state::<AppState>() {
                                kill_server(&state);
                            }
                            app.exit(0);
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray: &tauri::tray::TrayIcon, event: TrayIconEvent| {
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

            // -----------------------------------------------------
            // Initial Spawn (on boot)
            // -----------------------------------------------------
            // In cloud mode the local model is never loaded at all.
            if saved.engine != "groq" {
                spawn_server(&app_handle);
            }
            on_engine_state_changed(&app_handle);

            // JS frontend will explicitly invoke show_window() when ready to prevent blank flashes.

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Sottora")
        .run(|app, event| {
            // Clean shutdown path to kill the Python server process on app exit.
            if let tauri::RunEvent::Exit = event {
                if let Some(state) = app.try_state::<AppState>() {
                    kill_server(&state);
                }
            }
        });
}

#[cfg(test)]
mod tests {
    #[test]
    fn utc_timestamps() {
        assert_eq!(super::utc_timestamp(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(super::utc_timestamp(1_794_668_728), "2026-11-14 15:05:28 UTC");
        assert_eq!(super::utc_timestamp(951_782_400), "2000-02-29 00:00:00 UTC");
    }
}
