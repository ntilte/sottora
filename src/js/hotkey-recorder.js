// Layout-independent global hotkey recorder using physical KeyboardEvent.code.

import { DEFAULT_HOTKEY, appState } from './state.js';
import * as api from './tauri-api.js';

const MODIFIER_CODES = new Set([
  'ControlLeft', 'ControlRight',
  'ShiftLeft', 'ShiftRight',
  'AltLeft', 'AltRight',
  'MetaLeft', 'MetaRight',
  'OSLeft', 'OSRight',
]);

const CODE_MAP = {
  Space: 'Space',
  Backquote: 'Backquote',
  Minus: 'Minus',
  Equal: 'Equal',
  BracketLeft: 'BracketLeft',
  BracketRight: 'BracketRight',
  Backslash: 'Backslash',
  Semicolon: 'Semicolon',
  Quote: 'Quote',
  Comma: 'Comma',
  Period: 'Period',
  Slash: 'Slash',
  Insert: 'Insert',
  Delete: 'Delete',
  Home: 'Home',
  End: 'End',
  PageUp: 'PageUp',
  PageDown: 'PageDown',
  Pause: 'Pause',
  ScrollLock: 'ScrollLock',
  ArrowUp: 'ArrowUp',
  ArrowDown: 'ArrowDown',
  ArrowLeft: 'ArrowLeft',
  ArrowRight: 'ArrowRight',
};

const STANDALONE_KEYS = new Set(['Pause', 'ScrollLock']);
const FUNCTION_KEY_RE = /^F([1-9]|1[0-9]|2[0-4])$/;

let settingHotkey = null;
let hotkeyRecording = false;
let hotkeySaving = false;
let onHotkeyChangedCb = null;

// Map physical key codes to global-hotkey tokens so Cyrillic/DE/UK layouts behave like QWERTY.
export function mapPhysicalCode(code) {
  if (!code || MODIFIER_CODES.has(code)) return null;

  const keyMatch = /^Key([A-Z])$/.exec(code);
  if (keyMatch) return keyMatch[1];

  const digitMatch = /^Digit([0-9])$/.exec(code);
  if (digitMatch) return digitMatch[1];

  if (FUNCTION_KEY_RE.test(code)) return code;

  const numpadMatch = /^Numpad([0-9])$/.exec(code);
  if (numpadMatch) return `Numpad${numpadMatch[1]}`;

  return CODE_MAP[code] || null;
}

function isStandaloneAllowed(keyName) {
  return STANDALONE_KEYS.has(keyName) || FUNCTION_KEY_RE.test(keyName);
}

function setHintText(text) {
  const hint = settingHotkey?.querySelector('.hotkey-hint');
  if (hint) hint.textContent = text;
}

export function setDisplayedHotkey(combo) {
  const value = combo || DEFAULT_HOTKEY;
  appState.currentHotkey = value;
  const valSpan = settingHotkey?.querySelector('.hotkey-value');
  if (valSpan) valSpan.textContent = value;
}

export function isRecordingHotkey() {
  return hotkeyRecording;
}

function stopRecordingUi() {
  hotkeyRecording = false;
  if (settingHotkey) {
    settingHotkey.classList.remove('recording');
    setHintText('Нажмите...');
  }
}

export function initHotkeyRecorder({ onHotkeyChanged } = {}) {
  settingHotkey = document.getElementById('settingHotkey');
  onHotkeyChangedCb = onHotkeyChanged || null;
  if (!settingHotkey) return;

  settingHotkey.addEventListener('click', (e) => {
    e.preventDefault();
    e.stopPropagation();
    if (hotkeySaving) return;
    hotkeyRecording = true;
    setHintText('Нажмите...');
    settingHotkey.classList.add('recording');
  });

  document.addEventListener('keydown', async (e) => {
    if (!hotkeyRecording) return;
    e.preventDefault();
    e.stopPropagation();

    // Lone Escape cancels hotkey capture and is never bound as a hotkey.
    if (e.code === 'Escape' || e.key === 'Escape') {
      stopRecordingUi();
      return;
    }

    if (MODIFIER_CODES.has(e.code) || ['Control', 'Shift', 'Alt', 'Meta'].includes(e.key)) {
      return;
    }

    const keyName = mapPhysicalCode(e.code);
    if (!keyName) {
      setHintText('Неподдерживаемая клавиша');
      return;
    }

    const parts = [];
    if (e.ctrlKey) parts.push('Ctrl');
    if (e.altKey) parts.push('Alt');
    if (e.shiftKey) parts.push('Shift');
    if (e.metaKey) parts.push('Super');

    if (parts.length === 0 && !isStandaloneAllowed(keyName)) {
      setHintText('Нужен Ctrl/Alt/Shift');
      return;
    }

    parts.push(keyName);
    const combo = parts.join('+');
    stopRecordingUi();

    const prevCombo = appState.currentHotkey || DEFAULT_HOTKEY;
    if (combo === prevCombo) return;

    setDisplayedHotkey(combo);
    hotkeySaving = true;
    settingHotkey.disabled = true;

    try {
      await api.invoke('update_settings', { hotkey: combo });
      onHotkeyChangedCb?.(combo);
    } catch (err) {
      console.error('[Sottora] Hotkey update failed:', err);
      setDisplayedHotkey(prevCombo);
      onHotkeyChangedCb?.(prevCombo);
      await api.messageDialog(String(err), {
        title: 'Не удалось назначить хоткей',
        kind: 'error',
      });
    } finally {
      hotkeySaving = false;
      settingHotkey.disabled = false;
    }
  });

  document.addEventListener('click', (e) => {
    if (hotkeyRecording && !settingHotkey.contains(e.target)) {
      stopRecordingUi();
    }
  });
}
