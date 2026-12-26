"""Sottora — Local Transcription Server (Batch).

Usage: python server.py [--port 41215] [--data-dir <dir>]
Server runs on http://127.0.0.1:<port>
"""

import argparse
import contextlib
import ctypes
import gc
import hmac
import io
import logging
import multiprocessing
import os
import re
import site
import socket
import sys
import threading
import time
import traceback

# Force UTF-8 line-buffered output before any print() or import so redirected
# server.log never crashes on Cyrillic output under Windows cp1252.
for _stream in (sys.stdout, sys.stderr):
    if _stream is not None and hasattr(_stream, "reconfigure"):
        with contextlib.suppress(Exception):
            _stream.reconfigure(
                encoding="utf-8",
                errors="replace",
                line_buffering=True,
            )

# Parse CLI arguments (Rust passes --port and --data-dir).
parser = argparse.ArgumentParser(description="Sottora Transcription Server")
parser.add_argument(
    "--port",
    type=int,
    default=int(os.environ.get("SERVER_PORT", 41215)),
    help="HTTP port to listen on",
)
parser.add_argument(
    "--data-dir",
    type=str,
    default=None,
    help="Directory for settings and models cache",
)
args, _ = parser.parse_known_args()
SERVER_PORT = args.port
DATA_DIR = args.data_dir

if DATA_DIR:
    MODELS_DIR = os.path.join(DATA_DIR, "models")
else:
    MODELS_DIR = os.path.join(os.path.dirname(os.path.abspath(__file__)), "models")

os.makedirs(MODELS_DIR, exist_ok=True)
# Set Hugging Face cache dirs before importing huggingface_hub/faster_whisper.
os.environ["HF_HOME"] = MODELS_DIR
os.environ["HF_XET_CACHE"] = os.path.join(MODELS_DIR, "xet")
os.environ["HF_HUB_DISABLE_SYMLINKS_WARNING"] = "1"

# Use Windows system root CAs when truststore is available (corporate/AV TLS proxies).
try:
    import truststore

    truststore.inject_into_ssl()
except Exception:
    pass


def _register_cuda_dll_dirs():
    """Register pip-installed NVIDIA DLL directories before CTranslate2 loads."""
    candidates = []
    with contextlib.suppress(Exception):
        candidates.extend(site.getsitepackages())
    with contextlib.suppress(Exception):
        candidates.append(site.getusersitepackages())

    found = []
    for sp in candidates:
        for lib in ("cublas", "cudnn"):
            path = os.path.join(sp, "nvidia", lib, "bin")
            if os.path.isdir(path) and path not in found:
                found.append(path)

    for path in found:
        with contextlib.suppress(OSError, AttributeError):
            os.add_dll_directory(path)
        if path not in os.environ.get("PATH", ""):
            os.environ["PATH"] = path + os.pathsep + os.environ["PATH"]

    return found


try:
    CUDA_DLL_DIRS = _register_cuda_dll_dirs()
except Exception as e:
    print(f"Warning: Failed to auto-configure CUDA paths: {e}")
    CUDA_DLL_DIRS = []

# Third-party imports intentionally run after stdout, HF cache, TLS, and CUDA DLL setup.
import ctranslate2  # noqa: E402
import numpy as np  # noqa: E402
from faster_whisper import WhisperModel  # noqa: E402
from faster_whisper.audio import decode_audio  # noqa: E402
from faster_whisper.utils import _MODELS as _FW_MODELS  # noqa: E402
from faster_whisper.vad import get_vad_model  # noqa: E402
from flask import Flask, jsonify, request  # noqa: E402
from huggingface_hub import snapshot_download  # noqa: E402
from werkzeug.serving import ThreadedWSGIServer  # noqa: E402

# ========================
# Runtime & CUDA detection
# ========================
ALLOWED_MODELS = ("tiny", "small", "medium", "large-v3", "large-v3-turbo")
_MODEL_ALLOW_PATTERNS = [
    "config.json",
    "preprocessor_config.json",
    "model.bin",
    "tokenizer.json",
    "vocabulary.*",
]

MODEL_SIZE = os.environ.get("WHISPER_MODEL", "medium")
if MODEL_SIZE not in ALLOWED_MODELS:
    MODEL_SIZE = "medium"
DEVICE = os.environ.get("WHISPER_DEVICE", "cpu")
if DEVICE not in ("cpu", "cuda"):
    DEVICE = "cpu"

AUTH_TOKEN = os.environ.get("SOTTORA_TOKEN", "")
optimal_threads = min(8, max(1, multiprocessing.cpu_count() // 2))

# Check full cuBLAS/cuDNN runtime (not cudnn64_9.dll alone, which CPU builds also ship).
CUDA_RUNTIME_LIBS = (
    "cublas64_12.dll",
    "cublasLt64_12.dll",
    "cudnn_ops64_9.dll",
    "cudnn_cnn64_9.dll",
    "cudnn_graph64_9.dll",
)


def _verify_cublas_handle(cublas_dll):
    """Confirm cuBLAS can actually initialize a handle against the active GPU driver."""
    handle = ctypes.c_void_p()
    create = cublas_dll.cublasCreate_v2
    create.argtypes = [ctypes.POINTER(ctypes.c_void_p)]
    create.restype = ctypes.c_int
    destroy = cublas_dll.cublasDestroy_v2
    destroy.argtypes = [ctypes.c_void_p]
    destroy.restype = ctypes.c_int

    status = create(ctypes.byref(handle))
    if status != 0:
        print(f"CUDA unavailable: cublasCreate_v2 failed with status {status}.")
        return False
    if handle.value:
        destroy(handle)
    return True


def _can_load_cuda_libs():
    """Verify CUDA runtime DLLs load and work against the host NVIDIA driver."""
    meipass = getattr(sys, "_MEIPASS", None)
    cublas_dll = None

    for name in CUDA_RUNTIME_LIBS:
        if meipass:
            # Frozen builds search only _MEIPASS so CPU builds never load system DLLs.
            candidates = [os.path.join(meipass, name)]
        else:
            candidates = [os.path.join(d, name) for d in CUDA_DLL_DIRS] + [name]

        loaded_dll = None
        for candidate in candidates:
            try:
                loaded_dll = ctypes.WinDLL(candidate)
                break
            except OSError:
                continue

        if loaded_dll is None:
            print(f"CUDA unavailable: {name} could not be loaded.")
            return False
        if name == "cublas64_12.dll":
            cublas_dll = loaded_dll

    if cublas_dll is not None:
        try:
            if not _verify_cublas_handle(cublas_dll):
                return False
        except Exception as e:
            print(f"CUDA unavailable: cuBLAS verification failed ({e}).")
            return False

    try:
        supported = ctranslate2.get_supported_compute_types("cuda", 0)
        if not supported:
            print("CUDA unavailable: no supported compute types reported.")
            return False
    except Exception as e:
        print(f"CUDA unavailable: compute type query failed ({e}).")
        return False

    return True


def cuda_available():
    """Return True when this build and host driver can run CUDA inference."""
    try:
        if ctranslate2.get_cuda_device_count() <= 0:
            return False
    except Exception:
        return False
    return _can_load_cuda_libs()


def pick_compute_type(device):
    """Choose explicit compute_type: float32 on CPU, float16/float32 on CUDA."""
    if device == "cuda":
        try:
            supported = ctranslate2.get_supported_compute_types("cuda", 0)
            if "float16" in supported:
                return "float16"
        except Exception:
            pass
        # Fall back to float32 on Pascal (GTX 10xx) GPUs without fast FP16 support.
        return "float32"
    # Never use "auto"/int8 on CPU: int8 causes Russian transcription hallucinations.
    return "float32"


CUDA_AVAILABLE = cuda_available()

if DEVICE == "cuda" and not CUDA_AVAILABLE:
    print("CUDA requested but unavailable in this build/machine — falling back to CPU.")
    DEVICE = "cpu"

# ========================
# Model & download state
# ========================
model = None
current_model_size = MODEL_SIZE
last_load_error = None
model_lock = threading.Lock()
load_in_progress = threading.Lock()
status_lock = threading.Lock()
model_ready = threading.Event()  # set once initial background load finishes
model_loading = threading.Event()  # set while initial load or hot-swap is running

download_status = {
    "active": False,
    "model": "",
    "percentage": 0,
    "downloaded_mb": 0.0,
    "total_mb": 0.0,
    "speed_kb_s": 0.0,
    "eta": "",
    "error": None,
    "stage": "idle",  # "idle", "downloading", "loading", "completed", "error"
}


def _reset_download_status(model_name, stage="loading"):
    with status_lock:
        download_status["active"] = True
        download_status["model"] = model_name
        download_status["percentage"] = 0
        download_status["downloaded_mb"] = 0.0
        download_status["total_mb"] = 0.0
        download_status["speed_kb_s"] = 0.0
        download_status["eta"] = ""
        download_status["error"] = None
        download_status["stage"] = stage


def _update_download_status(**fields):
    with status_lock:
        download_status.update(fields)


class _ProgressTqdm:
    """Silent tqdm-compatible progress tracker for huggingface_hub.snapshot_download."""

    _lock = threading.RLock()

    @classmethod
    def get_lock(cls):
        if getattr(cls, "_lock", None) is None:
            cls._lock = threading.RLock()
        return cls._lock

    @classmethod
    def set_lock(cls, lock):
        cls._lock = lock

    def __init__(self, iterable=None, *args, **kwargs):
        self.iterable = iterable
        self.total = kwargs.get("total")
        if self.total is None and iterable is not None:
            try:
                self.total = len(iterable)
            except TypeError:
                self.total = None
        self.n = kwargs.get("initial", 0) or 0
        self.desc = kwargs.get("desc", "")
        self.unit = kwargs.get("unit", "")
        # Ignore disable=True so headless/redirected server.log still reports progress;
        # track byte bars only (skip thread_map's file-count bar).
        self._track_bytes = (
            self.unit == "B"
            or kwargs.get("name") == "huggingface_hub.snapshot_download"
            or (
                iterable is None
                and self.unit == ""
                and (self.total is None or self.total == 0 or self.total >= 1024 * 1024)
            )
        )
        self._start_time = time.monotonic()
        self._publish()

    def _publish(self):
        if not self._track_bytes:
            return
        total = self.total or 0
        if total <= 0:
            return
        elapsed = max(time.monotonic() - self._start_time, 1e-6)
        with status_lock:
            downloaded = min(self.n, total)
            pct = min(100, int((downloaded / total) * 100))
            rate_bps = downloaded / elapsed if downloaded > 0 else 0.0
            eta_str = ""
            if rate_bps > 0 and downloaded < total:
                remaining_s = int((total - downloaded) / rate_bps)
                mins, secs = divmod(remaining_s, 60)
                eta_str = (
                    f"Осталось: {mins}:{secs:02d}"
                    if mins
                    else f"Осталось: {secs}с"
                )
            download_status["active"] = True
            download_status["stage"] = "downloading"
            download_status["total_mb"] = round(total / (1024 * 1024), 1)
            download_status["downloaded_mb"] = round(downloaded / (1024 * 1024), 1)
            download_status["percentage"] = pct
            download_status["speed_kb_s"] = round(rate_bps / 1024, 1)
            download_status["eta"] = eta_str

    def update(self, n=1):
        if n:
            with status_lock:
                self.n += n
            self._publish()

    def refresh(self, *args, **kwargs):
        self._publish()

    def set_description(self, desc=None, refresh=True):
        if desc is not None:
            self.desc = desc

    def set_postfix(self, *args, **kwargs):
        pass

    def close(self):
        pass

    def __iter__(self):
        if self.iterable is None:
            return
        for item in self.iterable:
            yield item
            self.update(1)

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc_val, exc_tb):
        self.close()
        return False


def download_model_with_progress(model_size, local_files_only=False):
    """Download or resolve a cached Whisper snapshot with live progress tracking."""
    repo_id = _FW_MODELS.get(model_size)
    if repo_id is None:
        raise ValueError(f"Unsupported model: {model_size}")
    return snapshot_download(
        repo_id,
        cache_dir=MODELS_DIR,
        allow_patterns=_MODEL_ALLOW_PATTERNS,
        local_files_only=local_files_only,
        tqdm_class=_ProgressTqdm,
    )


def _unload_whisper_model(model_instance):
    if model_instance is None:
        return
    try:
        inner = getattr(model_instance, "model", None)
        if inner is not None and hasattr(inner, "unload_model"):
            inner.unload_model()
    except Exception:
        pass


def warmup_model(model_instance):
    """Warm up Silero VAD and Whisper kernels so CUDA/runtime errors fail fast."""
    get_vad_model()
    # vad_filter=False forces CTranslate2/cuBLAS/cuDNN kernels to run on short audio.
    sample = np.zeros(8000, dtype=np.float32)
    segments, _ = model_instance.transcribe(
        sample,
        language="ru",
        vad_filter=False,
        beam_size=1,
        max_new_tokens=1,
    )
    list(segments)


def _instantiate_and_warmup(model_path, device):
    """Load WhisperModel on the given device and run warmup, releasing on failure."""
    instance = WhisperModel(
        model_path,
        device=device,
        compute_type=pick_compute_type(device),
        cpu_threads=optimal_threads,
        num_workers=1,
        download_root=MODELS_DIR,
    )
    try:
        warmup_model(instance)
    except Exception:
        _unload_whisper_model(instance)
        gc.collect()
        raise
    return instance


def load_model_background():
    """Load initial Whisper model in background so /health answers immediately."""
    global model, DEVICE, current_model_size, last_load_error
    t0 = time.time()
    if not load_in_progress.acquire(blocking=False):
        return
    model_loading.set()
    try:
        with model_lock:
            if model is not None:
                return

        target_model = MODEL_SIZE
        target_device = DEVICE
        print(f"Loading Whisper model '{target_model}' on {target_device}...")
        print(f"Models directory: {MODELS_DIR}")
        _reset_download_status(target_model, stage="loading")

        local_dir = download_model_with_progress(target_model)
        _update_download_status(stage="loading", percentage=99, eta="Прогрев модели...")

        try:
            loaded = _instantiate_and_warmup(local_dir, target_device)
        except Exception as cuda_err:
            if target_device != "cuda":
                raise
            print(
                f"CUDA model load/warmup failed ({cuda_err}) "
                "— falling back to CPU float32."
            )
            target_device = "cpu"
            loaded = _instantiate_and_warmup(local_dir, target_device)

        with model_lock:
            # A manual /v1/models/load may have won the race while we were loading.
            if model is not None:
                _unload_whisper_model(loaded)
                return
            model = loaded
            current_model_size = target_model
            DEVICE = target_device
            last_load_error = None

        _update_download_status(stage="completed", percentage=100, eta="", error=None)
        print(f"Model loaded in {time.time() - t0:.1f}s! Server ready.")
    except Exception as e:
        print(f"Background load error: {e}")
        traceback.print_exc()
        last_load_error = str(e)
        _update_download_status(stage="error", eta="", error=str(e))
    finally:
        _update_download_status(active=False)
        model_loading.clear()
        model_ready.set()
        load_in_progress.release()


# ========================
# Text cleanup & prompts
# ========================
HALLUCINATION_MARKERS = (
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
)

_CYRILLIC_RE = re.compile(r"[\u0400-\u04ff]")
_LATIN_RE = re.compile(r"[A-Za-z]")

# Three or more identical words (including hyphenated tokens) in a row; pairs are kept.
_RUNAWAY_REPEAT_RE = re.compile(
    r"(?<![\w-])(\w+(?:-\w+)*)(?:\s+\1(?![\w-])){2,}",
    re.IGNORECASE | re.UNICODE,
)


def is_hallucination(segment):
    """Return True if a short segment matches a known Whisper subtitle hallucination."""
    if not segment:
        return False
    lower = segment.strip().lower()
    # Drop only short segments close to the stock phrase, never full sentences.
    return any(m in lower and len(lower) <= len(m) + 25 for m in HALLUCINATION_MARKERS)


def collapse_runaway_repeats(text):
    """Collapse 3+ consecutive identical words (including hyphenated words) to one."""
    if not text:
        return text
    return _RUNAWAY_REPEAT_RE.sub(r"\1", text)


def build_whisper_prompt(raw_words, language="ru"):
    """Wrap raw vocabulary words in a punctuated sentence to preserve Whisper style."""
    if not raw_words or not raw_words.strip():
        return None

    words = [w.strip() for w in re.split(r"[,\n]+", raw_words) if w.strip()]
    if not words:
        return None

    vocab_list = ", ".join(words)
    effective_lang = language
    if effective_lang == "auto":
        cyrillic = len(_CYRILLIC_RE.findall(vocab_list))
        latin = len(_LATIN_RE.findall(vocab_list))
        effective_lang = "ru" if cyrillic > 0 and cyrillic >= latin else "en"

    if effective_lang == "ru":
        return (
            f"В тексте могут встречаться следующие термины: {vocab_list}. "
            "Расставляй знаки препинания."
        )
    if effective_lang == "uk":
        return (
            f"У тексті можуть зустрічатися такі терміни: {vocab_list}. "
            "Розставляй розділові знаки."
        )
    if effective_lang == "de":
        return (
            f"Im Text können folgende Begriffe vorkommen: {vocab_list}. "
            "Verwende korrekte Zeichensetzung."
        )
    return f"The following terms may appear: {vocab_list}. Use proper punctuation."


# ========================
# Flask app & HTTP server
# ========================
app = Flask(__name__)
app.config["MAX_CONTENT_LENGTH"] = 64 * 1024 * 1024  # 64 MB upload cap

# Suppress Werkzeug per-request access logs in server.log.
logging.getLogger("werkzeug").setLevel(logging.ERROR)

_ALLOWED_HOSTS = frozenset({"127.0.0.1", "localhost"})
_http_server = None


def _is_local_host(host_header):
    if not host_header:
        return False
    hostname = host_header.split(":", 1)[0].strip().lower()
    return hostname in _ALLOWED_HOSTS


@app.before_request
def verify_request_security():
    """Block DNS rebinding via Host check and enforce optional SOTTORA_TOKEN auth."""
    if not _is_local_host(request.headers.get("Host", "")):
        return jsonify({"error": "Forbidden host"}), 403
    if AUTH_TOKEN:
        provided = request.headers.get("X-Sottora-Token", "")
        if not hmac.compare_digest(provided, AUTH_TOKEN):
            return jsonify({"error": "Unauthorized"}), 401
    return None


@app.route("/health", methods=["GET"])
def health():
    # Stay in "loading" during startup and model hot-swaps so UI never flags an error.
    if not model_ready.is_set() or model_loading.is_set():
        status = "loading"
        err = None
    elif model is None:
        status = "error"
        err = last_load_error
    else:
        status = "ok"
        err = None

    return jsonify(
        {
            "status": status,
            "model": current_model_size,
            "device": DEVICE,
            "cuda_available": CUDA_AVAILABLE,
            "error": err,
        }
    )


@app.route("/v1/models/load/progress", methods=["GET"])
def load_progress():
    with status_lock:
        return jsonify(dict(download_status))


@app.route("/v1/models/load", methods=["POST"])
def load_new_model():
    global model, current_model_size, DEVICE, last_load_error
    data = request.get_json(silent=True)
    if not isinstance(data, dict):
        data = {}

    new_model_size = data.get("model", current_model_size)
    new_device = data.get("device", DEVICE)

    if new_model_size not in ALLOWED_MODELS:
        return jsonify({"error": f"Неизвестная модель: {new_model_size}"}), 400
    if new_device not in ("cpu", "cuda"):
        return jsonify({"error": f"Неизвестное устройство: {new_device}"}), 400
    if new_device == "cuda" and not CUDA_AVAILABLE:
        return (
            jsonify(
                {
                    "error": (
                        "CUDA недоступна: нужна видеокарта NVIDIA и "
                        "CUDA-сборка приложения."
                    )
                }
            ),
            400,
        )

    if not load_in_progress.acquire(blocking=False):
        return jsonify({"error": "Загрузка модели уже выполняется"}), 409

    had_previous_model = False
    prev_model_size = current_model_size
    prev_device = DEVICE
    try:
        with model_lock:
            if (
                model is not None
                and new_model_size == current_model_size
                and new_device == DEVICE
            ):
                return jsonify({"status": "ok", "message": "Model already loaded"})

        model_loading.set()
        _reset_download_status(new_model_size, stage="loading")

        with model_lock:
            had_previous_model = model is not None
            prev_model_size = current_model_size
            prev_device = DEVICE

            if model is not None:
                print(
                    f"Unloading current model '{current_model_size}' from {DEVICE}..."
                )
                _unload_whisper_model(model)
            # Assign None instead of `del model` so global binding stays valid on error.
            model = None
            gc.collect()

            print(
                f"Loading Whisper model '{new_model_size}' on {new_device} "
                f"with {optimal_threads} threads..."
            )
            local_dir = download_model_with_progress(new_model_size)
            _update_download_status(
                stage="loading",
                percentage=99,
                eta="Прогрев модели...",
            )
            model = _instantiate_and_warmup(local_dir, new_device)

            current_model_size = new_model_size
            DEVICE = new_device
            last_load_error = None
            _update_download_status(
                stage="completed",
                percentage=100,
                eta="",
                error=None,
            )
            print("Model loaded successfully!")
            return jsonify(
                {
                    "status": "ok",
                    "message": f"Loaded {new_model_size} on {new_device}",
                }
            )
    except Exception as e:
        print(f"Error loading model: {e}")
        traceback.print_exc()
        last_load_error = str(e)
        _update_download_status(stage="error", eta="", error=str(e))
        if had_previous_model:
            try:
                with model_lock:
                    fallback_dir = download_model_with_progress(
                        prev_model_size,
                        local_files_only=True,
                    )
                    model = _instantiate_and_warmup(fallback_dir, prev_device)
                    current_model_size = prev_model_size
                    DEVICE = prev_device
                    last_load_error = None
                print(f"Fell back to '{prev_model_size}' on {prev_device}.")
            except Exception as fallback_err:
                print(f"Fallback also failed, no model is loaded: {fallback_err}")
        return jsonify({"error": str(e)}), 500
    finally:
        _update_download_status(active=False)
        model_loading.clear()
        model_ready.set()
        load_in_progress.release()


@app.route("/shutdown", methods=["POST"])
def shutdown_server():
    """Shut down the HTTP server gracefully so Rust can exit cleanly before kill()."""
    srv = _http_server
    if srv is not None:
        # Defer briefly so this HTTP response flushes before socket close.
        def _stop():
            time.sleep(0.05)
            srv.shutdown()

        threading.Thread(target=_stop, daemon=True).start()
    return jsonify({"status": "shutting_down"})


@app.route("/v1/audio/transcriptions", methods=["POST"])
def transcribe():
    if "file" not in request.files:
        return jsonify({"error": "No audio file provided"}), 400

    audio_file = request.files["file"]
    language = request.form.get("language", "ru")
    raw_prompt = request.form.get("prompt", "").strip()
    task = request.form.get("task", "transcribe")
    temp_raw = request.form.get("temperature", "").strip()

    if task not in ("transcribe", "translate"):
        return jsonify({"error": f"Invalid task: {task}"}), 400

    raw_bytes = audio_file.read()
    if not raw_bytes:
        return jsonify({"error": "Empty audio file"}), 400

    # Decode outside model_lock so invalid payloads fail fast without blocking workers.
    try:
        audio_samples = decode_audio(io.BytesIO(raw_bytes))
    except Exception as e:
        return jsonify({"error": f"Failed to decode audio: {e}"}), 400

    if audio_samples is None or len(audio_samples) == 0:
        return jsonify({"error": "Decoded audio is empty"}), 400

    # Translation always targets English, so the style prompt must be English too.
    prompt_lang = "en" if task == "translate" else language
    prompt = build_whisper_prompt(raw_prompt, prompt_lang)

    transcribe_kwargs = {
        "language": language if language != "auto" else None,
        "task": task,
        "initial_prompt": prompt,
        "beam_size": 3,  # balanced accuracy and performance
        "condition_on_previous_text": False,  # prevents looping hallucinations
        "repetition_penalty": 1.1,  # penalizes repeats (no_repeat_ngram_size not used)
        "log_prob_threshold": -1.0,  # avoids dropping valid Russian speech
        "no_speech_threshold": 0.6,
        "word_timestamps": True,  # required for hallucination_silence_threshold
        "hallucination_silence_threshold": 1,  # trims silence hallucinations >1s
        "vad_filter": True,
        "vad_parameters": {
            "min_silence_duration_ms": 300,  # gentle VAD thresholding
            "speech_pad_ms": 200,
        },
    }
    if temp_raw in ("0", "0.0"):
        transcribe_kwargs["temperature"] = 0.0

    try:
        if not model_ready.wait(timeout=15):
            return jsonify({"error": "Model still loading, try again in a moment"}), 503

        acquired = model_lock.acquire(timeout=15)
        if not acquired:
            return jsonify({"error": "Model is busy loading, try again shortly"}), 503
        try:
            if model is None:
                return (
                    jsonify({"error": "No model is loaded. Restart the server."}),
                    503,
                )

            segments, _ = model.transcribe(audio_samples, **transcribe_kwargs)
            # faster-whisper applies log_prob_threshold / no_speech_threshold during
            # decoding; filter known subtitle hallucination markers per segment.
            parts = []
            for seg in segments:
                cleaned = seg.text.strip()
                if cleaned and not is_hallucination(cleaned):
                    parts.append(cleaned)
            text = " ".join(parts)
        finally:
            model_lock.release()

        text = collapse_runaway_repeats(text)
        return jsonify({"text": text})
    except Exception as e:
        traceback.print_exc()
        return jsonify({"error": str(e)}), 500


class ExclusiveThreadedWSGIServer(ThreadedWSGIServer):
    """Threaded WSGI server using SO_EXCLUSIVEADDRUSE on Windows."""

    # Disable SO_REUSEADDR to prevent Windows dual-bind split-brain on the same port.
    allow_reuse_address = False

    def __init__(self, host, port, wsgi_app):
        self._bind_error = None
        try:
            super().__init__(host, port, wsgi_app)
        except SystemExit:
            # BaseWSGIServer.__init__ exits on bind OSError; re-raise for callers.
            if self._bind_error is not None:
                raise self._bind_error from None
            raise

    def server_bind(self):
        try:
            if sys.platform == "win32" and hasattr(socket, "SO_EXCLUSIVEADDRUSE"):
                self.socket.setsockopt(
                    socket.SOL_SOCKET,
                    socket.SO_EXCLUSIVEADDRUSE,
                    1,
                )
            super().server_bind()
        except OSError as exc:
            self._bind_error = exc
            raise

    def server_activate(self):
        try:
            super().server_activate()
        except OSError as exc:
            self._bind_error = exc
            raise


def create_http_server(host="127.0.0.1", port=SERVER_PORT, wsgi_app=app):
    """Create the exclusive-bind threaded HTTP server."""
    return ExclusiveThreadedWSGIServer(host, port, wsgi_app)


if __name__ == "__main__":
    print("\n" + "=" * 50)
    print("  Sottora Transcription Server (Batch)")
    print(f"  REST:      http://127.0.0.1:{SERVER_PORT}")
    print(f"  Models:    {MODELS_DIR}")
    print("  Ctrl+C to stop")
    print("=" * 50 + "\n")

    try:
        _http_server = create_http_server("127.0.0.1", SERVER_PORT, app)
    except OSError as e:
        print(
            f"ERROR: Could not bind to 127.0.0.1:{SERVER_PORT}: {e}",
            file=sys.stderr,
        )
        sys.exit(1)

    # Start model loading in background — HTTP server accepts /health immediately.
    loader_thread = threading.Thread(target=load_model_background, daemon=True)
    loader_thread.start()

    _http_server.serve_forever()
