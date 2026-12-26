// Serialized window visibility, drawer expand/collapse, and dormant render control.

import { appState } from './state.js';
import * as api from './tauri-api.js';
import { requestRender, stopRender, clearCanvas } from './canvas-renderer.js';

let panel = null;
let btnSettings = null;
let settingsView = null;
let onSettingsOpenCb = null;
let onSettingsCloseCb = null;

// Single serialized promise chain prevents overlapping 50ms/260ms/320ms animation races.
let animQueue = Promise.resolve();

function delay(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

function enqueue(task) {
  const run = animQueue.then(task, task);
  animQueue = run.catch(() => {});
  return run;
}

export function enterDormant() {
  appState.panelVisible = false;
  stopRender();
  clearCanvas();
  // Pause CSS animations and canvas rAF while panel is off-screen to conserve CPU/GPU.
  document.documentElement.classList.add('render-paused');
}

export function exitDormant() {
  appState.panelVisible = true;
  document.documentElement.classList.remove('render-paused');
  requestRender();
}

export function initWindowCtrl({ onSettingsOpen, onSettingsClose } = {}) {
  panel = document.getElementById('panel');
  btnSettings = document.getElementById('btnSettings');
  settingsView = document.getElementById('settingsView');
  onSettingsOpenCb = onSettingsOpen || null;
  onSettingsCloseCb = onSettingsClose || null;

  document.addEventListener('visibilitychange', () => {
    if (document.hidden) {
      stopRender();
      document.documentElement.classList.add('render-paused');
    } else if (appState.panelVisible) {
      document.documentElement.classList.remove('render-paused');
      requestRender();
    }
  });

  window.addEventListener('focus', () => {
    if (appState.panelVisible) requestRender();
  });
}

export function showWindow() {
  return enqueue(async () => {
    try {
      const alreadyVisible = appState.panelVisible;
      exitDormant();

      if (alreadyVisible) {
        if (panel) {
          panel.classList.remove('collapse-horizontal', 'pre-expand');
        }
        await api.invoke('show_window');
        const win = api.getCurrentWindow();
        if (win) await win.setFocus().catch(() => {});
        return;
      }

      if (panel) {
        panel.classList.remove('collapse-horizontal', 'expand-horizontal');
        panel.classList.add('pre-expand');
      }

      await api.invoke('show_window');
      const win = api.getCurrentWindow();
      if (win) await win.setFocus().catch(() => {});

      await delay(50);

      if (panel) {
        panel.classList.remove('pre-expand');
        panel.classList.add('expand-horizontal');
      }
    } catch (e) {
      console.error('[Sottora] showWindow:', e);
    }
  });
}

export function hideWindow() {
  return enqueue(async () => {
    try {
      if (!appState.panelVisible && !appState.settingsOpen) {
        enterDormant();
        return;
      }

      if (appState.settingsOpen) {
        appState.settingsOpen = false;
        if (panel) panel.classList.remove('settings-open');
        if (btnSettings) btnSettings.classList.remove('active');
        if (settingsView) settingsView.classList.add('hidden');
        onSettingsCloseCb?.();

        await api.invoke('toggle_settings_size', { expand: false }).catch((e) => {
          console.error('[Sottora] toggle_settings_size:', e);
        });
        await delay(320);
      }

      if (panel) {
        panel.classList.remove('expand-horizontal', 'pre-expand');
        // Force reflow at width:100% so CSS transition animates smoothly to 48px.
        void panel.offsetWidth;
        panel.classList.add('collapse-horizontal');
      }

      await api.invoke('hide_window');
      // Wait past 250ms CSS shrink and 260ms Rust OS hide before going dormant.
      await delay(280);
      enterDormant();
    } catch (e) {
      console.error('[Sottora] hideWindow:', e);
      enterDormant();
    }
  });
}

async function applySettingsOpen(target) {
  if (target === appState.settingsOpen) return;
  appState.settingsOpen = target;

  if (target) {
    if (settingsView) settingsView.classList.remove('hidden');
    if (panel) panel.classList.add('settings-open');
    if (btnSettings) btnSettings.classList.add('active');
    requestRender();
    onSettingsOpenCb?.();

    await api.invoke('toggle_settings_size', { expand: true }).catch((e) => {
      console.error('[Sottora] toggle_settings_size:', e);
    });
    await delay(320);
  } else {
    if (panel) panel.classList.remove('settings-open');
    if (btnSettings) btnSettings.classList.remove('active');
    onSettingsCloseCb?.();

    await api.invoke('toggle_settings_size', { expand: false }).catch((e) => {
      console.error('[Sottora] toggle_settings_size:', e);
    });
    await delay(320);
    if (!appState.settingsOpen && settingsView) {
      settingsView.classList.add('hidden');
    }
    requestRender();
  }
}

export function setSettingsOpen(open) {
  return enqueue(() => applySettingsOpen(Boolean(open)));
}

export function toggleSettings() {
  return enqueue(() => applySettingsOpen(!appState.settingsOpen));
}
