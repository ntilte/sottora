//! Local Python/PyInstaller transcription server lifecycle, job object, and diagnostics.

use crate::state::{lock_or_recover, AppState};
use crate::{settings, transcribe, tray};
use std::collections::hash_map::RandomState;
use std::fs::{self, File};
use std::hash::BuildHasher;
use std::io::{Read, Seek, SeekFrom};
use std::net::TcpListener;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(target_os = "windows")]
use std::sync::LazyLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::Manager;

/// Maximum tail size read from `server.log` so huge logs never blow up memory.
const MAX_LOG_TAIL_BYTES: u64 = 64 * 1024;

#[derive(Default)]
pub struct ServerState {
    /// False after the user unloads the local model or switches to Groq.
    pub wanted: bool,
    pub process: Option<Child>,
    /// Surfaced to the UI so a broken install or crash reports itself clearly.
    pub error: Option<String>,
    /// Actual bound port for the currently spawned server process.
    pub runtime_port: u16,
    /// Per-launch random bearer token passed via `SOTTORA_TOKEN` / `X-Sottora-Token`.
    pub token: String,
}

pub fn build_url(port: u16) -> String {
    format!("http://127.0.0.1:{}", port)
}

/// Try the preferred loopback port first; fall back to an OS-assigned ephemeral port if occupied
/// or blocked by Windows Hyper-V excluded port ranges.
pub fn pick_free_port(preferred: u16) -> Result<u16, String> {
    if preferred != 0 {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", preferred)) {
            if let Ok(addr) = listener.local_addr() {
                return Ok(addr.port());
            }
        }
    }
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("Не удалось выделить локальный TCP-порт: {}", e))?;
    listener
        .local_addr()
        .map(|a| a.port())
        .map_err(|e| format!("Не удалось определить выделенный порт: {}", e))
}

/// Generate a random 32-byte (64-hex-char) per-launch authentication token.
pub fn generate_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let pid = std::process::id() as u64;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);

    let mut hex = String::with_capacity(64);
    for round in 0..4u64 {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let h = RandomState::new().hash_one((pid, nanos, seq, round));
        use std::fmt::Write;
        let _ = write!(&mut hex, "{:016x}", h);
    }
    hex
}

/// Windows Job Object with `KILL_ON_JOB_CLOSE` guarantees `server.exe` dies if Sottora crashes.
#[cfg(target_os = "windows")]
mod winjob {
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    pub struct Job(HANDLE);
    // Job object handles are safe to share across threads through Win32 calls.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    pub fn create() -> Option<Job> {
        unsafe {
            let handle = CreateJobObjectW(None, None).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .is_err()
            {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Job(handle))
        }
    }

    pub fn assign(job: &Job, child: &Child) {
        // Use the child's own process handle directly to avoid OpenProcess AV/EDR friction.
        let proc_handle = HANDLE(child.as_raw_handle() as _);
        unsafe {
            let _ = AssignProcessToJobObject(job.0, proc_handle);
        }
    }
}

#[cfg(target_os = "windows")]
static SERVER_JOB: LazyLock<Option<winjob::Job>> = LazyLock::new(winjob::create);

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

#[cfg(debug_assertions)]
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

#[cfg(debug_assertions)]
fn find_dev_python(repo_dir: &Path) -> PathBuf {
    for venv in [".venv-cuda", ".venv-cpu", ".venv"] {
        let candidate = repo_dir.join(venv).join("Scripts").join("python.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("python")
}

pub fn server_log_path(data_dir: &Path) -> PathBuf {
    data_dir.join("server.log")
}

/// Read up to the last 64 KB of `server.log` lossily (handles Windows cp1251 bytes safely)
/// and return the final `lines` non-empty lines.
pub fn server_log_tail(data_dir: &Path, lines: usize) -> String {
    let Ok(mut file) = File::open(server_log_path(data_dir)) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let truncated = len > MAX_LOG_TAIL_BYTES;
    if truncated
        && file
            .seek(SeekFrom::Start(len - MAX_LOG_TAIL_BYTES))
            .is_err()
    {
        return String::new();
    }

    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut iter = text.lines();
    if truncated {
        // Drop the first line because seeking into the middle of the file may have split it.
        let _ = iter.next();
    }
    let all: Vec<&str> = iter.map(str::trim_end).filter(|l| !l.is_empty()).collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

fn build_server_command(
    app: &tauri::AppHandle,
    port: u16,
    model_str: &str,
    device_str: &str,
    token: &str,
) -> Result<Command, String> {
    let mut cmd = if let Some(exe) = find_server_exe(app) {
        Command::new(&exe)
    } else {
        #[cfg(debug_assertions)]
        if let Some(script) = find_dev_script() {
            let py = script
                .parent()
                .map(find_dev_python)
                .unwrap_or_else(|| PathBuf::from("python"));
            let mut c = Command::new(py);
            c.arg(&script);
            c
        } else {
            return Err(missing_server_error());
        }
        #[cfg(not(debug_assertions))]
        {
            return Err(missing_server_error());
        }
    };

    let data_dir = settings::app_data_dir(app);
    cmd.arg("--port")
        .arg(port.to_string())
        .arg("--data-dir")
        .arg(&data_dir)
        .env("WHISPER_MODEL", model_str)
        .env("WHISPER_DEVICE", device_str)
        .env("SOTTORA_TOKEN", token)
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8:replace")
        .env("PYTHONUNBUFFERED", "1");

    match fs::File::create(server_log_path(&data_dir)) {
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

fn missing_server_error() -> String {
    "Не найден компонент распознавания речи (server.exe).\n\n\
     Похоже, приложение запущено без сопутствующих файлов. \
     Установите его через установщик или распакуйте портативный архив целиком, \
     не вынимая Sottora.exe из папки."
        .to_string()
}

/// Gracefully request `/shutdown` (1 s timeout) before force-killing and reaping the child.
fn kill_child_locked(srv: &mut ServerState) {
    let Some(mut child) = srv.process.take() else {
        return;
    };

    if srv.runtime_port != 0 {
        let url = build_url(srv.runtime_port);
        if transcribe::request_shutdown(&url, &srv.token) {
            let deadline = Instant::now() + Duration::from_millis(1500);
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    let _ = child.kill();
    let _ = child.wait();
}

fn spawn_server_locked(
    srv: &mut ServerState,
    app: &tauri::AppHandle,
    preferred_port: u16,
    model_str: &str,
    device_str: &str,
) {
    kill_child_locked(srv);
    srv.wanted = true;

    let port = match pick_free_port(preferred_port) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[Sottora] {}", e);
            srv.error = Some(e);
            return;
        }
    };
    let token = generate_token();

    let mut cmd = match build_server_command(app, port, model_str, device_str, &token) {
        Ok(cmd) => cmd,
        Err(e) => {
            eprintln!("[Sottora] {}", e);
            srv.error = Some(e);
            return;
        }
    };

    match cmd.spawn() {
        Ok(child) => {
            #[cfg(target_os = "windows")]
            if let Some(job) = SERVER_JOB.as_ref() {
                winjob::assign(job, &child);
            }
            srv.process = Some(child);
            srv.runtime_port = port;
            srv.token = token;
            srv.error = None;
        }
        Err(e) => {
            let msg = format!(
                "Не удалось запустить компонент распознавания речи.\n\nПодробности: {}",
                e
            );
            eprintln!("[Sottora] {}", msg);
            srv.error = Some(msg);
        }
    }
}

/// Stop any running server and reap it cleanly.
pub fn kill_server(state: &AppState) {
    let mut srv = lock_or_recover(&state.server);
    kill_child_locked(&mut srv);
}

/// Serialized restart/spawn under the `server` mutex so two servers can never spawn concurrently.
pub fn spawn_server(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let (preferred_port, model_str, device_str) = {
        let s = lock_or_recover(&state.settings);
        (s.port, s.model.clone(), s.device.clone())
    };
    let mut srv = lock_or_recover(&state.server);
    spawn_server_locked(&mut srv, app, preferred_port, &model_str, &device_str);
}

/// Stop the local server entirely to free VRAM, RAM, and CPU.
pub fn unload_local(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    {
        let mut srv = lock_or_recover(&state.server);
        srv.wanted = false;
        kill_child_locked(&mut srv);
        srv.error = None;
    }
    tray::on_engine_state_changed(app);
}

/// Start the local server unless it is already running or starting.
pub fn load_local(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let (preferred_port, model_str, device_str) = {
        let s = lock_or_recover(&state.settings);
        (s.port, s.model.clone(), s.device.clone())
    };
    {
        let mut srv = lock_or_recover(&state.server);
        if !(srv.wanted && srv.process.is_some()) {
            spawn_server_locked(&mut srv, app, preferred_port, &model_str, &device_str);
        }
    }
    tray::on_engine_state_changed(app);
}

/// Inspect whether the local server process exited unexpectedly; if so, record a detailed error.
pub fn check_child_exited(app: &tauri::AppHandle) -> bool {
    let state = app.state::<AppState>();
    let exit_code = {
        let mut srv = lock_or_recover(&state.server);
        match srv.process.as_mut().map(|c| c.try_wait()) {
            Some(Ok(Some(status))) => {
                srv.process = None;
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
        let tail = server_log_tail(&settings::app_data_dir(app), 12);
        if !tail.is_empty() {
            message.push_str("\n\nПоследние строки журнала:\n");
            message.push_str(&tail);
        }
        lock_or_recover(&state.server).error = Some(message);
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_distinct_64_char_hex_tokens() {
        let a = generate_token();
        let b = generate_token();
        assert_eq!(a.len(), 64);
        assert_eq!(b.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn picks_fallback_port_when_preferred_is_busy() {
        let busy = TcpListener::bind("127.0.0.1:0").unwrap();
        let occupied_port = busy.local_addr().unwrap().port();
        let picked = pick_free_port(occupied_port).unwrap();
        assert_ne!(picked, 0);
        assert_ne!(picked, occupied_port);
        drop(busy);
    }

    #[test]
    fn log_tail_handles_non_utf8_bytes_and_truncates_safely() {
        let dir = std::env::temp_dir().join(format!("sottora_srv_log_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Mix valid UTF-8 and raw Windows cp1251 bytes (0xCE, 0xF8, 0xE8, 0xE1, 0xEA, 0xE0)
        let mut payload = Vec::new();
        for i in 0..2000 {
            payload.extend_from_slice(
                format!("old line {:04} padding padding padding\n", i).as_bytes(),
            );
        }
        payload.extend_from_slice(b"cp1251: \xce\xf8\xe8\xe1\xea\xe0\nlast line\n");
        fs::write(server_log_path(&dir), &payload).unwrap();

        let tail = server_log_tail(&dir, 2);
        assert!(tail.contains("cp1251:"));
        assert!(tail.ends_with("last line"));
        assert_eq!(tail.lines().count(), 2);

        let _ = fs::remove_dir_all(&dir);
    }
}
