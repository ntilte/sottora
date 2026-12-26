//! Strict Hugging Face model cache lookup, verification, and deletion.

use std::fs;
use std::path::{Path, PathBuf};

pub const ALLOWED_LOCAL_MODELS: &[&str] =
    &["tiny", "small", "medium", "large-v3", "large-v3-turbo"];

pub fn is_allowed_model(model: &str) -> bool {
    ALLOWED_LOCAL_MODELS.contains(&model)
}

/// Match only canonical Hugging Face faster-whisper cache directories so `large-v3` never matches
/// `large-v3-turbo` and arbitrary paths/suffixes can never be targeted.
pub fn matches_model_cache_dir(dir_name: &str, model: &str) -> bool {
    if !is_allowed_model(model) {
        return false;
    }
    let suffix = format!("--faster-whisper-{}", model);
    dir_name.starts_with("models--") && dir_name.ends_with(&suffix)
}

/// Find every Hugging Face cache directory belonging to `model` under `data_dir/models`.
pub fn find_model_dirs(data_dir: &Path, model: &str) -> Vec<PathBuf> {
    if !is_allowed_model(model) {
        return Vec::new();
    }

    let models_dir = data_dir.join("models");
    let mut roots = vec![models_dir.clone()];
    let hub_dir = models_dir.join("hub");
    if hub_dir.is_dir() {
        roots.push(hub_dir);
    }

    let mut found = Vec::new();
    for root in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if matches_model_cache_dir(&name, model) {
                found.push(entry.path());
            }
        }
    }
    found
}

/// A repo directory counts as installed only when a snapshot holds a non-empty `model.bin`.
pub fn model_dir_has_weights(repo_dir: &Path) -> bool {
    let snapshots = repo_dir.join("snapshots");
    let Ok(entries) = fs::read_dir(&snapshots) else {
        return false;
    };

    for snap in entries.flatten() {
        let bin = snap.path().join("model.bin");
        if let Ok(meta) = fs::metadata(&bin) {
            if meta.is_file() && meta.len() > 0 {
                return true;
            }
        }
    }
    false
}

pub fn is_model_downloaded_in(data_dir: &Path, model: &str) -> Result<bool, String> {
    if !is_allowed_model(model) {
        return Ok(false);
    }
    Ok(find_model_dirs(data_dir, model)
        .iter()
        .any(|p| model_dir_has_weights(p)))
}

/// Safely delete cached weights and `.locks/<repo>` for `model`.
/// Rejects unknown names, rejects deleting the currently active local model while the local
/// server is running, and returns `Err` on any partial deletion failure.
pub fn delete_model_in(
    data_dir: &Path,
    model: &str,
    active_local_model: Option<&str>,
) -> Result<(), String> {
    if !is_allowed_model(model) {
        return Err(format!("Неизвестная модель: {}", model));
    }

    if active_local_model == Some(model) {
        return Err(
            "Нельзя удалить активную модель, пока локальный сервер запущен. \
             Переключитесь на другую модель или выгрузите её перед удалением."
                .to_string(),
        );
    }

    let dirs = find_model_dirs(data_dir, model);
    if dirs.is_empty() {
        return Err("Модель не найдена на диске.".to_string());
    }

    let mut errors: Vec<String> = Vec::new();
    for dir in &dirs {
        if let Err(e) = fs::remove_dir_all(dir) {
            errors.push(format!("{}: {}", dir.display(), e));
            continue;
        }
        if let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) {
            let lock_dir = parent.join(".locks").join(name);
            if lock_dir.exists() {
                if let Err(e) = fs::remove_dir_all(&lock_dir) {
                    errors.push(format!("{}: {}", lock_dir.display(), e));
                }
            }
        }
    }

    if !errors.is_empty() {
        return Err(format!(
            "Не удалось полностью удалить файлы модели. Возможно, они используются.\nПодробности: {}",
            errors.join("; ")
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sottora_models_test_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn strict_cache_dir_matching() {
        assert!(matches_model_cache_dir(
            "models--Systran--faster-whisper-large-v3",
            "large-v3"
        ));
        assert!(!matches_model_cache_dir(
            "models--mobiuslabsgmbh--faster-whisper-large-v3-turbo",
            "large-v3"
        ));
        assert!(matches_model_cache_dir(
            "models--mobiuslabsgmbh--faster-whisper-large-v3-turbo",
            "large-v3-turbo"
        ));
        assert!(!matches_model_cache_dir("other-tiny", "tiny"));
        assert!(!matches_model_cache_dir(
            "models--Systran--faster-whisper-tiny",
            ""
        ));
        assert!(!matches_model_cache_dir(
            "models--Systran--faster-whisper-tiny",
            "../tiny"
        ));
    }

    #[test]
    fn delete_validates_allowlist_active_model_and_cleans_locks() {
        let root = temp_dir("delete");
        let repo = root
            .join("models")
            .join("models--Systran--faster-whisper-small");
        let snap = repo.join("snapshots").join("abc123");
        let lock = root
            .join("models")
            .join(".locks")
            .join("models--Systran--faster-whisper-small");
        fs::create_dir_all(&snap).unwrap();
        fs::create_dir_all(&lock).unwrap();
        fs::write(snap.join("model.bin"), b"weights").unwrap();
        fs::write(lock.join("model.bin.lock"), b"").unwrap();

        assert!(is_model_downloaded_in(&root, "small").unwrap());
        assert!(!is_model_downloaded_in(&root, "medium").unwrap());

        // Rejects unknown model
        assert!(delete_model_in(&root, "../small", None).is_err());
        assert!(delete_model_in(&root, "", None).is_err());

        // Rejects deleting currently active local model
        assert!(delete_model_in(&root, "small", Some("small")).is_err());
        assert!(repo.exists());

        // Succeeds when inactive and cleans .locks/<repo>
        assert!(delete_model_in(&root, "small", Some("medium")).is_ok());
        assert!(!repo.exists());
        assert!(!lock.exists());
        assert!(!is_model_downloaded_in(&root, "small").unwrap());

        let _ = fs::remove_dir_all(&root);
    }
}
