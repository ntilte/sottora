//! Groq cloud transcription (OpenAI-compatible endpoint, free tier).
//!
//! The local server does a lot of cleanup that a bare API call does not: VAD, the
//! silence-hallucination trim, the dictionary prompt wrapper and the repeat collapse.
//! This module recreates that on our side so switching engines does not make the output
//! noticeably worse.

use reqwest::multipart;

const GROQ_BASE: &str = "https://api.groq.com/openai/v1/audio";
/// Fast and free; transcription only.
const TRANSCRIBE_MODEL: &str = "whisper-large-v3-turbo";
/// Turbo cannot translate, the full v3 can.
const TRANSLATE_MODEL: &str = "whisper-large-v3";
const API_SAMPLE_RATE: u32 = 16_000;
/// Shorter than this is a mis-tap of the hotkey, not speech.
const MIN_SPEECH_SECONDS: f32 = 0.3;
/// The loudest 30 ms window must reach this RMS (about -50 dBFS) or the clip counts as silence.
/// Kept low on purpose: dropping real speech is far worse than one wasted request.
const SILENCE_RMS: f32 = 0.003;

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

/// Decode our own mono 16-bit WAV back into f32 samples.
fn decode_wav(wav: &[u8]) -> Result<(Vec<f32>, u32), String> {
    let reader = hound::WavReader::new(std::io::Cursor::new(wav))
        .map_err(|e| format!("WAV read error: {}", e))?;
    let rate = reader.spec().sample_rate;
    let samples = reader
        .into_samples::<i16>()
        .filter_map(Result::ok)
        .map(|s| s as f32 / 32768.0)
        .collect();
    Ok((samples, rate))
}

/// Downsample to 16 kHz with a box filter (averaging), so high frequencies don't alias.
/// Whisper resamples to 16 kHz anyway; doing it here cuts the upload about 3x and keeps long
/// dictations under the API's 25 MB cap.
fn resample_to_16k(samples: &[f32], rate: u32) -> Vec<f32> {
    if rate == API_SAMPLE_RATE || samples.is_empty() {
        return samples.to_vec();
    }
    let ratio = rate as f64 / API_SAMPLE_RATE as f64;
    let out_len = (samples.len() as f64 / ratio).floor() as usize;
    let half = (ratio / 2.0).max(0.5);
    (0..out_len)
        .map(|i| {
            let center = i as f64 * ratio;
            let start = ((center - half).max(0.0) as usize).min(samples.len() - 1);
            let end = ((center + half).ceil() as usize).clamp(start + 1, samples.len());
            let window = &samples[start..end];
            window.iter().sum::<f32>() / window.len() as f32
        })
        .collect()
}

/// True when the clip is too short or never rises above background noise.
fn is_effectively_silent(samples: &[f32]) -> bool {
    if (samples.len() as f32) < MIN_SPEECH_SECONDS * API_SAMPLE_RATE as f32 {
        return true;
    }
    let window = (API_SAMPLE_RATE as usize * 30) / 1000;
    let loudest = samples
        .chunks(window)
        .map(|c| (c.iter().map(|s| s * s).sum::<f32>() / c.len() as f32).sqrt())
        .fold(0.0f32, f32::max);
    loudest < SILENCE_RMS
}

fn encode_wav_16k(samples: &[f32]) -> Result<Vec<u8>, String> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: API_SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = std::io::Cursor::new(Vec::with_capacity(samples.len() * 2 + 44));
    {
        let mut writer = hound::WavWriter::new(&mut cursor, spec)
            .map_err(|e| format!("WAV write error: {}", e))?;
        for &s in samples {
            writer
                .write_sample((s * 32767.0).clamp(-32768.0, 32767.0) as i16)
                .map_err(|e| format!("WAV sample error: {}", e))?;
        }
        writer
            .finalize()
            .map_err(|e| format!("WAV finalize error: {}", e))?;
    }
    Ok(cursor.into_inner())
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

/// Transcribe through Groq's hosted Whisper. Returns an empty string for silence.
pub async fn transcribe(
    wav_bytes: Vec<u8>,
    api_key: &str,
    language: &str,
    raw_prompt: &str,
    translate: bool,
) -> Result<String, String> {
    let (samples, rate) = decode_wav(&wav_bytes)?;
    let samples = resample_to_16k(&samples, rate);
    if is_effectively_silent(&samples) {
        return Ok(String::new());
    }
    let wav = encode_wav_16k(&samples)?;

    let (endpoint, model) = if translate {
        ("translations", TRANSLATE_MODEL)
    } else {
        ("transcriptions", TRANSCRIBE_MODEL)
    };
    // Translation always targets English, so the prompt has to be English too.
    let prompt_lang = if translate { "en" } else { language };

    let file_part = multipart::Part::bytes(wav)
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
    if let Some(p) = build_whisper_prompt(raw_prompt, prompt_lang) {
        form = form.text("prompt", p);
    }

    let response = reqwest::Client::new()
        .post(format!("{}/{}", GROQ_BASE, endpoint))
        .bearer_auth(api_key)
        .multipart(form)
        .timeout(std::time::Duration::from_secs(60))
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "Groq не ответил за 60 с".to_string()
            } else if e.is_connect() {
                "Groq недоступен, проверьте интернет".to_string()
            } else {
                format!("Groq: ошибка сети: {}", e)
            }
        })?;

    let status = response.status();
    let json: serde_json::Value = response
        .json()
        .await
        .unwrap_or_else(|_| serde_json::json!({}));

    if !status.is_success() {
        let detail = json["error"]["message"].as_str().unwrap_or("").to_string();
        return Err(match status.as_u16() {
            401 | 403 => "Groq: неверный API-ключ".to_string(),
            413 => "Groq: запись слишком длинная".to_string(),
            429 => "Groq: лимит исчерпан, попробуйте позже".to_string(),
            code => format!("Groq {}: {}", code, detail),
        });
    }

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

    Ok(collapse_runaway_repeats(&text))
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

    /// Hits the real endpoint with a bogus key: proves URL, multipart shape and error mapping.
    /// Run with `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn live_rejects_bad_key() {
        let tone: Vec<f32> = (0..48_000).map(|i| (i as f32 * 0.05).sin() * 0.2).collect();
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::new(&mut cursor, spec).unwrap();
            for s in tone {
                w.write_sample((s * 32767.0) as i16).unwrap();
            }
            w.finalize().unwrap();
        }
        let err = transcribe(cursor.into_inner(), "gsk_invalid_test_key", "ru", "", false)
            .await
            .unwrap_err();
        assert_eq!(err, "Groq: неверный API-ключ");
    }

    #[test]
    fn resample_and_silence() {
        let silent = vec![0.0f32; 48_000];
        let r = resample_to_16k(&silent, 48_000);
        assert_eq!(r.len(), 16_000);
        assert!(is_effectively_silent(&r));
        let tone: Vec<f32> = (0..48_000).map(|i| (i as f32 * 0.05).sin() * 0.1).collect();
        assert!(!is_effectively_silent(&resample_to_16k(&tone, 48_000)));
        assert!(is_effectively_silent(&vec![0.5f32; 1000]));
    }
}
