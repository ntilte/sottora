use reqwest::multipart;

/// Send audio WAV bytes to server and get transcription text back (batch mode).
pub async fn transcribe_audio(
    wav_bytes: Vec<u8>,
    server_url: &str,
    language: &str,
    prompt: &str,
    translate: bool,
) -> Result<String, String> {
    let client = reqwest::Client::new();

    let file_part = multipart::Part::bytes(wav_bytes)
        .file_name("recording.wav")
        .mime_str("audio/wav")
        .map_err(|e| format!("MIME error: {}", e))?;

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

    let response = client
        .post(&url)
        .multipart(form)
        .timeout(std::time::Duration::from_secs(300))
        .send()
        .await
        .map_err(|e| {
            if e.is_connect() {
                "Server not running. Start server.py on port 41215.".to_string()
            } else if e.is_timeout() {
                "Transcription timed out (300s).".to_string()
            } else {
                format!("Network error: {}", e)
            }
        })?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(format!("Server error {}: {}", status, body));
    }

    let json: serde_json::Value = response
        .json()
        .await
        .map_err(|e| format!("JSON parse error: {}", e))?;

    let text = json["text"].as_str().unwrap_or("").trim().to_string();

    Ok(text)
}

/// Check if the server is healthy and the model is loaded.
pub async fn check_health(server_url: &str) -> Result<bool, String> {
    let client = reqwest::Client::new();
    let url = format!("{}/health", server_url);

    let result = tokio::time::timeout(
        std::time::Duration::from_millis(2000),
        client.get(&url).send(),
    )
    .await;

    match result {
        Ok(Ok(response)) => {
            if let Ok(json) = response.json::<serde_json::Value>().await {
                // Only report "online" when the model is actually loaded
                Ok(json["status"].as_str() == Some("ok"))
            } else {
                Ok(false)
            }
        }
        _ => Ok(false),
    }
}

/// Request the Python server to load a different Whisper model or switch device.
/// This can take minutes if the model needs downloading, so 10min timeout.
pub async fn load_model(server_url: &str, model: &str, device: &str) -> Result<String, String> {
    let client = reqwest::Client::new();
    let url = format!("{}/v1/models/load", server_url);

    let payload = serde_json::json!({
        "model": model,
        "device": device
    });

    let response = client
        .post(&url)
        .json(&payload)
        .timeout(std::time::Duration::from_secs(600)) // 10 minutes timeout
        .send()
        .await
        .map_err(|e| {
            if e.is_connect() {
                "Server offline.".to_string()
            } else if e.is_timeout() {
                "Download taking too long (>10m). Check server console.".to_string()
            } else {
                format!("Network error: {}", e)
            }
        })?;

    let status = response.status();
    let json: serde_json::Value = response
        .json()
        .await
        .unwrap_or_else(|_| serde_json::json!({}));

    if !status.is_success() {
        let err_msg = json["error"].as_str().unwrap_or("Unknown server error");
        return Err(format!("Model load failed: {}", err_msg));
    }

    Ok(json["message"].as_str().unwrap_or("Loaded.").to_string())
}
