//! Cohesive application state with poison-safe lock recovery.

use crate::audio::AudioRecorder;
use crate::groq;
use crate::server::{self, ServerState};
use crate::settings::Settings;
use std::sync::atomic::AtomicU64;
use std::sync::{Mutex, MutexGuard};

/// Recover from a poisoned mutex rather than cascading a panic across IPC commands.
pub fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Default)]
pub struct GroqRuntime {
    pub limits: Option<groq::Limits>,
    /// Cached keyring presence so 3 s UI polls never hit Win32 `CredReadW`.
    pub has_key: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct EngineStatus {
    pub engine: String,
    /// The local server is running or starting (not unloaded on purpose).
    pub local_loaded: bool,
    pub has_groq_key: bool,
}

pub struct AppState {
    pub settings: Mutex<Settings>,
    pub server: Mutex<ServerState>,
    pub recorder: Mutex<AudioRecorder>,
    pub groq: Mutex<GroqRuntime>,
    /// Generation counter canceling stale delayed hide threads after a fresh `show_window`.
    pub hide_gen: AtomicU64,
    /// Generation counter canceling superseded settings resize animations.
    pub resize_gen: AtomicU64,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

impl AppState {
    pub fn new() -> Self {
        Self {
            settings: Mutex::new(Settings::default()),
            server: Mutex::new(ServerState::default()),
            recorder: Mutex::new(AudioRecorder::new()),
            groq: Mutex::new(GroqRuntime::default()),
            hide_gen: AtomicU64::new(0),
            resize_gen: AtomicU64::new(0),
        }
    }

    pub fn engine_status(&self) -> EngineStatus {
        let engine = lock_or_recover(&self.settings).engine.clone();
        let local_loaded = lock_or_recover(&self.server).wanted;
        let has_groq_key = lock_or_recover(&self.groq).has_key;
        EngineStatus {
            engine,
            local_loaded,
            has_groq_key,
        }
    }

    pub fn server_url_and_token(&self) -> (String, String) {
        let fallback_port = lock_or_recover(&self.settings).port;
        let srv = lock_or_recover(&self.server);
        let port = if srv.runtime_port != 0 {
            srv.runtime_port
        } else {
            fallback_port
        };
        (server::build_url(port), srv.token.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn lock_or_recover_survives_poisoned_mutex() {
        let m = Arc::new(Mutex::new(42u32));
        let m2 = Arc::clone(&m);
        let _ = std::thread::spawn(move || {
            let mut g = m2.lock().unwrap();
            *g = 99;
            panic!("intentional poison");
        })
        .join();
        assert!(m.is_poisoned());
        assert_eq!(*lock_or_recover(&m), 99);
    }

    #[test]
    fn server_url_prefers_runtime_port_and_includes_token() {
        let state = AppState::new();
        let (url, token) = state.server_url_and_token();
        assert_eq!(url, "http://127.0.0.1:41215");
        assert!(token.is_empty());

        {
            let mut srv = lock_or_recover(&state.server);
            srv.runtime_port = 51234;
            srv.token = "abc123".to_string();
        }
        let (url2, token2) = state.server_url_and_token();
        assert_eq!(url2, "http://127.0.0.1:51234");
        assert_eq!(token2, "abc123");
    }
}
