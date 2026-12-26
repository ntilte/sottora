//! Dedicated WASAPI audio capture thread.
//!
//! `cpal::Stream` is `!Send` on Windows (WASAPI COM thread affinity), so stream creation,
//! ownership, and teardown stay permanently on a single worker thread.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::Emitter;

/// Limit level-meter IPC updates to ~30 Hz, emitted off the real-time audio callback thread.
const LEVEL_EMIT_INTERVAL: Duration = Duration::from_millis(33);
/// Hard cap on buffered audio (10 minutes) to prevent OOM if recording is left running.
const MAX_RECORDING_SECS: usize = 600;

/// Raw mono f32 samples captured at the device's native sample rate (no WAV encoding here).
#[derive(Debug, Clone)]
pub struct RecordedAudio {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
}

enum Cmd {
    Start(tauri::AppHandle, Option<String>, Sender<Result<(), String>>),
    Stop(Sender<Result<RecordedAudio, String>>),
    Abort(Sender<Result<(), String>>),
}

struct ActiveCapture {
    // Held purely for its Drop side effect, which halts the WASAPI callback on this thread.
    _stream: cpal::Stream,
    buffer: Arc<Mutex<Vec<f32>>>,
    sample_rate: u32,
    emitter_stop: Arc<AtomicBool>,
}

impl ActiveCapture {
    fn teardown(self) -> (Vec<f32>, u32) {
        self.emitter_stop.store(true, Ordering::Release);
        drop(self._stream);
        let samples = self
            .buffer
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        (samples, self.sample_rate)
    }

    fn abort(self) {
        self.emitter_stop.store(true, Ordering::Release);
        drop(self._stream);
        drop(self.buffer);
    }
}

/// Handle to the dedicated audio capture thread, with automatic respawn on thread exit.
pub struct AudioRecorder {
    tx: Sender<Cmd>,
}

impl Default for AudioRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioRecorder {
    pub fn new() -> Self {
        Self {
            tx: spawn_audio_thread(),
        }
    }

    fn send_with_respawn(&mut self, make_cmd: impl Fn() -> Cmd) -> Result<(), String> {
        if self.tx.send(make_cmd()).is_ok() {
            return Ok(());
        }
        self.tx = spawn_audio_thread();
        self.tx
            .send(make_cmd())
            .map_err(|_| "Аудиопоток не отвечает".to_string())
    }

    pub fn start(
        &mut self,
        app: tauri::AppHandle,
        preferred_device: Option<String>,
    ) -> Result<(), String> {
        let (reply_tx, reply_rx) = channel();
        if self
            .tx
            .send(Cmd::Start(app.clone(), preferred_device.clone(), reply_tx))
            .is_err()
        {
            self.tx = spawn_audio_thread();
            let (retry_tx, retry_rx) = channel();
            self.tx
                .send(Cmd::Start(app, preferred_device, retry_tx))
                .map_err(|_| "Аудиопоток не запущен".to_string())?;
            return retry_rx
                .recv()
                .map_err(|_| "Аудиопоток перестал отвечать".to_string())?;
        }
        reply_rx
            .recv()
            .map_err(|_| "Аудиопоток перестал отвечать".to_string())?
    }

    pub fn stop(&mut self) -> Result<RecordedAudio, String> {
        let (reply_tx, reply_rx) = channel();
        if self.tx.send(Cmd::Stop(reply_tx)).is_err() {
            self.tx = spawn_audio_thread();
            return Err("Запись не активна".to_string());
        }
        reply_rx
            .recv()
            .map_err(|_| "Аудиопоток перестал отвечать".to_string())?
    }

    /// Stop capture and drop recorded audio immediately with zero WAV encoding.
    pub fn abort(&mut self) -> Result<(), String> {
        let (reply_tx, reply_rx) = channel();
        let reply_tx = Mutex::new(Some(reply_tx));
        self.send_with_respawn(|| {
            let tx = reply_tx
                .lock()
                .ok()
                .and_then(|mut g| g.take())
                .unwrap_or_else(|| channel().0);
            Cmd::Abort(tx)
        })?;
        reply_rx
            .recv()
            .map_err(|_| "Аудиопоток перестал отвечать".to_string())?
    }
}

fn spawn_audio_thread() -> Sender<Cmd> {
    let (tx, rx) = channel::<Cmd>();
    std::thread::spawn(move || audio_thread(rx));
    tx
}

/// Owns `cpal::Stream` (`!Send`) for the lifetime of each recording.
fn audio_thread(rx: Receiver<Cmd>) {
    let mut active: Option<ActiveCapture> = None;

    while let Ok(cmd) = rx.recv() {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match cmd {
            Cmd::Start(app, preferred_device, reply) => {
                if let Some(prev) = active.take() {
                    prev.abort();
                }
                match open_stream(app, preferred_device.as_deref()) {
                    Ok(capture) => {
                        if let Err(e) = capture._stream.play() {
                            capture.abort();
                            let _ = reply.send(Err(map_audio_error(&e.to_string())));
                            return;
                        }
                        active = Some(capture);
                        let _ = reply.send(Ok(()));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            Cmd::Stop(reply) => {
                let result = match active.take() {
                    Some(capture) => {
                        let (samples, sample_rate) = capture.teardown();
                        if samples.is_empty() {
                            Err("Аудио не записано".to_string())
                        } else {
                            Ok(RecordedAudio {
                                samples,
                                sample_rate,
                            })
                        }
                    }
                    None => Err("Аудио не записано".to_string()),
                };
                let _ = reply.send(result);
            }
            Cmd::Abort(reply) => {
                if let Some(capture) = active.take() {
                    capture.abort();
                }
                let _ = reply.send(Ok(()));
            }
        }));

        if outcome.is_err() {
            eprintln!("[Sottora] Audio thread caught panic; resetting capture state");
            if let Some(capture) = active.take() {
                capture.abort();
            }
        }
    }

    if let Some(capture) = active.take() {
        capture.abort();
    }
}

/// Map low-level WASAPI / CPAL error text into a clear Russian user message.
pub fn map_audio_error(raw: &str) -> String {
    let lower = raw.to_lowercase();
    if lower.contains("0x80070005")
        || lower.contains("access is denied")
        || lower.contains("access denied")
        || lower.contains("permission")
    {
        return "Нет доступа к микрофону. Разрешите доступ в Параметрах Windows → Конфиденциальность и защита → Микрофон.".to_string();
    }
    if lower.contains("device") && (lower.contains("invalidated") || lower.contains("disconnected"))
    {
        return "Микрофон был отключён во время записи.".to_string();
    }
    format!("Ошибка микрофона: {}", raw)
}

/// Downmix interleaved capture samples to mono f32, enforce the max-length cap, and publish RMS
/// via lock-free atomics (never touching Tauri IPC on the real-time audio callback thread).
fn process_chunk<T: cpal::Sample>(
    data: &[T],
    channels: usize,
    max_samples: usize,
    buffer: &Mutex<Vec<f32>>,
    level_bits: &AtomicU32,
    level_dirty: &AtomicBool,
) where
    f32: cpal::FromSample<T>,
{
    if channels == 0 || data.is_empty() {
        return;
    }

    let mut sum_sq = 0.0f32;
    let count;

    {
        let Ok(mut buf) = buffer.lock() else {
            return;
        };
        let remaining = max_samples.saturating_sub(buf.len());
        if channels == 1 {
            let take = data.len().min(remaining);
            buf.reserve(take);
            for &s in &data[..take] {
                let v: f32 = s.to_sample();
                buf.push(v);
                sum_sq += v * v;
            }
            // Still update level meter even after max recording cap is reached.
            for &s in &data[take..] {
                let v: f32 = s.to_sample();
                sum_sq += v * v;
            }
            count = data.len();
        } else {
            let frames = data.len() / channels;
            let take_frames = frames.min(remaining);
            buf.reserve(take_frames);
            let inv_ch = 1.0 / channels as f32;
            for (idx, chunk) in data.chunks_exact(channels).enumerate() {
                let mut acc = 0.0f32;
                for &s in chunk {
                    acc += s.to_sample::<f32>();
                }
                let mono = acc * inv_ch;
                if idx < take_frames {
                    buf.push(mono);
                }
                sum_sq += mono * mono;
            }
            count = frames;
        }
    }

    if count > 0 {
        let rms = (sum_sq / count as f32).sqrt();
        level_bits.store(rms.to_bits(), Ordering::Release);
        level_dirty.store(true, Ordering::Release);
    }
}

struct CaptureSink {
    channels: usize,
    max_samples: usize,
    buffer: Arc<Mutex<Vec<f32>>>,
    level_bits: Arc<AtomicU32>,
    level_dirty: Arc<AtomicBool>,
    err_app: tauri::AppHandle,
}

fn build_typed_stream<T: cpal::SizedSample + cpal::Sample + Send + 'static>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    sink: CaptureSink,
) -> Result<cpal::Stream, String>
where
    f32: cpal::FromSample<T>,
{
    let error_emitted = Arc::new(AtomicBool::new(false));
    let err_app = sink.err_app;
    let channels = sink.channels;
    let max_samples = sink.max_samples;
    let buffer = sink.buffer;
    let level_bits = sink.level_bits;
    let level_dirty = sink.level_dirty;

    device
        .build_input_stream(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                process_chunk(
                    data,
                    channels,
                    max_samples,
                    &buffer,
                    &level_bits,
                    &level_dirty,
                );
            },
            move |err| {
                eprintln!("[Sottora] Audio stream error: {}", err);
                if !error_emitted.swap(true, Ordering::AcqRel) {
                    let _ = err_app.emit("audio-error", map_audio_error(&err.to_string()));
                }
            },
            None,
        )
        .map_err(|e| map_audio_error(&e.to_string()))
}

/// Deduplicate and trim audio input device names while preserving host enumeration order.
pub fn deduplicate_device_names<I, S>(names: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    for raw in names {
        let name = raw.as_ref().trim();
        if !name.is_empty() && !out.iter().any(|existing: &String| existing == name) {
            out.push(name.to_string());
        }
    }
    out
}

/// Enumerate available WASAPI audio input devices (deduplicated).
pub fn list_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    deduplicate_device_names(devices.filter_map(|d| d.name().ok()))
}

fn select_input_device(host: &cpal::Host, preferred: Option<&str>) -> Result<cpal::Device, String> {
    if let Some(wanted) = preferred.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(devices) = host.input_devices() {
            for dev in devices {
                if dev.name().map(|n| n.trim() == wanted).unwrap_or(false) {
                    return Ok(dev);
                }
            }
        }
        eprintln!(
            "[Sottora] Preferred microphone '{}' not found; falling back to Windows default",
            wanted
        );
    }

    host.default_input_device()
        .ok_or_else(|| "Микрофон не найден. Проверьте подключение устройства записи.".to_string())
}

fn open_stream(
    app: tauri::AppHandle,
    preferred_device: Option<&str>,
) -> Result<ActiveCapture, String> {
    let host = cpal::default_host();
    let device = select_input_device(&host, preferred_device)?;

    let default_config = device
        .default_input_config()
        .map_err(|e| map_audio_error(&e.to_string()))?;

    let sample_format = default_config.sample_format();
    // Capture at the device's native rate; speech.rs resamples cleanly to 16 kHz afterward.
    let config: cpal::StreamConfig = default_config.into();
    let sample_rate = config.sample_rate.0;
    let channels = config.channels as usize;
    if channels == 0 {
        return Err("Микрофон вернул 0 аудиоканалов.".to_string());
    }
    if sample_rate == 0 {
        return Err("Микрофон вернул нулевую частоту дискретизации.".to_string());
    }

    let max_samples = (sample_rate as usize).saturating_mul(MAX_RECORDING_SECS);
    let buffer = Arc::new(Mutex::new(Vec::<f32>::new()));
    let level_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
    let level_dirty = Arc::new(AtomicBool::new(false));
    let emitter_stop = Arc::new(AtomicBool::new(false));

    let sink = CaptureSink {
        channels,
        max_samples,
        buffer: Arc::clone(&buffer),
        level_bits: Arc::clone(&level_bits),
        level_dirty: Arc::clone(&level_dirty),
        err_app: app.clone(),
    };

    let stream = match sample_format {
        cpal::SampleFormat::F32 => build_typed_stream::<f32>(&device, &config, sink)?,
        cpal::SampleFormat::I16 => build_typed_stream::<i16>(&device, &config, sink)?,
        cpal::SampleFormat::U16 => build_typed_stream::<u16>(&device, &config, sink)?,
        cpal::SampleFormat::I32 => build_typed_stream::<i32>(&device, &config, sink)?,
        cpal::SampleFormat::I8 => build_typed_stream::<i8>(&device, &config, sink)?,
        cpal::SampleFormat::U8 => build_typed_stream::<u8>(&device, &config, sink)?,
        other => {
            return Err(format!("Неподдерживаемый формат аудио: {:?}", other));
        }
    };

    // Lightweight emitter thread keeps IPC out of the real-time WASAPI callback.
    let stop_flag = Arc::clone(&emitter_stop);
    std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            std::thread::sleep(LEVEL_EMIT_INTERVAL);
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            if level_dirty.swap(false, Ordering::AcqRel) {
                let rms = f32::from_bits(level_bits.load(Ordering::Acquire));
                let _ = app.emit("audio-level", rms);
            }
        }
    });

    Ok(ActiveCapture {
        _stream: stream,
        buffer,
        sample_rate,
        emitter_stop,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_windows_mic_permission_error() {
        let msg = map_audio_error("WASAPI error 0x80070005 (Access is denied)");
        assert!(msg.contains("Конфиденциальность"));
        let msg2 = map_audio_error("Audio device invalidated");
        assert!(msg2.contains("отключён"));
    }

    #[test]
    fn downmixes_stereo_and_converts_integer_sample_formats() {
        let buf = Mutex::new(Vec::new());
        let bits = AtomicU32::new(0);
        let dirty = AtomicBool::new(false);

        // Stereo i16: L = +16384 (~0.5), R = 0 -> mono ~0.25
        process_chunk::<i16>(&[16384, 0, -16384, 0], 2, 100, &buf, &bits, &dirty);
        let guard = buf.lock().unwrap();
        assert_eq!(guard.len(), 2);
        assert!((guard[0] - 0.25).abs() < 0.01);
        assert!((guard[1] + 0.25).abs() < 0.01);
        assert!(dirty.load(Ordering::Acquire));
        assert!(f32::from_bits(bits.load(Ordering::Acquire)) > 0.2);
    }

    #[test]
    fn enforces_max_recording_cap_and_zero_channel_guard() {
        let buf = Mutex::new(Vec::new());
        let bits = AtomicU32::new(0);
        let dirty = AtomicBool::new(false);

        process_chunk::<f32>(&[0.5, 0.5, 0.5], 0, 10, &buf, &bits, &dirty);
        assert!(buf.lock().unwrap().is_empty());

        process_chunk::<f32>(&[0.5; 10], 1, 4, &buf, &bits, &dirty);
        assert_eq!(buf.lock().unwrap().len(), 4);
    }

    #[test]
    fn abort_when_idle_succeeds_cleanly() {
        let mut rec = AudioRecorder::default();
        assert!(rec.abort().is_ok());
        assert!(rec.stop().is_err());
    }

    #[test]
    fn deduplicates_and_trims_input_device_names() {
        let names = deduplicate_device_names([
            "  HyperX QuadCast S  ",
            "",
            "   ",
            "HyperX QuadCast S",
            "Headset (WH-1000XM5 Hands-Free)",
            "Headset (WH-1000XM5 Hands-Free) ",
        ]);
        assert_eq!(
            names,
            vec![
                "HyperX QuadCast S".to_string(),
                "Headset (WH-1000XM5 Hands-Free)".to_string()
            ]
        );
    }
}
