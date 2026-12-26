//! HTTP client for the local faster-whisper server (`127.0.0.1`).
//!
//! Bypasses system proxies (`.no_proxy()`) so VPN/proxy settings never break localhost IPC,
//! authenticates every call with `X-Sottora-Token`, and bounds both connection and body reads.

use reqwest::multipart;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::OnceLock;
use std::time::Duration;

pub const TOKEN_HEADER: &str = "X-Sottora-Token";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ServerHealth {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub device: String,
    #[serde(default)]
    pub cuda_available: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LoadProgress {
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub percentage: u32,
    #[serde(default)]
    pub downloaded_mb: f64,
    #[serde(default)]
    pub total_mb: f64,
    #[serde(default)]
    pub speed_kb_s: f64,
    #[serde(default)]
    pub eta: String,
    #[serde(default)]
    pub stage: String,
    #[serde(default)]
    pub error: Option<String>,
}

fn local_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(2))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

fn with_token(req: reqwest::RequestBuilder, token: &str) -> reqwest::RequestBuilder {
    if token.is_empty() {
        req
    } else {
        req.header(TOKEN_HEADER, token)
    }
}

fn extract_server_error(body: &str) -> String {
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(err) = json["error"].as_str() {
            let trimmed = err.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    body.trim().to_string()
}

/// Fetch full health details from the local server.
pub async fn get_health(server_url: &str, token: &str) -> Result<ServerHealth, String> {
    let url = format!("{}/health", server_url);
    let timeout = Duration::from_secs(2);

    let fut = async {
        let response = with_token(local_client().get(&url), token)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() {
                    "Локальный сервер не запущен".to_string()
                } else if e.is_timeout() {
                    "Локальный сервер не отвечает".to_string()
                } else {
                    format!("Ошибка связи с сервером: {}", e)
                }
            })?;

        if !response.status().is_success() {
            let code = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            let detail = extract_server_error(&body);
            return Err(if detail.is_empty() {
                format!("Ошибка сервера ({})", code)
            } else {
                format!("Ошибка сервера ({}): {}", code, detail)
            });
        }

        response
            .json::<ServerHealth>()
            .await
            .map_err(|e| format!("Некорректный ответ /health: {}", e))
    };

    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| "Локальный сервер не отвечает".to_string())?
}

/// Fetch model download/loading progress from the local server.
pub async fn get_load_progress(server_url: &str, token: &str) -> Result<LoadProgress, String> {
    let url = format!("{}/v1/models/load/progress", server_url);
    let timeout = Duration::from_secs(2);

    let fut = async {
        let response = with_token(local_client().get(&url), token)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() {
                    "Локальный сервер не запущен".to_string()
                } else if e.is_timeout() {
                    "Локальный сервер не отвечает".to_string()
                } else {
                    format!("Ошибка связи с сервером: {}", e)
                }
            })?;

        if !response.status().is_success() {
            let code = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            let detail = extract_server_error(&body);
            return Err(if detail.is_empty() {
                format!("Ошибка сервера ({})", code)
            } else {
                format!("Ошибка сервера ({}): {}", code, detail)
            });
        }

        response
            .json::<LoadProgress>()
            .await
            .map_err(|e| format!("Некорректный ответ прогресса загрузки: {}", e))
    };

    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| "Локальный сервер не отвечает".to_string())?
}

/// Returns `Ok(true)` only when the local server responds and its Whisper model is ready.
pub async fn check_health(server_url: &str, token: &str) -> Result<bool, String> {
    match get_health(server_url, token).await {
        Ok(health) => Ok(health.status == "ok"),
        Err(_) => Ok(false),
    }
}

/// Send 16 kHz WAV audio to the local server and return the raw transcription text.
pub async fn transcribe_audio(
    wav_bytes: Vec<u8>,
    server_url: &str,
    token: &str,
    language: &str,
    prompt: &str,
    translate: bool,
) -> Result<String, String> {
    let file_part = multipart::Part::bytes(wav_bytes)
        .file_name("recording.wav")
        .mime_str("audio/wav")
        .map_err(|e| format!("Ошибка MIME: {}", e))?;

    let task_str = if translate { "translate" } else { "transcribe" };

    let form = multipart::Form::new()
        .part("file", file_part)
        .text("model", "whisper")
        .text("language", language.to_string())
        .text("prompt", prompt.to_string())
        .text("task", task_str.to_string())
        .text("response_format", "json")
        .text("temperature", "0");

    let url = format!("{}/v1/audio/transcriptions", server_url);
    let timeout = Duration::from_secs(300);

    let fut = async {
        let response = with_token(local_client().post(&url), token)
            .multipart(form)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() {
                    "Локальный сервер не запущен".to_string()
                } else if e.is_timeout() {
                    "Превышено время ожидания распознавания (300 с)".to_string()
                } else {
                    format!("Ошибка сети при распознавании: {}", e)
                }
            })?;

        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|e| format!("Ошибка чтения ответа сервера: {}", e))?;

        if !status.is_success() {
            let detail = extract_server_error(&body);
            return Err(if detail.is_empty() {
                format!("Ошибка сервера ({})", status.as_u16())
            } else {
                format!("Ошибка сервера ({}): {}", status.as_u16(), detail)
            });
        }

        let json: serde_json::Value = serde_json::from_str(&body)
            .map_err(|e| format!("Некорректный JSON от сервера: {}", e))?;

        json["text"]
            .as_str()
            .map(|s| s.trim().to_string())
            .ok_or_else(|| "Сервер вернул некорректный ответ без текста".to_string())
    };

    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| "Превышено время ожидания распознавания (300 с)".to_string())?
}

/// Request the local server to load a different Whisper model or switch device (10 min timeout).
pub async fn load_model(
    server_url: &str,
    token: &str,
    model: &str,
    device: &str,
) -> Result<String, String> {
    let url = format!("{}/v1/models/load", server_url);
    let timeout = Duration::from_secs(600);
    let payload = serde_json::json!({
        "model": model,
        "device": device
    });

    let fut = async {
        let response = with_token(local_client().post(&url), token)
            .json(&payload)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() {
                    "Локальный сервер не запущен".to_string()
                } else if e.is_timeout() {
                    "Загрузка модели заняла слишком много времени (>10 мин)".to_string()
                } else {
                    format!("Ошибка сети при загрузке модели: {}", e)
                }
            })?;

        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|e| format!("Ошибка чтения ответа сервера: {}", e))?;

        if !status.is_success() {
            let detail = extract_server_error(&body);
            let msg = if detail.is_empty() {
                format!("код {}", status.as_u16())
            } else {
                detail
            };
            return Err(format!("Не удалось загрузить модель: {}", msg));
        }

        let json: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        Ok(json["message"]
            .as_str()
            .unwrap_or("Модель загружена")
            .to_string())
    };

    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| "Загрузка модели заняла слишком много времени (>10 мин)".to_string())?
}

/// Best-effort graceful shutdown POST `/shutdown` with a 1-second timeout.
/// Uses a direct loopback socket so it can be called safely from sync teardown/exit paths.
pub fn request_shutdown(server_url: &str, token: &str) -> bool {
    let Some(port) = parse_loopback_port(server_url) else {
        return false;
    };
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));

    let req = if token.is_empty() {
        format!(
            "POST /shutdown HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            port
        )
    } else {
        format!(
            "POST /shutdown HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{}: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            port, TOKEN_HEADER, token
        )
    };

    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }

    let mut buf = [0u8; 256];
    match stream.read(&mut buf) {
        Ok(n) if n > 0 => {
            let head = String::from_utf8_lossy(&buf[..n]);
            head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
        }
        _ => false,
    }
}

fn parse_loopback_port(server_url: &str) -> Option<u16> {
    let rest = server_url
        .strip_prefix("http://127.0.0.1:")
        .or_else(|| server_url.strip_prefix("http://localhost:"))?;
    rest.split('/').next()?.parse::<u16>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_error_json_and_loopback_port() {
        assert_eq!(
            extract_server_error("{\"error\":\"CUDA unavailable\"}"),
            "CUDA unavailable"
        );
        assert_eq!(extract_server_error("  plain failure  "), "plain failure");
        assert_eq!(parse_loopback_port("http://127.0.0.1:41215"), Some(41215));
        assert_eq!(parse_loopback_port("https://example.com:443"), None);
    }

    #[test]
    fn shutdown_sends_token_header_to_loopback() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let n = conn.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            req
        });

        let ok = request_shutdown(&format!("http://127.0.0.1:{}", port), "secret123");
        assert!(ok);
        let received = handle.join().unwrap();
        assert!(received.starts_with("POST /shutdown HTTP/1.1"));
        assert!(received.contains("X-Sottora-Token: secret123"));
    }

    #[tokio::test]
    async fn health_and_progress_send_token_and_parse_json() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for response_body in [
                r#"{"status":"ok","model":"medium","device":"cpu","cuda_available":false,"error":null}"#,
                r#"{"active":true,"model":"small","percentage":42,"downloaded_mb":100.5,"total_mb":240.0,"speed_kb_s":1500.0,"eta":"10s","stage":"downloading"}"#,
            ] {
                let (mut conn, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let n = conn.read(&mut buf).unwrap();
                seen.push(String::from_utf8_lossy(&buf[..n]).to_string());
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response_body.len(),
                    response_body
                );
                let _ = conn.write_all(resp.as_bytes());
            }
            seen
        });

        let url = format!("http://127.0.0.1:{}", port);
        let health = get_health(&url, "tok_abc").await.unwrap();
        assert_eq!(health.status, "ok");
        assert_eq!(health.model, "medium");
        assert!(!health.cuda_available);

        let prog = get_load_progress(&url, "tok_abc").await.unwrap();
        assert!(prog.active);
        assert_eq!(prog.percentage, 42);
        assert_eq!(prog.stage, "downloading");
        assert_eq!(prog.error, None);

        let reqs = server_handle.join().unwrap();
        assert!(reqs[0].to_lowercase().contains("x-sottora-token: tok_abc"));
        assert!(reqs[1].to_lowercase().contains("x-sottora-token: tok_abc"));
    }
}
