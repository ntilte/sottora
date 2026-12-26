//! Groq cloud transcription (OpenAI-compatible endpoint, free tier).
//!
//! Uses system proxies (including SOCKS), reuses a pooled keep-alive client with a 60 s prewarm
//! cooldown, encodes captured audio to WAV only once, and applies unified `text_post` cleanup.

use crate::audio::RecordedAudio;
use crate::{settings, speech, text_post};
use reqwest::multipart;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const GROQ_BASE: &str = "https://api.groq.com/openai/v1/audio";
/// Unauthenticated endpoint used only to pre-establish TCP + TLS while the user speaks.
const WARMUP_URL: &str = "https://api.groq.com/openai/v1/models";
/// Speech models Groq offers. Turbo is the default: faster and cheaper on the free quota.
pub const MODELS: &[&str] = &["whisper-large-v3-turbo", "whisper-large-v3"];
pub const DEFAULT_MODEL: &str = "whisper-large-v3-turbo";
/// Turbo cannot translate, so translation always uses the full v3.
const TRANSLATE_MODEL: &str = "whisper-large-v3";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// A 429 that clears within this long is waited out once; anything longer is reported.
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(5);
/// Avoid spamming 401 warmup probes on back-to-back dictations while the socket is still warm.
const PREWARM_COOLDOWN: Duration = Duration::from_secs(60);

const KEYRING_SERVICE: &str = "Sottora";
const KEYRING_USER: &str = "groq_api_key";

static LAST_GROQ_ACTIVITY: Mutex<Option<Instant>> = Mutex::new(None);

fn touch_activity() {
    let mut guard = LAST_GROQ_ACTIVITY.lock().unwrap_or_else(|p| p.into_inner());
    *guard = Some(Instant::now());
}

fn should_prewarm() -> bool {
    let mut guard = LAST_GROQ_ACTIVITY.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    if let Some(prev) = *guard {
        if now.duration_since(prev) < PREWARM_COOLDOWN {
            return false;
        }
    }
    *guard = Some(now);
    true
}

/// Shared client preserving the kept-alive TLS socket and honoring system HTTP/SOCKS proxies.
fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .pool_idle_timeout(Duration::from_secs(300))
            .tcp_keepalive(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// Open (or refresh) the connection to Groq in the background while the user speaks,
/// rate-limited to at most once every 60 seconds of inactivity.
pub async fn prewarm() {
    if !should_prewarm() {
        return;
    }
    if let Ok(response) = client()
        .get(WARMUP_URL)
        .timeout(Duration::from_secs(20))
        .send()
        .await
    {
        let _ = response.bytes().await;
    }
}

/// The Groq key lives in Windows Credential Manager, never in `settings.json`.
pub fn read_key() -> Option<String> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
        .ok()?
        .get_password()
        .ok()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
}

/// Store the key, or remove it when `key` is blank.
pub fn write_key(key: &str) -> Result<(), String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER).map_err(|e| e.to_string())?;
    let key = key.trim();
    if key.is_empty() {
        match entry.delete_credential() {
            Ok(_) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    } else {
        entry.set_password(key).map_err(|e| e.to_string())
    }
}

/// Which model actually serves a request: translation forces v3, unknown names fall back.
pub fn effective_model(chosen: &str, translate: bool) -> &'static str {
    if translate {
        return TRANSLATE_MODEL;
    }
    MODELS
        .iter()
        .copied()
        .find(|m| *m == chosen)
        .unwrap_or(DEFAULT_MODEL)
}

/// `"через 40 с"` / `"через 3 мин"` for a Retry-After value.
fn human_wait(wait: Duration) -> String {
    let secs = wait.as_secs().max(1);
    if secs < 120 {
        format!("через {} с", secs)
    } else {
        format!("через {} мин", secs.div_ceil(60))
    }
}

/// Retry-After as sent by Groq: plain seconds, possibly fractional.
fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(Duration::from_secs_f64)
}

/// Rate-limit state reported on the most recent Groq response.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Limits {
    pub limit_requests: Option<u64>,
    pub remaining_requests: Option<u64>,
    /// Seconds until the request quota is fully restored, measured at `captured_at`.
    pub reset_requests_secs: Option<f64>,
    pub limit_audio_seconds: Option<u64>,
    pub remaining_audio_seconds: Option<u64>,
    pub reset_audio_secs: Option<f64>,
    /// Unix time (seconds) of the response these numbers came from.
    pub captured_at: u64,
}

/// Parse Groq's reset durations: `"2m59.56s"`, `"7.66s"`, `"1h2m3s"`, `"250ms"`.
/// Rejects non-finite and negative values.
fn parse_reset(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() || text.starts_with('-') || text.starts_with('+') {
        return None;
    }
    if let Ok(plain) = text.parse::<f64>() {
        return (plain.is_finite() && plain >= 0.0).then_some(plain);
    }
    let mut total = 0.0f64;
    let mut number = String::new();
    let mut chars = text.chars().peekable();
    let mut matched = false;
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            number.push(c);
            continue;
        }
        let value: f64 = number.parse().ok()?;
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        number.clear();
        let unit_secs = match c {
            'h' => 3600.0,
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                0.001
            }
            'm' => 60.0,
            's' => 1.0,
            _ => return None,
        };
        total += value * unit_secs;
        matched = true;
    }
    (matched && number.is_empty() && total.is_finite() && total >= 0.0).then_some(total)
}

impl Limits {
    fn from_headers(headers: &reqwest::header::HeaderMap) -> Option<Limits> {
        let get = |name: &str| -> Option<&str> { headers.get(name)?.to_str().ok().map(str::trim) };
        let num = |name: &str| -> Option<u64> { get(name)?.parse::<u64>().ok() };

        let limit_requests = num("x-ratelimit-limit-requests");
        let remaining_requests = num("x-ratelimit-remaining-requests");
        let reset_requests_secs = get("x-ratelimit-reset-requests").and_then(parse_reset);
        let limit_audio_seconds = num("x-ratelimit-limit-audio-seconds");
        let remaining_audio_seconds = num("x-ratelimit-remaining-audio-seconds");
        let reset_audio_secs = get("x-ratelimit-reset-audio-seconds").and_then(parse_reset);

        if limit_requests.is_none()
            && remaining_requests.is_none()
            && reset_requests_secs.is_none()
            && limit_audio_seconds.is_none()
            && remaining_audio_seconds.is_none()
            && reset_audio_secs.is_none()
        {
            return None;
        }

        Some(Limits {
            limit_requests,
            remaining_requests,
            reset_requests_secs,
            limit_audio_seconds,
            remaining_audio_seconds,
            reset_audio_secs,
            captured_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        })
    }
}

fn limits_path(data_dir: &Path) -> PathBuf {
    data_dir.join("groq_limits.json")
}

pub fn load_limits(data_dir: &Path) -> Option<Limits> {
    let raw = fs::read_to_string(limits_path(data_dir)).ok()?;
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    serde_json::from_str(clean).ok()
}

pub fn store_limits(data_dir: &Path, limits: &Limits) {
    if let Ok(json) = serde_json::to_string_pretty(limits) {
        let _ = settings::atomic_write(&limits_path(data_dir), json.as_bytes());
    }
}

/// `"2026-11-14 15:05:28 UTC"` from a Unix timestamp (Howard Hinnant's civil-from-days).
pub fn utc_timestamp(unix: u64) -> String {
    let (days, secs) = ((unix / 86_400) as i64, unix % 86_400);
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

fn sanitize_log_field(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\r' | '\n' => ' ',
            other => other,
        })
        .collect()
}

/// Append one timing/size line per Groq dictation to `groq.log` (never logging transcript text).
pub fn log_request(
    data_dir: &Path,
    trace: &Trace,
    result: &Result<String, String>,
    total_ms: u128,
) {
    let path = data_dir.join("groq.log");
    if fs::metadata(&path)
        .map(|m| m.len() > 256 * 1024)
        .unwrap_or(false)
    {
        let _ = fs::rename(&path, path.with_extension("log.old"));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let attempts = trace
        .attempts
        .iter()
        .map(|(ms, how)| format!("{} ms ({})", ms, sanitize_log_field(how)))
        .collect::<Vec<_>>()
        .join(", then ");
    let outcome = match result {
        Ok(text) => format!("ok, {} chars", text.chars().count()),
        Err(e) => sanitize_log_field(e),
    };
    let line = format!(
        "{} | {} | speech {:.1} s, upload {} KB, prepare {} ms | request: {} | total {} ms | {}\n",
        utc_timestamp(now),
        if trace.model.is_empty() {
            "-"
        } else {
            trace.model
        },
        trace.speech_seconds,
        trace.upload_bytes / 1024,
        trace.prepare_ms,
        if attempts.is_empty() {
            "not sent".to_string()
        } else {
            attempts
        },
        total_ms,
        outcome
    );
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(line.as_bytes());
    }
}

fn format_http_error(code: u16, detail: &str) -> String {
    let detail = detail.trim();
    if detail.is_empty() {
        format!("Groq: ошибка сервера ({})", code)
    } else {
        format!("Groq {}: {}", code, detail)
    }
}

enum Attempt {
    Done(serde_json::Value),
    Retry(Duration, String),
    Fail(String),
}

async fn send_once(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
    form: multipart::Form,
    limits: &mut Option<Limits>,
) -> Attempt {
    let response = match client
        .post(url)
        .bearer_auth(api_key)
        .multipart(form)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
    {
        Ok(r) => r,
        // Checked before is_timeout: a stalled handshake reports both and is worth retrying immediately.
        Err(e) if e.is_connect() => {
            return Attempt::Retry(
                Duration::from_millis(200),
                "Groq недоступен, проверьте интернет".to_string(),
            )
        }
        Err(e) if e.is_timeout() => return Attempt::Fail("Groq не ответил за 60 с".to_string()),
        Err(e) => {
            return Attempt::Retry(
                Duration::from_millis(800),
                format!("Groq: ошибка сети: {}", e),
            )
        }
    };

    touch_activity();

    let status = response.status();
    let wait = retry_after(&response);
    if let Some(fresh) = Limits::from_headers(response.headers()) {
        *limits = Some(fresh);
    }

    let body = match response.bytes().await {
        Ok(b) => b,
        Err(e) => {
            return Attempt::Retry(
                Duration::from_millis(400),
                format!("Groq: обрыв при чтении ответа: {}", e),
            )
        }
    };

    if status.is_success() {
        return match serde_json::from_slice::<serde_json::Value>(&body) {
            Ok(json)
                if json.is_object()
                    && (json.get("text").is_some() || json.get("segments").is_some()) =>
            {
                Attempt::Done(json)
            }
            _ => Attempt::Retry(
                Duration::from_millis(400),
                "Groq вернул некорректный ответ".to_string(),
            ),
        };
    }

    let detail = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|j| j["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_default();

    match status.as_u16() {
        401 | 403 => Attempt::Fail("Groq: неверный API-ключ".to_string()),
        413 => Attempt::Fail("Groq: запись слишком длинная".to_string()),
        429 => {
            let message = match wait {
                Some(w) => format!("Groq: лимит исчерпан, повтор {}", human_wait(w)),
                None => "Groq: лимит исчерпан, попробуйте позже".to_string(),
            };
            match wait {
                Some(w) if w <= MAX_RATE_LIMIT_WAIT => Attempt::Retry(w, message),
                _ => Attempt::Fail(message),
            }
        }
        code if code >= 500 => Attempt::Retry(
            Duration::from_millis(1000),
            format_http_error(code, &detail),
        ),
        code => Attempt::Fail(format_http_error(code, &detail)),
    }
}

/// Turn a `verbose_json` response into the final cleaned text.
fn extract_text(json: &serde_json::Value) -> String {
    // Mirror Whisper's no-speech rule (no_speech_prob > 0.6 && avg_logprob < -1.0).
    let text = match json["segments"].as_array() {
        Some(segments) => segments
            .iter()
            .filter(|s| {
                let no_speech = s["no_speech_prob"].as_f64().unwrap_or(0.0);
                let logprob = s["avg_logprob"].as_f64().unwrap_or(0.0);
                !(no_speech > 0.6 && logprob < -1.0)
            })
            .filter_map(|s| s["text"].as_str())
            .map(str::trim)
            .filter(|t| !t.is_empty() && !text_post::is_hallucination(t))
            .collect::<Vec<_>>()
            .join(" "),
        None => json["text"].as_str().unwrap_or("").trim().to_string(),
    };
    text_post::post_process(&text)
}

/// Diagnostics for one Groq transcription (quota display + timing log).
#[derive(Debug, Default)]
pub struct Trace {
    pub limits: Option<Limits>,
    pub model: &'static str,
    pub speech_seconds: f32,
    pub upload_bytes: usize,
    pub prepare_ms: u128,
    pub attempts: Vec<(u128, String)>,
}

/// Transcribe raw captured audio through Groq's hosted Whisper with a single 16 kHz WAV encode.
/// Silent clips are never sent and return `Err(speech::SILENT_CLIP)`.
pub async fn transcribe(
    audio: RecordedAudio,
    api_key: &str,
    model: &str,
    language: &str,
    raw_prompt: &str,
    translate: bool,
    trace: &mut Trace,
) -> Result<String, String> {
    let prepare_started = Instant::now();
    let (speech_len, wav) =
        tokio::task::spawn_blocking(move || -> Result<(usize, Vec<u8>), String> {
            let speech_samples = speech::prepare_16k(&audio.samples, audio.sample_rate)
                .ok_or_else(|| speech::SILENT_CLIP.to_string())?;
            let wav = speech::encode_wav_16k(&speech_samples)?;
            Ok((speech_samples.len(), wav))
        })
        .await
        .map_err(|e| format!("Ошибка обработки аудио: {}", e))??;

    trace.prepare_ms = prepare_started.elapsed().as_millis();
    trace.speech_seconds = speech_len as f32 / speech::SAMPLE_RATE as f32;
    trace.upload_bytes = wav.len();

    let model = effective_model(model, translate);
    trace.model = model;
    let endpoint = if translate {
        "translations"
    } else {
        "transcriptions"
    };
    let url = format!("{}/{}", GROQ_BASE, endpoint);
    // Translation always targets English, so the style prompt must be in English too.
    let prompt =
        text_post::build_whisper_prompt(raw_prompt, if translate { "en" } else { language });

    let make_form = || -> Result<multipart::Form, String> {
        let file_part = multipart::Part::bytes(wav.clone())
            .file_name("recording.wav")
            .mime_str("audio/wav")
            .map_err(|e| format!("Ошибка MIME: {}", e))?;
        let mut form = multipart::Form::new()
            .part("file", file_part)
            .text("model", model)
            .text("response_format", "verbose_json")
            .text("temperature", "0");
        if !translate && language != "auto" {
            form = form.text("language", language.to_string());
        }
        if let Some(p) = &prompt {
            form = form.text("prompt", p.clone());
        }
        Ok(form)
    };

    for attempt in 1..=2 {
        let started = Instant::now();
        let outcome = send_once(client(), &url, api_key, make_form()?, &mut trace.limits).await;
        let took = started.elapsed().as_millis();
        match outcome {
            Attempt::Done(json) => {
                trace.attempts.push((took, "ok".to_string()));
                return Ok(extract_text(&json));
            }
            Attempt::Fail(message) => {
                trace.attempts.push((took, message.clone()));
                return Err(message);
            }
            Attempt::Retry(pause, message) => {
                trace.attempts.push((took, message.clone()));
                if attempt == 2 {
                    return Err(message);
                }
                tokio::time::sleep(pause).await;
            }
        }
    }
    unreachable!("the loop always returns on its second attempt")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_choice() {
        assert_eq!(
            effective_model("whisper-large-v3", false),
            "whisper-large-v3"
        );
        assert_eq!(
            effective_model("whisper-large-v3-turbo", false),
            "whisper-large-v3-turbo"
        );
        assert_eq!(
            effective_model("whisper-large-v3-turbo", true),
            "whisper-large-v3"
        );
        assert_eq!(effective_model("something-retired", false), DEFAULT_MODEL);
    }

    #[test]
    fn segment_filtering() {
        let json = serde_json::json!({ "segments": [
            { "text": " Привет, мир.", "no_speech_prob": 0.01, "avg_logprob": -0.2 },
            { "text": " шум", "no_speech_prob": 0.9, "avg_logprob": -1.5 },
            { "text": " Продолжение следует...", "no_speech_prob": 0.3, "avg_logprob": -0.5 },
        ]});
        assert_eq!(extract_text(&json), "Привет, мир.");

        // Fallback text field without segments still collapses repeats and filters hallucinations.
        let fallback = serde_json::json!({ "text": "  да да да да  " });
        assert_eq!(extract_text(&fallback), "да");
        let hall = serde_json::json!({ "text": "Спасибо за просмотр!" });
        assert_eq!(extract_text(&hall), "");
    }

    #[test]
    fn prewarm_cooldown_blocks_immediate_reprobe() {
        touch_activity();
        assert!(!should_prewarm(), "must not re-probe within 60 s cooldown");
    }

    #[test]
    fn wait_and_http_error_formatting() {
        assert_eq!(human_wait(Duration::from_secs_f64(2.4)), "через 2 с");
        assert_eq!(human_wait(Duration::from_secs(400)), "через 7 мин");
        assert_eq!(format_http_error(502, ""), "Groq: ошибка сервера (502)");
        assert_eq!(format_http_error(502, "   "), "Groq: ошибка сервера (502)");
        assert_eq!(format_http_error(500, "overload"), "Groq 500: overload");
    }

    #[test]
    fn reset_durations_reject_negative_and_non_finite() {
        assert_eq!(parse_reset("7.66s"), Some(7.66));
        assert!((parse_reset("2m59.56s").unwrap() - 179.56).abs() < 1e-9);
        assert_eq!(parse_reset("1h2m3s"), Some(3723.0));
        assert_eq!(parse_reset("250ms"), Some(0.25));
        assert_eq!(parse_reset("12"), Some(12.0));
        assert_eq!(parse_reset("-5"), None);
        assert_eq!(parse_reset("-5s"), None);
        assert_eq!(parse_reset("NaN"), None);
        assert_eq!(parse_reset("inf"), None);
        assert_eq!(parse_reset("Infinity"), None);
        assert_eq!(parse_reset("soon"), None);
        assert_eq!(parse_reset("3x"), None);
    }

    #[test]
    fn limits_from_headers_and_persistence() {
        use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
        let mut h = HeaderMap::new();
        for (k, v) in [
            ("x-ratelimit-limit-requests", "2000"),
            ("x-ratelimit-remaining-requests", "1987"),
            ("x-ratelimit-reset-requests", "9m21.6s"),
            ("x-ratelimit-limit-audio-seconds", "7200"),
            ("x-ratelimit-remaining-audio-seconds", "7199"),
            ("x-ratelimit-reset-audio-seconds", "500ms"),
            ("content-type", "application/json"),
        ] {
            h.insert(HeaderName::from_static(k), HeaderValue::from_static(v));
        }
        let l = Limits::from_headers(&h).unwrap();
        assert_eq!(l.limit_requests, Some(2000));
        assert_eq!(l.remaining_requests, Some(1987));
        assert!((l.reset_requests_secs.unwrap() - 561.6).abs() < 1e-9);
        assert_eq!(l.limit_audio_seconds, Some(7200));
        assert_eq!(l.remaining_audio_seconds, Some(7199));
        assert_eq!(l.reset_audio_secs, Some(0.5));
        assert_eq!(Limits::from_headers(&HeaderMap::new()), None);

        // Persisting and loading legacy JSON that still contains a `"raw"` field works cleanly.
        let dir = std::env::temp_dir().join(format!("sottora_groq_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        store_limits(&dir, &l);
        assert_eq!(load_limits(&dir), Some(l));

        let legacy = r#"{"limit_requests":100,"raw":{"x-foo":"bar"}}"#;
        fs::write(limits_path(&dir), legacy).unwrap();
        assert_eq!(load_limits(&dir).unwrap().limit_requests, Some(100));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn utc_timestamps_and_log_sanitization() {
        assert_eq!(utc_timestamp(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc_timestamp(1_794_668_728), "2026-11-14 15:05:28 UTC");
        assert_eq!(utc_timestamp(951_782_400), "2000-02-29 00:00:00 UTC");
        assert_eq!(
            sanitize_log_field("line1\r\nline2\nline3"),
            "line1  line2 line3"
        );
    }

    #[tokio::test]
    async fn silence_is_never_sent() {
        let silent = RecordedAudio {
            samples: vec![0.0; 96_000],
            sample_rate: 48_000,
        };
        let mut trace = Trace::default();
        let err = transcribe(
            silent,
            "not-a-key",
            DEFAULT_MODEL,
            "ru",
            "",
            false,
            &mut trace,
        )
        .await
        .unwrap_err();
        assert_eq!(err, speech::SILENT_CLIP);
        assert!(trace.attempts.is_empty(), "nothing may be sent for silence");
    }
}
