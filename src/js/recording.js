// Recording state machine, hotkey orchestration, abort, and audio-error recovery.

import {
  State,
  SILENT_CLIP,
  DEFAULT_HOTKEY,
  appState,
  setNamedTimer,
  clearNamedTimer,
} from './state.js';
import * as api from './tauri-api.js';
import { requestRender, resetAudioLevel } from './canvas-renderer.js';
import { showWindow, hideWindow, setSettingsOpen } from './window-ctrl.js';
import {
  fetchEngineStatus,
  startBgPoll,
  markServerOffline,
  showFatalDialog,
  getFatalShortLabel,
} from './server-health.js';

let stateIdle = null;
let stateRecording = null;
let stateTranscribing = null;
let stateError = null;
let errorText = null;
let windowControls = null;
let btnRecordManual = null;
let btnRecordManualText = null;
let btnClose = null;

let lastHotkeyTime = 0;
let hotkeyBusy = false;

export function updateRecordButtonHotkey(hotkey) {
  if (btnRecordManualText) {
    btnRecordManualText.textContent = `Нажмите ${hotkey || DEFAULT_HOTKEY} для записи`;
  }
}

export function setState(newState, data = {}) {
  appState.currentState = newState;
  clearNamedTimer('autoHide');

  [stateIdle, stateRecording, stateTranscribing, stateError].forEach((el) => {
    if (el) el.classList.add('hidden');
  });

  if (windowControls) {
    const hideControls = newState === State.RECORDING || newState === State.TRANSCRIBING;
    windowControls.classList.toggle('hidden', hideControls);
  }

  switch (newState) {
    case State.IDLE:
      if (stateIdle) stateIdle.classList.remove('hidden');
      break;
    case State.RECORDING:
      if (stateRecording) stateRecording.classList.remove('hidden');
      break;
    case State.TRANSCRIBING:
      if (stateTranscribing) stateTranscribing.classList.remove('hidden');
      resetAudioLevel();
      break;
    case State.ERROR: {
      if (stateError) {
        stateError.classList.remove('hidden');
        stateError.classList.toggle('soft', Boolean(data.soft));
      }
      const msg = data.message || 'Неизвестная ошибка';
      if (errorText) {
        errorText.textContent = msg;
        errorText.title = msg;
      }
      const duration = data.durationMs ?? (data.soft ? 1500 : 3000);
      setNamedTimer('autoHide', () => {
        if (!appState.settingsOpen) {
          hideWindow();
        }
        setState(State.IDLE);
      }, duration);
      break;
    }
  }

  requestRender();
}

async function showErrorNotice(message, opts = {}) {
  if (!appState.panelVisible) {
    await showWindow();
  }
  setState(State.ERROR, { message, ...opts });
}

export async function abortRecordingLogic() {
  if (appState.currentState !== State.RECORDING) return;

  // Transition out of RECORDING synchronously so rapid Escape/hotkey cannot invoke stop_recording.
  appState.currentState = State.IDLE;
  resetAudioLevel();

  try {
    await api.invoke('abort_recording');
  } catch (err) {
    console.error('[Sottora] abort_recording ERR:', err);
  }

  await hideWindow();
  if (appState.currentState === State.IDLE) {
    setState(State.IDLE);
  }
}

export async function handleAudioError(payload) {
  const message = typeof payload === 'string' && payload.trim()
    ? payload.trim()
    : 'Ошибка микрофона';
  console.error('[Sottora] audio-error:', message);

  if (appState.currentState === State.RECORDING) {
    // Transition out of RECORDING immediately to block stop_recording races.
    appState.currentState = State.ERROR;
    resetAudioLevel();
    await api.invoke('abort_recording').catch(() => {});
    await showErrorNotice(message);
  }
}

export async function handleTrayHide() {
  if (appState.currentState === State.TRANSCRIBING) return;
  if (appState.currentState === State.RECORDING) {
    await abortRecordingLogic();
    return;
  }
  await hideWindow();
  setState(State.IDLE);
}

export async function handleHotkey() {
  if (hotkeyBusy) return;
  if (appState.currentState === State.TRANSCRIBING) return;

  const now = Date.now();
  if (now - lastHotkeyTime < 500) return;
  lastHotkeyTime = now;

  hotkeyBusy = true;
  try {
    switch (appState.currentState) {
      case State.IDLE:
        await startRecordingFlow();
        break;
      case State.RECORDING:
        await stopRecordingFlow();
        break;
      case State.ERROR:
        await hideWindow();
        setState(State.IDLE);
        break;
    }
  } finally {
    hotkeyBusy = false;
  }
}

async function startRecordingFlow() {
  // Verify backend readiness BEFORE closing settings so errors keep settings accessible.
  if (!appState.serverOnline) {
    try {
      appState.serverOnline = Boolean(await api.invoke('check_server'));
    } catch {
      appState.serverOnline = false;
    }
  }

  if (!appState.serverOnline) {
    await fetchEngineStatus();

    if (appState.engineStatus.engine === 'groq') {
      await showErrorNotice('Укажите API-ключ Groq в настройках');
      return;
    }
    if (!appState.engineStatus.local_loaded) {
      await showErrorNotice('Модель выгружена (трей → Загрузить)');
      return;
    }

    try {
      const fatal = await api.invoke('get_server_error');
      if (fatal) appState.serverFatalError = fatal;
    } catch {
      // Ignore if backend has no error stored.
    }

    if (appState.serverFatalError) {
      await showErrorNotice(getFatalShortLabel(appState.serverFatalError));
      showFatalDialog();
      return;
    }

    console.warn('[Sottora] Refused recording: Server offline.');
    startBgPoll();

    let msg = 'Сервер ещё запускается';
    const progress = await api.getLoadProgress();
    if (progress?.active && progress.stage === 'downloading') {
      msg = `Скачивание модели ${progress.model} (${progress.percentage ?? 0}%)`;
    } else if (progress?.active && progress.stage === 'loading') {
      msg = `Загрузка модели ${progress.model} в память`;
    }
    await showErrorNotice(msg);
    return;
  }

  if (appState.settingsOpen) {
    await setSettingsOpen(false);
  }
  await showWindow();

  setState(State.RECORDING);
  try {
    await api.invoke('start_recording');
  } catch (e) {
    console.error(`[Sottora] start_recording ERR: ${e}`);
    await api.invoke('abort_recording').catch(() => {});
    setState(State.ERROR, { message: `Mic: ${e}` });
  }
}

async function stopRecordingFlow() {
  setState(State.TRANSCRIBING);
  try {
    const result = await api.invoke('stop_recording');
    const s = await api.invoke('get_settings');

    if (s.auto_copy && result) {
      await api.invoke('copy_to_clipboard', { text: result });
    }

    resetAudioLevel();
    await hideWindow();
    setState(State.IDLE);

    if (result && result.trim().length > 0 && s.auto_type) {
      // Brief pause after OS window hides so foreground focus settles on the target app.
      setNamedTimer('typeText', async () => {
        try {
          const outcome = await api.invoke('type_text', {
            text: result,
            pressEnter: s.auto_enter,
          });
          if (outcome === 'clipboard_fallback' && appState.currentState === State.IDLE) {
            await showWindow();
            setState(State.ERROR, {
              message: 'Скопировано в буфер (окно от администратора)',
              soft: true,
              durationMs: 2500,
            });
          }
        } catch (e) {
          console.error(`[Sottora] type_text ERR: ${e}`);
        }
      }, 60);
    }
  } catch (e) {
    const msg = String(e);
    if (msg === SILENT_CLIP) {
      setState(State.ERROR, { message: SILENT_CLIP, soft: true });
      return;
    }
    console.error(`[Sottora] stop_recording ERR: ${e}`);
    if (/not running|offline|network error|connect|сервер не запущен|сервер не отвечает|ошибка связи с сервером/i.test(msg)) {
      markServerOffline();
    }
    setState(State.ERROR, { message: msg });
  }
}

export function initRecording() {
  stateIdle = document.getElementById('stateIdle');
  stateRecording = document.getElementById('stateRecording');
  stateTranscribing = document.getElementById('stateTranscribing');
  stateError = document.getElementById('stateError');
  errorText = document.getElementById('errorText');
  windowControls = document.querySelector('.window-controls');
  btnRecordManual = document.getElementById('btnRecordManual');
  btnRecordManualText = document.getElementById('btnRecordManualText');
  btnClose = document.getElementById('btnClose');

  if (btnRecordManual) {
    btnRecordManual.addEventListener('click', (e) => {
      e.preventDefault();
      handleHotkey();
    });
  }

  if (btnClose) {
    btnClose.addEventListener('click', async (e) => {
      e.preventDefault();
      e.stopPropagation();
      if (appState.currentState === State.TRANSCRIBING) return;
      if (appState.currentState === State.RECORDING) {
        await abortRecordingLogic();
        return;
      }
      await hideWindow();
      setState(State.IDLE);
    });
  }

  // Fallback DOM Escape listener when the Sottora window has focus.
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && appState.currentState === State.RECORDING) {
      e.preventDefault();
      abortRecordingLogic();
    }
  });
}
