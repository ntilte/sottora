// Safe wrappers around Tauri v2 global IPC & plugin APIs (zero direct HTTP fetch).

function getTauri() {
  return typeof window !== 'undefined' ? window.__TAURI__ : null;
}

export async function invoke(cmd, args) {
  const tauri = getTauri();
  if (!tauri?.core?.invoke) {
    throw new Error(`Tauri IPC unavailable for command: ${cmd}`);
  }
  return args === undefined ? tauri.core.invoke(cmd) : tauri.core.invoke(cmd, args);
}

export async function listen(event, handler) {
  const tauri = getTauri();
  if (!tauri?.event?.listen) {
    console.error(`[Sottora] Tauri event API unavailable for: ${event}`);
    return () => {};
  }
  return tauri.event.listen(event, handler);
}

export function getCurrentWindow() {
  const tauri = getTauri();
  if (!tauri?.window?.getCurrentWindow) return null;
  try {
    return tauri.window.getCurrentWindow();
  } catch (e) {
    console.error('[Sottora] getCurrentWindow failed:', e);
    return null;
  }
}

export async function confirmDialog(message, { title = 'Sottora', kind = 'warning' } = {}) {
  const tauri = getTauri();
  if (tauri?.dialog?.confirm) {
    return Boolean(await tauri.dialog.confirm(message, { title, kind }));
  }
  return typeof window !== 'undefined' ? window.confirm(message) : false;
}

export async function messageDialog(message, { title = 'Sottora', kind = 'info' } = {}) {
  const tauri = getTauri();
  if (tauri?.dialog?.message) {
    await tauri.dialog.message(message, { title, kind });
    return;
  }
  console.error(`[Sottora] ${title}: ${message}`);
}

export async function openUrl(url) {
  const tauri = getTauri();
  if (!tauri?.opener?.openUrl) return;
  await tauri.opener.openUrl(url);
}

export async function getAppVersion() {
  const tauri = getTauri();
  if (!tauri?.app?.getVersion) return '';
  try {
    return (await tauri.app.getVersion()) || '';
  } catch {
    return '';
  }
}

export async function getServerHealth() {
  try {
    return (await invoke('get_server_health')) || null;
  } catch {
    return null;
  }
}

export async function getLoadProgress() {
  try {
    return (await invoke('get_load_progress')) || null;
  } catch {
    return null;
  }
}

export async function listInputDevices() {
  try {
    const devices = await invoke('list_input_devices');
    return Array.isArray(devices) ? devices : [];
  } catch {
    return [];
  }
}
