// Settings persistence, engine switching, Groq key management, and model download/delete.

import {
  DEFAULT_HOTKEY,
  DEFAULT_PORT,
  DEFAULT_GROQ_MODEL,
  appState,
  setNamedTimer,
  clearNamedTimer,
} from './state.js';
import * as api from './tauri-api.js';
import {
  fetchEngineStatus,
  startBgPoll,
  setGroqLimits,
} from './server-health.js';
import {
  setDictionaries,
  clearDictionaries,
  getDictionaryStrings,
  renderTags,
} from './dictionary.js';
import { setDisplayedHotkey } from './hotkey-recorder.js';
import { setSettingsOpen } from './window-ctrl.js';

let settingsView = null;
let settingEngine = null;
let settingGroqKey = null;
let btnClearGroqKey = null;
let settingGroqModel = null;
let settingInputDevice = null;
let settingLang = null;
let settingTranslate = null;
let settingModel = null;
let turboTranslateHint = null;
let settingDevice = null;
let modelDownloadRow = null;
let modelStatusText = null;
let btnDownloadModel = null;
let btnDeleteModel = null;
let memStatusText = null;
let btnToggleLoaded = null;
let modelProgressContainer = null;
let modelProgressFill = null;
let modelProgressText = null;
let btnSaveSettings = null;
let btnSaveSettingsText = null;
let saveIconLoading = null;
let saveIconOk = null;
let saveIconErr = null;
let btnResetSettings = null;
let settingsStatusbar = null;
let linkGroqKeys = null;

let lastStatusBarArgs = null;
let groqKeyBusy = false;
let saveInFlight = false;
let onHotkeyChangedCb = null;

function field(id, prop, fallback) {
  const el = document.getElementById(id);
  return el ? el[prop] : fallback;
}

function setChecked(id, value) {
  const el = document.getElementById(id);
  if (el) el.checked = Boolean(value);
}

function setSaveButtonState(mode, text) {
  if (saveIconLoading) saveIconLoading.classList.toggle('hidden', mode !== 'loading');
  if (saveIconOk) saveIconOk.classList.toggle('hidden', mode !== 'ok');
  if (saveIconErr) saveIconErr.classList.toggle('hidden', mode !== 'error');
  if (btnSaveSettingsText) btnSaveSettingsText.textContent = text;
}

function updateSaveButtonDisabled() {
  if (!btnSaveSettings) return;
  if (appState.isDownloading || saveInFlight) {
    btnSaveSettings.disabled = true;
    btnSaveSettings.title = appState.isDownloading ? 'Дождитесь окончания скачивания модели' : '';
    return;
  }
  const isGroq = appState.engineStatus.engine === 'groq';
  const shouldDisable = !isGroq && !appState.selectedModelInstalled;
  btnSaveSettings.disabled = shouldDisable;
  btnSaveSettings.title = shouldDisable ? 'Пожалуйста, сначала скачайте выбранную модель' : '';
}

export function updateTurboTranslateHint() {
  if (!turboTranslateHint || !settingModel || !settingTranslate) return;
  const show = settingModel.value === 'large-v3-turbo' && settingTranslate.checked;
  turboTranslateHint.classList.toggle('hidden', !show);
}

export function updateStatusBar(model, device) {
  lastStatusBarArgs = [model, device];
  if (!settingsStatusbar) return;

  const version = appState.appVersion ? ` • v${appState.appVersion}` : '';
  if (appState.engineStatus.engine === 'groq') {
    // Groq translation always runs on whisper-large-v3 because turbo cannot translate.
    const groqModel = (settingTranslate && settingTranslate.checked)
      ? 'whisper-large-v3'
      : (settingGroqModel ? settingGroqModel.value : DEFAULT_GROQ_MODEL);
    settingsStatusbar.textContent = `Groq • ${groqModel}${version}`;
    return;
  }

  const modelName = model || 'medium';
  const deviceName = device === 'cuda' ? 'CUDA' : 'CPU';
  const unloaded = appState.engineStatus.local_loaded ? '' : ' • выгружена';
  const prettyModel = modelName.charAt(0).toUpperCase() + modelName.slice(1);
  settingsStatusbar.textContent = `${prettyModel} • ${deviceName}${unloaded}${version}`;
}

function refreshStatusBar() {
  if (lastStatusBarArgs) {
    updateStatusBar(...lastStatusBarArgs);
  }
}

export function renderEngineUi() {
  const isGroq = appState.engineStatus.engine === 'groq';
  if (settingsView) settingsView.classList.toggle('engine-groq', isGroq);
  if (settingEngine) settingEngine.value = appState.engineStatus.engine;

  if (settingGroqKey) {
    settingGroqKey.placeholder = appState.engineStatus.has_groq_key
      ? '•••••••• сохранён'
      : 'gsk_…  + Enter';
  }
  if (btnClearGroqKey) {
    btnClearGroqKey.classList.toggle('hidden', !appState.engineStatus.has_groq_key);
  }

  if (memStatusText && btnToggleLoaded) {
    if (!appState.engineStatus.local_loaded) {
      memStatusText.textContent = 'Выгружена';
      memStatusText.className = 'model-status-text not-installed';
      btnToggleLoaded.textContent = 'Загрузить';
      btnToggleLoaded.className = 'btn-download-model';
      btnToggleLoaded.title = 'Запустить локальное распознавание';
    } else if (appState.serverFatalError) {
      memStatusText.textContent = 'Ошибка';
      memStatusText.className = 'model-status-text error';
      btnToggleLoaded.textContent = 'Выгрузить';
      btnToggleLoaded.className = 'btn-delete-model';
      btnToggleLoaded.title = 'Остановить локальный сервер';
    } else {
      memStatusText.textContent = appState.serverOnline ? '✓ Загружена' : 'Загрузка…';
      memStatusText.className = `model-status-text ${appState.serverOnline ? 'installed' : ''}`.trim();
      btnToggleLoaded.textContent = 'Выгрузить';
      btnToggleLoaded.className = 'btn-delete-model';
      btnToggleLoaded.title = 'Освободить видеопамять и ОЗУ, не закрывая программу';
    }
  }

  if (btnDownloadModel && !appState.isDownloading) {
    btnDownloadModel.disabled = !appState.engineStatus.local_loaded;
    btnDownloadModel.title = appState.engineStatus.local_loaded
      ? 'Скачать и установить модель'
      : 'Сначала загрузите модель в память';
  }

  updateSaveButtonDisabled();
  updateTurboTranslateHint();
  refreshStatusBar();
}

export async function refreshEngine() {
  await fetchEngineStatus();
  renderEngineUi();
}

function resetProgressUi() {
  clearNamedTimer('downloadHide');
  if (modelProgressContainer) modelProgressContainer.classList.add('hidden');
  if (modelProgressFill) {
    modelProgressFill.classList.remove('error');
    modelProgressFill.style.width = '0%';
  }
  if (modelProgressText) modelProgressText.textContent = '0%';
}

export async function checkSelectedModelStatus() {
  if (!settingModel) return;
  const selectedModel = settingModel.value;

  if (!selectedModel) {
    appState.selectedModelInstalled = true;
    if (modelDownloadRow) modelDownloadRow.classList.add('hidden');
    updateSaveButtonDisabled();
    return;
  }

  try {
    const isDownloaded = Boolean(await api.invoke('is_model_downloaded', { model: selectedModel }));
    appState.selectedModelInstalled = isDownloaded;

    if (modelDownloadRow) modelDownloadRow.classList.remove('hidden');

    if (isDownloaded) {
      if (modelStatusText) {
        modelStatusText.textContent = '✓ Установлена';
        modelStatusText.className = 'model-status-text installed';
      }
      if (btnDownloadModel) btnDownloadModel.classList.add('hidden');
      if (btnDeleteModel) btnDeleteModel.classList.remove('hidden');
    } else {
      if (modelStatusText) {
        modelStatusText.textContent = '⚠ Не установлена';
        modelStatusText.className = 'model-status-text not-installed';
      }
      if (btnDownloadModel) {
        btnDownloadModel.classList.remove('hidden');
        btnDownloadModel.textContent = 'Скачать';
      }
      if (btnDeleteModel) btnDeleteModel.classList.add('hidden');
    }
  } catch (e) {
    console.error('[Sottora] Error checking model status:', e);
  }

  renderEngineUi();
}

export async function updateModelOptionsLabels() {
  if (!settingModel) return;
  const options = Array.from(settingModel.options);
  for (const opt of options) {
    const val = opt.value;
    if (!val || opt.disabled) continue;
    try {
      const base = opt.dataset.label || opt.textContent.replace(/^[✓↓]\s*/, '');
      opt.dataset.label = base;
      const isDownloaded = Boolean(await api.invoke('is_model_downloaded', { model: val }));
      opt.textContent = `${isDownloaded ? '✓' : '↓'} ${base}`;
    } catch (e) {
      console.error(`[Sottora] Failed to check status for ${val}:`, e);
    }
  }
}

export async function refreshInputDevices(preferredName) {
  if (!settingInputDevice) return;
  const selected = preferredName !== undefined ? preferredName : settingInputDevice.value;
  const devices = await api.listInputDevices();

  settingInputDevice.textContent = '';

  const defaultOpt = document.createElement('option');
  defaultOpt.value = '';
  defaultOpt.textContent = 'По умолчанию (Windows)';
  settingInputDevice.appendChild(defaultOpt);

  for (const name of devices) {
    const opt = document.createElement('option');
    opt.value = name;
    opt.textContent = name;
    settingInputDevice.appendChild(opt);
  }

  if (selected && !devices.includes(selected)) {
    const offlineOpt = document.createElement('option');
    offlineOpt.value = selected;
    offlineOpt.textContent = `${selected} (отключён)`;
    settingInputDevice.appendChild(offlineOpt);
  }

  settingInputDevice.value = selected || '';
  settingInputDevice.title = selected || 'По умолчанию (Windows)';
}

export function collectSettings() {
  const { prompt, translatePrompt } = getDictionaryStrings();
  return {
    port: appState.currentPort,
    language: settingLang ? settingLang.value : 'ru',
    model: settingModel ? settingModel.value : 'medium',
    device: field('settingDevice', 'checked', false) ? 'cuda' : 'cpu',
    hotkey: appState.currentHotkey || DEFAULT_HOTKEY,
    autoType: field('settingAutoType', 'checked', true),
    autoCopy: field('settingAutoCopy', 'checked', false),
    autoEnter: field('settingAutoEnter', 'checked', false),
    autostart: field('settingAutostart', 'checked', false),
    prompt,
    translatePrompt,
    translateToEnglish: field('settingTranslate', 'checked', false),
    groqModel: settingGroqModel ? settingGroqModel.value : DEFAULT_GROQ_MODEL,
    inputDevice: settingInputDevice ? settingInputDevice.value : '',
  };
}

export async function autoSaveToggles() {
  try {
    const next = collectSettings();
    // Persist only instant toggles/dictionary/language; model/device wait for Save.
    await api.invoke('update_settings', {
      language: next.language,
      autoType: next.autoType,
      autoCopy: next.autoCopy,
      autoEnter: next.autoEnter,
      autostart: next.autostart,
      prompt: next.prompt,
      translatePrompt: next.translatePrompt,
      translateToEnglish: next.translateToEnglish,
      groqModel: next.groqModel,
      inputDevice: next.inputDevice,
    });
  } catch (e) {
    console.error('[Sottora] autoSaveToggles:', e);
  }
}

export async function loadSettings() {
  // Resolve binary version in parallel and update footer once ready.
  api.getAppVersion().then((v) => {
    if (!v) return;
    appState.appVersion = v;
    refreshStatusBar();
  });

  try {
    const s = await api.invoke('get_settings');
    appState.currentPort = s.port || DEFAULT_PORT;

    const hotkey = s.hotkey || DEFAULT_HOTKEY;
    setDisplayedHotkey(hotkey);
    onHotkeyChangedCb?.(hotkey);

    if (settingLang) settingLang.value = s.language;
    if (settingModel) settingModel.value = s.model;
    setChecked('settingDevice', s.device === 'cuda');
    setChecked('settingAutoType', s.auto_type);
    setChecked('settingAutoEnter', s.auto_enter);
    setChecked('settingAutoCopy', s.auto_copy);
    setChecked('settingAutostart', s.autostart);
    setChecked('settingTranslate', s.translate_to_english);
    if (settingGroqModel && s.groq_model) settingGroqModel.value = s.groq_model;
    await refreshInputDevices(s.input_device || '');

    setDictionaries(s.prompt, s.translate_prompt);
    updateTurboTranslateHint();
    updateStatusBar(s.model, s.device);

    await updateModelOptionsLabels();
    await checkSelectedModelStatus();
    await refreshEngine();

    try {
      setGroqLimits(await api.invoke('get_groq_limits'));
    } catch {
      // No saved quota snapshot yet.
    }
  } catch (e) {
    console.error(`[Sottora] get_settings ERR: ${e}`);
  }
}

export async function saveSettings() {
  if (saveInFlight || appState.isDownloading) return;
  clearNamedTimer('saveReset');
  clearNamedTimer('saveClose');

  saveInFlight = true;
  updateSaveButtonDisabled();

  try {
    const previous = await api.invoke('get_settings');
    const next = collectSettings();
    const newModel = next.model;
    const newDevice = next.device;

    await fetchEngineStatus();
    const canHotSwap = appState.engineStatus.engine === 'local' && appState.engineStatus.local_loaded;
    const modelOrDeviceChanged = newModel !== previous.model || newDevice !== previous.device;

    // Hot-swap the model BEFORE persisting model/device so a failed load never corrupts settings.json.
    if (canHotSwap && modelOrDeviceChanged) {
      setSaveButtonState('loading', 'Загрузка в память...');
      try {
        await api.invoke('load_model', { model: newModel, device: newDevice });
      } catch (loadErr) {
        console.error('[Sottora] Model load error:', loadErr);
        setSaveButtonState('error', 'Ошибка загрузки');
        setNamedTimer('saveReset', () => {
          setSaveButtonState('idle', 'Сохранить');
          saveInFlight = false;
          updateSaveButtonDisabled();
        }, 3000);
        return;
      }
    }

    await api.invoke('update_settings', next);
    updateStatusBar(newModel, newDevice);

    setSaveButtonState(
      'ok',
      canHotSwap && modelOrDeviceChanged ? 'Загружено и сохранено!' : 'Сохранено!',
    );

    setNamedTimer('saveClose', () => {
      setSaveButtonState('idle', 'Сохранить');
      saveInFlight = false;
      updateSaveButtonDisabled();
      if (appState.settingsOpen) {
        setSettingsOpen(false);
      }
    }, 1500);
  } catch (e) {
    console.error('[Sottora] saveSettings:', e);
    setSaveButtonState('error', 'Ошибка');
    setNamedTimer('saveReset', () => {
      setSaveButtonState('idle', 'Сохранить');
      saveInFlight = false;
      updateSaveButtonDisabled();
    }, 2000);
  }
}

async function handleDownloadModel(e) {
  e.preventDefault();
  e.stopPropagation();
  if (appState.isDownloading) return;

  const selectedModel = settingModel?.value;
  if (!selectedModel) return;
  const selectedDevice = (settingDevice && settingDevice.checked) ? 'cuda' : 'cpu';

  clearNamedTimer('downloadHide');
  appState.isDownloading = true;

  if (settingModel) settingModel.disabled = true;
  if (settingEngine) settingEngine.disabled = true;
  if (btnToggleLoaded) btnToggleLoaded.disabled = true;
  if (btnDownloadModel) btnDownloadModel.disabled = true;
  if (btnDeleteModel) btnDeleteModel.disabled = true;
  if (btnResetSettings) btnResetSettings.disabled = true;
  if (settingDevice) settingDevice.disabled = true;
  updateSaveButtonDisabled();

  if (modelProgressContainer) {
    modelProgressContainer.classList.remove('hidden');
  }
  if (modelProgressFill) {
    modelProgressFill.classList.remove('error');
    modelProgressFill.style.width = '0%';
  }
  if (modelProgressText) {
    modelProgressText.textContent = 'Подключение к серверу...';
  }

  let pollActive = true;
  const pollDownloadProgress = async () => {
    if (!pollActive) return;
    const data = await api.getLoadProgress();
    if (!pollActive) return;

    if (data?.active) {
      const pct = Math.min(100, Math.max(0, Number(data.percentage) || 0));
      if (modelProgressFill) modelProgressFill.style.width = `${pct}%`;

      if (modelProgressText) {
        if (data.stage === 'downloading') {
          const speed = data.speed_kb_s ? ` • ${data.speed_kb_s} КБ/с` : '';
          const eta = data.eta ? ` • ${data.eta}` : '';
          modelProgressText.textContent = `Скачивание: ${pct}% (${data.downloaded_mb} / ${data.total_mb} МБ)${speed}${eta}`;
        } else if (data.stage === 'loading') {
          modelProgressText.textContent = `Загрузка в память: ${pct}% • ${data.eta || 'Подготовка...'}`;
        } else {
          modelProgressText.textContent = 'Подготовка...';
        }
      }
    }

    if (pollActive) {
      setNamedTimer('downloadProgress', pollDownloadProgress, 500);
    }
  };

  setNamedTimer('downloadProgress', pollDownloadProgress, 500);

  try {
    await api.invoke('load_model', { model: selectedModel, device: selectedDevice });

    pollActive = false;
    clearNamedTimer('downloadProgress');

    // Sync settings & footer with the newly loaded model/device.
    await api.invoke('update_settings', { model: selectedModel, device: selectedDevice });
    updateStatusBar(selectedModel, selectedDevice);

    if (modelProgressFill) {
      modelProgressFill.classList.remove('error');
      modelProgressFill.style.width = '100%';
    }
    if (modelProgressText) {
      modelProgressText.textContent = '✓ Успешно установлено!';
    }

    setNamedTimer('downloadHide', () => {
      if (modelProgressContainer) modelProgressContainer.classList.add('hidden');
    }, 2000);
  } catch (err) {
    console.error('[Sottora] Model load failed:', err);
    pollActive = false;
    clearNamedTimer('downloadProgress');

    if (modelProgressFill) {
      modelProgressFill.classList.add('error');
      modelProgressFill.style.width = '100%';
    }
    if (modelProgressText) {
      modelProgressText.textContent = `Ошибка: ${err}`;
    }
  } finally {
    pollActive = false;
    clearNamedTimer('downloadProgress');
    appState.isDownloading = false;

    if (settingModel) settingModel.disabled = false;
    if (settingEngine) settingEngine.disabled = false;
    if (btnToggleLoaded) btnToggleLoaded.disabled = false;
    if (btnResetSettings) btnResetSettings.disabled = false;
    if (btnDeleteModel) btnDeleteModel.disabled = false;
    // Preserve CUDA capability check so CPU-only machines never re-enable CUDA toggle.
    if (settingDevice) settingDevice.disabled = !appState.cudaAvailable;

    await updateModelOptionsLabels();
    await checkSelectedModelStatus();
  }
}

async function handleDeleteModel(e) {
  e.preventDefault();
  e.stopPropagation();

  const selectedModel = settingModel?.value;
  if (!selectedModel) return;

  const confirmDel = await api.confirmDialog(
    `Удалить файлы модели "${selectedModel}" с диска безвозвратно?`,
    { title: 'Удаление модели', kind: 'warning' },
  );
  if (!confirmDel) return;

  btnDeleteModel.disabled = true;
  try {
    await api.invoke('delete_model', { model: selectedModel });
    await api.messageDialog(`Модель "${selectedModel}" успешно удалена с диска.`, {
      title: 'Успех',
      kind: 'info',
    });
  } catch (err) {
    console.error('[Sottora] delete_model ERR:', err);
    await api.messageDialog(String(err), { title: 'Не удалось удалить', kind: 'error' });
  } finally {
    btnDeleteModel.disabled = false;
    await updateModelOptionsLabels();
    await checkSelectedModelStatus();
  }
}

async function saveGroqKey() {
  if (groqKeyBusy || !settingGroqKey) return;
  const key = settingGroqKey.value.trim();
  if (!key) return;

  groqKeyBusy = true;
  settingGroqKey.disabled = true;
  if (btnClearGroqKey) btnClearGroqKey.disabled = true;

  try {
    appState.engineStatus = await api.invoke('set_groq_key', { key });
    settingGroqKey.value = '';
    settingGroqKey.blur();
  } catch (err) {
    console.error('[Sottora] set_groq_key:', err);
    await api.messageDialog(String(err), { title: 'Не удалось сохранить ключ', kind: 'error' });
  } finally {
    groqKeyBusy = false;
    settingGroqKey.disabled = false;
    if (btnClearGroqKey) btnClearGroqKey.disabled = false;
    renderEngineUi();
    startBgPoll();
  }
}

async function clearGroqKey(e) {
  e.preventDefault();
  e.stopPropagation();
  if (groqKeyBusy || !appState.engineStatus.has_groq_key) return;

  const confirmed = await api.confirmDialog(
    'Удалить сохранённый API-ключ Groq из Диспетчера учётных данных Windows?',
    { title: 'Удалить API-ключ', kind: 'warning' },
  );
  if (!confirmed) return;

  groqKeyBusy = true;
  if (btnClearGroqKey) btnClearGroqKey.disabled = true;
  if (settingGroqKey) settingGroqKey.disabled = true;

  try {
    appState.engineStatus = await api.invoke('set_groq_key', { key: '' });
  } catch (err) {
    console.error('[Sottora] clear set_groq_key:', err);
    await api.messageDialog(String(err), { title: 'Не удалось удалить ключ', kind: 'error' });
  } finally {
    groqKeyBusy = false;
    if (btnClearGroqKey) btnClearGroqKey.disabled = false;
    if (settingGroqKey) settingGroqKey.disabled = false;
    renderEngineUi();
    startBgPoll();
  }
}

export async function resetSettings() {
  if (appState.isDownloading) return;

  const confirmReset = await api.confirmDialog(
    'Эта операция удалит все добавленные вами слова, настройки языка и сбросит хоткей на Ctrl+Shift+Space.\n\nПродолжить?',
    { title: 'Сбросить настройки?', kind: 'warning' },
  );
  if (!confirmReset) return;

  if (btnResetSettings) btnResetSettings.disabled = true;
  try {
    let previous = null;
    try {
      previous = await api.invoke('get_settings');
    } catch {
      previous = null;
    }

    appState.currentPort = DEFAULT_PORT;
    if (settingLang) settingLang.value = 'ru';
    if (settingModel) settingModel.value = 'medium';
    if (settingGroqModel) settingGroqModel.value = DEFAULT_GROQ_MODEL;
    await refreshInputDevices('');
    setChecked('settingDevice', false);
    setChecked('settingAutoType', true);
    setChecked('settingAutoEnter', false);
    setChecked('settingAutoCopy', false);
    setChecked('settingAutostart', false);
    setChecked('settingTranslate', false);

    setDisplayedHotkey(DEFAULT_HOTKEY);
    onHotkeyChangedCb?.(DEFAULT_HOTKEY);
    clearDictionaries();
    resetProgressUi();

    // Persist factory defaults BEFORE set_engine('local') so any spawned server starts with defaults.
    await api.invoke('update_settings', collectSettings());

    if (appState.engineStatus.engine !== 'local') {
      try {
        appState.engineStatus = await api.invoke('set_engine', { engine: 'local' });
        appState.serverOnline = false;
        startBgPoll();
      } catch (err) {
        console.error('[Sottora] reset set_engine:', err);
      }
    } else if (
      appState.engineStatus.local_loaded
      && previous
      && (previous.model !== 'medium' || previous.device !== 'cpu')
    ) {
      const medInstalled = await api.invoke('is_model_downloaded', { model: 'medium' }).catch(() => false);
      if (medInstalled) {
        await api.invoke('load_model', { model: 'medium', device: 'cpu' }).catch((err) => {
          console.error('[Sottora] reset load_model:', err);
        });
      }
    }

    updateTurboTranslateHint();
    updateStatusBar('medium', 'cpu');
    await updateModelOptionsLabels();
    await checkSelectedModelStatus();
    renderEngineUi();
  } catch (err) {
    console.error('[Sottora] resetSettings ERR:', err);
    await api.messageDialog(String(err), { title: 'Ошибка сброса настроек', kind: 'error' });
  } finally {
    if (btnResetSettings) btnResetSettings.disabled = false;
  }
}

export function initSettings({ onHotkeyChanged } = {}) {
  onHotkeyChangedCb = onHotkeyChanged || null;

  settingsView = document.getElementById('settingsView');
  settingEngine = document.getElementById('settingEngine');
  settingGroqKey = document.getElementById('settingGroqKey');
  btnClearGroqKey = document.getElementById('btnClearGroqKey');
  settingGroqModel = document.getElementById('settingGroqModel');
  settingInputDevice = document.getElementById('settingInputDevice');
  settingLang = document.getElementById('settingLang');
  settingTranslate = document.getElementById('settingTranslate');
  settingModel = document.getElementById('settingModel');
  turboTranslateHint = document.getElementById('turboTranslateHint');
  settingDevice = document.getElementById('settingDevice');
  modelDownloadRow = document.getElementById('modelDownloadRow');
  modelStatusText = document.getElementById('modelStatusText');
  btnDownloadModel = document.getElementById('btnDownloadModel');
  btnDeleteModel = document.getElementById('btnDeleteModel');
  memStatusText = document.getElementById('memStatusText');
  btnToggleLoaded = document.getElementById('btnToggleLoaded');
  modelProgressContainer = document.getElementById('modelProgressContainer');
  modelProgressFill = document.getElementById('modelProgressFill');
  modelProgressText = document.getElementById('modelProgressText');
  btnSaveSettings = document.getElementById('btnSaveSettings');
  btnSaveSettingsText = document.getElementById('btnSaveSettingsText');
  saveIconLoading = document.getElementById('saveIconLoading');
  saveIconOk = document.getElementById('saveIconOk');
  saveIconErr = document.getElementById('saveIconErr');
  btnResetSettings = document.getElementById('btnResetSettings');
  settingsStatusbar = document.getElementById('settingsStatusbar');
  linkGroqKeys = document.getElementById('linkGroqKeys');

  if (btnSaveSettings) {
    btnSaveSettings.addEventListener('click', (e) => {
      e.preventDefault();
      saveSettings();
    });
  }

  if (btnResetSettings) {
    btnResetSettings.addEventListener('click', (e) => {
      e.preventDefault();
      resetSettings();
    });
  }

  if (btnDownloadModel) {
    btnDownloadModel.addEventListener('click', handleDownloadModel);
  }

  if (btnDeleteModel) {
    btnDeleteModel.addEventListener('click', handleDeleteModel);
  }

  ['settingAutoType', 'settingAutoEnter', 'settingAutoCopy', 'settingAutostart'].forEach((id) => {
    const el = document.getElementById(id);
    if (el) el.addEventListener('change', autoSaveToggles);
  });

  if (settingInputDevice) {
    settingInputDevice.addEventListener('change', () => {
      settingInputDevice.title = settingInputDevice.value || 'По умолчанию (Windows)';
      autoSaveToggles();
    });
  }

  if (settingLang) {
    settingLang.addEventListener('change', () => {
      const dictInput = document.getElementById('dictInput');
      renderTags(dictInput ? dictInput.value : '');
      autoSaveToggles();
    });
  }

  if (settingTranslate) {
    settingTranslate.addEventListener('change', () => {
      const dictInput = document.getElementById('dictInput');
      renderTags(dictInput ? dictInput.value : '');
      updateTurboTranslateHint();
      autoSaveToggles();
      renderEngineUi();
    });
  }

  if (settingGroqModel) {
    settingGroqModel.addEventListener('change', () => {
      autoSaveToggles();
      renderEngineUi();
    });
  }

  if (settingModel) {
    settingModel.addEventListener('change', async () => {
      resetProgressUi();
      updateTurboTranslateHint();
      await checkSelectedModelStatus();
    });
  }

  if (settingEngine) {
    settingEngine.addEventListener('change', async () => {
      const wanted = settingEngine.value;
      settingEngine.disabled = true;
      try {
        appState.engineStatus = await api.invoke('set_engine', { engine: wanted });
      } catch (err) {
        console.error('[Sottora] set_engine:', err);
      } finally {
        settingEngine.disabled = false;
      }
      appState.serverOnline = false;
      renderEngineUi();
      startBgPoll();
      if (wanted === 'groq' && !appState.engineStatus.has_groq_key && settingGroqKey) {
        settingGroqKey.focus();
      }
    });
  }

  if (settingGroqKey) {
    settingGroqKey.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') {
        e.preventDefault();
        saveGroqKey();
      }
    });
    settingGroqKey.addEventListener('change', saveGroqKey);
  }

  if (btnClearGroqKey) {
    btnClearGroqKey.addEventListener('click', clearGroqKey);
  }

  if (linkGroqKeys) {
    linkGroqKeys.addEventListener('click', (e) => {
      e.preventDefault();
      api.openUrl('https://console.groq.com/keys').catch((err) => console.error(err));
    });
  }

  if (btnToggleLoaded) {
    btnToggleLoaded.addEventListener('click', async (e) => {
      e.preventDefault();
      e.stopPropagation();
      btnToggleLoaded.disabled = true;
      try {
        if (appState.engineStatus.local_loaded) {
          await api.invoke('unload_local_model');
        } else {
          await api.invoke('load_local_model');
        }
      } catch (err) {
        console.error('[Sottora] toggle model:', err);
      } finally {
        btnToggleLoaded.disabled = false;
      }
      appState.serverOnline = false;
      appState.serverFatalError = null;
      await refreshEngine();
      startBgPoll();
    });
  }
}
