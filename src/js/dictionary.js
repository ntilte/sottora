// Pure in-memory RU/EN custom vocabulary tag editor (no hidden DOM fields).

import { MAX_DICT_TAGS, setNamedTimer, clearNamedTimer } from './state.js';

const LANG_META = {
  ru: { label: 'Словарь (RU)', placeholder: 'Русские слова (напр. Сбербанк)' },
  en: { label: 'Словарь (EN)', placeholder: 'English words (e.g. Kubernetes)' },
  uk: { label: 'Словарь (UK)', placeholder: 'Українські слова (напр. ПриватБанк)' },
  de: { label: 'Словарь (DE)', placeholder: 'Deutsche Wörter (z. B. München)' },
  auto: { label: 'Словарь (Auto)', placeholder: 'Введите слово и нажмите Enter' },
};

const NEAR_LIMIT_THRESHOLD = 25;

let dictTagsRu = [];
let dictTagsEng = [];
let tempHintText = '';
let onChangedCb = null;

let dictInput = null;
let dictTagsContainer = null;
let dictCounter = null;
let dictFilterHint = null;
let dictHeaderTitle = null;

function isTranslateMode() {
  const toggle = document.getElementById('settingTranslate');
  return Boolean(toggle && toggle.checked);
}

function getActiveDict() {
  return isTranslateMode() ? dictTagsEng : dictTagsRu;
}

function showTemporaryHint(message) {
  tempHintText = message;
  updateHintUi();
  setNamedTimer('dictHint', () => {
    tempHintText = '';
    updateHintUi();
  }, 2600);
}

function clearTemporaryHint() {
  tempHintText = '';
  clearNamedTimer('dictHint');
}

function updateHintUi(filter = '', visibleCount = 0, totalCount = 0) {
  if (!dictFilterHint) return;
  if (tempHintText) {
    dictFilterHint.textContent = tempHintText;
    dictFilterHint.classList.add('warn');
    dictFilterHint.classList.remove('hidden');
    return;
  }
  dictFilterHint.classList.remove('warn');
  if (filter && totalCount > 0) {
    dictFilterHint.textContent = `показано ${visibleCount} из ${totalCount}`;
    dictFilterHint.classList.remove('hidden');
  } else {
    dictFilterHint.classList.add('hidden');
  }
}

function splitCleanUnique(raw) {
  const seen = new Set();
  const out = [];
  for (const part of String(raw || '').split(',')) {
    const clean = part.trim();
    if (!clean) continue;
    const key = clean.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    out.push(clean);
    if (out.length >= MAX_DICT_TAGS) break;
  }
  return out;
}

export function setDictionaries(promptStr, translatePromptStr) {
  dictTagsRu = splitCleanUnique(promptStr);
  dictTagsEng = splitCleanUnique(translatePromptStr);
  renderTags(dictInput ? dictInput.value : '');
}

export function clearDictionaries() {
  dictTagsRu = [];
  dictTagsEng = [];
  clearTemporaryHint();
  if (dictInput) dictInput.value = '';
  renderTags('');
}

export function getDictionaryStrings() {
  return {
    prompt: dictTagsRu.join(', '),
    translatePrompt: dictTagsEng.join(', '),
  };
}

export function renderTags(filterText = '') {
  if (!dictTagsContainer) return;

  const translateMode = isTranslateMode();
  const langEl = document.getElementById('settingLang');
  const langKey = langEl ? langEl.value : 'ru';
  const meta = translateMode
    ? { label: 'Словарь (EN)', placeholder: 'Английские слова (напр. Sberbank)' }
    : (LANG_META[langKey] || LANG_META.auto);

  if (dictHeaderTitle) {
    dictHeaderTitle.textContent = meta.label;
  }
  if (dictInput) {
    dictInput.placeholder = meta.placeholder;
  }

  dictTagsContainer.replaceChildren();
  const filter = String(filterText || '').toLowerCase().trim();
  const activeDict = getActiveDict();
  let visibleCount = 0;

  activeDict.forEach((word, index) => {
    const tag = document.createElement('span');
    tag.className = translateMode ? 'dict-tag lang-en' : 'dict-tag';

    if (filter && !word.toLowerCase().includes(filter)) {
      tag.classList.add('filtered-out');
    } else {
      visibleCount += 1;
    }

    const text = document.createElement('span');
    text.textContent = word;

    const removeBtn = document.createElement('span');
    removeBtn.className = 'dict-tag-remove';
    removeBtn.textContent = '×';
    removeBtn.addEventListener('click', () => {
      getActiveDict().splice(index, 1);
      clearTemporaryHint();
      renderTags(dictInput ? dictInput.value : '');
      onChangedCb?.();
    });

    tag.append(text, removeBtn);
    dictTagsContainer.appendChild(tag);
  });

  if (dictCounter) {
    const len = activeDict.length;
    dictCounter.classList.toggle('near-limit', len >= NEAR_LIMIT_THRESHOLD && len < MAX_DICT_TAGS);
    dictCounter.classList.toggle('at-limit', len >= MAX_DICT_TAGS);
    if (len >= NEAR_LIMIT_THRESHOLD) {
      dictCounter.textContent = `${len}/${MAX_DICT_TAGS}`;
    } else if (len > 0) {
      dictCounter.textContent = `${len} сл.`;
    } else {
      dictCounter.textContent = '';
    }
  }

  updateHintUi(filter, visibleCount, activeDict.length);
}

function addWordsFromText(rawText) {
  const parts = String(rawText || '')
    .split(',')
    .map((w) => w.trim())
    .filter(Boolean);

  if (parts.length === 0) return;

  const activeDict = getActiveDict();
  const skipped = [];
  let addedAny = false;
  let hitLimit = false;
  let hitDuplicate = false;

  for (const word of parts) {
    if (activeDict.some((t) => t.toLowerCase() === word.toLowerCase())) {
      hitDuplicate = true;
      skipped.push(word);
      continue;
    }
    if (activeDict.length >= MAX_DICT_TAGS) {
      hitLimit = true;
      skipped.push(word);
      continue;
    }
    activeDict.push(word);
    addedAny = true;
  }

  if (addedAny) {
    onChangedCb?.();
  }

  if (skipped.length === 0) {
    clearTemporaryHint();
    if (dictInput) dictInput.value = '';
    renderTags('');
    return;
  }

  // Keep rejected terms in the input so the user sees why they were not added.
  if (dictInput) {
    dictInput.value = skipped.join(', ');
  }
  renderTags(dictInput ? dictInput.value : '');
  if (hitLimit) {
    showTemporaryHint(`Лимит: ${MAX_DICT_TAGS}/${MAX_DICT_TAGS} слов`);
  } else if (hitDuplicate) {
    showTemporaryHint('Уже в словаре');
  }
}

export function clearFilter() {
  clearTemporaryHint();
  if (dictInput && dictInput.value !== '') {
    dictInput.value = '';
  }
  renderTags('');
}

export function initDictionary({ onChanged } = {}) {
  onChangedCb = onChanged || null;
  dictInput = document.getElementById('dictInput');
  dictTagsContainer = document.getElementById('dictTagsContainer');
  dictCounter = document.getElementById('dictCounter');
  dictFilterHint = document.getElementById('dictFilterHint');
  dictHeaderTitle = document.getElementById('dictHeaderTitle');

  if (!dictInput) return;

  dictInput.addEventListener('input', () => {
    clearTemporaryHint();
    renderTags(dictInput.value);
  });

  dictInput.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' || e.key === ',') {
      e.preventDefault();
      addWordsFromText(dictInput.value);
    }
  });

  dictInput.addEventListener('paste', (e) => {
    const pasted = e.clipboardData?.getData('text') || '';
    if (!pasted.includes(',')) return;
    e.preventDefault();
    const start = dictInput.selectionStart ?? dictInput.value.length;
    const end = dictInput.selectionEnd ?? dictInput.value.length;
    const combined = dictInput.value.slice(0, start) + pasted + dictInput.value.slice(end);
    addWordsFromText(combined);
  });
}
