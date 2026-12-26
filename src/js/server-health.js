// Server health polling, CUDA detection, fatal-error classification, and Groq quota tracking.

import { appState, setNamedTimer, clearNamedTimer } from './state.js';
import * as api from './tauri-api.js';

let serverStatusDot = null;
let serverStatusText = null;
let onEngineUiSyncCb = null;

// Epoch guard discards stale async poll results after engine switch or restart.
let pollActive = false;
let pollSeq = 0;

export function initServerHealth({ onEngineUiSync } = {}) {
  serverStatusDot = document.getElementById('serverStatusDot');
  serverStatusText = document.getElementById('serverStatusText');
  onEngineUiSyncCb = onEngineUiSync || null;
}

function syncEngineUi() {
  onEngineUiSyncCb?.();
}

export function setStatus(cls, text) {
  if (serverStatusDot) {
    serverStatusDot.className = `status-dot ${cls}`;
  }
  if (serverStatusText) {
    serverStatusText.textContent = text;
  }
}

export function getFatalShortLabel(fatalMsg) {
  const msg = String(fatalMsg || '');
  if (/не найден компонент|server\.exe/i.test(msg)) return 'Компонент не найден';
  if (/не удалось выделить.*порт|tcp-порт/i.test(msg)) return 'Ошибка локального порта';
  if (/не удалось запустить/i.test(msg)) return 'Ошибка запуска сервера';
  if (/неожиданно завершился/i.test(msg)) return 'Сервер аварийно завершился';
  if (/не удалось загрузить модель/i.test(msg)) return 'Ошибка модели';
  return 'Ошибка сервера';
}

export async function showFatalDialog() {
  if (appState.fatalDialogShown || !appState.serverFatalError) return;
  appState.fatalDialogShown = true;
  await api.messageDialog(appState.serverFatalError, {
    title: 'Sottora не может работать',
    kind: 'error',
  });
}

export async function fetchEngineStatus() {
  try {
    appState.engineStatus = await api.invoke('get_engine_status');
  } catch {
    // Keep last known status when IPC fails transiently.
  }
  return appState.engineStatus;
}

function applyCudaAvailability(available) {
  appState.cudaAvailable = available;
  const toggle = document.getElementById('settingDevice');
  if (!toggle) return;

  if (!appState.isDownloading) {
    toggle.disabled = !available;
  }
  const row = toggle.closest('.setting-row');
  if (row) {
    row.classList.toggle('setting-disabled', !available);
    const label = row.querySelector('.setting-label');
    if (label) {
      label.title = available
        ? 'Использовать видеокарту NVIDIA — заметно быстрее и точнее'
        : 'Недоступно: нужна видеокарта NVIDIA и CUDA-сборка приложения';
    }
  }
  if (!available && toggle.checked) {
    toggle.checked = false;
  }
}

export async function refreshCudaAvailability() {
  const health = await api.getServerHealth();
  if (!health) return;
  applyCudaAvailability(health.cuda_available !== false);
}

// --- Groq quota helpers ---

function formatWait(seconds) {
  const s = Math.max(1, Math.round(seconds));
  if (s < 90) return `${s} с`;
  if (s < 90 * 60) return `${Math.round(s / 60)} мин`;
  return `${Math.round(s / 3600)} ч`;
}

// Estimate continuously refilling quota from last snapshot with strict bounds clamping.
export function quotaNow(limit, remaining, resetSecs, capturedAt) {
  if (limit == null || remaining == null || limit <= 0) return null;
  const elapsed = (capturedAt != null && capturedAt > 0)
    ? Math.max(0, Date.now() / 1000 - capturedAt)
    : 0;
  let now = remaining;
  if (resetSecs != null && resetSecs > 0) {
    const progress = Math.min(1, Math.max(0, elapsed / resetSecs));
    now = remaining + (limit - remaining) * progress;
  }
  const clampedNow = Math.min(limit, Math.max(0, Math.floor(now)));
  const untilFull = resetSecs == null ? null : Math.max(0, resetSecs - elapsed);
  return { limit, now: clampedNow, untilFull };
}

function groqQuotas() {
  const l = appState.groqLimits;
  if (!l) return { requests: null, audio: null };
  return {
    requests: quotaNow(l.limit_requests, l.remaining_requests, l.reset_requests_secs, l.captured_at),
    audio: quotaNow(l.limit_audio_seconds, l.remaining_audio_seconds, l.reset_audio_secs, l.captured_at),
  };
}

const isLow = (q) => q && q.now <= q.limit * 0.1;

export function formatGroqLimits() {
  const { requests, audio } = groqQuotas();
  if (!requests && !audio) return 'лимиты — после первой диктовки';
  const n = (v) => v.toLocaleString('ru-RU');
  const parts = [];
  if (requests) parts.push(`запросы ${n(requests.now)}/${n(requests.limit)}`);
  if (audio) parts.push(`аудио ${Math.floor(audio.now / 60)}/${Math.floor(audio.limit / 60)} мин/ч`);
  const tight = [requests, audio].filter((q) => isLow(q) && q.untilFull != null && q.untilFull > 0);
  if (tight.length) {
    parts.push(`восстановится через ${formatWait(Math.max(...tight.map((q) => q.untilFull)))}`);
  }
  return parts.join(' · ');
}

export function setGroqLimits(limits) {
  appState.groqLimits = limits || null;
}

export function showGroqStatus() {
  if (!appState.settingsOpen || appState.engineStatus.engine !== 'groq') return;
  if (!appState.engineStatus.has_groq_key) {
    setStatus('offline', 'Нет API-ключа Groq');
    return;
  }
  const { requests, audio } = groqQuotas();
  setStatus(isLow(requests) || isLow(audio) ? 'loading' : 'online', `Groq · ${formatGroqLimits()}`);
}

// --- Single-flight health polling ---

export function stopBgPoll() {
  pollActive = false;
  pollSeq += 1;
  clearNamedTimer('serverPoll');
}

export function startBgPoll() {
  stopBgPoll();
  pollActive = true;
  const seq = pollSeq;
  void runPollLoop(seq);
}

export function markServerOffline() {
  appState.serverOnline = false;
  console.warn('[Sottora] Server marked offline — resuming health polling');
  startBgPoll();
}

async function runPollLoop(seq) {
  const shouldContinue = await pollServerOnce(seq);
  if (seq !== pollSeq || !pollActive || !shouldContinue) return;
  setNamedTimer('serverPoll', () => {
    if (seq !== pollSeq || !pollActive) return;
    void runPollLoop(seq);
  }, 3000);
}

export async function pollServerOnce(seq = pollSeq) {
  await fetchEngineStatus();
  if (seq !== pollSeq) return false;

  if (appState.engineStatus.engine === 'groq') {
    appState.serverOnline = Boolean(appState.engineStatus.has_groq_key);
    appState.serverFatalError = null;
    showGroqStatus();
    syncEngineUi();
    return false;
  }

  if (!appState.engineStatus.local_loaded) {
    appState.serverOnline = false;
    appState.serverFatalError = null;
    if (appState.settingsOpen) setStatus('offline', 'Модель выгружена');
    syncEngineUi();
    return false;
  }

  // Call check_server FIRST so Rust detects an exited child and records server_error immediately.
  let ok = false;
  let checkFailed = false;
  try {
    ok = Boolean(await api.invoke('check_server'));
  } catch (e) {
    console.error(`[Sottora] check_server ERR: ${e}`);
    checkFailed = true;
  }
  if (seq !== pollSeq) return false;

  if (ok) {
    appState.serverOnline = true;
    appState.serverFatalError = null;
    appState.fatalDialogShown = false;
    if (appState.settingsOpen) setStatus('online', 'Онлайн');
    await refreshCudaAvailability();
    if (seq !== pollSeq) return false;
    syncEngineUi();
    return false;
  }

  appState.serverOnline = false;

  try {
    const fatal = await api.invoke('get_server_error');
    if (seq !== pollSeq) return false;
    if (fatal) {
      appState.serverFatalError = fatal;
      setStatus('offline', getFatalShortLabel(fatal));
      syncEngineUi();
      showFatalDialog();
      return false;
    }
    appState.serverFatalError = null;
    appState.fatalDialogShown = false;
  } catch {
    // Backend may not report an error string yet.
  }

  if (checkFailed) {
    if (appState.settingsOpen) setStatus('offline', 'Нет ответа');
    syncEngineUi();
    return true;
  }

  // Check health over IPC for model-load fatal errors and CUDA status.
  const health = await api.getServerHealth();
  if (seq !== pollSeq) return false;

  if (health) {
    if (typeof health.cuda_available === 'boolean') {
      applyCudaAvailability(health.cuda_available);
    }
    if (health.status === 'error') {
      appState.serverFatalError =
        'Не удалось загрузить модель распознавания.\n\n' +
        (health.error || 'Причина неизвестна.') +
        '\n\nПроверьте подключение к интернету — модель скачивается при первом запуске.';
      setStatus('offline', 'Ошибка модели');
      syncEngineUi();
      showFatalDialog();
      return false;
    }
  }

  syncEngineUi();

  if (!appState.settingsOpen) return true;

  const progress = await api.getLoadProgress();
  if (seq !== pollSeq) return false;

  if (progress?.active && progress.stage === 'downloading') {
    const pct = progress.percentage ?? 0;
    const speed = progress.speed_kb_s ? ` • ${progress.speed_kb_s} КБ/с` : '';
    const eta = progress.eta ? ` • ${progress.eta}` : '';
    setStatus('loading', `Скачивание ${progress.model} (${pct}%)${speed}${eta}`);
  } else if (progress?.active && progress.stage === 'loading') {
    setStatus('loading', `Загрузка ${progress.model} в память...`);
  } else if (progress?.active) {
    setStatus('loading', `Подготовка ${progress.model}...`);
  } else {
    setStatus('loading', 'Загрузка модели...');
  }

  return true;
}
