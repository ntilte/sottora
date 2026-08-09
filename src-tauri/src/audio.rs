use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use hound::{WavSpec, WavWriter};
use std::io::Cursor;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::Emitter;

/// Limit level meter emissions to at most ~30 times per second to optimize IPC.
const LEVEL_EMIT_INTERVAL: Duration = Duration::from_millis(33);

/// Commands for the dedicated audio thread.
enum Cmd {
    Start(tauri::AppHandle, Sender<Result<(), String>>),
    Stop(Sender<Result<Vec<u8>, String>>),
}

/// Handle to the dedicated audio capture thread.
/// Stream ownership remains on the creating thread to ensure thread-safe WASAPI COM object access.
pub struct AudioRecorder {
    tx: Sender<Cmd>,
}

impl AudioRecorder {
    pub fn new() -> Self {
        let (tx, rx) = channel::<Cmd>();
        std::thread::spawn(move || audio_thread(rx));
        Self { tx }
    }

    pub fn start(&mut self, app: tauri::AppHandle) -> Result<(), String> {
        let (reply_tx, reply_rx) = channel();
        self.tx
            .send(Cmd::Start(app, reply_tx))
            .map_err(|_| "Audio thread is not running".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "Audio thread stopped responding".to_string())?
    }

    pub fn stop(&mut self) -> Result<Vec<u8>, String> {
        let (reply_tx, reply_rx) = channel();
        self.tx
            .send(Cmd::Stop(reply_tx))
            .map_err(|_| "Audio thread is not running".to_string())?;
        reply_rx
            .recv()
            .map_err(|_| "Audio thread stopped responding".to_string())?
    }
}

/// Owns the input stream on a dedicated thread for process lifespan because cpal::Stream is !Send.
fn audio_thread(rx: Receiver<Cmd>) {
    let mut stream: Option<cpal::Stream> = None;
    let mut buffer: Option<Arc<Mutex<Vec<f32>>>> = None;
    let mut sample_rate: u32 = 16_000;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            Cmd::Start(app, reply) => {
                // Drop any previous stream first, on this same thread.
                // `take()` rather than `= None` so the value is genuinely read — the stream is
                // held purely for its Drop side effect, which the compiler cannot infer.
                drop(stream.take());
                drop(buffer.take());

                match open_stream(app) {
                    Ok((new_stream, buf, rate)) => {
                        if let Err(e) = new_stream.play() {
                            let _ = reply.send(Err(format!("Failed to start stream: {}", e)));
                            continue;
                        }
                        stream = Some(new_stream);
                        buffer = Some(buf);
                        sample_rate = rate;
                        let _ = reply.send(Ok(()));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }

            Cmd::Stop(reply) => {
                // Dropping the stream stops the capture callback
                drop(stream.take());

                // Move recorded samples out of the buffer using mem::take.
                let taken = buffer
                    .take()
                    .and_then(|b| b.lock().ok().map(|mut g| std::mem::take(&mut *g)));

                let result = match taken {
                    Some(samples) if !samples.is_empty() => encode_wav(&samples, sample_rate),
                    _ => Err("No audio recorded".to_string()),
                };
                let _ = reply.send(result);
            }
        }
    }
}

fn open_stream(app: tauri::AppHandle) -> Result<(cpal::Stream, Arc<Mutex<Vec<f32>>>, u32), String> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or("No input device found. Check your microphone.")?;

    let default_config = device
        .default_input_config()
        .map_err(|e| format!("No supported input config: {}", e))?;

    let config: cpal::StreamConfig = default_config.into();
    let sample_rate = config.sample_rate.0;
    let channels = config.channels as usize;

    let buffer = Arc::new(Mutex::new(Vec::<f32>::new()));
    let cb_buffer = Arc::clone(&buffer);
    let mut last_emit = Instant::now() - LEVEL_EMIT_INTERVAL;

    let stream = device
        .build_input_stream(
            &config,
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                let mut sum_sq = 0.0f32;
                let count;

                {
                    let Ok(mut buf) = cb_buffer.lock() else {
                        return;
                    };
                    if channels == 1 {
                        buf.extend_from_slice(data);
                        for &s in data {
                            sum_sq += s * s;
                        }
                        count = data.len();
                    } else {
                        // Downmix to mono
                        let mut n = 0usize;
                        for chunk in data.chunks(channels) {
                            let mono: f32 = chunk.iter().sum::<f32>() / channels as f32;
                            buf.push(mono);
                            sum_sq += mono * mono;
                            n += 1;
                        }
                        count = n;
                    }
                } // release the lock before touching the event bus

                if count > 0 && last_emit.elapsed() >= LEVEL_EMIT_INTERVAL {
                    last_emit = Instant::now();
                    let rms = (sum_sq / count as f32).sqrt();
                    let _ = app.emit("audio-level", rms);
                }
            },
            |err| {
                eprintln!("Audio stream error: {}", err);
            },
            None,
        )
        .map_err(|e| format!("Failed to build input stream: {}", e))?;

    Ok((stream, buffer, sample_rate))
}

/// Encode mono f32 samples as 16-bit PCM WAV at the capture device's native rate.
fn encode_wav(samples: &[f32], sample_rate: u32) -> Result<Vec<u8>, String> {
    let spec = WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };

    let mut cursor = Cursor::new(Vec::with_capacity(samples.len() * 2 + 44));
    {
        let mut writer =
            WavWriter::new(&mut cursor, spec).map_err(|e| format!("WAV write error: {}", e))?;

        for &sample in samples {
            let s = (sample * 32767.0).clamp(-32768.0, 32767.0) as i16;
            writer
                .write_sample(s)
                .map_err(|e| format!("WAV sample error: {}", e))?;
        }

        writer
            .finalize()
            .map_err(|e| format!("WAV finalize error: {}", e))?;
    }

    Ok(cursor.into_inner())
}
