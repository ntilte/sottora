//! Client-side speech gate: decides whether a recording contains speech at all, and where.
//!
//! Runs before anything is sent anywhere, for both engines. An empty or noise-only clip never
//! reaches Groq (no wasted request, no "Продолжение следует…" typed into a chat) and never
//! wakes the GPU. For the cloud engine the clip is also trimmed to the speech, because the
//! leading and trailing silence is exactly where Whisper invents text.

/// Everything downstream (Whisper, the gate itself) works at 16 kHz.
pub const SAMPLE_RATE: u32 = 16_000;
/// Shown to the user instead of an empty result. The frontend matches on this exact text.
pub const SILENT_CLIP: &str = "Тишина — запись не отправлена";

/// 30 ms analysis frames.
const FRAME: usize = (SAMPLE_RATE as usize * 30) / 1000;
/// Clips shorter than this are a mis-tap of the hotkey.
const MIN_CLIP_SECONDS: f32 = 0.3;
/// A frame counts as speech when it is this many times louder than the clip's own noise floor
/// (2.5x is about 8 dB)...
const FLOOR_RATIO: f32 = 2.5;
/// ...but never below this absolute level (about -48 dBFS), so a dead-silent room with a
/// near-zero floor doesn't turn every breath into "speech"...
const MIN_THRESHOLD: f32 = 0.004;
/// ...and never above this one (about -34 dBFS), so in a noisy room, or a clip that is speech
/// from start to end, normal speech still clears the bar.
const MAX_THRESHOLD: f32 = 0.02;
/// Needs at least this much loud audio in total (7 frames = 210 ms): one keyboard click or
/// a desk knock is a frame or two, a spoken word is several.
const MIN_VOICED_FRAMES: usize = 7;
/// Context kept around the detected speech when trimming. Generous on purpose: cutting a
/// soft first or last syllable is worse than sending a little silence.
const PAD_BEFORE_SECONDS: f32 = 0.3;
const PAD_AFTER_SECONDS: f32 = 0.5;

/// Decode our own mono 16-bit WAV into f32 samples.
pub fn decode_wav(wav: &[u8]) -> Result<(Vec<f32>, u32), String> {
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
pub fn resample_to_16k(samples: &[f32], rate: u32) -> Vec<f32> {
    if rate == SAMPLE_RATE || samples.is_empty() {
        return samples.to_vec();
    }
    let ratio = rate as f64 / SAMPLE_RATE as f64;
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

pub fn encode_wav_16k(samples: &[f32]) -> Result<Vec<u8>, String> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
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

/// RMS of one frame with its DC offset removed (some mics sit slightly off zero).
fn frame_rms(frame: &[f32]) -> f32 {
    let mean = frame.iter().sum::<f32>() / frame.len() as f32;
    (frame.iter().map(|s| (s - mean) * (s - mean)).sum::<f32>() / frame.len() as f32).sqrt()
}

/// Find the speech in a 16 kHz clip. Returns the sample range to keep (speech plus padding),
/// or None when there is nothing worth transcribing.
pub fn detect_speech(samples: &[f32]) -> Option<(usize, usize)> {
    if (samples.len() as f32) < MIN_CLIP_SECONDS * SAMPLE_RATE as f32 {
        return None;
    }

    let levels: Vec<f32> = samples.chunks(FRAME).map(frame_rms).collect();

    // The noise floor is the level of the quieter part of the clip. Push-to-talk recordings
    // nearly always start with a reaction gap and have pauses between words, so the 20th
    // percentile lands on background noise rather than on speech.
    let mut sorted = levels.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let floor = sorted[sorted.len() / 5];
    let threshold = (floor * FLOOR_RATIO).clamp(MIN_THRESHOLD, MAX_THRESHOLD);

    let voiced: Vec<usize> = levels
        .iter()
        .enumerate()
        .filter(|(_, &l)| l > threshold)
        .map(|(i, _)| i)
        .collect();
    if voiced.len() < MIN_VOICED_FRAMES {
        return None;
    }

    let pad_before = (PAD_BEFORE_SECONDS * SAMPLE_RATE as f32) as usize;
    let pad_after = (PAD_AFTER_SECONDS * SAMPLE_RATE as f32) as usize;
    let start = (voiced[0] * FRAME).saturating_sub(pad_before);
    let end = ((voiced[voiced.len() - 1] + 1) * FRAME + pad_after).min(samples.len());
    Some((start, end))
}

/// Decode, resample and gate a recording in one go. `None` means "silence, send nothing".
pub fn speech_16k(wav: &[u8]) -> Result<Option<Vec<f32>>, String> {
    let (samples, rate) = decode_wav(wav)?;
    let samples = resample_to_16k(&samples, rate);
    Ok(detect_speech(&samples).map(|(start, end)| samples[start..end].to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: usize = SAMPLE_RATE as usize;

    /// Deterministic white noise in [-amp, amp] (no rand crate needed).
    fn noise(len: usize, amp: f32, seed: u32) -> Vec<f32> {
        let mut x = seed.wrapping_mul(2_654_435_761).max(1);
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x as f32 / u32::MAX as f32 * 2.0 - 1.0) * amp
            })
            .collect()
    }

    /// Mix a 220 Hz "voice" of the given amplitude into `buf` between two times (seconds).
    fn add_voice(buf: &mut [f32], from: f32, to: f32, amp: f32) {
        let (a, b) = ((from * SR as f32) as usize, (to * SR as f32) as usize);
        for (i, s) in buf[a..b].iter_mut().enumerate() {
            *s += (i as f32 * 2.0 * std::f32::consts::PI * 220.0 / SR as f32).sin() * amp;
        }
    }

    #[test]
    fn digital_silence_is_skipped() {
        assert_eq!(detect_speech(&vec![0.0; 3 * SR]), None);
    }

    #[test]
    fn steady_room_noise_is_skipped() {
        // Fan / hum level noise with nobody talking — the case that used to get sent.
        assert_eq!(detect_speech(&noise(3 * SR, 0.01, 1)), None);
        assert_eq!(detect_speech(&noise(3 * SR, 0.03, 2)), None);
    }

    #[test]
    fn mis_tap_is_skipped() {
        let mut clip = noise(SR / 5, 0.001, 3);
        add_voice(&mut clip, 0.0, 0.2, 0.2);
        assert_eq!(detect_speech(&clip), None, "0.2 s is shorter than the minimum");
    }

    #[test]
    fn single_click_is_skipped() {
        let mut clip = noise(2 * SR, 0.002, 4);
        add_voice(&mut clip, 1.0, 1.03, 0.5); // one 30 ms knock
        assert_eq!(detect_speech(&clip), None);
    }

    #[test]
    fn normal_speech_is_kept_and_trimmed() {
        let mut clip = noise(4 * SR, 0.002, 5);
        add_voice(&mut clip, 1.5, 2.5, 0.1);
        let (start, end) = detect_speech(&clip).expect("speech must be detected");
        // Trimmed to roughly 1.2 s .. 3.0 s (speech plus padding), within a frame or so.
        assert!((start as f32 / SR as f32 - 1.2).abs() < 0.05, "start {}", start);
        assert!((end as f32 / SR as f32 - 3.0).abs() < 0.05, "end {}", end);
    }

    #[test]
    fn quiet_voice_on_a_quiet_mic_is_kept() {
        let mut clip = noise(3 * SR, 0.0005, 6);
        add_voice(&mut clip, 1.0, 1.6, 0.012);
        assert!(detect_speech(&clip).is_some());
    }

    #[test]
    fn speech_over_loud_background_is_kept() {
        let mut clip = noise(3 * SR, 0.02, 7);
        add_voice(&mut clip, 0.8, 2.2, 0.15);
        assert!(detect_speech(&clip).is_some());
    }

    #[test]
    fn speech_from_start_to_end_is_kept() {
        // No pauses at all: the floor is the voice itself, the cap keeps the bar reachable.
        let mut clip = vec![0.0; 2 * SR];
        add_voice(&mut clip, 0.0, 2.0, 0.1);
        let (start, end) = detect_speech(&clip).expect("continuous speech must be kept");
        assert_eq!((start, end), (0, 2 * SR));
    }

    #[test]
    fn resample_keeps_duration() {
        let r = resample_to_16k(&vec![0.0f32; 48_000], 48_000);
        assert_eq!(r.len(), 16_000);
        let r = resample_to_16k(&vec![0.0f32; 44_100], 44_100);
        assert_eq!(r.len(), 16_000);
    }
}
