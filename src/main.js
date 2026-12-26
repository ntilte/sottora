// Sottora — Frontend Entry Point (module wiring, Tauri event registration, startup init).

import { State, appState, setNamedTimer } from './js/state.js';
import * as api from './js/tauri-api.js';
import { initCanvas, setAudioLevel } from './js/canvas-renderer.js';
import {
  initWindowCtrl,
  enterDormant,
  showWindow,
  toggleSettings,
  setSettingsOpen,
} from './js/window-ctrl.js';
import {
  initServerHealth,
  startBgPoll,
  markServerOffline,
  setStatus,
  setGroqLimits,
  showGroqStatus,
} from './js/server-health.js';
import { initDictionary, clearFilter } from './js/dictionary.js';
import { initHotkeyRecorder } from './js/hotkey-recorder.js';
import {
  initSettings,
  loadSettings,
  autoSaveToggles,
  renderEngineUi,
  refreshEngine,
  updateModelOptionsLabels,
  checkSelectedModelStatus,
  refreshInputDevices,
} from './js/settings.js';
import {
  initRecording,
  setState,
  handleHotkey,
  abortRecordingLogic,
  handleAudioError,
  handleTrayHide,
  updateRecordButtonHotkey,
} from './js/recording.js';

document.addEventListener('DOMContentLoaded', () => {
  initCanvas();

  initWindowCtrl({
    onSettingsOpen: () => {
      updateModelOptionsLabels().catch((e) => console.error(e));
      checkSelectedModelStatus().catch((e) => console.error(e));
      refreshInputDevices().catch((e) => console.error(e));
      startBgPoll();
    },
    onSettingsClose: () => {
      clearFilter();
    },
  });

  initServerHealth({ onEngineUiSync: renderEngineUi });
  initDictionary({ onChanged: autoSaveToggles });
  initHotkeyRecorder({ onHotkeyChanged: updateRecordButtonHotkey });
  initSettings({ onHotkeyChanged: updateRecordButtonHotkey });
  initRecording();

  const btnSettings = document.getElementById('btnSettings');
  if (btnSettings) {
    btnSettings.addEventListener('click', (e) => {
      e.preventDefault();
      e.stopPropagation();
      if (appState.currentState === State.RECORDING || appState.currentState === State.TRANSCRIBING) {
        return;
      }
      toggleSettings();
    });
  }

  // --- Single Registration Point for All Tauri Backend Events ---
  api.listen('tray-show', () => {
    showWindow();
  });

  api.listen('tray-hide', () => {
    handleTrayHide();
  });

  api.listen('hotkey-pressed', () => {
    handleHotkey();
  });

  api.listen('abort-pressed', () => {
    if (appState.currentState === State.RECORDING) {
      abortRecordingLogic();
    }
  });

  api.listen('restart-server', () => {
    appState.serverFatalError = null;
    appState.fatalDialogShown = false;
    setStatus('loading', 'Перезапуск сервера...');
    markServerOffline();
  });

  api.listen('groq-limits', (event) => {
    setGroqLimits(event.payload);
    showGroqStatus();
  });

  api.listen('engine-changed', async () => {
    appState.serverOnline = false;
    await refreshEngine();
    startBgPoll();
  });

  api.listen('open-settings', async () => {
    if (appState.currentState === State.RECORDING || appState.currentState === State.TRANSCRIBING) {
      return;
    }
    await showWindow();
    await setSettingsOpen(true);
  });

  api.listen('audio-level', (event) => {
    if (appState.currentState === State.RECORDING) {
      setAudioLevel(event.payload);
    }
  });

  api.listen('audio-error', (event) => {
    handleAudioError(event.payload);
  });

  // --- Startup ---
  setState(State.IDLE);
  loadSettings();
  startBgPoll();

  (async () => {
    let startHidden = false;
    try {
      startHidden = Boolean(await api.invoke('start_hidden'));
    } catch {
      startHidden = false;
    }

    if (startHidden) {
      enterDormant();
    } else {
      setNamedTimer('startupShow', () => {
        showWindow().catch(() => {});
      }, 100);
    }
  })();
});
