// ========================================
// Sottora — Main Controller
// ========================================

const State = {
  IDLE: 'idle',
  RECORDING: 'recording',
  TRANSCRIBING: 'transcribing',
  DONE: 'done',
  ERROR: 'error',
};

let currentState = State.IDLE;
let autoHideTimer = null;
let settingsOpen = false;
let currentPort = 41215;
// Must match speech::SILENT_CLIP in the Rust backend.
const SILENT_CLIP = 'Тишина — запись не отправлена';

document.addEventListener('DOMContentLoaded', () => {
  // DOM
  const panel = document.getElementById('panel');
  const btnClose = document.getElementById('btnClose');
  const btnSettings = document.getElementById('btnSettings');
  const mainView = document.getElementById('mainView');
  const settingsView = document.getElementById('settingsView');

  const stateIdle = document.getElementById('stateIdle');
  const stateRecording = document.getElementById('stateRecording');
  const stateTranscribing = document.getElementById('stateTranscribing');
  const stateError = document.getElementById('stateError');

  const errorText = document.getElementById('errorText');

  // Settings DOM
  const settingLang = document.getElementById('settingLang');
  const settingModel = document.getElementById('settingModel');
  const serverStatus = document.getElementById('serverStatus');

  const settingHotkey = document.getElementById('settingHotkey');
  const btnSaveSettings = document.getElementById('btnSaveSettings');
  const btnResetSettings = document.getElementById('btnResetSettings');

  const modelDownloadRow = document.getElementById('modelDownloadRow');
  const modelStatusText = document.getElementById('modelStatusText');
  const btnDownloadModel = document.getElementById('btnDownloadModel');
  const modelProgressContainer = document.getElementById('modelProgressContainer');
  const modelProgressFill = document.getElementById('modelProgressFill');
  const modelProgressText = document.getElementById('modelProgressText');
  const btnDeleteModel = document.getElementById('btnDeleteModel');

  // --- Tauri API ---
  let invoke, listen, getCurrentWindow;

  try {
    invoke = window.__TAURI__.core.invoke;
    listen = window.__TAURI__.event.listen;
    getCurrentWindow = window.__TAURI__.window.getCurrentWindow;
    // Note: Event listeners are registered in the External Events section below.
  } catch (e) {
    console.error('[Sottora] Tauri API failed:', e);
    invoke = async (cmd, args) => 'Mock';
    listen = async (event, handler) => {};
    getCurrentWindow = () => ({ show: async () => { }, hide: async () => { }, setFocus: async () => { } });
  }

  // --- Render Loop Control ---
  // Stop render loops and CSS animations when panel is hidden to conserve CPU.
  let panelVisible = false;
  let dormantTimer = null;
  // Assigned real implementations by the canvas block further down; no-ops until then.
  let requestRender = () => { };
  let stopRender = () => { };
  let clearCanvas = () => { };

  function enterDormant() {
    if (dormantTimer) { clearTimeout(dormantTimer); dormantTimer = null; }
    panelVisible = false;
    stopRender();
    clearCanvas();
    // Pauses the conic-gradient border animation — the single most expensive thing on the GPU
    document.documentElement.classList.add('render-paused');
  }

  function exitDormant() {
    // Cancel a pending sleep — the user re-opened the panel mid-collapse
    if (dormantTimer) { clearTimeout(dormantTimer); dormantTimer = null; }
    panelVisible = true;
    document.documentElement.classList.remove('render-paused');
    requestRender();
  }

  // Safety net: if the OS/compositor ever marks the document hidden, stop burning frames
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) {
      stopRender();
      document.documentElement.classList.add('render-paused');
    } else if (panelVisible) {
      document.documentElement.classList.remove('render-paused');
      requestRender();
    }
  });

  // --- State Machine ---
  function setState(newState, data = {}) {
    currentState = newState;

    if (autoHideTimer) { clearTimeout(autoHideTimer); autoHideTimer = null; }

    [stateIdle, stateRecording, stateTranscribing, stateError]
      .forEach(el => el && el.classList.add('hidden'));

    const controls = document.querySelector('.window-controls');
    if (controls) {
      if (newState === State.RECORDING || newState === State.TRANSCRIBING) {
        controls.classList.add('hidden');
      } else {
        controls.classList.remove('hidden');
      }
    }

    switch (newState) {
      case State.IDLE:
        stateIdle.classList.remove('hidden');
        break;
      case State.RECORDING:
        stateRecording.classList.remove('hidden');
        break;
      case State.TRANSCRIBING:
        stateTranscribing.classList.remove('hidden');
        // Kill audio waves instantly when transcription begins
        targetVolume = 0;
        currentVolume = 0;
        break;
      case State.ERROR:
        stateError.classList.remove('hidden');
        // "Nothing was said" is a notice, not a failure: muted, and gone faster
        stateError.classList.toggle('soft', !!data.soft);
        if (errorText) errorText.textContent = data.message || 'Unknown error';
        autoHideTimer = setTimeout(() => { hideWindow(); setState(State.IDLE); }, data.soft ? 1500 : 3000);
        break;
    }

    // Redraw once for the new state. The loop keeps itself alive only while the waveform
    // is actually moving (RECORDING, or the volume envelope still decaying to zero).
    requestRender();
  }

  // --- Window ---
  async function showWindow() {
    try {
      // Wake the renderer before the OS shows anything, so the first painted frame is correct
      exitDormant();
      if (panel) {
        // Reset all animation states
        panel.classList.remove('collapse-horizontal');
        panel.classList.remove('expand-horizontal');

        // Force the pill into an invisible 56px dot BEFORE the OS shows the window
        panel.classList.add('pre-expand');
      }

      // Make the OS window visible (it renders the invisible dot)
      await invoke('show_window');

      const win = await getCurrentWindow();
      if (win) {
        await win.setFocus();
      }

      // Wait 50ms for the OS to finish its DWM pipeline and Chromium to wake up,
      // then fire the gorgeous 250ms horizontal expansion
      if (panel) {
        setTimeout(() => {
          panel.classList.remove('pre-expand');
          panel.classList.add('expand-horizontal');
        }, 50);
      }

    } catch (e) { console.error('[Sottora] showWindow:', e); }
  }

  async function hideWindow() {
    try {
      if (panel) {
        // If settings panel is expanded, close it vertically first
        if (settingsOpen) {
          settingsOpen = false;
          panel.classList.remove('settings-open');
          btnSettings.classList.remove('active');
          settingsView.classList.add('hidden');

          // Trigger vertical collapse animation via Rust toggle_settings_size
          await invoke('toggle_settings_size', { expand: false });
          // Wait for the vertical collapse to finish before hiding
          await new Promise(resolve => setTimeout(resolve, 320));
        }

        panel.classList.remove('expand-horizontal');
        // Force browser to recalculate layout at width:100% BEFORE we set width:56px
        // Without this reflow, the browser batches both changes and skips the transition
        void panel.offsetWidth;
        // Now the browser sees a genuine width CHANGE and fires the CSS transition
        panel.classList.add('collapse-horizontal');
      }

      // Rust awaits 260ms for CSS to shrink the pill before slicing the OS window context
      await invoke('hide_window');

      // Let the 250ms collapse animation finish, then go fully dormant: no rAF, no border spin.
      // This is what actually stops the round-the-clock CPU burn.
      if (dormantTimer) clearTimeout(dormantTimer);
      dormantTimer = setTimeout(() => { dormantTimer = null; enterDormant(); }, 320);
    } catch (e) { console.error('[Sottora] hideWindow:', e); }
  }

  // --- Hotkey ---
  let lastHotkeyTime = 0;

  // --- Engine (local model vs Groq API) ---
  // Mirrors the backend; refreshed on every poll and whenever the backend emits engine-changed.
  let engineStatus = { engine: 'local', local_loaded: true, has_groq_key: false };
  const settingEngine = document.getElementById('settingEngine');
  const settingGroqKey = document.getElementById('settingGroqKey');
  const memStatusText = document.getElementById('memStatusText');
  const btnToggleLoaded = document.getElementById('btnToggleLoaded');

  async function fetchEngineStatus() {
    try { engineStatus = await invoke('get_engine_status'); } catch (e) { /* keep last known */ }
    return engineStatus;
  }

  function renderEngineUi() {
    const isGroq = engineStatus.engine === 'groq';
    if (settingsView) settingsView.classList.toggle('engine-groq', isGroq);
    if (settingEngine) settingEngine.value = engineStatus.engine;

    if (settingGroqKey) {
      // The saved key is never sent back to the page — only whether one exists.
      settingGroqKey.placeholder = engineStatus.has_groq_key ? '•••••••• сохранён' : 'gsk_…  + Enter';
    }

    if (memStatusText && btnToggleLoaded) {
      if (!engineStatus.local_loaded) {
        memStatusText.textContent = 'Выгружена';
        memStatusText.className = 'model-status-text not-installed';
        btnToggleLoaded.textContent = 'Загрузить';
        btnToggleLoaded.className = 'btn-download-model';
        btnToggleLoaded.title = 'Запустить локальное распознавание';
      } else {
        memStatusText.textContent = serverOnline ? '✓ Загружена' : 'Загрузка…';
        memStatusText.className = 'model-status-text ' + (serverOnline ? 'installed' : '');
        btnToggleLoaded.textContent = 'Выгрузить';
        btnToggleLoaded.className = 'btn-delete-model';
        btnToggleLoaded.title = 'Освободить видеопамять и ОЗУ, не закрывая программу';
      }
    }

    // Downloading a model goes through the local server, so it needs the model loaded.
    if (btnDownloadModel && !isDownloading) {
      btnDownloadModel.disabled = !engineStatus.local_loaded;
      if (!engineStatus.local_loaded) btnDownloadModel.title = 'Сначала загрузите модель в память';
    }
    // In cloud mode an undownloaded local model must not block saving other settings.
    if (isGroq && btnSaveSettings) {
      btnSaveSettings.disabled = false;
      btnSaveSettings.title = '';
    }

    lastStatusBarArgs && updateStatusBar(...lastStatusBarArgs);
  }

  async function refreshEngine() {
    await fetchEngineStatus();
    renderEngineUi();
  }

  // Report an unrecoverable startup failure once per run, never on a loop
  let fatalDialogShown = false;
  async function showFatalDialog() {
    if (fatalDialogShown || !serverFatalError) return;
    fatalDialogShown = true;
    try {
      await window.__TAURI__.dialog.message(serverFatalError, {
        title: 'Sottora не может работать',
        kind: 'error',
      });
    } catch (e) {
      console.error('[Sottora] fatal:', serverFatalError);
    }
  }
  async function handleHotkey() {
    const now = Date.now();
    if (now - lastHotkeyTime < 500) {
      return; // Debounce auto-repeat
    }
    lastHotkeyTime = now;

    let wasSettingsOpen = settingsOpen;
    if (settingsOpen) {
      toggleSettings();
    }

    switch (currentState) {
      case State.IDLE:
        if (!serverOnline) {
          // Ask once right now instead of waiting up to 3s for the next background poll
          try { serverOnline = await invoke('check_server'); } catch (e) { serverOnline = false; }
        }

        // Not-ready states the user chose on purpose: say what to do, don't pretend it's starting.
        if (!serverOnline) {
          await fetchEngineStatus();
          if (engineStatus.engine === 'groq') {
            setState(State.ERROR, { message: 'Укажите API-ключ Groq в настройках' });
            return;
          }
          if (!engineStatus.local_loaded) {
            setState(State.ERROR, { message: 'Модель выгружена (трей → Загрузить)' });
            return;
          }
        }

        // A broken install can never recover by waiting, so say so properly and loudly
        // instead of flashing "Сервер ещё запускается" every time the hotkey is pressed.
        if (!serverOnline && serverFatalError) {
          setState(State.ERROR, { message: 'Компонент не найден' });
          showFatalDialog();
          return;
        }

        if (!serverOnline) {
          console.warn('[Sottora] Refused recording: Server offline.');
          startBgPoll();
          let msg = 'Сервер ещё запускается';
          try {
            const res = await fetch(`http://127.0.0.1:${currentPort}/v1/models/load/progress`);
            if (res.ok) {
              const data = await res.json();
              if (data.active && data.stage === 'downloading') {
                msg = `Скачивание модели ${data.model} (${data.percentage}%)`;
              } else if (data.active && data.stage === 'loading') {
                msg = `Загрузка модели ${data.model} в память`;
              }
            }
          } catch (err) {}
          setState(State.ERROR, { message: msg });
          return;
        }
        
        // Only trigger the hard 'showWindow' expansion animation if the window 
        // wasn't already expanded from having the settings panel open.
        // Otherwise, it forces opacity:0 and breaks the waveform animation.
        if (!wasSettingsOpen) {
          await showWindow();
        } else {
          // If we skip showWindow(), ensure the window stays visible but DO NOT
          // re-add expand-horizontal, because that restarts the animation from
          // width: 48px and opacity: 0! We just let it stay at 100% width.
          exitDormant();
          panel.classList.remove('collapse-horizontal');
          panel.classList.remove('pre-expand');
          // intentionally NOT adding expand-horizontal here.
        }
        
        setState(State.RECORDING);
        try {
          await invoke('start_recording');
        } catch (e) {
          console.error(`[Sottora] start_recording ERR: ${e}`);
          setState(State.ERROR, { message: `Mic: ${e}` });
        }
        break;
      case State.RECORDING:
        setState(State.TRANSCRIBING);
        try {
          const result = await invoke('stop_recording');
          const s = await invoke('get_settings');

          if (s.auto_copy) {
            await invoke('copy_to_clipboard', { text: result });
          }

          targetVolume = 0;
          // Trigger the premium horizontal shrinking 'pill' CSS animation uniformly
          await hideWindow();

          if (result && result.trim().length > 0 && s.auto_type) {
            setTimeout(async () => {
              try {
                await invoke('type_text', { text: result, pressEnter: s.auto_enter });
              } catch (e) {
                console.error(`[Sottora] type_text ERR: ${e}`);
              }
            }, 300);
          }

          // Delay resetting the UI to IDLE until the horizontal shrink animation finishes
          setTimeout(() => {
            setState(State.IDLE);
          }, 250);
        } catch (e) {
          // The speech gate found nothing to send — expected, not an error.
          if (String(e) === SILENT_CLIP) {
            setState(State.ERROR, { message: SILENT_CLIP, soft: true });
            break;
          }
          console.error(`[Sottora] stop_recording ERR: ${e}`);
          // A connect/timeout failure means the Python server died — resume health polling
          // instead of silently believing it is still online for the rest of the session.
          const msg = String(e);
          if (/not running|offline|Network error|connect/i.test(msg)) markServerOffline();
          setState(State.ERROR, { message: `${e}` });
        }
        break;
      case State.DONE:
      case State.ERROR:
        invoke('hide_window').catch(() => { });
        setState(State.IDLE);
        break;
    }
  }

  async function abortRecordingLogic() {
    // Stop the visual recording state immediately
    targetVolume = 0;
    await hideWindow();

    try {
      await invoke('abort_recording');
    } catch (err) {
      console.error('[Sottora] abort_recording ERR:', err);
    }

    // Safely reset state after the UI animation concludes
    setTimeout(() => {
      setState(State.IDLE);
    }, 250);
  }

  // --- Keyboard Abort (Cancel Recording) ---
  // 1. Fallback DOM listener if window has focus
  document.addEventListener('keydown', async (e) => {
    if (e.key === 'Escape' && currentState === State.RECORDING) {
      e.preventDefault();
      await abortRecordingLogic();
    }
  });

  // 2. Global OS-level listener (fires instantly even if the app loses window focus)
  listen('abort-pressed', async () => {
    // Enforce condition: only actually abort if we are currently recording
    if (currentState === State.RECORDING) {
      await abortRecordingLogic();
    }
  });

  // --- Settings Toggle ---
  let isAnimating = false;

  async function toggleSettings() {
    if (isAnimating) return;
    isAnimating = true;

    settingsOpen = !settingsOpen;

    if (settingsOpen) {
      settingsView.classList.remove('hidden');
      updateModelOptionsLabels().catch(e => console.error(e));
      checkSelectedModelStatus().catch(e => console.error(e));
      invoke('toggle_settings_size', { expand: true }).catch(e => console.error('[Sottora] toggle_settings_size:', e));
      panel.classList.add('settings-open');
      btnSettings.classList.add('active');
      requestRender(); // redraw the mesh at the expanded height
      startBgPoll();   // verify the server now, and keep retrying if it is still starting

      setTimeout(() => { isAnimating = false; }, 320);
    } else {
      panel.classList.remove('settings-open');
      invoke('toggle_settings_size', { expand: false }).catch(e => console.error('[Sottora] toggle_settings_size:', e));
      btnSettings.classList.remove('active');
      setTimeout(() => {
        if (!settingsOpen) {
          settingsView.classList.add('hidden');
        }
        isAnimating = false;
        requestRender(); // redraw the mesh back at the collapsed height
      }, 320);
      setState(currentState);
    }
  }

  // --- Server Health ---
  // Polls server status every 3s until online, then resumes polling on connection drop.
  let serverOnline = false;
  let pollTimer = null;
  // Set when the backend reports the server can never start (missing component, spawn failure).
  // Distinct from "not online yet" — retrying will not help, so we stop polling and tell the user.
  let serverFatalError = null;

  // Query server for CUDA support and update device toggle state.
  async function refreshCudaAvailability() {
    const toggle = document.getElementById('settingDevice');
    if (!toggle) return;

    try {
      const res = await fetch(`http://127.0.0.1:${currentPort}/health`);
      if (!res.ok) return;
      const data = await res.json();
      const available = data.cuda_available !== false;

      toggle.disabled = !available;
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
    } catch (e) { /* server not up yet — we retry on the next successful poll */ }
  }

  function startBgPoll() {
    if (pollTimer) return;
    pollTimer = setInterval(pollServerOnce, 3000);
    pollServerOnce();
  }

  function stopBgPoll() {
    if (pollTimer) { clearInterval(pollTimer); pollTimer = null; }
  }

  // Called when a request tells us the server is gone, so polling resumes and the UI recovers
  function markServerOffline() {
    serverOnline = false;
    console.warn('[Sottora] Server marked offline — resuming health polling');
    startBgPoll();
  }

  function setStatus(cls, text) {
    if (serverStatus) {
      serverStatus.innerHTML = `<span class="status-dot ${cls}"></span> ${text}`;
    }
  }

  // --- Groq quota ---
  // Groq reports the remaining daily requests in the headers of every response; the backend
  // keeps the latest numbers (also across restarts) and pushes them after each dictation.
  let groqLimits = null;

  function formatWait(seconds) {
    const s = Math.max(1, Math.round(seconds));
    if (s < 90) return `${s} с`;
    if (s < 90 * 60) return `${Math.round(s / 60)} мин`;
    return `${Math.round(s / 3600)} ч`;
  }

  // Groq's quotas refill continuously ("reset" = time until full), so estimate where one is
  // now from the last snapshot instead of showing a number that may be minutes old.
  function quotaNow(limit, remaining, resetSecs, capturedAt) {
    if (limit == null || remaining == null) return null;
    const elapsed = Date.now() / 1000 - (capturedAt || 0);
    let now = remaining;
    if (resetSecs != null && resetSecs > 0) {
      now = remaining + (limit - remaining) * Math.min(1, elapsed / resetSecs);
    }
    return { limit, now: Math.min(limit, Math.floor(now)), untilFull: resetSecs == null ? null : resetSecs - elapsed };
  }

  function groqQuotas() {
    const l = groqLimits;
    if (!l) return { requests: null, audio: null };
    return {
      requests: quotaNow(l.limit_requests, l.remaining_requests, l.reset_requests_secs, l.captured_at),
      audio: quotaNow(l.limit_audio_seconds, l.remaining_audio_seconds, l.reset_audio_secs, l.captured_at),
    };
  }

  const isLow = (q) => q && q.now <= q.limit * 0.1;

  function formatGroqLimits() {
    const { requests, audio } = groqQuotas();
    if (!requests && !audio) return 'лимиты — после первой диктовки';
    const n = (v) => v.toLocaleString('ru-RU');
    const parts = [];
    // Requests are per day; audio is seconds per hour, shown in minutes (fits the narrow footer)
    if (requests) parts.push(`запросы ${n(requests.now)}/${n(requests.limit)}`);
    if (audio) parts.push(`аудио ${Math.floor(audio.now / 60)}/${Math.floor(audio.limit / 60)} мин/ч`);
    // Only worth mentioning when it's getting tight
    const tight = [requests, audio].filter(q => isLow(q) && q.untilFull > 0);
    if (tight.length) {
      parts.push(`восстановится через ${formatWait(Math.max(...tight.map(q => q.untilFull)))}`);
    }
    return parts.join(' · ');
  }

  function showGroqStatus() {
    if (!settingsOpen || engineStatus.engine !== 'groq') return;
    if (!engineStatus.has_groq_key) {
      setStatus('offline', 'Нет API-ключа Groq');
      return;
    }
    const { requests, audio } = groqQuotas();
    setStatus(isLow(requests) || isLow(audio) ? 'loading' : 'online', `Groq · ${formatGroqLimits()}`);
  }

  async function pollServerOnce() {
    // States that waiting cannot change (cloud mode, model unloaded on purpose) stop the poll;
    // the backend's engine-changed event restarts it when the user changes them.
    await fetchEngineStatus();
    if (engineStatus.engine === 'groq') {
      serverOnline = engineStatus.has_groq_key;
      stopBgPoll();
      showGroqStatus();
      renderEngineUi();
      return;
    }
    if (!engineStatus.local_loaded) {
      serverOnline = false;
      stopBgPoll();
      if (settingsOpen) setStatus('offline', 'Модель выгружена');
      renderEngineUi();
      return;
    }

    // Check backend server error state on poll.
    try {
      const fatal = await invoke('get_server_error');
      if (fatal) {
        serverFatalError = fatal;
        serverOnline = false;
        stopBgPoll();
        setStatus('offline', 'Компонент не найден');
        // Say it immediately rather than waiting for the user to press the hotkey and
        // wonder why nothing happens — the app cannot do anything at all in this state.
        showFatalDialog();
        return;
      }
      serverFatalError = null;
      // A restart cleared the fault, so allow the dialog again if it ever comes back
      fatalDialogShown = false;
    } catch (e) { /* older backend without the command */ }

    let ok = false;
    try {
      ok = await invoke('check_server');
    } catch (e) {
      console.error(`[Sottora] check_server ERR: ${e}`);
      serverOnline = false;
      if (settingsOpen) setStatus('offline', 'Нет ответа');
      return;
    }

    if (ok) {
      serverOnline = true;
      stopBgPoll();
      if (settingsOpen) setStatus('online', 'Онлайн');
      refreshCudaAvailability();
      renderEngineUi();
      return;
    }

    serverOnline = false;
    renderEngineUi();

    // The server can also be alive but unable to load a model at all — a failed download,
    // a blocked connection, a corrupted cache. That reports status "error", which used to
    // look exactly like "still loading" and left the UI spinning forever.
    try {
      const res = await fetch(`http://127.0.0.1:${currentPort}/health`);
      if (res.ok) {
        const health = await res.json();
        if (health.status === 'error') {
          serverFatalError =
            'Не удалось загрузить модель распознавания.\n\n' +
            (health.error || 'Причина неизвестна.') +
            '\n\nПроверьте подключение к интернету — модель скачивается при первом запуске.';
          stopBgPoll();
          setStatus('offline', 'Ошибка модели');
          showFatalDialog();
          return;
        }
      }
    } catch (e) { /* server not answering yet */ }

    // Otherwise the model really is still downloading or loading — show progress
    if (!settingsOpen) return;

    try {
      const res = await fetch(`http://127.0.0.1:${currentPort}/v1/models/load/progress`);
      const data = res.ok ? await res.json() : null;
      if (data && data.active && data.stage === 'downloading') {
        setStatus('loading', `Скачивание ${data.model} (${data.percentage}%)...`);
      } else if (data && data.active && data.stage === 'loading') {
        setStatus('loading', `Загрузка ${data.model} в память...`);
      } else if (data && data.active) {
        setStatus('loading', `Подготовка ${data.model}...`);
      } else {
        setStatus('loading', 'Загрузка модели...');
      }
    } catch (err) {
      setStatus('loading', 'Загрузка модели...');
    }
  }

  // --- Model Status & Downloading ---
  async function checkSelectedModelStatus() {
    if (!settingModel) return;
    const selectedModel = settingModel.value;

    if (!selectedModel) {
      if (modelDownloadRow) modelDownloadRow.classList.add('hidden');
      if (btnSaveSettings) btnSaveSettings.disabled = false;
      return;
    }

    try {
      const isDownloaded = await invoke('is_model_downloaded', { model: selectedModel });
      if (isDownloaded) {
        if (modelDownloadRow) {
          modelDownloadRow.classList.remove('hidden');
        }
        if (modelStatusText) {
          modelStatusText.textContent = '✓ Установлена';
          modelStatusText.className = 'model-status-text installed';
        }
        if (btnDownloadModel) {
          btnDownloadModel.classList.add('hidden');
        }
        if (btnDeleteModel) {
          btnDeleteModel.classList.remove('hidden');
        }
        if (btnSaveSettings) {
          btnSaveSettings.disabled = false;
          btnSaveSettings.title = '';
        }
      } else {
        if (modelDownloadRow) {
          modelDownloadRow.classList.remove('hidden');
        }
        if (modelStatusText) {
          modelStatusText.textContent = '⚠ Не установлена';
          modelStatusText.className = 'model-status-text not-installed';
        }
        if (btnDownloadModel) {
          btnDownloadModel.classList.remove('hidden');
          btnDownloadModel.textContent = 'Скачать';
          btnDownloadModel.disabled = false;
        }
        if (btnDeleteModel) {
          btnDeleteModel.classList.add('hidden');
        }
        if (btnSaveSettings) {
          btnSaveSettings.disabled = true;
          btnSaveSettings.title = 'Пожалуйста, сначала скачайте выбранную модель';
        }
      }
    } catch (e) {
      console.error('[Sottora] Error checking model status:', e);
    }
    // Re-apply engine-dependent overrides (cloud mode never blocks Save, unloaded blocks Download)
    renderEngineUi();
  }

  async function updateModelOptionsLabels() {
    if (!settingModel) return;
    const options = Array.from(settingModel.options);
    for (const opt of options) {
      const val = opt.value;
      if (!val || opt.disabled) continue;
      try {
        const isDownloaded = await invoke('is_model_downloaded', { model: val });
        let cleanText = opt.textContent.replace(/\s*\[(скачано|не скачано)\]/g, '');
        if (isDownloaded) {
          opt.textContent = `${cleanText} [скачано]`;
        } else {
          opt.textContent = `${cleanText} [не скачано]`;
        }
      } catch (e) {
        console.error(`[Sottora] Failed to check status for ${val}:`, e);
      }
    }
  }

  let isDownloading = false;
  if (btnDownloadModel) {
    btnDownloadModel.addEventListener('click', async (e) => {
      e.preventDefault();
      e.stopPropagation();
      
      const selectedModel = settingModel.value;
      const deviceToggle = document.getElementById('settingDevice');
      const selectedDevice = (deviceToggle && deviceToggle.checked) ? 'cuda' : 'cpu';

      if (!selectedModel) return;

      isDownloading = true;

      settingModel.disabled = true;
      btnDownloadModel.disabled = true;
      if (btnDeleteModel) btnDeleteModel.disabled = true;
      btnSaveSettings.disabled = true;
      btnResetSettings.disabled = true;
      if (deviceToggle) deviceToggle.disabled = true;

      if (modelProgressContainer) {
        modelProgressContainer.classList.remove('hidden');
        if (modelProgressFill) modelProgressFill.style.width = '0%';
        if (modelProgressText) modelProgressText.textContent = 'Подключение к серверу...';
      }

      let progressInterval = setInterval(async () => {
        try {
          const res = await fetch(`http://127.0.0.1:${currentPort}/v1/models/load/progress`);
          if (res.ok) {
            const data = await res.json();
            if (data.active) {
              const pct = data.percentage || 0;
              if (modelProgressFill) modelProgressFill.style.width = `${pct}%`;
              
              if (data.stage === 'downloading') {
                if (modelProgressText) {
                  modelProgressText.textContent = `Скачивание: ${pct}% (${data.downloaded_mb} / ${data.total_mb} МБ) • ${data.speed_kb_s || 0} КБ/с • ${data.eta || ''}`;
                }
              } else if (data.stage === 'loading') {
                if (modelProgressText) {
                  modelProgressText.textContent = `Загрузка в память: ${pct}% • ${data.eta || 'Подготовка...'}`;
                }
              } else {
                if (modelProgressText) {
                  modelProgressText.textContent = `Подготовка...`;
                }
              }
            }
          }
        } catch (err) {
          console.error('[Sottora] Error polling progress:', err);
        }
      }, 500);

      try {
        await invoke('load_model', { model: selectedModel, device: selectedDevice });
        
        clearInterval(progressInterval);

        if (modelProgressFill) modelProgressFill.style.width = '100%';
        if (modelProgressText) modelProgressText.textContent = '✓ Успешно установлено!';
        
        setTimeout(() => {
          if (modelProgressContainer) modelProgressContainer.classList.add('hidden');
        }, 2000);

      } catch (err) {
        console.error('[Sottora] Model load failed:', err);
        clearInterval(progressInterval);
        
        if (modelProgressText) {
          modelProgressText.textContent = `Ошибка: ${err}`;
        }
        if (modelProgressFill) {
          modelProgressFill.style.width = '100%';
        }
      } finally {
        isDownloading = false;
        settingModel.disabled = false;
        btnResetSettings.disabled = false;
        if (btnDeleteModel) btnDeleteModel.disabled = false;
        if (deviceToggle) deviceToggle.disabled = false;

        await updateModelOptionsLabels();
        await checkSelectedModelStatus();
      }
    });
  }

  if (btnDeleteModel) {
    btnDeleteModel.addEventListener('click', async (e) => {
      e.preventDefault();
      e.stopPropagation();

      const selectedModel = settingModel.value;
      if (!selectedModel) return;

      const confirmDel = await window.__TAURI__.dialog.confirm(
        `Удалить файлы модели "${selectedModel}" с диска безвозвратно?`,
        { title: 'Удаление модели', type: 'warning' }
      );

      if (confirmDel) {
        btnDeleteModel.disabled = true;
        try {
          await invoke('delete_model', { model: selectedModel });
          await window.__TAURI__.dialog.message(`Модель "${selectedModel}" успешно удалена с диска.`, { title: 'Успех', type: 'info' });
        } catch (err) {
          console.error(err);
          await window.__TAURI__.dialog.message(err.toString(), { title: 'Не удалось удалить', type: 'error' });
        } finally {
          btnDeleteModel.disabled = false;
          await updateModelOptionsLabels();
          await checkSelectedModelStatus();
        }
      }
    });
  }

  // --- Dictionary Tag Engine ---
  let dictTagsRu = [];
  let dictTagsEng = [];
  
  const dictInput = document.getElementById('dictInput');
  const dictTagsContainer = document.getElementById('dictTagsContainer');
  const dictCounter = document.getElementById('dictCounter');
  const dictFilterHint = document.getElementById('dictFilterHint');
  const dictHeaderTitle = document.getElementById('dictHeaderTitle');
  const settingsStatusbar = document.getElementById('settingsStatusbar');
  const MAX_DICT_TAGS = 30;

  function getActiveDict() {
      const toggle = document.getElementById('settingTranslate');
      return (toggle && toggle.checked) ? dictTagsEng : dictTagsRu;
  }

  function renderTags(filterText = '') {
    if (!dictTagsContainer) return;
    dictTagsContainer.innerHTML = '';
    const filter = filterText.toLowerCase().trim();
    let visibleCount = 0;
    
    // Update Header Text based on mode
    const toggle = document.getElementById('settingTranslate');
    if (dictHeaderTitle) {
        dictHeaderTitle.textContent = (toggle && toggle.checked) ? 'Словарь (EN)' : 'Словарь (RU)';
    }
    
    // Update input placeholder
    if (dictInput) {
        dictInput.placeholder = (toggle && toggle.checked) ? 'Английские слова (напр. Sberbank)' : 'Русские слова (напр. Сбербанк)';
    }

    const activeDict = getActiveDict();

    activeDict.forEach((word, index) => {
      const tag = document.createElement('span');
      tag.className = 'dict-tag';
      if (toggle && toggle.checked) tag.style.background = 'rgba(10, 132, 255, 0.15)'; // Different color for Eng

      // Filter logic
      if (filter && !word.toLowerCase().includes(filter)) {
        tag.classList.add('filtered-out');
      } else {
        visibleCount++;
      }

      const text = document.createElement('span');
      text.textContent = word;

      const removeBtn = document.createElement('span');
      removeBtn.className = 'dict-tag-remove';
      removeBtn.textContent = '×';
      removeBtn.addEventListener('click', () => {
        getActiveDict().splice(index, 1);
        renderTags(dictInput ? dictInput.value : '');
        syncDictToHidden();
        autoSaveToggles();
      });

      tag.appendChild(text);
      tag.appendChild(removeBtn);
      dictTagsContainer.appendChild(tag);
    });

    // Update counter
    if (dictCounter) {
      dictCounter.textContent = activeDict.length > 0 ? `${activeDict.length} сл.` : '';
    }

    // Update filter hint
    if (dictFilterHint) {
      if (filter && activeDict.length > 0) {
        dictFilterHint.textContent = `показано ${visibleCount} из ${activeDict.length}`;
        dictFilterHint.classList.remove('hidden');
      } else {
        dictFilterHint.classList.add('hidden');
      }
    }
  }

  function syncDictToHidden() {
    const settingPrompt = document.getElementById('settingPrompt');
    if (settingPrompt) {
      settingPrompt.value = dictTagsRu.join(', ');
    }
    const settingTranslatePrompt = document.getElementById('settingTranslatePrompt');
    if (settingTranslatePrompt) {
      settingTranslatePrompt.value = dictTagsEng.join(', ');
    }
  }

  function addDictTag(word) {
    const clean = word.trim();
    if (!clean) return;
    const activeDict = getActiveDict();
    // Prevent duplicates (case-insensitive)
    if (activeDict.some(t => t.toLowerCase() === clean.toLowerCase())) return;
    if (activeDict.length >= MAX_DICT_TAGS) return;
    activeDict.push(clean);
    renderTags();
    syncDictToHidden();
    autoSaveToggles();
  }

  if (dictInput) {
    // Filter on keystrokes
    dictInput.addEventListener('input', () => {
      renderTags(dictInput.value);
    });

    // Enter or comma to add
    dictInput.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' || e.key === ',') {
        e.preventDefault();
        const val = dictInput.value.replace(/,/g, '').trim();
        if (val) {
          addDictTag(val);
          dictInput.value = '';
          renderTags();
        }
      }
    });
  }

  // Read the real version from the binary instead of a hardcoded string that drifts on release
  let appVersion = '';
  (async () => {
    try { appVersion = await window.__TAURI__.app.getVersion(); } catch (e) { }
  })();

  let lastStatusBarArgs = null;
  function updateStatusBar(model, device) {
    lastStatusBarArgs = [model, device];
    if (settingsStatusbar && engineStatus.engine === 'groq') {
      const version = appVersion ? ` • v${appVersion}` : '';
      const groqModelEl = document.getElementById('settingGroqModel');
      const translateEl = document.getElementById('settingTranslate');
      // Translation always runs on full v3 (turbo can't translate), so show what is really used
      const groqModel = (translateEl && translateEl.checked)
        ? 'whisper-large-v3'
        : (groqModelEl ? groqModelEl.value : 'whisper-large-v3-turbo');
      settingsStatusbar.textContent = `Groq • ${groqModel}${version}`;
      return;
    }
    if (settingsStatusbar) {
      const modelName = model || 'medium';
      const deviceName = (device === 'cuda') ? 'CUDA' : 'CPU';
      const version = appVersion ? ` • v${appVersion}` : '';
      const unloaded = engineStatus.local_loaded ? '' : ' • выгружена';
      settingsStatusbar.textContent = `${modelName.charAt(0).toUpperCase() + modelName.slice(1)} • ${deviceName}${unloaded}${version}`;
    }
  }

  // --- Load Settings ---
  async function loadSettings() {
    try {
      // Fetch settings object from Rust backend
      const s = await invoke('get_settings');
      currentPort = s.port || 41215;

      const hotkey = s.hotkey || 'Ctrl+Shift+Space';
      if (settingHotkey) {
        const valSpan = settingHotkey.querySelector('.hotkey-value');
        if (valSpan) valSpan.textContent = hotkey;
        settingHotkey._hotkeyValue = hotkey;
      }
      settingLang.value = s.language;
      settingModel.value = s.model;

      const setChecked = (id, value) => {
        const el = document.getElementById(id);
        if (el) el.checked = value;
      };
      setChecked('settingDevice', s.device === 'cuda');
      setChecked('settingAutoType', s.auto_type);
      setChecked('settingAutoEnter', s.auto_enter);
      setChecked('settingAutoCopy', s.auto_copy);
      setChecked('settingAutostart', s.autostart);
      setChecked('settingTranslate', s.translate_to_english);
      const groqModelEl = document.getElementById('settingGroqModel');
      if (groqModelEl && s.groq_model) groqModelEl.value = s.groq_model;

      // Load dictionary tags from saved comma-separated strings
      const splitWords = (v) => (v || '').split(',').map(w => w.trim()).filter(Boolean);
      dictTagsRu = splitWords(s.prompt);
      dictTagsEng = splitWords(s.translate_prompt);

      renderTags();
      syncDictToHidden();

      // Update status bar
      updateStatusBar(s.model, s.device);

      // Update model labels and check status of selected model
      await updateModelOptionsLabels();
      await checkSelectedModelStatus();
      await refreshEngine();
      try { groqLimits = await invoke('get_groq_limits'); } catch (e) { }
    } catch (e) {
      console.error(`[Sottora] get_settings ERR: ${e}`);
    }
  }

  // Collect settings from UI fields into a single payload object
  function collectSettings() {
    const field = (id, prop, fallback) => {
      const el = document.getElementById(id);
      return el ? el[prop] : fallback;
    };

    return {
      port: currentPort,
      language: settingLang ? settingLang.value : 'ru',
      model: settingModel ? settingModel.value : 'medium',
      device: field('settingDevice', 'checked', false) ? 'cuda' : 'cpu',
      hotkey: settingHotkey ? (settingHotkey._hotkeyValue || 'Ctrl+Shift+Space') : 'Ctrl+Shift+Space',
      autoType: field('settingAutoType', 'checked', true),
      autoCopy: field('settingAutoCopy', 'checked', false),
      autoEnter: field('settingAutoEnter', 'checked', false),
      autostart: field('settingAutostart', 'checked', false),
      prompt: field('settingPrompt', 'value', ''),
      translatePrompt: field('settingTranslatePrompt', 'value', ''),
      translateToEnglish: field('settingTranslate', 'checked', false),
      groqModel: field('settingGroqModel', 'value', 'whisper-large-v3-turbo'),
    };
  }

  // --- Auto Save Toggles (silent background save) ---
  async function autoSaveToggles() {
    try {
      await invoke('update_settings', collectSettings());
    } catch (e) {
      console.error('[Sottora] autoSaveToggles:', e);
    }
  }

  // --- Save Settings ---
  async function saveSettings() {
    btnSaveSettings.disabled = true;
    try {
      const previous = await invoke('get_settings');
      const next = collectSettings();
      const newModel = next.model;
      const newDevice = next.device;

      await invoke('update_settings', next);

      // A stopped server picks up the saved model/device the next time it is loaded,
      // so there is nothing to hot-swap in cloud mode or while the model is unloaded.
      await fetchEngineStatus();
      const canHotSwap = engineStatus.engine === 'local' && engineStatus.local_loaded;

      if (canHotSwap && (newModel !== previous.model || newDevice !== previous.device)) {
        btnSaveSettings.innerHTML = '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" style="margin-right:6px"><path d="M21 12a9 9 0 1 1-6.219-8.56"/></svg> Загрузка в память...';
        try {
          await invoke('load_model', { model: newModel, device: newDevice });
          btnSaveSettings.innerHTML = '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" style="margin-right:6px"><polyline points="20 6 9 17 4 12"/></svg> Загружено и сохранено!';
        } catch (loadErr) {
          console.error('[Sottora] Model load error:', loadErr);
          btnSaveSettings.innerHTML = '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" style="margin-right:6px"><circle cx="12" cy="12" r="10"/><line x1="15" y1="9" x2="9" y2="15"/><line x1="9" y1="9" x2="15" y2="15"/></svg> Ошибка загрузки';
          setTimeout(() => { btnSaveSettings.textContent = 'Сохранить'; btnSaveSettings.disabled = false; }, 3000);
          return;
        }
      } else {
        btnSaveSettings.innerHTML = '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" style="margin-right:6px"><polyline points="20 6 9 17 4 12"/></svg> Сохранено!';
      }

      setTimeout(() => {
        btnSaveSettings.textContent = 'Сохранить';
        btnSaveSettings.disabled = false;
        toggleSettings();
      }, 1500);

    } catch (e) {
      console.error('[Sottora] saveSettings:', e);
      btnSaveSettings.disabled = false;
      btnSaveSettings.innerHTML = '<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" style="margin-right:6px"><circle cx="12" cy="12" r="10"/><line x1="15" y1="9" x2="9" y2="15"/><line x1="9" y1="9" x2="15" y2="15"/></svg> Ошибка';
      setTimeout(() => { btnSaveSettings.textContent = 'Сохранить'; }, 2000);
    }
  }

  // --- Event Listeners ---
  btnClose.addEventListener('click', (e) => {
    e.preventDefault();
    e.stopPropagation();
    if (currentState === State.RECORDING) invoke('stop_recording').catch(() => { });

    hideWindow();
    setState(State.IDLE);
  });

  btnSettings.addEventListener('click', (e) => {
    e.preventDefault();
    e.stopPropagation();
    toggleSettings();
  });

  btnSaveSettings.addEventListener('click', (e) => {
    e.preventDefault();
    saveSettings();
  });


  ['settingAutoType', 'settingAutoEnter', 'settingAutoCopy', 'settingAutostart'].forEach(id => {
      const el = document.getElementById(id);
      if (el) el.addEventListener('change', autoSaveToggles);
  });
  if (settingLang) settingLang.addEventListener('change', autoSaveToggles);

  // Translate toggle swaps active dictionary view and triggers auto-save
  const settingTranslateEl = document.getElementById('settingTranslate');
  if (settingTranslateEl) {
    settingTranslateEl.addEventListener('change', () => {
      renderTags(dictInput ? dictInput.value : '');
      autoSaveToggles();
      renderEngineUi(); // the status bar shows which Groq model translation uses
    });
  }

  const settingGroqModelEl = document.getElementById('settingGroqModel');
  if (settingGroqModelEl) {
    settingGroqModelEl.addEventListener('change', () => {
      autoSaveToggles();
      renderEngineUi();
    });
  }

  if (settingModel) {
      let prevModelVal = settingModel.value;
      settingModel.addEventListener('focus', () => {
          prevModelVal = settingModel.value;
      });
      settingModel.addEventListener('change', async (e) => {
          prevModelVal = settingModel.value;
          await checkSelectedModelStatus();
      });
  }

  if (btnResetSettings) {
    btnResetSettings.addEventListener('click', async (e) => {
      e.preventDefault();

      // Prompt for confirmation
      const confirmReset = await window.__TAURI__.dialog.confirm(
        'Эта операция удалит все добавленные вами слова, настройки языка и сбросит хоткей на Ctrl+Shift+Space.\n\nПродолжить?',
        { title: 'Сбросить настройки?', type: 'warning' }
      );

      if (!confirmReset) return;

      // Apply factory defaults to UI elements
      currentPort = 41215;
      if (settingLang) settingLang.value = 'ru';
      if (settingModel) settingModel.value = 'medium';

      const deviceToggle = document.getElementById('settingDevice');
      if (deviceToggle) deviceToggle.checked = false; // CPU

      const settingAutoType = document.getElementById('settingAutoType');
      if (settingAutoType) settingAutoType.checked = true;

      const settingAutoEnter = document.getElementById('settingAutoEnter');
      if (settingAutoEnter) settingAutoEnter.checked = false;

      const settingAutoCopy = document.getElementById('settingAutoCopy');
      if (settingAutoCopy) settingAutoCopy.checked = false;

      const settingAutostart = document.getElementById('settingAutostart');
      if (settingAutostart) settingAutostart.checked = false;

      if (settingHotkey) {
        const valSpan = settingHotkey.querySelector('.hotkey-value');
        if (valSpan) valSpan.textContent = 'Ctrl+Shift+Space';
        settingHotkey._hotkeyValue = 'Ctrl+Shift+Space';
      }

      // Clear both RU and EN dictionaries
      dictTagsRu = [];
      dictTagsEng = [];

      const settingTranslate = document.getElementById('settingTranslate');
      if (settingTranslate) settingTranslate.checked = false;

      syncDictToHidden();
      renderTags();

      // Defaults mean the local engine; the Groq key itself is left in Credential Manager.
      if (engineStatus.engine !== 'local') {
        try { engineStatus = await invoke('set_engine', { engine: 'local' }); } catch (err) { }
        renderEngineUi();
      }

      // Trigger save automatically
      saveSettings();
    });
  }

  // --- Engine controls ---
  if (settingEngine) {
    settingEngine.addEventListener('change', async () => {
      const wanted = settingEngine.value;
      settingEngine.disabled = true;
      try {
        engineStatus = await invoke('set_engine', { engine: wanted });
      } catch (err) {
        console.error('[Sottora] set_engine:', err);
      } finally {
        settingEngine.disabled = false;
      }
      serverOnline = false;
      renderEngineUi();
      startBgPoll();
      if (wanted === 'groq' && !engineStatus.has_groq_key && settingGroqKey) settingGroqKey.focus();
    });
  }

  async function saveGroqKey() {
    const key = settingGroqKey.value.trim();
    if (!key) return;
    try {
      engineStatus = await invoke('set_groq_key', { key });
      settingGroqKey.value = '';
      settingGroqKey.blur();
    } catch (err) {
      console.error('[Sottora] set_groq_key:', err);
      await window.__TAURI__.dialog.message(String(err), { title: 'Не удалось сохранить ключ', kind: 'error' });
    }
    renderEngineUi();
    startBgPoll();
  }

  if (settingGroqKey) {
    settingGroqKey.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') { e.preventDefault(); saveGroqKey(); }
    });
    settingGroqKey.addEventListener('change', saveGroqKey);
  }

  const linkGroqKeys = document.getElementById('linkGroqKeys');
  if (linkGroqKeys) {
    linkGroqKeys.addEventListener('click', (e) => {
      e.preventDefault();
      window.__TAURI__.opener.openUrl('https://console.groq.com/keys').catch(err => console.error(err));
    });
  }

  if (btnToggleLoaded) {
    btnToggleLoaded.addEventListener('click', async (e) => {
      e.preventDefault();
      e.stopPropagation();
      btnToggleLoaded.disabled = true;
      try {
        if (engineStatus.local_loaded) {
          await invoke('unload_local_model');
        } else {
          await invoke('load_local_model');
        }
      } catch (err) {
        console.error('[Sottora] toggle model:', err);
      } finally {
        btnToggleLoaded.disabled = false;
      }
      serverOnline = false;
      await refreshEngine();
      startBgPoll();
    });
  }

  // --- Hotkey Recorder ---
  let hotkeyRecording = false;
  if (settingHotkey) {
    settingHotkey.addEventListener('click', (e) => {
      e.preventDefault();
      e.stopPropagation();
      hotkeyRecording = true;
      settingHotkey.classList.add('recording');
    });

    document.addEventListener('keydown', (e) => {
      if (!hotkeyRecording) return;
      e.preventDefault();
      e.stopPropagation();

      // Escape cancels recording
      if (e.key === 'Escape') {
        hotkeyRecording = false;
        settingHotkey.classList.remove('recording');
        return;
      }

      // Ignore lone modifier keys
      if (['Control', 'Shift', 'Alt', 'Meta'].includes(e.key)) return;

      // Build the combo string
      const parts = [];
      if (e.ctrlKey) parts.push('Ctrl');
      if (e.altKey) parts.push('Alt');
      if (e.shiftKey) parts.push('Shift');

      // Normalize the key name
      let keyName = e.key;
      if (keyName === ' ') keyName = 'Space';
      else if (keyName.length === 1) keyName = keyName.toUpperCase();
      else keyName = keyName.charAt(0).toUpperCase() + keyName.slice(1);
      parts.push(keyName);

      const combo = parts.join('+');
      settingHotkey._hotkeyValue = combo;
      const valSpan = settingHotkey.querySelector('.hotkey-value');
      if (valSpan) valSpan.textContent = combo;

      hotkeyRecording = false;
      settingHotkey.classList.remove('recording');
      autoSaveToggles();
    });

    // Cancel recording on outside click
    document.addEventListener('click', (e) => {
      if (hotkeyRecording && !settingHotkey.contains(e.target)) {
        hotkeyRecording = false;
        settingHotkey.classList.remove('recording');
      }
    });
  }

  // Badge click for manual trigger
  const badge = document.getElementById('btnRecordManual');
  if (badge) {
    badge.addEventListener('click', (e) => {
      e.preventDefault();
      handleHotkey();
    });
  }

  // Cursor light tracking
  panel.addEventListener('mousemove', (e) => {
    const rect = panel.getBoundingClientRect();
    const x = ((e.clientX - rect.left) / rect.width * 100);
    const y = ((e.clientY - rect.top) / rect.height * 100);
    panel.style.setProperty('--lx', `${x}%`);
    panel.style.setProperty('--ly', `${y}%`);
  });

  // Regaining focus requests render update if panel is visible
  window.addEventListener('focus', () => {
    if (panelVisible) requestRender();
  });

  // Check --minimized flag on autostart launch
  (async () => {
    let startHidden = false;
    try {
      startHidden = await invoke('start_hidden');
    } catch (e) { /* older backend: fall back to showing */ }

    if (startHidden) {
      enterDormant();
    } else {
      setTimeout(() => { showWindow().catch(() => { }); }, 100);
    }
  })();

  // --- External Events (single registration point) ---
  listen('tray-show', () => { showWindow(); });
  listen('tray-hide', () => { hideWindow(); });

  listen('hotkey-pressed', () => {
    handleHotkey();
  });

  listen('restart-server', () => {
    setStatus('loading', 'Перезапуск сервера...');
    // The server was just killed and respawned — resume polling until it answers again
    markServerOffline();
  });

  // Fresh quota after every Groq request
  listen('groq-limits', (event) => {
    groqLimits = event.payload;
    showGroqStatus();
  });

  // Fired by the backend whenever the engine or the loaded state changes (tray item included)
  listen('engine-changed', async () => {
    serverOnline = false;
    await refreshEngine();
    startBgPoll();
  });

  listen('open-settings', async () => {
    try {
      await showWindow();
      if (!settingsOpen) toggleSettings();
    } catch (e) { }
  });

  let currentVolume = 0.0;
  let targetVolume = 0.0;
  let phase = 0;

  listen('audio-level', (event) => {
    if (currentState === State.RECORDING) {
      const rms = event.payload;
      let vol = 0;
      if (rms > 0.0) {
        // Boost logarithmically, highly sensitive to low sounds
        vol = Math.min(1.0, Math.max(0.0, (Math.log10(rms) + 3.5) / 2.0));
      }
      targetVolume = vol;
    }
  });
  const bgCanvas = document.getElementById('bgCanvas');
  const bgCtx = bgCanvas ? bgCanvas.getContext('2d', { alpha: true }) : null;

  if (bgCanvas && bgCtx) {
    // Pull explicit geometry from the active DOM container to ensure absolutely perfect tracking
    const rect = panel ? panel.getBoundingClientRect() : { width: 410 };
    const exactWidth = rect.width > 100 ? rect.width : 410;

    bgCanvas.width = exactWidth;
    bgCanvas.height = 500;

    const WAVE_LINES = [
      { color: 'rgba(80, 255, 200, 0.9)', maxAmp: 22, speed: 0.15, pOffset: 0, freq: 0.03 },
      { color: 'rgba(70, 220, 170, 0.8)', maxAmp: 16, speed: 0.12, pOffset: 2.1, freq: 0.04 },
      { color: 'rgba(100, 240, 255, 0.6)', maxAmp: 26, speed: 0.20, pOffset: 4.5, freq: 0.02 },
      { color: 'rgba(0, 180, 200, 0.5)', maxAmp: 12, speed: 0.08, pOffset: 1.2, freq: 0.035 }
    ];

    // Pre-render static mesh grid offscreen to improve per-frame draw performance
    const meshCache = new Map(); // maxVisY -> HTMLCanvasElement

    function getMesh(maxVisY) {
      const cached = meshCache.get(maxVisY);
      if (cached) return cached;

      const off = document.createElement('canvas');
      off.width = bgCanvas.width;
      off.height = bgCanvas.height;
      const octx = off.getContext('2d');
      octx.fillStyle = 'rgba(160, 240, 255, 0.12)';

      const spacing = 4;
      const intervalsX = Math.floor(off.width / spacing);
      const startX = (off.width - (intervalsX * spacing)) / 2;
      const startY = 4;

      for (let x = startX; x <= off.width; x += spacing) {
        for (let y = startY; y <= maxVisY + 10; y += spacing) {
          octx.fillRect(x - 0.3, y - 0.3, 0.6, 0.6);
        }
      }

      meshCache.set(maxVisY, off);
      return off;
    }

    function drawScene() {
      // Smooth the raw audio level coming from the Rust recorder
      currentVolume += (targetVolume - currentVolume) * 0.15;

      bgCtx.clearRect(0, 0, bgCanvas.width, bgCanvas.height);

      // Only draw the visible slice of the canvas to save fill-rate
      const isExpanded = settingsView && !settingsView.classList.contains('hidden');
      const maxVisY = isExpanded ? bgCanvas.height : 48;

      bgCtx.drawImage(getMesh(maxVisY), 0, 0);

      if (currentState !== State.RECORDING && currentVolume <= 0.001) return;

      // --- Unified audio waveform ---
      const width = bgCanvas.width;
      const waveMidY = 24; // 48px height / 2
      phase += 0.1;

      bgCtx.save();
      bgCtx.globalCompositeOperation = 'screen';
      bgCtx.lineWidth = 2.5;
      bgCtx.lineCap = 'round';
      bgCtx.lineJoin = 'round';

      for (const line of WAVE_LINES) {
        bgCtx.beginPath();
        bgCtx.strokeStyle = line.color;

        for (let x = 0; x < width; x += 2) {
          const xNorm = (x / width) * 2 - 1;
          const envelope = Math.pow(Math.cos(xNorm * Math.PI / 2), 2);
          const localPhase = phase * line.speed + line.pOffset;
          const currentAmp = (1.5 + (line.maxAmp * currentVolume)) * envelope;

          const y = waveMidY + Math.sin(localPhase + x * line.freq) * currentAmp;

          if (x === 0) bgCtx.moveTo(x, y);
          else bgCtx.lineTo(x, y);
        }
        bgCtx.stroke();
      }

      bgCtx.restore();
    }

    // Keep animating only while the waveform actually moves: during RECORDING, or while the
    // volume envelope is still decaying back to silence after the recording stops.
    function needsAnimation() {
      return panelVisible && (currentState === State.RECORDING || currentVolume > 0.001);
    }

    let rafId = null;

    function frame() {
      rafId = null;
      drawScene();
      if (needsAnimation()) rafId = requestAnimationFrame(frame);
    }

    // Wire up the controllers declared near the top of this file
    requestRender = () => {
      if (!panelVisible) return;
      if (rafId === null) rafId = requestAnimationFrame(frame);
    };

    stopRender = () => {
      if (rafId !== null) { cancelAnimationFrame(rafId); rafId = null; }
    };

    clearCanvas = () => {
      bgCtx.clearRect(0, 0, bgCanvas.width, bgCanvas.height);
    };
  }

  // --- Init ---
  setState(State.IDLE);
  loadSettings();
  startBgPoll();
});
