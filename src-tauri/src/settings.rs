//! Persistent user settings with BOM-safe loading, corruption backup, and atomic writes.

use crate::{groq, models};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use tauri::Manager;

pub const DEFAULT_PORT: u16 = 41215;
pub const DEFAULT_HOTKEY: &str = "Ctrl+Shift+Space";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Settings {
    pub port: u16,
    pub language: String,
    pub model: String,
    pub device: String,
    pub hotkey: String,
    pub auto_type: bool,
    pub auto_copy: bool,
    pub auto_enter: bool,
    pub autostart: bool,
    pub prompt: String,
    pub translate_prompt: String,
    pub translate_to_english: bool,
    /// `"local"` (faster-whisper server) or `"groq"` (cloud API).
    pub engine: String,
    /// Groq model for transcription (translation always uses `whisper-large-v3`).
    pub groq_model: String,
    /// Preferred audio input device name; empty string means Windows system default.
    pub input_device: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            language: "ru".to_string(),
            model: "medium".to_string(),
            device: "cpu".to_string(),
            hotkey: DEFAULT_HOTKEY.to_string(),
            auto_type: true,
            auto_copy: false,
            auto_enter: false,
            autostart: false,
            prompt: String::new(),
            translate_prompt: String::new(),
            translate_to_english: false,
            engine: "local".to_string(),
            groq_model: groq::DEFAULT_MODEL.to_string(),
            input_device: String::new(),
        }
    }
}

/// Application local data directory with a writable temp fallback (never `"."`).
pub fn app_data_dir(app: &tauri::AppHandle) -> PathBuf {
    let path = app
        .path()
        .app_local_data_dir()
        .unwrap_or_else(|_| std::env::temp_dir().join("Sottora"));
    let _ = fs::create_dir_all(&path);
    path
}

pub fn settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join("settings.json")
}

/// Normalize legacy or invalid persisted settings values into safe runtime defaults.
pub fn normalize(mut s: Settings) -> Settings {
    if s.port == 8080 || s.port == 0 {
        s.port = DEFAULT_PORT;
    }
    if s.engine != "local" && s.engine != "groq" {
        s.engine = "local".to_string();
    }
    if s.device != "cpu" && s.device != "cuda" {
        s.device = "cpu".to_string();
    }
    if !models::is_allowed_model(&s.model) {
        s.model = "medium".to_string();
    }
    s.groq_model = groq::effective_model(&s.groq_model, false).to_string();
    let trimmed_hk = s.hotkey.trim();
    if trimmed_hk.is_empty() || trimmed_hk.eq_ignore_ascii_case("escape") {
        s.hotkey = DEFAULT_HOTKEY.to_string();
    }
    s.input_device = s.input_device.trim().to_string();
    s
}

/// Atomically write bytes via `<path>.tmp` + `sync_all()` + `fs::rename`.
pub fn atomic_write(path: &Path, content: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Не удалось создать папку данных: {}", e))?;
    }

    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);

    {
        let mut file = File::create(&tmp_path)
            .map_err(|e| format!("Не удалось создать временный файл настроек: {}", e))?;
        file.write_all(content)
            .map_err(|e| format!("Не удалось записать файл настроек: {}", e))?;
        file.sync_all()
            .map_err(|e| format!("Не удалось сбросить буфер файла настроек на диск: {}", e))?;
    }

    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("Не удалось сохранить файл настроек: {}", e)
    })
}

/// Load settings from `path`, stripping UTF-8 BOM and backing up corrupted JSON to
/// `settings.json.corrupt` so user dictionaries are never silently lost.
pub fn load_from_path(path: &Path) -> Settings {
    let data = match fs::read_to_string(path) {
        Ok(d) => d,
        Err(_) => return Settings::default(),
    };
    let clean = data.strip_prefix('\u{feff}').unwrap_or(&data);
    match serde_json::from_str::<Settings>(clean) {
        Ok(s) => normalize(s),
        Err(e) => {
            eprintln!("[Sottora] Corrupted settings.json ({}), backing up", e);
            let backup = path.with_file_name("settings.json.corrupt");
            let _ = fs::copy(path, backup);
            Settings::default()
        }
    }
}

pub fn load_from_disk(app: &tauri::AppHandle) -> Settings {
    let path = settings_path(&app_data_dir(app));
    load_from_path(&path)
}

pub fn save_to_path(path: &Path, settings: &Settings) -> Result<(), String> {
    let data = serde_json::to_string_pretty(settings)
        .map_err(|e| format!("Ошибка сериализации настроек: {}", e))?;
    atomic_write(path, data.as_bytes())
}

pub fn save_to_disk(app: &tauri::AppHandle, settings: &Settings) -> Result<(), String> {
    let path = settings_path(&app_data_dir(app));
    save_to_path(&path, settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sottora_settings_test_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn loads_utf8_bom_and_normalizes_legacy_fields() {
        let dir = temp_dir("bom");
        let path = settings_path(&dir);
        let raw = "\u{feff}{\"port\":8080,\"engine\":\"weird\",\"device\":\"tpu\",\"model\":\"nope\",\"groq_model\":\"retired-v1\",\"hotkey\":\"Escape\",\"prompt\":\"Sottora\"}";
        fs::write(&path, raw).unwrap();

        let loaded = load_from_path(&path);
        assert_eq!(loaded.port, DEFAULT_PORT);
        assert_eq!(loaded.engine, "local");
        assert_eq!(loaded.device, "cpu");
        assert_eq!(loaded.model, "medium");
        assert_eq!(loaded.groq_model, groq::DEFAULT_MODEL);
        assert_eq!(loaded.hotkey, DEFAULT_HOTKEY);
        assert_eq!(loaded.prompt, "Sottora");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_json_is_backed_up_before_falling_back() {
        let dir = temp_dir("corrupt");
        let path = settings_path(&dir);
        let corrupt = "{ \"prompt\": \"мои термины\", broken";
        fs::write(&path, corrupt).unwrap();

        let loaded = load_from_path(&path);
        assert_eq!(loaded, Settings::default());

        let backup = dir.join("settings.json.corrupt");
        assert!(backup.is_file());
        assert_eq!(fs::read_to_string(&backup).unwrap(), corrupt);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_save_roundtrips_cleanly() {
        let dir = temp_dir("atomic");
        let path = settings_path(&dir);
        let s = Settings {
            port: 42000,
            language: "en".to_string(),
            model: "large-v3-turbo".to_string(),
            device: "cuda".to_string(),
            hotkey: "Alt+Space".to_string(),
            auto_type: false,
            auto_copy: true,
            auto_enter: true,
            autostart: true,
            prompt: "Rust, Tauri".to_string(),
            translate_prompt: "Sottora".to_string(),
            translate_to_english: true,
            engine: "groq".to_string(),
            groq_model: "whisper-large-v3".to_string(),
            input_device: "HyperX QuadCast S".to_string(),
        };

        save_to_path(&path, &s).unwrap();
        assert!(!dir.join("settings.json.tmp").exists());
        assert_eq!(load_from_path(&path), s);

        let _ = fs::remove_dir_all(&dir);
    }
}
