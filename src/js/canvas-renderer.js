// HiDPI dot-mesh backdrop and audio-reactive waveform renderer.

import { State, appState } from './state.js';

const LOGICAL_WIDTH = 390;
const LOGICAL_HEIGHT = 510;
const COLLAPSED_HEIGHT = 48;

const WAVE_LINES = [
  { color: 'rgba(80, 255, 200, 0.9)', maxAmp: 22, speed: 0.15, pOffset: 0, freq: 0.03 },
  { color: 'rgba(70, 220, 170, 0.8)', maxAmp: 16, speed: 0.12, pOffset: 2.1, freq: 0.04 },
  { color: 'rgba(100, 240, 255, 0.6)', maxAmp: 26, speed: 0.20, pOffset: 4.5, freq: 0.02 },
  { color: 'rgba(0, 180, 200, 0.5)', maxAmp: 12, speed: 0.08, pOffset: 1.2, freq: 0.035 },
];

let bgCanvas = null;
let bgCtx = null;
let settingsView = null;
let currentDpr = 0;
let rafId = null;

let currentVolume = 0;
let targetVolume = 0;
let phase = 0;

// Offscreen dot-mesh cache keyed by visible logical height; cleared on DPR change.
const meshCache = new Map();

function syncCanvasDpr() {
  if (!bgCanvas) return;
  const dpr = Math.max(1, window.devicePixelRatio || 1);
  const physW = Math.round(LOGICAL_WIDTH * dpr);
  const physH = Math.round(LOGICAL_HEIGHT * dpr);
  if (dpr === currentDpr && bgCanvas.width === physW && bgCanvas.height === physH) return;
  currentDpr = dpr;
  bgCanvas.width = physW;
  bgCanvas.height = physH;
  meshCache.clear();
}

function getMesh(maxVisY) {
  const cached = meshCache.get(maxVisY);
  if (cached) return cached;

  const off = document.createElement('canvas');
  off.width = Math.round(LOGICAL_WIDTH * currentDpr);
  off.height = Math.round(LOGICAL_HEIGHT * currentDpr);
  const octx = off.getContext('2d');
  octx.setTransform(currentDpr, 0, 0, currentDpr, 0, 0);
  octx.fillStyle = 'rgba(160, 240, 255, 0.12)';

  const spacing = 4;
  const intervalsX = Math.floor(LOGICAL_WIDTH / spacing);
  const startX = (LOGICAL_WIDTH - intervalsX * spacing) / 2;
  const startY = 4;

  for (let x = startX; x <= LOGICAL_WIDTH; x += spacing) {
    for (let y = startY; y <= maxVisY + 10; y += spacing) {
      octx.fillRect(x - 0.3, y - 0.3, 0.6, 0.6);
    }
  }

  meshCache.set(maxVisY, off);
  return off;
}

function drawScene() {
  if (!bgCanvas || !bgCtx) return;
  syncCanvasDpr();

  currentVolume += (targetVolume - currentVolume) * 0.15;
  if (appState.currentState !== State.RECORDING && currentVolume <= 0.001) {
    currentVolume = 0;
  }

  bgCtx.setTransform(1, 0, 0, 1, 0, 0);
  bgCtx.clearRect(0, 0, bgCanvas.width, bgCanvas.height);

  const isExpanded = settingsView && !settingsView.classList.contains('hidden');
  const maxVisY = isExpanded ? LOGICAL_HEIGHT : COLLAPSED_HEIGHT;
  bgCtx.drawImage(getMesh(maxVisY), 0, 0);

  if (appState.currentState !== State.RECORDING && currentVolume <= 0.001) return;

  const waveMidY = COLLAPSED_HEIGHT / 2;
  phase += 0.1;

  bgCtx.save();
  bgCtx.setTransform(currentDpr, 0, 0, currentDpr, 0, 0);
  bgCtx.globalCompositeOperation = 'screen';
  bgCtx.lineWidth = 2.5;
  bgCtx.lineCap = 'round';
  bgCtx.lineJoin = 'round';

  for (const line of WAVE_LINES) {
    bgCtx.beginPath();
    bgCtx.strokeStyle = line.color;

    for (let x = 0; x < LOGICAL_WIDTH; x += 2) {
      const xNorm = (x / LOGICAL_WIDTH) * 2 - 1;
      const envelope = Math.pow(Math.cos((xNorm * Math.PI) / 2), 2);
      const localPhase = phase * line.speed + line.pOffset;
      const currentAmp = (1.5 + line.maxAmp * currentVolume) * envelope;
      const y = waveMidY + Math.sin(localPhase + x * line.freq) * currentAmp;

      if (x === 0) bgCtx.moveTo(x, y);
      else bgCtx.lineTo(x, y);
    }
    bgCtx.stroke();
  }

  bgCtx.restore();
}

// Keep the rAF loop paused whenever the panel is hidden or idle to conserve CPU/GPU.
function needsAnimation() {
  return appState.panelVisible && (appState.currentState === State.RECORDING || currentVolume > 0.001);
}

function frame() {
  rafId = null;
  drawScene();
  if (needsAnimation()) {
    rafId = requestAnimationFrame(frame);
  }
}

export function initCanvas() {
  bgCanvas = document.getElementById('bgCanvas');
  settingsView = document.getElementById('settingsView');
  bgCtx = bgCanvas ? bgCanvas.getContext('2d', { alpha: true }) : null;
  if (bgCanvas && bgCtx) {
    syncCanvasDpr();
  }
}

export function requestRender() {
  if (!bgCtx || !appState.panelVisible) return;
  if (rafId === null) {
    rafId = requestAnimationFrame(frame);
  }
}

export function stopRender() {
  if (rafId !== null) {
    cancelAnimationFrame(rafId);
    rafId = null;
  }
}

export function clearCanvas() {
  if (!bgCanvas || !bgCtx) return;
  bgCtx.setTransform(1, 0, 0, 1, 0, 0);
  bgCtx.clearRect(0, 0, bgCanvas.width, bgCanvas.height);
}

export function setAudioLevel(rms) {
  let vol = 0;
  if (rms > 0) {
    vol = Math.min(1.0, Math.max(0.0, (Math.log10(rms) + 3.5) / 2.0));
  }
  targetVolume = vol;
  requestRender();
}

export function resetAudioLevel() {
  targetVolume = 0;
  currentVolume = 0;
}

export function decayAudioLevel() {
  targetVolume = 0;
}
