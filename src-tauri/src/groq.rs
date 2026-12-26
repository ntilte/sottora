//! Groq cloud transcription (OpenAI-compatible endpoint, free tier).
//!
//! The local server does a lot of cleanup that a bare API call does not: VAD, the
//! silence-hallucination trim, the dictionary prompt wrapper and the repeat collapse.
//! This module (together with `speech`) recreates that on our side so switching engines does
//! not make the output noticeably worse.

use crate::speech;
use reqwest::multipart;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const GROQ_BASE: &str = "https://api.groq.com/openai/v1/audio";
/// Cheap unauthenticated endpoint used only to open the connection ahead of time.
const WARMUP_URL: &str = "https://api.groq.com/openai/v1/models";
/// Speech models Groq offers. Turbo is the default: faster and cheaper on the free quota.
pub const MODELS: &[&str] = &["whisper-large-v3-turbo", "whisper-large-v3"];
pub const DEFAULT_MODEL: &str = "whisper-large-v3-turbo";
/// Turbo cannot translate, so translation always uses the full v3.
const TRANSLATE_MODEL: &str = "whisper-large-v3";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// A 429 that clears within this long is waited out once; anything longer is reported.
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(5);

/// Phrases Whisper invents on silence or noise: subtitle credits it saw in training data.
const HALLUCINATION_MARKERS: &[&str] = &[
    "продолжение следует",
    "субтитры сделал",
    "субтитры создавал",
    "субтитры подогнал",
    "редактор субтитров",
    "dimatorzok",
    "спасибо за просмотр",
    "подписывайтесь на канал",
    "thank you for watching",
    "thanks for watching",
    "subtitles by",
];

/// One client for the whole app, so its connection pool survives between dictations.
///
/// Opening a fresh TLS connection to Groq is usually ~60 ms, but on this network it
/// occasionally takes 7-8 s (measured). A new client per request paid that on every
/// dictation; a shared, kept-alive connection pays it at most once in a while, and
/// `prewarm` moves even that into the time the user is still talking.
fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            // Keep the warm connection around between dictations. An idle socket costs nothing.
            .pool_idle_timeout(Duration::from_secs(300))
            .tcp_keepalive(Duration::from_secs(30))
            // A handshake that stalls this long is abandoned and retried on a fresh connection,
            // which in practice comes up in well under a second.
            .connect_timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

/// Open (or refresh) the connection to Groq in the background while the user is speaking.
/// No key is sent, so this neither touches the account nor counts against any limit.
pub async fn prewarm() {
    if let Ok(response) = client()
        .get(WARMUP_URL)
        .timeout(Duration::from_secs(20))
        .send()
        .await
    {
        // Drain the (tiny 401) body so the connection goes back into the pool for reuse.
        let _ = response.bytes().await;
    }
}

pub const KEYRING_SERVICE: &str = "Sottora";
pub const KEYRING_USER: &str = "groq_api_key";

/// The Groq key lives in Windows Credential Manager, never in settings.json.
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

/// Same as `build_whisper_prompt` in server.py: a bare word list makes Whisper drop punctuation,
/// so the dictionary is wrapped into a properly punctuated sentence.
fn build_whisper_prompt(raw_words: &str, language: &str) -> Option<String> {
    let words: Vec<&str> = raw_words
        .split([',', '\n'])
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return None;
    }
    let list = words.join(", ");
    Some(if language == "ru" {
        format!(
            "В тексте могут встречаться следующие термины: {}. Расставляй знаки препинания.",
            list
        )
    } else {
        format!("The following terms may appear: {}. Use proper punctuation.", list)
    })
}

/// Same as `collapse_runaway_repeats` in server.py: three or more identical words separated only
/// by whitespace become one word. Two in a row is left alone on purpose.
fn collapse_runaway_repeats(text: &str) -> String {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let is_bare = |t: &str| t.chars().all(char::is_alphanumeric);
    // The word part of a token, i.e. without trailing punctuation, lowercased.
    let word = |t: &str| {
        t.trim_end_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase()
    };

    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let key = word(tokens[i]);
        let mut j = i + 1;
        // The run continues only while the previous token had no punctuation after it.
        while j < tokens.len() && !key.is_empty() && is_bare(tokens[j - 1]) && word(tokens[j]) == key {
            j += 1;
        }
        if j - i >= 3 {
            // Keep the first spelling, plus whatever punctuation closed the run.
            let last = tokens[j - 1];
            let tail = &last[last.trim_end_matches(|c: char| !c.is_alphanumeric()).len()..];
            out.push(format!("{}{}", tokens[i], tail));
        } else {
            out.extend(tokens[i..j].iter().map(|t| t.to_string()));
        }
        i = j;
    }
    out.join(" ")
}

fn is_hallucination(segment: &str) -> bool {
    let lower = segment.to_lowercase();
    HALLUCINATION_MARKERS.iter().any(|m| {
        // Only drop short segments that are essentially the stock phrase,
        // never a real sentence that happens to contain it.
        lower.contains(m) && lower.chars().count() <= m.chars().count() + 25
    })
}

/// "через 40 с" / "через 3 мин" for a Retry-After value.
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

/// Rate-limit state as Groq reported it on the most recent response.
///
/// On audio endpoints Groq sends `x-ratelimit-*-requests` (requests per day) and
/// `x-ratelimit-*-audio-seconds` (audio seconds per hour); the latter is not in the docs but
/// was observed on real responses. Both quotas refill continuously, and `reset_*` is the time
/// until fully refilled. Every `x-ratelimit-*` header is also kept verbatim in `raw`.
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
    pub raw: std::collections::BTreeMap<String, String>,
}

/// Parse Groq's reset durations: "2m59.56s", "7.66s", "1h2m3s", "250ms".
fn parse_reset(text: &str) -> Option<f64> {
    let text = text.trim();
    if let Ok(plain) = text.parse::<f64>() {
        return Some(plain);
    }
    let mut total = 0.0;
    let mut number = String::new();
    let mut chars = text.chars().peekable();
    let mut matched = false;
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            number.push(c);
            continue;
        }
        let value: f64 = number.parse().ok()?;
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
    (matched && number.is_empty()).then_some(total)
}

impl Limits {
    fn from_headers(headers: &reqwest::header::HeaderMap) -> Option<Limits> {
        let raw: std::collections::BTreeMap<String, String> = headers
            .iter()
            .filter(|(name, _)| name.as_str().starts_with("x-ratelimit-"))
            .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_string())))
            .collect();
        if raw.is_empty() {
            return None;
        }
        let num = |key: &str| raw.get(key).and_then(|v| v.trim().parse::<u64>().ok());
        Some(Limits {
            limit_requests: num("x-ratelimit-limit-requests"),
            remaining_requests: num("x-ratelimit-remaining-requests"),
            reset_requests_secs: raw.get("x-ratelimit-reset-requests").and_then(|v| parse_reset(v)),
            limit_audio_seconds: num("x-ratelimit-limit-audio-seconds"),
            remaining_audio_seconds: num("x-ratelimit-remaining-audio-seconds"),
            reset_audio_secs: raw
                .get("x-ratelimit-reset-audio-seconds")
                .and_then(|v| parse_reset(v)),
            captured_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            raw,
        })
    }
}

enum Attempt {
    Done(serde_json::Value),
    /// Worth one more try after this pause (network blip, Groq 5xx, a short rate-limit wait).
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
        // Checked before is_timeout: a stalled handshake reports both, and unlike a stalled
        // response it is worth retrying at once on a fresh connection.
        Err(e) if e.is_connect() => {
            return Attempt::Retry(
                Duration::from_millis(200),
                "Groq недоступен, проверьте интернет".to_string(),
            )
        }
        // A full timeout already cost a minute; retrying would make the user wait two.
        Err(e) if e.is_timeout() => return Attempt::Fail("Groq не ответил за 60 с".to_string()),
        Err(e) => return Attempt::Retry(Duration::from_millis(800), format!("Groq: ошибка сети: {}", e)),
    };

    let status = response.status();
    let wait = retry_after(&response);
    // Every response carries the quota, a 429 included (that's the one showing zero left).
    if let Some(fresh) = Limits::from_headers(response.headers()) {
        *limits = Some(fresh);
    }
    let json: serde_json::Value = response
        .json()
        .await
        .unwrap_or_else(|_| serde_json::json!({}));
    if status.is_success() {
        return Attempt::Done(json);
    }

    let detail = json["error"]["message"].as_str().unwrap_or("").to_string();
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
        code if code >= 500 => {
            Attempt::Retry(Duration::from_millis(1000), format!("Groq {}: {}", code, detail))
        }
        code => Attempt::Fail(format!("Groq {}: {}", code, detail)),
    }
}

/// Turn a verbose_json response into the final text.
fn extract_text(json: &serde_json::Value) -> String {
    // Mirror Whisper's own no-speech rule (the local server applies it while decoding):
    // drop a segment when it is probably silence AND the model was unsure of it.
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
            .filter(|t| !t.is_empty() && !is_hallucination(t))
            .collect::<Vec<_>>()
            .join(" "),
        None => json["text"].as_str().unwrap_or("").trim().to_string(),
    };
    collapse_runaway_repeats(&text)
}

/// What happened during one transcription, for the quota display and the timing log.
#[derive(Debug, Default)]
pub struct Trace {
    /// Quota from the last response Groq sent, if any reached us.
    pub limits: Option<Limits>,
    pub model: &'static str,
    /// Length of the speech actually sent, after trimming.
    pub speech_seconds: f32,
    pub upload_bytes: usize,
    /// Time spent locally on decode, gate, resample and encode.
    pub prepare_ms: u128,
    /// One entry per attempt: how long it took and how it ended.
    pub attempts: Vec<(u128, String)>,
}

/// Transcribe through Groq's hosted Whisper. A clip with no speech is never sent and comes
/// back as `Err(speech::SILENT_CLIP)`. `trace` is filled in either way.
pub async fn transcribe(
    wav_bytes: Vec<u8>,
    api_key: &str,
    model: &str,
    language: &str,
    raw_prompt: &str,
    translate: bool,
    trace: &mut Trace,
) -> Result<String, String> {
    let prepare_started = Instant::now();
    let speech = speech::speech_16k(&wav_bytes)?.ok_or_else(|| speech::SILENT_CLIP.to_string())?;
    let wav = speech::encode_wav_16k(&speech)?;
    trace.prepare_ms = prepare_started.elapsed().as_millis();
    trace.speech_seconds = speech.len() as f32 / speech::SAMPLE_RATE as f32;
    trace.upload_bytes = wav.len();

    let model = effective_model(model, translate);
    trace.model = model;
    let endpoint = if translate { "translations" } else { "transcriptions" };
    let url = format!("{}/{}", GROQ_BASE, endpoint);
    // Translation always targets English, so the prompt has to be English too.
    let prompt = build_whisper_prompt(raw_prompt, if translate { "en" } else { language });

    // multipart::Form can't be cloned, so each attempt builds its own.
    let make_form = || -> Result<multipart::Form, String> {
        let file_part = multipart::Part::bytes(wav.clone())
            .file_name("recording.wav")
            .mime_str("audio/wav")
            .map_err(|e| format!("MIME error: {}", e))?;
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

    // Up to two attempts: one retry for transient failures, so a network blip doesn't eat
    // a long dictation.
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
    fn collapses_three_or_more() {
        assert_eq!(collapse_runaway_repeats("да да да да"), "да");
        assert_eq!(collapse_runaway_repeats("ну да да да."), "ну да.");
        assert_eq!(collapse_runaway_repeats("Да да ДА, хорошо"), "Да, хорошо");
    }

    #[test]
    fn keeps_pairs_and_punctuated_runs() {
        assert_eq!(collapse_runaway_repeats("да да"), "да да");
        assert_eq!(collapse_runaway_repeats("да, да, да"), "да, да, да");
        assert_eq!(collapse_runaway_repeats("привет мир"), "привет мир");
    }

    #[test]
    fn hallucination_filter_is_narrow() {
        assert!(is_hallucination("Продолжение следует..."));
        assert!(is_hallucination("Субтитры сделал DimaTorzok"));
        assert!(!is_hallucination(
            "Я написал, что продолжение следует, в конце длинного письма коллегам по работе"
        ));
    }

    #[test]
    fn prompt_wrapping() {
        assert_eq!(build_whisper_prompt(" , ", "ru"), None);
        assert_eq!(
            build_whisper_prompt("агента, Sottora", "ru").unwrap(),
            "В тексте могут встречаться следующие термины: агента, Sottora. Расставляй знаки препинания."
        );
    }

    #[test]
    fn model_choice() {
        assert_eq!(effective_model("whisper-large-v3", false), "whisper-large-v3");
        assert_eq!(effective_model("whisper-large-v3-turbo", false), "whisper-large-v3-turbo");
        assert_eq!(effective_model("whisper-large-v3-turbo", true), "whisper-large-v3");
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
    }

    #[test]
    fn wait_formatting() {
        assert_eq!(human_wait(Duration::from_secs_f64(2.4)), "через 2 с");
        assert_eq!(human_wait(Duration::from_secs(400)), "через 7 мин");
    }

    fn tone_wav() -> Vec<u8> {
        // 0.5 s of near-silence, 1 s of tone, 0.5 s of near-silence, at a 48 kHz device rate.
        let samples: Vec<f32> = (0..96_000)
            .map(|i| {
                if (24_000..72_000).contains(&i) {
                    (i as f32 * 0.05).sin() * 0.2
                } else {
                    0.0
                }
            })
            .collect();
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::new(&mut cursor, spec).unwrap();
            for s in samples {
                w.write_sample((s * 32767.0) as i16).unwrap();
            }
            w.finalize().unwrap();
        }
        cursor.into_inner()
    }

    #[tokio::test]
    async fn silence_is_never_sent() {
        // An invalid key would produce a 401 if anything went out; silence must stop earlier.
        let silent = {
            let mut cursor = std::io::Cursor::new(Vec::new());
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::new(&mut cursor, spec).unwrap();
            for _ in 0..96_000 {
                w.write_sample(0i16).unwrap();
            }
            w.finalize().unwrap();
            cursor.into_inner()
        };
        let mut trace = Trace::default();
        let err = transcribe(silent, "not-a-key", DEFAULT_MODEL, "ru", "", false, &mut trace)
            .await
            .unwrap_err();
        assert_eq!(err, speech::SILENT_CLIP);
        assert!(trace.attempts.is_empty(), "nothing may be sent for silence");
    }

    #[test]
    fn reset_durations() {
        assert_eq!(parse_reset("7.66s"), Some(7.66));
        assert!((parse_reset("2m59.56s").unwrap() - 179.56).abs() < 1e-9);
        assert_eq!(parse_reset("1h2m3s"), Some(3723.0));
        assert_eq!(parse_reset("250ms"), Some(0.25));
        assert_eq!(parse_reset("12"), Some(12.0));
        assert_eq!(parse_reset("soon"), None);
        assert_eq!(parse_reset("5"), Some(5.0));
        assert_eq!(parse_reset("3x"), None);
    }

    #[test]
    fn limits_from_headers() {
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
        assert_eq!(l.raw.len(), 6, "every x-ratelimit header is kept, others are not");
        assert_eq!(Limits::from_headers(&HeaderMap::new()), None);
    }

    /// Hits the real endpoint with a bogus key: proves URL, multipart shape and error mapping.
    /// Run with `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn live_rejects_bad_key() {
        prewarm().await;
        for model in MODELS {
            let mut trace = Trace::default();
            let err = transcribe(tone_wav(), "gsk_invalid_test_key", model, "ru", "", false, &mut trace)
                .await
                .unwrap_err();
            assert_eq!(err, "Groq: неверный API-ключ");
            assert_eq!(trace.attempts.len(), 1, "a bad key must not be retried");
            eprintln!("{} after prewarm: {:?}", model, trace.attempts);
        }
    }
}
