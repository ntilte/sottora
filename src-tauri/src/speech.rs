//! Client-side speech gate and 16 kHz PCM WAV encoder shared by both engines.
//!
//! Runs directly on raw capture samples to avoid double WAV encode/decode roundtrips. Empty or
//! noise-only clips never reach Groq or wake the local GPU.

/// Downstream sample rate expected by Whisper and the speech gate.
pub const SAMPLE_RATE: u32 = 16_000;
/// Shown to the user instead of an empty result. The frontend matches on this exact text.
pub const SILENT_CLIP: &str = "Тишина — запись не отправлена";

/// 30 ms analysis frames.
const FRAME: usize = (SAMPLE_RATE as usize * 30) / 1000;
/// Clips shorter than this are a mis-tap of the hotkey.
const MIN_CLIP_SECONDS: f32 = 0.3;
/// A frame counts as speech when it is this many times louder than the clip's own noise floor (~8 dB).
const FLOOR_RATIO: f32 = 2.5;
/// Absolute floor (~ -48 dBFS) so dead-silent rooms don't treat breaths as speech.
const MIN_THRESHOLD: f32 = 0.004;
/// Ceiling (~ -34 dBFS) so speech in noisy rooms or continuous speech still clears the gate.
const MAX_THRESHOLD: f32 = 0.02;
/// Minimum voiced frames (7 * 30 ms = 210 ms) to ignore clicks and knocks.
const MIN_VOICED_FRAMES: usize = 7;
/// Generous padding around detected speech so soft leading/trailing syllables are preserved.
const PAD_BEFORE_SECONDS: f32 = 0.3;
const PAD_AFTER_SECONDS: f32 = 0.5;

#[inline]
fn sanitize(sample: f32) -> f32 {
    if sample.is_finite() {
        sample
    } else {
        0.0
    }
}

/// Resample mono f32 audio to 16 kHz: linear interpolation when upsampling (e.g. 8 kHz Bluetooth
/// HFP) and box-filter averaging when downsampling to prevent aliasing.
pub fn resample_to_16k(samples: &[f32], rate: u32) -> Vec<f32> {
    if rate == 0 || samples.is_empty() {
        return Vec::new();
    }
    if rate == SAMPLE_RATE {
        return samples.iter().copied().map(sanitize).collect();
    }

    let ratio = rate as f64 / SAMPLE_RATE as f64;
    if rate < SAMPLE_RATE {
        let out_len = (samples.len() as f64 / ratio).round() as usize;
        if out_len == 0 {
            return Vec::new();
        }
        let last_idx = samples.len() - 1;
        return (0..out_len)
            .map(|i| {
                let pos = i as f64 * ratio;
                let idx = (pos.floor() as usize).min(last_idx);
                let next = (idx + 1).min(last_idx);
                let frac = (pos - idx as f64) as f32;
                let a = sanitize(samples[idx]);
                let b = sanitize(samples[next]);
                a + (b - a) * frac
            })
            .collect();
    }

    let out_len = (samples.len() as f64 / ratio).floor() as usize;
    let half = (ratio / 2.0).max(0.5);
    (0..out_len)
        .map(|i| {
            let center = i as f64 * ratio;
            let start = ((center - half).max(0.0) as usize).min(samples.len() - 1);
            let end = ((center + half).ceil() as usize).clamp(start + 1, samples.len());
            let window = &samples[start..end];
            window.iter().copied().map(sanitize).sum::<f32>() / window.len() as f32
        })
        .collect()
}

/// Single canonical 16 kHz mono 16-bit PCM WAV encoder.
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
            .map_err(|e| format!("Ошибка записи WAV: {}", e))?;
        for &s in samples {
            let clean = sanitize(s);
            writer
                .write_sample((clean * 32767.0).clamp(-32768.0, 32767.0) as i16)
                .map_err(|e| format!("Ошибка сэмпла WAV: {}", e))?;
        }
        writer
            .finalize()
            .map_err(|e| format!("Ошибка финализации WAV: {}", e))?;
    }
    Ok(cursor.into_inner())
}

/// RMS of one frame with DC offset removed and non-finite samples sanitized.
fn frame_rms(frame: &[f32]) -> f32 {
    let len = frame.len() as f32;
    let mean = frame.iter().copied().map(sanitize).sum::<f32>() / len;
    let var = frame
        .iter()
        .copied()
        .map(|s| {
            let d = sanitize(s) - mean;
            d * d
        })
        .sum::<f32>()
        / len;
    var.sqrt()
}

/// Find the speech span in a 16 kHz clip. Returns `(start, end)` sample indices with padding,
/// or `None` when the clip contains no speech.
pub fn detect_speech(samples: &[f32]) -> Option<(usize, usize)> {
    if (samples.len() as f32) < MIN_CLIP_SECONDS * SAMPLE_RATE as f32 {
        return None;
    }

    let levels: Vec<f32> = samples.chunks_exact(FRAME).map(frame_rms).collect();
    if levels.is_empty() {
        return None;
    }

    // 20th-percentile frame energy estimates background noise floor across pauses.
    let mut sorted = levels.clone();
    sorted.sort_by(f32::total_cmp);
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

/// Resample raw captured mono f32 samples to 16 kHz and trim to detected speech.
/// Returns `None` when the recording is silent or noise-only.
pub fn prepare_16k(samples: &[f32], rate: u32) -> Option<Vec<f32>> {
    let resampled = resample_to_16k(samples, rate);
    detect_speech(&resampled).map(|(start, end)| resampled[start..end].to_vec())
}

#[cfg(test)]
fn decode_wav(wav: &[u8]) -> Result<(Vec<f32>, u32), String> {
    let reader = hound::WavReader::new(std::io::Cursor::new(wav))
        .map_err(|e| format!("WAV read error: {}", e))?;
    let spec = reader.spec();
    if spec.sample_rate == 0 {
        return Err("WAV has zero sample rate".to_string());
    }
    if spec.channels != 1 {
        return Err(format!("Expected mono WAV, got {} channels", spec.channels));
    }
    let samples = reader
        .into_samples::<i16>()
        .map(|res| res.map(|s| s as f32 / 32768.0))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("WAV sample decode error: {}", e))?;
    Ok((samples, spec.sample_rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: usize = SAMPLE_RATE as usize;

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
        assert_eq!(detect_speech(&noise(3 * SR, 0.01, 1)), None);
        assert_eq!(detect_speech(&noise(3 * SR, 0.03, 2)), None);
    }

    #[test]
    fn mis_tap_is_skipped() {
        let mut clip = noise(SR / 5, 0.001, 3);
        add_voice(&mut clip, 0.0, 0.2, 0.2);
        assert_eq!(detect_speech(&clip), None);
    }

    #[test]
    fn single_click_is_skipped() {
        let mut clip = noise(2 * SR, 0.002, 4);
        add_voice(&mut clip, 1.0, 1.03, 0.5);
        assert_eq!(detect_speech(&clip), None);
    }

    #[test]
    fn normal_speech_is_kept_and_trimmed() {
        let mut clip = noise(4 * SR, 0.002, 5);
        add_voice(&mut clip, 1.5, 2.5, 0.1);
        let (start, end) = detect_speech(&clip).expect("speech must be detected");
        assert!(
            (start as f32 / SR as f32 - 1.2).abs() < 0.05,
            "start {}",
            start
        );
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
        let mut clip = vec![0.0; 2 * SR];
        add_voice(&mut clip, 0.0, 2.0, 0.1);
        let (start, end) = detect_speech(&clip).expect("continuous speech must be kept");
        assert_eq!((start, end), (0, 2 * SR));
    }

    #[test]
    fn resample_handles_zero_rate_and_upsampling() {
        assert!(resample_to_16k(&[0.5, 0.5], 0).is_empty());
        assert!(prepare_16k(&[0.5; 48_000], 0).is_none());

        // 8 kHz Bluetooth HFP linear interpolation upsample
        let input = vec![0.0, 1.0, 0.0, -1.0];
        let up = resample_to_16k(&input, 8_000);
        assert_eq!(up.len(), 8);
        assert!((up[0] - 0.0).abs() < 1e-6);
        assert!((up[1] - 0.5).abs() < 1e-6);
        assert!((up[2] - 1.0).abs() < 1e-6);
        assert!((up[3] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn resample_keeps_duration() {
        assert_eq!(resample_to_16k(&vec![0.0f32; 48_000], 48_000).len(), 16_000);
        assert_eq!(resample_to_16k(&vec![0.0f32; 44_100], 44_100).len(), 16_000);
        assert_eq!(resample_to_16k(&vec![0.0f32; 8_000], 8_000).len(), 16_000);
    }

    #[test]
    fn sanitizes_nan_and_inf_samples() {
        let mut clip = vec![0.0; 2 * SR];
        add_voice(&mut clip, 0.5, 1.2, 0.15);
        clip[10] = f32::NAN;
        clip[11] = f32::INFINITY;
        clip[12] = f32::NEG_INFINITY;
        let prepared = prepare_16k(&clip, SAMPLE_RATE).expect("NaN must not poison detection");
        assert!(prepared.iter().all(|s| s.is_finite()));

        let wav = encode_wav_16k(&[f32::NAN, 0.5, f32::INFINITY]).unwrap();
        let (decoded, rate) = decode_wav(&wav).unwrap();
        assert_eq!(rate, SAMPLE_RATE);
        assert_eq!(decoded.len(), 3);
        assert!(decoded.iter().all(|s| s.is_finite()));
    }
}
