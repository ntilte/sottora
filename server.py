"""
Sottora — Transcription Server (Batch only)
Usage: python server.py [--port 8080]
Server runs on http://localhost:<port>
Models: ./models/
"""
import argparse
import gc
import io
import logging
import multiprocessing
import os
import re
import site
import sys
import threading
import time

from flask import Flask, request, jsonify
from faster_whisper import WhisperModel

# Parse CLI arguments (Rust will pass --port)
parser = argparse.ArgumentParser(description='Sottora Server')
parser.add_argument('--port', type=int, default=int(os.environ.get('SERVER_PORT', 41215)), help='HTTP port to listen on')
parser.add_argument('--data-dir', type=str, default=None, help='Directory for settings and models cache')
args, _ = parser.parse_known_args()
SERVER_PORT = args.port
DATA_DIR = args.data_dir

# ========================
# Auto-configure CUDA DLLs
# ========================
def _register_cuda_dll_dirs():
    """
    Make a pip-installed NVIDIA runtime discoverable and return the directories found.

    Adds candidate directories via os.add_dll_directory and PATH for extension module DLL resolution.
    """
    candidates = []
    try:
        candidates.extend(site.getsitepackages())
    except Exception:
        pass
    try:
        candidates.append(site.getusersitepackages())
    except Exception:
        pass

    found = []
    for sp in candidates:
        for lib in ("cublas", "cudnn"):
            path = os.path.join(sp, "nvidia", lib, "bin")
            if os.path.isdir(path) and path not in found:
                found.append(path)

    for path in found:
        try:
            os.add_dll_directory(path)
        except (OSError, AttributeError):
            pass
        if path not in os.environ.get("PATH", ""):
            os.environ["PATH"] = path + os.pathsep + os.environ["PATH"]

    return found


try:
    CUDA_DLL_DIRS = _register_cuda_dll_dirs()
except Exception as e:
    print(f"Warning: Failed to auto-configure CUDA paths: {e}")
    CUDA_DLL_DIRS = []

# ========================
# Config (portable paths)
# ========================
if DATA_DIR:
    MODELS_DIR = os.path.join(DATA_DIR, "models")
else:
    MODELS_DIR = os.path.join(os.path.dirname(os.path.abspath(__file__)), "models")

os.makedirs(MODELS_DIR, exist_ok=True)
os.environ["HF_HOME"] = MODELS_DIR

def cleanup_incomplete_downloads(models_dir):
    """
    Recursively find and delete `.lock` and `.incomplete` files inside the models directory
    to prevent huggingface_hub from hanging or failing due to aborted previous downloads.
    """
    if not os.path.exists(models_dir):
        return
    print(f"Cleaning up aborted downloads (.lock and .incomplete files) in {models_dir}...")
    for root, dirs, files in os.walk(models_dir):
        for file in files:
            if file.endswith(".lock") or file.endswith(".incomplete"):
                file_path = os.path.join(root, file)
                try:
                    os.remove(file_path)
                    print(f"Deleted stuck download artifact: {file_path}")
                except Exception as e:
                    print(f"Failed to delete {file_path}: {e}")

MODEL_SIZE = os.environ.get("WHISPER_MODEL", "medium")
DEVICE = os.environ.get("WHISPER_DEVICE", "cpu")

optimal_threads = min(8, max(1, multiprocessing.cpu_count() // 2))


#: CUDA maths libraries that ctranslate2 needs at inference time.
CUDA_RUNTIME_LIBS = ("cublas64_12.dll", "cudnn64_9.dll")


def _can_load_cuda_libs():
    """
    Check that the CUDA maths libraries are actually loadable in this build (pre-check CUDA DLLs).

    A present NVIDIA driver is NOT enough. ctranslate2 links cuBLAS lazily, so a CPU-only
    build on a machine with an NVIDIA card would happily report CUDA as available, load the
    model without complaint, and then fail on the very first real utterance with
    "Library cublas64_12.dll is not found or cannot be loaded". Loading them up front is the
    only way to know before we promise the user something.
    """
    import ctypes

    search_dirs = []
    # PyInstaller onedir puts bundled DLLs in sys._MEIPASS (the _internal folder)
    meipass = getattr(sys, "_MEIPASS", None)
    if meipass:
        search_dirs.append(meipass)
    # Source runs: wherever the pip-installed NVIDIA wheels landed
    search_dirs.extend(CUDA_DLL_DIRS)

    for name in CUDA_RUNTIME_LIBS:
        loaded = False
        for candidate in [name] + [os.path.join(d, name) for d in search_dirs]:
            try:
                ctypes.WinDLL(candidate)
                loaded = True
                break
            except OSError:
                continue
        if not loaded:
            print(f"CUDA unavailable: {name} could not be loaded.")
            return False
    return True


def cuda_available():
    """
    True when this build can actually run inference on the GPU.

    The CPU and CUDA releases share one codebase and differ only in whether the cuBLAS/cuDNN
    runtime is shipped alongside. The UI asks this so it can grey out the CUDA switch instead
    of letting the user pick an option that is going to fail.
    """
    try:
        import ctranslate2
        if ctranslate2.get_cuda_device_count() <= 0:
            return False
    except Exception:
        return False

    return _can_load_cuda_libs()


def pick_compute_type(device):
    """
    Choose an explicit compute type for the given device.

    float32 on CPU, float16 on CUDA. Never pass "auto" for CPU: ctranslate2 resolves it to
    int8 on x86, and int8 is what makes Russian transcription hallucinate.
    """
    if device == "cuda":
        return "float16"
    return "float32"


CUDA_AVAILABLE = cuda_available()

# Fall back to CPU if CUDA is requested but unavailable on the host system.
if DEVICE == "cuda" and not CUDA_AVAILABLE:
    print("CUDA requested but not available in this build/machine — falling back to CPU.")
    DEVICE = "cpu"

compute_type = pick_compute_type(DEVICE)

# Model starts as None — loaded asynchronously in background to unblock Flask startup
model = None
current_model_size = MODEL_SIZE
model_lock = threading.Lock()
model_ready = threading.Event()  # signaled when model finishes loading

# Global dictionary to track model loading/downloading progress
download_status = {
    "active": False,
    "model": "",
    "percentage": 0,
    "downloaded_mb": 0.0,
    "total_mb": 0.0,
    "speed_kb_s": 0.0,
    "eta": "",
    "stage": "idle"  # "idle", "downloading", "loading", "completed", "error"
}

# Patch tqdm to intercept Hugging Face download progress
try:
    import tqdm
    original_init = tqdm.tqdm.__init__
    original_update = tqdm.tqdm.update

    def patched_init(self, *args, **kwargs):
        original_init(self, *args, **kwargs)
        total = kwargs.get("total", None)
        desc = kwargs.get("desc", "")
        # If total is set and it looks like a Hugging Face download (often downloads large bin/safetensors files)
        if total and total > 1024 * 1024:  # > 1MB
            self._is_model_download = True
            download_status["stage"] = "downloading"
            download_status["total_mb"] = round(total / (1024 * 1024), 1)
            download_status["downloaded_mb"] = 0.0
            download_status["percentage"] = 0
            download_status["active"] = True
            if desc:
                download_status["eta"] = f"Файл: {desc}"
        else:
            self._is_model_download = False

    def patched_update(self, n=1):
        res = original_update(self, n)
        if getattr(self, "_is_model_download", False) and self.total:
            download_status["downloaded_mb"] = round(self.n / (1024 * 1024), 1)
            pct = int((self.n / self.total) * 100) if self.total > 0 else 0
            download_status["percentage"] = pct
            
            # Extract speed/eta if available
            format_dict = self.format_dict
            rate = format_dict.get("rate")
            if rate:
                download_status["speed_kb_s"] = round(rate / 1024, 1)
            remaining = format_dict.get("remaining")
            if remaining is not None:
                eta_formatted = self.format_interval(remaining)
                download_status["eta"] = f"Осталось: {eta_formatted}"
        return res

    tqdm.tqdm.__init__ = patched_init
    tqdm.tqdm.update = patched_update
except Exception as e:
    print(f"Warning: failed to patch tqdm for progress tracking: {e}")


def warmup_model(model_instance):
    """Warm up the model to initialize CUDA/CPU kernels."""
    try:
        import numpy as np
        # 1 second of silence at 16kHz
        silence = np.zeros(16000, dtype=np.float32)
        # Run a quick silent transcribe to initialize the engine and download VAD if missing
        list(model_instance.transcribe(silence, language="ru", vad_filter=True)[0])
    except Exception as e:
        print(f"Warmup skipped: {e}")


def load_model_background():
    """Load the Whisper model in a background thread so Flask can accept health checks immediately."""
    global model
    t0 = time.time()
    print(f"Loading Whisper model '{MODEL_SIZE}' on {DEVICE}...")
    print(f"Models directory: {MODELS_DIR}")
    
    download_status["active"] = True
    download_status["model"] = MODEL_SIZE
    download_status["stage"] = "loading"
    download_status["percentage"] = 0
    download_status["downloaded_mb"] = 0.0
    download_status["total_mb"] = 0.0
    download_status["speed_kb_s"] = 0.0
    download_status["eta"] = ""

    cleanup_incomplete_downloads(MODELS_DIR)

    try:
        with model_lock:
            model = WhisperModel(
                MODEL_SIZE,
                device=DEVICE,
                compute_type=compute_type,
                cpu_threads=optimal_threads,
                num_workers=1,
                download_root=MODELS_DIR
            )
            warmup_model(model)
        download_status["stage"] = "completed"
        download_status["percentage"] = 100
    except Exception as e:
        print(f"Background load error: {e}")
        download_status["stage"] = "error"
        download_status["eta"] = str(e)
    finally:
        download_status["active"] = False
        model_ready.set()
        print(f"Model loaded in {time.time()-t0:.1f}s! Server ready.")

app = Flask(__name__)

# Suppress Flask development warnings and Werkzeug HTTP access logs
log = logging.getLogger('werkzeug')
log.setLevel(logging.ERROR)

@app.route("/health", methods=["GET"])
def health():
    # /health distinguishes server state: loading, error, or ok
    if not model_ready.is_set():
        status = "loading"
    elif model is None:
        status = "error"
    else:
        status = "ok"

    return jsonify({
        "status": status,
        "model": current_model_size,
        "device": DEVICE,
        "cuda_available": CUDA_AVAILABLE,
        "error": download_status.get("eta") if status == "error" else None,
    })

@app.route("/v1/models/load/progress", methods=["GET"])
def load_progress():
    return jsonify(download_status)

@app.route("/v1/models/load", methods=["POST"])
def load_new_model():
    global model, current_model_size, DEVICE
    data = request.json or {}
    new_model_size = data.get("model", current_model_size)
    new_device = data.get("device", DEVICE)

    if not new_model_size:
        return jsonify({"error": "No model specified"}), 400

    if new_device == "cuda" and not CUDA_AVAILABLE:
        return jsonify({
            "error": "CUDA недоступна: нужна видеокарта NVIDIA и CUDA-сборка приложения."
        }), 400

    with model_lock:
        if new_model_size == current_model_size and new_device == DEVICE:
            return jsonify({"status": "ok", "message": "Model already loaded"})

        download_status["active"] = True
        download_status["model"] = new_model_size
        download_status["stage"] = "loading"
        download_status["percentage"] = 0
        download_status["downloaded_mb"] = 0.0
        download_status["total_mb"] = 0.0
        download_status["speed_kb_s"] = 0.0
        download_status["eta"] = ""

        cleanup_incomplete_downloads(MODELS_DIR)

        try:
            print(f"Unloading current model '{current_model_size}' from {DEVICE}...")
            # Set model to None during transition (instead of del model) to release memory cleanly.
            model = None
            gc.collect()

            print(f"Loading Whisper model '{new_model_size}' on {new_device} with {optimal_threads} threads...")
            new_compute = pick_compute_type(new_device)

            model = WhisperModel(
                new_model_size,
                device=new_device,
                compute_type=new_compute,
                cpu_threads=optimal_threads,
                num_workers=1,
                download_root=MODELS_DIR
            )

            download_status["stage"] = "loading"  # transitioning to model warm-up
            download_status["percentage"] = 99
            download_status["eta"] = "Прогрев модели..."
            warmup_model(model)

            current_model_size = new_model_size
            DEVICE = new_device
            download_status["stage"] = "completed"
            download_status["percentage"] = 100
            print("Model loaded successfully!")
            return jsonify({"status": "ok", "message": f"Loaded {new_model_size} on {new_device}"})
        except Exception as e:
            print(f"Error loading model: {e}")
            download_status["stage"] = "error"
            download_status["eta"] = str(e)
            # Fall back to the previously working model if loading fails.
            try:
                model = WhisperModel(
                    current_model_size,
                    device=DEVICE,
                    compute_type=pick_compute_type(DEVICE),
                    cpu_threads=optimal_threads,
                    num_workers=1,
                    download_root=MODELS_DIR
                )
                warmup_model(model)
                print(f"Fell back to '{current_model_size}' on {DEVICE}.")
            except Exception as fallback_err:
                print(f"Fallback also failed, no model is loaded: {fallback_err}")
            return jsonify({"error": str(e)}), 500
        finally:
            download_status["active"] = False

def build_whisper_prompt(raw_words, language="ru"):
    """
    Transform a raw vocabulary list into a natural-language prompt with proper punctuation.
    
    Whisper uses initial_prompt as a STYLE REFERENCE — if you feed it bare unpunctuated words,
    the model interprets that as a signal to stop producing commas, periods, and capitalization.
    
    This function wraps user vocabulary into a properly punctuated sentence template
    that primes Whisper to maintain correct grammar and punctuation.
    """
    if not raw_words or not raw_words.strip():
        return None

    # Split by commas, newlines, or multiple spaces — normalize the input
    words = [w.strip() for w in re.split(r'[,\n]+', raw_words) if w.strip()]
    
    if not words:
        return None
    
    # Build a natural sentence that contains all the vocabulary
    vocab_list = ", ".join(words)
    
    if language == "ru":
        prompt = f"В тексте могут встречаться следующие термины: {vocab_list}. Расставляй знаки препинания."
    else:
        prompt = f"The following terms may appear: {vocab_list}. Use proper punctuation."
    
    return prompt


# Three or more of the same word in a row. Two in a row is left alone on purpose.
_RUNAWAY_REPEAT_RE = re.compile(r'\b(\w+)(?:\s+\1\b){2,}', re.IGNORECASE | re.UNICODE)


def collapse_runaway_repeats(text):
    """
    Collapse hallucinated word loops (3 or more consecutive identical words) down to a single word.
    """
    if not text:
        return text
    return _RUNAWAY_REPEAT_RE.sub(r'\1', text)


@app.route("/v1/audio/transcriptions", methods=["POST"])
def transcribe():
    if "file" not in request.files:
        return jsonify({"error": "No audio file provided"}), 400

    audio_file = request.files["file"]
    language = request.form.get("language", "ru")
    raw_prompt = request.form.get("prompt", "").strip()
    task = request.form.get("task", "transcribe")
    
    # Transform vocabulary list into a properly formatted Whisper prompt
    # Note: If task='translate', the target language is ALWAYS English, so prompt must be in English!
    prompt_lang = "en" if task == "translate" else language
    prompt = build_whisper_prompt(raw_prompt, prompt_lang)

    audio_stream = io.BytesIO(audio_file.read())

    try:
        # Wait for model to finish loading (background thread may still be working)
        if not model_ready.wait(timeout=120):
            return jsonify({"error": "Model still loading, try again in a moment"}), 503
        with model_lock:
            if model is None:
                return jsonify({"error": "No model is loaded. Restart the server."}), 503

            # Decoding configuration:
            # - beam_size=3: balanced accuracy and performance
            # - condition_on_previous_text=False: prevents looping hallucinations
            # - repetition_penalty=1.1: penalizes word duplication (no_repeat_ngram_size not used)
            # - log_prob_threshold=-1.0: prevents dropping valid Russian speech
            # - word_timestamps=True: required for hallucination_silence_threshold filtering
            # - hallucination_silence_threshold=1: trims silence hallucinations >1s
            # - vad min_silence=300ms: gentle VAD thresholding
            segments, _ = model.transcribe(
                audio_stream,
                language=language if language != "auto" else None,
                task=task,
                initial_prompt=prompt,
                beam_size=3,
                condition_on_previous_text=False,
                repetition_penalty=1.1,
                log_prob_threshold=-1.0,
                no_speech_threshold=0.6,
                word_timestamps=True,
                hallucination_silence_threshold=1,
                vad_filter=True,
                vad_parameters=dict(
                    min_silence_duration_ms=300,
                    speech_pad_ms=200,
                )
            )
            # faster-whisper already applies log_prob_threshold / no_speech_threshold while
            # decoding, so we only join what it returns here.
            parts = [seg.text.strip() for seg in segments if seg.text.strip()]
            text = " ".join(parts)

        text = collapse_runaway_repeats(text)
        return jsonify({"text": text})
    except Exception as e:
        return jsonify({"error": str(e)}), 500

if __name__ == "__main__":
    print("\n" + "=" * 50)
    print("  Sottora Transcription Server (Batch)")
    print(f"  REST:      http://localhost:{SERVER_PORT}")
    print(f"  Models:    {MODELS_DIR}")
    print("  Ctrl+C to stop")
    print("=" * 50 + "\n")
    
    # Start model loading in background — Flask accepts connections immediately
    loader_thread = threading.Thread(target=load_model_background, daemon=True)
    loader_thread.start()

    # Bind to 127.0.0.1 for local security.
    app.run(host="127.0.0.1", port=SERVER_PORT, debug=False, threaded=True)
