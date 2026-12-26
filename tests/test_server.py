"""Unit tests for Sottora transcription server (server.py)."""

import io
import os
import socket
import struct
import sys
import threading
import unittest
import wave
from types import SimpleNamespace
from unittest import mock

# Ensure repo root is importable when running `unittest discover -s tests`.
ROOT_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
if ROOT_DIR not in sys.path:
    sys.path.insert(0, ROOT_DIR)

import server  # noqa: E402


def _make_wav_bytes(samples=None, sample_rate=16000):
    """Build an in-memory 16-bit mono PCM WAV buffer."""
    if samples is None:
        samples = [0] * 1600  # 0.1s of silence
    buf = io.BytesIO()
    with wave.open(buf, "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(sample_rate)
        wf.writeframes(struct.pack(f"<{len(samples)}h", *samples))
    return buf.getvalue()


class ServerTestBase(unittest.TestCase):
    """Save and restore module-level server state around each test."""

    def setUp(self):
        self._saved = {
            "model": server.model,
            "current_model_size": server.current_model_size,
            "DEVICE": server.DEVICE,
            "CUDA_AVAILABLE": server.CUDA_AVAILABLE,
            "AUTH_TOKEN": server.AUTH_TOKEN,
            "last_load_error": server.last_load_error,
            "model_ready": server.model_ready.is_set(),
            "model_loading": server.model_loading.is_set(),
            "download_status": dict(server.download_status),
            "_http_server": server._http_server,
        }
        server.AUTH_TOKEN = ""
        server.last_load_error = None
        server.model_loading.clear()
        server.model_ready.set()
        self.client = server.app.test_client()

    def tearDown(self):
        server.model = self._saved["model"]
        server.current_model_size = self._saved["current_model_size"]
        server.DEVICE = self._saved["DEVICE"]
        server.CUDA_AVAILABLE = self._saved["CUDA_AVAILABLE"]
        server.AUTH_TOKEN = self._saved["AUTH_TOKEN"]
        server.last_load_error = self._saved["last_load_error"]
        server._http_server = self._saved["_http_server"]
        if self._saved["model_ready"]:
            server.model_ready.set()
        else:
            server.model_ready.clear()
        if self._saved["model_loading"]:
            server.model_loading.set()
        else:
            server.model_loading.clear()
        with server.status_lock:
            server.download_status.clear()
            server.download_status.update(self._saved["download_status"])


class HealthEndpointTests(ServerTestBase):
    def test_health_loading_before_ready(self):
        server.model = None
        server.model_ready.clear()
        res = self.client.get("/health")
        self.assertEqual(res.status_code, 200)
        data = res.get_json()
        self.assertEqual(data["status"], "loading")
        self.assertIsNone(data["error"])

    def test_health_ok_when_model_loaded(self):
        server.model = object()
        server.current_model_size = "medium"
        server.DEVICE = "cpu"
        server.model_ready.set()
        server.model_loading.clear()
        res = self.client.get("/health")
        self.assertEqual(res.status_code, 200)
        data = res.get_json()
        self.assertEqual(data["status"], "ok")
        self.assertEqual(data["model"], "medium")
        self.assertEqual(data["device"], "cpu")
        self.assertIsNone(data["error"])

    def test_health_error_when_ready_and_no_model(self):
        server.model = None
        server.last_load_error = "network down"
        server.model_ready.set()
        server.model_loading.clear()
        res = self.client.get("/health")
        self.assertEqual(res.status_code, 200)
        data = res.get_json()
        self.assertEqual(data["status"], "error")
        self.assertEqual(data["error"], "network down")

    def test_health_stays_loading_during_hotswap(self):
        server.model = None
        server.last_load_error = "old error"
        server.model_ready.set()
        server.model_loading.set()
        res = self.client.get("/health")
        self.assertEqual(res.status_code, 200)
        data = res.get_json()
        self.assertEqual(data["status"], "loading")
        self.assertIsNone(data["error"])


class ModelLoadingTests(ServerTestBase):
    def test_rejects_invalid_model_and_device(self):
        res = self.client.post("/v1/models/load", json={"model": "evil/repo"})
        self.assertEqual(res.status_code, 400)

        res2 = self.client.post("/v1/models/load", json={"model": "", "device": "cpu"})
        self.assertEqual(res2.status_code, 400)

        res3 = self.client.post(
            "/v1/models/load",
            json={"model": "tiny", "device": "tpu"},
        )
        self.assertEqual(res3.status_code, 400)

    def test_does_not_claim_already_loaded_when_model_is_none(self):
        server.model = None
        server.current_model_size = "tiny"
        server.DEVICE = "cpu"
        fake_model = mock.MagicMock()

        with (
            mock.patch.object(
                server,
                "download_model_with_progress",
                return_value="/tmp/fake-tiny",
            ) as dl_mock,
            mock.patch.object(
                server,
                "_instantiate_and_warmup",
                return_value=fake_model,
            ) as init_mock,
        ):
            res = self.client.post(
                "/v1/models/load",
                json={"model": "tiny", "device": "cpu"},
            )

        self.assertEqual(res.status_code, 200)
        self.assertNotEqual(res.get_json()["message"], "Model already loaded")
        dl_mock.assert_called_once_with("tiny")
        init_mock.assert_called_once_with("/tmp/fake-tiny", "cpu")
        self.assertIs(server.model, fake_model)

    def test_returns_already_loaded_when_same_model_is_active(self):
        server.model = object()
        server.current_model_size = "tiny"
        server.DEVICE = "cpu"
        res = self.client.post(
            "/v1/models/load",
            json={"model": "tiny", "device": "cpu"},
        )
        self.assertEqual(res.status_code, 200)
        self.assertEqual(res.get_json()["message"], "Model already loaded")

    def test_concurrent_load_returns_409(self):
        server.load_in_progress.acquire()
        try:
            res = self.client.post(
                "/v1/models/load",
                json={"model": "tiny", "device": "cpu"},
            )
            self.assertEqual(res.status_code, 409)
            self.assertIn("выполняется", res.get_json()["error"])
        finally:
            server.load_in_progress.release()

    def test_failed_hotswap_restores_previous_model_offline(self):
        old_model = mock.MagicMock()
        restored_model = mock.MagicMock()
        server.model = old_model
        server.current_model_size = "tiny"
        server.DEVICE = "cpu"

        def fake_download(model_size, local_files_only=False):
            if model_size == "small":
                raise RuntimeError("download failed")
            self.assertTrue(local_files_only)
            return "/tmp/cached-tiny"

        with (
            mock.patch.object(
                server,
                "download_model_with_progress",
                side_effect=fake_download,
            ),
            mock.patch.object(
                server,
                "_instantiate_and_warmup",
                return_value=restored_model,
            ),
        ):
            res = self.client.post(
                "/v1/models/load",
                json={"model": "small", "device": "cpu"},
            )

        self.assertEqual(res.status_code, 500)
        self.assertIn("download failed", res.get_json()["error"])
        old_model.model.unload_model.assert_called_once()
        self.assertIs(server.model, restored_model)
        self.assertIsNone(server.last_load_error)

        health = self.client.get("/health").get_json()
        self.assertEqual(health["status"], "ok")
        self.assertEqual(health["model"], "tiny")
        self.assertIsNone(health["error"])

    def test_background_load_cuda_falls_back_to_cpu(self):
        server.model = None
        server.DEVICE = "cuda"
        server.model_ready.clear()
        cpu_model = mock.MagicMock()
        devices_tried = []

        def fake_init(path, device):
            devices_tried.append(device)
            if device == "cuda":
                raise RuntimeError("CUDA out of memory")
            return cpu_model

        with (
            mock.patch.object(
                server,
                "download_model_with_progress",
                return_value="/tmp/cached",
            ),
            mock.patch.object(server, "_instantiate_and_warmup", side_effect=fake_init),
        ):
            server.load_model_background()

        self.assertEqual(devices_tried, ["cuda", "cpu"])
        self.assertEqual(server.DEVICE, "cpu")
        self.assertIs(server.model, cpu_model)
        self.assertIsNone(server.last_load_error)
        self.assertTrue(server.model_ready.is_set())

    def test_background_load_does_not_print_loaded_on_failure(self):
        server.model = None
        server.DEVICE = "cpu"
        server.model_ready.clear()
        out = io.StringIO()

        with (
            mock.patch.object(
                server,
                "download_model_with_progress",
                side_effect=RuntimeError("offline"),
            ),
            mock.patch("sys.stdout", out),
            mock.patch("traceback.print_exc"),
        ):
            server.load_model_background()

        self.assertNotIn("Model loaded in", out.getvalue())
        self.assertIsNone(server.model)
        self.assertEqual(server.last_load_error, "offline")

    def test_background_load_does_not_overwrite_manual_model(self):
        manual_model = mock.MagicMock()
        server.model = manual_model
        server.model_ready.clear()

        with mock.patch.object(server, "download_model_with_progress") as dl_mock:
            server.load_model_background()

        dl_mock.assert_not_called()
        self.assertIs(server.model, manual_model)
        self.assertTrue(server.model_ready.is_set())


class SecurityTests(ServerTestBase):
    def test_max_content_length_configured(self):
        self.assertEqual(server.app.config["MAX_CONTENT_LENGTH"], 64 * 1024 * 1024)

    def test_token_authentication(self):
        server.model = object()
        server.AUTH_TOKEN = "sottora-secret-token"

        res_missing = self.client.get("/health")
        self.assertEqual(res_missing.status_code, 401)

        res_wrong = self.client.get("/health", headers={"X-Sottora-Token": "wrong"})
        self.assertEqual(res_wrong.status_code, 401)

        res_ok = self.client.get(
            "/health",
            headers={"X-Sottora-Token": "sottora-secret-token"},
        )
        self.assertEqual(res_ok.status_code, 200)
        self.assertEqual(res_ok.get_json()["status"], "ok")

    def test_host_header_validation_blocks_dns_rebinding(self):
        server.model = object()

        for bad_host in (
            "evil.com",
            "evil.com:41215",
            "localhost.evil.com",
            "127.0.0.1.evil.com:41215",
        ):
            res = self.client.get("/health", headers={"Host": bad_host})
            self.assertEqual(res.status_code, 403, f"Host {bad_host} must be 403")

        for good_host in ("127.0.0.1:41215", "127.0.0.1", "localhost:41215"):
            res = self.client.get("/health", headers={"Host": good_host})
            self.assertEqual(res.status_code, 200, f"Host {good_host} must be 200")


class ProgressTqdmTests(ServerTestBase):
    def test_tracks_progress_when_disabled_and_total_grows(self):
        server._reset_download_status("medium", stage="loading")
        out = io.StringIO()
        err = io.StringIO()

        with mock.patch("sys.stdout", out), mock.patch("sys.stderr", err):
            bar = server._ProgressTqdm(
                desc="Downloading (incomplete total...)",
                disable=True,
                total=0,
                initial=0,
                unit="B",
                name="huggingface_hub.snapshot_download",
            )
            # Total grows dynamically after __init__ (huggingface_hub _AggregatedTqdm).
            bar.total += 10 * 1024 * 1024
            bar.refresh()
            bar.update(5 * 1024 * 1024)

        self.assertEqual(out.getvalue(), "")
        self.assertEqual(err.getvalue(), "")
        with server.status_lock:
            snap = dict(server.download_status)
        self.assertTrue(snap["active"])
        self.assertEqual(snap["stage"], "downloading")
        self.assertEqual(snap["total_mb"], 10.0)
        self.assertEqual(snap["downloaded_mb"], 5.0)
        self.assertEqual(snap["percentage"], 50)
        self.assertGreater(snap["speed_kb_s"], 0.0)
        self.assertIn("Осталось:", snap["eta"])

    def test_file_count_iterable_bar_does_not_overwrite_byte_progress(self):
        server._reset_download_status("medium", stage="loading")
        byte_bar = server._ProgressTqdm(total=20 * 1024 * 1024, unit="B", disable=True)
        byte_bar.update(10 * 1024 * 1024)

        items = list(server._ProgressTqdm(["a", "b", "c"], desc="Fetching 3 files"))
        self.assertEqual(items, ["a", "b", "c"])
        with server.status_lock:
            self.assertEqual(server.download_status["total_mb"], 20.0)
            self.assertEqual(server.download_status["percentage"], 50)


class TextAndPromptTests(unittest.TestCase):
    def test_build_whisper_prompt_languages(self):
        self.assertIsNone(server.build_whisper_prompt("", "ru"))
        self.assertIsNone(server.build_whisper_prompt(" , \n ", "en"))

        ru = server.build_whisper_prompt("Сбербанк, Тинькофф", "ru")
        self.assertIn("В тексте могут встречаться следующие термины:", ru)
        self.assertIn("Сбербанк, Тинькофф", ru)

        en = server.build_whisper_prompt("Kubernetes, Docker", "en")
        self.assertIn("The following terms may appear:", en)
        self.assertIn("Kubernetes, Docker", en)

        uk = server.build_whisper_prompt("Київ, Sottora", "uk")
        self.assertIn("У тексті можуть зустрічатися такі терміни:", uk)

        de = server.build_whisper_prompt("München, Sottora", "de")
        self.assertIn("Im Text können folgende Begriffe vorkommen:", de)

    def test_build_whisper_prompt_auto_cyrillic_vs_latin(self):
        auto_cyr = server.build_whisper_prompt("Сбербанк, Госуслуги", "auto")
        self.assertIn("В тексте могут встречаться следующие термины:", auto_cyr)

        auto_lat = server.build_whisper_prompt("FastAPI, PostgreSQL", "auto")
        self.assertIn("The following terms may appear:", auto_lat)

    def test_is_hallucination(self):
        self.assertTrue(server.is_hallucination("Продолжение следует..."))
        self.assertTrue(server.is_hallucination("Субтитры сделал DimaTorzok"))
        self.assertTrue(server.is_hallucination("Thanks for watching!"))
        self.assertFalse(server.is_hallucination("Привет, как дела?"))
        self.assertFalse(
            server.is_hallucination(
                "Я написал, что продолжение следует, в конце длинного письма коллегам"
            )
        )

    def test_collapse_runaway_repeats_including_hyphenated(self):
        self.assertEqual(server.collapse_runaway_repeats("да да да да"), "да")
        self.assertEqual(server.collapse_runaway_repeats("ну да да да."), "ну да.")
        self.assertEqual(
            server.collapse_runaway_repeats("Да да ДА, хорошо"),
            "Да, хорошо",
        )
        self.assertEqual(server.collapse_runaway_repeats("да да"), "да да")
        self.assertEqual(server.collapse_runaway_repeats("да, да, да"), "да, да, да")
        self.assertEqual(
            server.collapse_runaway_repeats("кто-то кто-то кто-то"),
            "кто-то",
        )
        self.assertEqual(
            server.collapse_runaway_repeats("по-моему по-моему по-моему."),
            "по-моему.",
        )
        self.assertEqual(
            server.collapse_runaway_repeats("кто-то кто-то"),
            "кто-то кто-то",
        )
        self.assertEqual(
            server.collapse_runaway_repeats("какой-то то то"),
            "какой-то то то",
        )


class CudaAndComputeTypeTests(unittest.TestCase):
    def test_pick_compute_type_cpu_always_float32(self):
        self.assertEqual(server.pick_compute_type("cpu"), "float32")

    def test_pick_compute_type_cuda_respects_supported_types(self):
        with mock.patch.object(
            server.ctranslate2,
            "get_supported_compute_types",
            return_value={"float16", "float32"},
        ):
            self.assertEqual(server.pick_compute_type("cuda"), "float16")

        with mock.patch.object(
            server.ctranslate2,
            "get_supported_compute_types",
            return_value={"float32", "int8"},
        ):
            self.assertEqual(server.pick_compute_type("cuda"), "float32")

    def test_frozen_cuda_check_searches_only_meipass(self):
        seen_paths = []

        def fake_windll(path):
            seen_paths.append(path)
            raise OSError("missing")

        with (
            mock.patch.object(sys, "_MEIPASS", r"C:\fake\_internal", create=True),
            mock.patch.object(server.ctypes, "WinDLL", side_effect=fake_windll),
        ):
            self.assertFalse(server._can_load_cuda_libs())

        self.assertEqual(
            seen_paths,
            [os.path.join(r"C:\fake\_internal", "cublas64_12.dll")],
        )


class TranscriptionAndShutdownTests(ServerTestBase):
    def test_transcribe_validation_and_filtering(self):
        res_no_file = self.client.post("/v1/audio/transcriptions")
        self.assertEqual(res_no_file.status_code, 400)

        res_bad_task = self.client.post(
            "/v1/audio/transcriptions",
            data={"file": (io.BytesIO(b"123"), "a.wav"), "task": "bogus"},
        )
        self.assertEqual(res_bad_task.status_code, 400)

        res_empty = self.client.post(
            "/v1/audio/transcriptions",
            data={"file": (io.BytesIO(b""), "a.wav")},
        )
        self.assertEqual(res_empty.status_code, 400)

        res_bad_audio = self.client.post(
            "/v1/audio/transcriptions",
            data={"file": (io.BytesIO(b"not valid audio"), "a.wav")},
        )
        self.assertEqual(res_bad_audio.status_code, 400)

        fake_model = mock.MagicMock()
        fake_model.transcribe.return_value = (
            [
                SimpleNamespace(text=" Привет кто-то кто-то кто-то "),
                SimpleNamespace(text=" Продолжение следует... "),
            ],
            None,
        )
        server.model = fake_model

        wav_bytes = _make_wav_bytes()
        res_ok = self.client.post(
            "/v1/audio/transcriptions",
            data={
                "file": (io.BytesIO(wav_bytes), "rec.wav"),
                "language": "ru",
                "temperature": "0",
            },
        )
        self.assertEqual(res_ok.status_code, 200)
        self.assertEqual(res_ok.get_json()["text"], "Привет кто-то")
        _, kwargs = fake_model.transcribe.call_args
        self.assertEqual(kwargs["temperature"], 0.0)
        self.assertEqual(kwargs["beam_size"], 3)
        self.assertFalse(kwargs["condition_on_previous_text"])
        self.assertEqual(kwargs["repetition_penalty"], 1.1)
        self.assertEqual(kwargs["log_prob_threshold"], -1.0)
        self.assertTrue(kwargs["word_timestamps"])
        self.assertEqual(kwargs["hallucination_silence_threshold"], 1)

    def test_transcribe_returns_503_when_model_lock_busy(self):
        fake_lock = mock.MagicMock()
        fake_lock.acquire.return_value = False
        wav_bytes = _make_wav_bytes()

        with mock.patch.object(server, "model_lock", fake_lock):
            res = self.client.post(
                "/v1/audio/transcriptions",
                data={"file": (io.BytesIO(wav_bytes), "rec.wav")},
            )

        self.assertEqual(res.status_code, 503)
        fake_lock.acquire.assert_called_once_with(timeout=15)

    def test_warmup_model_initializes_vad_and_propagates_errors(self):
        fake_model = mock.MagicMock()
        fake_model.transcribe.return_value = (iter([]), None)
        with mock.patch.object(server, "get_vad_model") as vad_mock:
            server.warmup_model(fake_model)

        vad_mock.assert_called_once()
        args, kwargs = fake_model.transcribe.call_args
        self.assertEqual(len(args[0]), 8000)
        self.assertFalse(kwargs["vad_filter"])
        self.assertEqual(kwargs["beam_size"], 1)
        self.assertEqual(kwargs["max_new_tokens"], 1)

        fake_model.transcribe.side_effect = RuntimeError("cuBLAS error")
        with (
            mock.patch.object(server, "get_vad_model"),
            self.assertRaises(RuntimeError),
        ):
            server.warmup_model(fake_model)

    def test_shutdown_endpoint_calls_server_shutdown(self):
        stopped = threading.Event()

        class DummyServer:
            def shutdown(self):
                stopped.set()

        server._http_server = DummyServer()
        res = self.client.post("/shutdown")
        self.assertEqual(res.status_code, 200)
        self.assertEqual(res.get_json(), {"status": "shutting_down"})
        self.assertTrue(stopped.wait(timeout=2.0))


class ExclusiveBindTests(unittest.TestCase):
    @unittest.skipUnless(sys.platform == "win32", "Windows SO_EXCLUSIVEADDRUSE test")
    def test_exclusive_port_bind_blocks_duplicate_bind(self):
        srv1 = server.create_http_server("127.0.0.1", 0, server.app)
        try:
            port = srv1.port
            with self.assertRaises(OSError):
                server.create_http_server("127.0.0.1", port, server.app)

            # Even a socket requesting SO_REUSEADDR must be rejected on Windows.
            probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                with self.assertRaises(OSError):
                    probe.bind(("127.0.0.1", port))
            finally:
                probe.close()
        finally:
            srv1.server_close()


if __name__ == "__main__":
    unittest.main()
