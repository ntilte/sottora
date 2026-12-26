// Shared application state, constants, and centralized timer registry.

export const State = Object.freeze({
  IDLE: 'idle',
  RECORDING: 'recording',
  TRANSCRIBING: 'transcribing',
  ERROR: 'error',
});

// Must match speech::SILENT_CLIP in the Rust backend.
export const SILENT_CLIP = 'Тишина — запись не отправлена';
export const MAX_DICT_TAGS = 30;
export const DEFAULT_HOTKEY = 'Ctrl+Shift+Space';
export const DEFAULT_PORT = 41215;
export const DEFAULT_GROQ_MODEL = 'whisper-large-v3-turbo';

export const appState = {
  currentState: State.IDLE,
  settingsOpen: false,
  panelVisible: false,
  serverOnline: false,
  serverFatalError: null,
  fatalDialogShown: false,
  cudaAvailable: true,
  isDownloading: false,
  selectedModelInstalled: true,
  engineStatus: { engine: 'local', local_loaded: true, has_groq_key: false },
  groqLimits: null,
  appVersion: '',
  currentHotkey: DEFAULT_HOTKEY,
  currentPort: DEFAULT_PORT,
};

const activeTimers = new Map();

export function setNamedTimer(name, fn, delayMs) {
  clearNamedTimer(name);
  const id = setTimeout(() => {
    activeTimers.delete(name);
    fn();
  }, delayMs);
  activeTimers.set(name, id);
  return id;
}

export function clearNamedTimer(name) {
  const id = activeTimers.get(name);
  if (id !== undefined) {
    clearTimeout(id);
    activeTimers.delete(name);
  }
}

export function clearAllTimers() {
  for (const id of activeTimers.values()) {
    clearTimeout(id);
  }
  activeTimers.clear();
}
