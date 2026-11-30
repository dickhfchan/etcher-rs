// etcher-rs UI. No framework, no build step; talks to the Rust backend via
// Tauri's global API (`withGlobalTauri`).
'use strict';

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const state = {
  image: null,          // ImageView from the backend
  imageLoading: false,
  urlMode: false,
  drives: [],           // DriveView[] (latest scan)
  selected: [],         // device paths chosen as targets
  showHidden: false,
  phase: 'select',      // 'select' | 'flashing' | 'finished'
  stage: null,          // 'authorizing' | 'flashing'
  progress: null,       // helper `state` payload
  failures: [],         // helper `fail` payloads
  outcome: null,        // { kind: 'done' | 'cancelled' | 'skipped' | 'auth-cancelled' | 'error', results?, message? }
};

// ---- helpers ---------------------------------------------------------------

/** Build a DOM element; strings become text nodes (never HTML). */
function h(tag, attrs = {}, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v === false || v == null) continue;
    if (k.startsWith('on')) el.addEventListener(k.slice(2), v);
    else if (k === 'class') el.className = v;
    else el.setAttribute(k, v === true ? '' : v);
  }
  for (const c of children.flat()) {
    if (c == null || c === false) continue;
    el.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return el;
}

function bytes(n) {
  if (n == null) return '?';
  const units = ['B', 'kB', 'MB', 'GB', 'TB'];
  let i = 0;
  while (n >= 1000 && i < units.length - 1) { n /= 1000; i++; }
  return i === 0 ? `${n} B` : `${n.toFixed(1)} ${units[i]}`;
}

function duration(s) {
  if (s == null || !isFinite(s)) return '';
  s = Math.max(0, Math.round(s));
  const m = Math.floor(s / 60);
  return m > 0 ? `${m}m ${String(s % 60).padStart(2, '0')}s` : `${s}s`;
}

let toastTimer;
function toast(msg) {
  const t = document.getElementById('toast');
  t.textContent = msg;
  t.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => (t.hidden = true), 6000);
}

const selectedDrives = () => state.selected.map(d => state.drives.find(x => x.device === d)).filter(Boolean);

// ---- actions ----------------------------------------------------------------

async function loadImage(location) {
  if (!location) return;
  state.imageLoading = true;
  state.urlMode = false;
  render();
  try {
    state.image = await invoke('inspect_image', { location });
    await refreshDrives(); // statuses depend on the image (size, location)
    // Drop targets that became invalid for this image.
    state.selected = state.selected.filter(d => state.drives.find(x => x.device === d)?.selectable);
  } catch (e) {
    state.image = null;
    toast(`Couldn't open image: ${e}`);
  } finally {
    state.imageLoading = false;
    render();
  }
}

async function pickFile() {
  const path = await invoke('pick_image');
  if (path) loadImage(path);
}

async function refreshDrives() {
  try {
    state.drives = await invoke('list_drives', { showHidden: true });
  } catch (e) {
    toast(`Couldn't list drives: ${e}`);
    return;
  }
  // A selected drive that disappeared is deselected.
  const before = state.selected.length;
  state.selected = state.selected.filter(d => state.drives.some(x => x.device === d));
  if (before !== state.selected.length && state.phase === 'select') toast('A selected drive was removed.');
}

async function startFlash() {
  state.phase = 'flashing';
  state.stage = 'authorizing';
  state.progress = null;
  state.failures = [];
  state.outcome = null;
  render();
  try {
    await invoke('start_flash', { devices: state.selected });
  } catch (e) {
    state.phase = 'select';
    toast(String(e));
    render();
  }
}

function resetForAnother() {
  state.phase = 'select';
  state.selected = [];
  state.outcome = null;
  state.progress = null;
  render();
}

// ---- backend events ----------------------------------------------------------

listen('flash-stage', e => { state.stage = e.payload; render(); });
listen('flash-state', e => { state.progress = e.payload; render(); });
listen('flash-fail', e => { state.failures.push(e.payload); render(); });
listen('flash-done', e => { state.outcome = { kind: 'done', results: e.payload }; });
listen('flash-ended', e => { state.outcome = { kind: e.payload }; });
listen('flash-error', e => { state.outcome = { kind: 'error', message: String(e.payload) }; });
listen('flash-finished', () => {
  if (state.outcome?.kind === 'auth-cancelled') {
    state.phase = 'select';
    toast('Authorization was cancelled; nothing was written.');
  } else {
    state.phase = 'finished';
  }
  render();
});
listen('close-requested-while-flashing', () => document.getElementById('quit-dialog').showModal());

listen('tauri://drag-enter', () => document.body.classList.add('dragging'));
listen('tauri://drag-leave', () => document.body.classList.remove('dragging'));
listen('tauri://drag-drop', e => {
  document.body.classList.remove('dragging');
  const path = e.payload?.paths?.[0];
  if (path && state.phase === 'select') loadImage(path);
});

// ---- rendering ------------------------------------------------------------------

function renderImage() {
  const body = document.getElementById('image-body');
  const busy = state.phase !== 'select';
  if (state.imageLoading) return [h('div', { class: 'spinner' }), h('div', { class: 'meta' }, 'Reading image…')];
  if (state.image) {
    const img = state.image;
    const size = img.size == null ? `${bytes(img.compressed_size)} download` : `${img.size_estimated ? '~' : ''}${bytes(img.size)}`;
    return [
      h('div', { class: 'name', title: img.location }, img.name),
      h('div', { class: 'meta' }, `${size} · ${img.compression === 'none' ? 'uncompressed' : img.compression}`),
      h('div', { class: 'meta' }, img.partition_table ? `${img.partition_table}, ${img.partitions} partition${img.partitions === 1 ? '' : 's'}` : 'no partition table'),
      !busy && h('button', { class: 'link-btn', onclick: () => { state.image = null; state.selected = []; invoke('clear_image'); render(); } }, 'Remove'),
    ];
  }
  if (state.urlMode) {
    const input = h('input', { type: 'url', placeholder: 'https://…/image.img.xz', 'aria-label': 'Image URL' });
    const go = () => loadImage(input.value.trim());
    input.addEventListener('keydown', e => { if (e.key === 'Enter') go(); if (e.key === 'Escape') { state.urlMode = false; render(); } });
    setTimeout(() => input.focus());
    return [h('div', { class: 'url-form' }, input, h('div', { class: 'row' },
      h('button', { class: 'secondary', onclick: () => { state.urlMode = false; render(); } }, 'Back'),
      h('button', { onclick: go }, 'Load')))];
  }
  void body;
  return [
    h('button', { onclick: pickFile }, 'Choose file'),
    h('button', { class: 'link-btn', onclick: () => { state.urlMode = true; render(); } }, 'Use a URL'),
  ];
}

function renderTarget() {
  const chosen = selectedDrives();
  if (chosen.length === 0) {
    return [h('button', { onclick: openDriveDialog, disabled: !state.image || state.imageLoading }, 'Select target')];
  }
  const warned = chosen.filter(d => d.statuses.length > 0).length;
  return [
    chosen.length === 1
      ? h('div', { class: 'name', title: chosen[0].device }, chosen[0].description || chosen[0].device)
      : h('div', { class: 'name' }, `${chosen.length} targets`),
    h('div', { class: 'meta' }, chosen.length === 1 ? `${chosen[0].device} · ${bytes(chosen[0].size)}` : chosen.map(d => d.device).join(', ')),
    warned > 0 && state.phase === 'select' && h('div', { class: 'meta warn' }, `⚠ ${warned === 1 && chosen.length === 1 ? 'has warnings' : `${warned} with warnings`}`),
    state.phase === 'select' && h('button', { class: 'link-btn', onclick: openDriveDialog }, 'Change'),
  ];
}

function renderFlash() {
  if (state.phase === 'select') {
    return [h('button', { class: 'big', disabled: !state.image || state.selected.length === 0, onclick: startFlash }, 'Flash!')];
  }
  if (state.phase === 'flashing') {
    if (state.stage === 'authorizing') {
      return [h('div', { class: 'spinner' }), h('div', { class: 'meta' }, 'Waiting for administrator permission…')];
    }
    const p = state.progress;
    const verifying = p?.type === 'verifying';
    const pct = p?.percentage;
    const bar = h('div', { class: `progress${verifying ? ' verifying' : ''}${pct == null ? ' indeterminate' : ''}` }, h('div', { style: pct == null ? '' : `width:${pct}%` }));
    const label = !p ? 'Starting…' : verifying ? 'Verifying…' : 'Flashing…';
    const detail = !p ? '' : [
      p.speed ? `${bytes(p.speed)}/s` : null,
      p.eta != null ? `${duration(p.eta)} left` : null,
      pct == null && p.position ? `${bytes(p.position)} written` : null,
    ].filter(Boolean).join(' · ');
    return [
      h('div', { class: 'pct' }, pct == null ? '—' : `${Math.floor(pct)}%`),
      bar,
      h('div', { class: 'meta' }, label, detail && ` ${detail}`),
      state.failures.length > 0 && h('div', { class: 'meta err' }, `${state.failures.length} target${state.failures.length > 1 ? 's' : ''} failed`),
      h('div', { class: 'row' },
        verifying && h('button', { class: 'secondary', onclick: () => invoke('skip_verify') }, 'Skip'),
        h('button', { class: 'secondary', onclick: () => invoke('cancel_flash') }, 'Cancel')),
    ];
  }
  // finished
  const o = state.outcome || { kind: 'error', message: 'Unknown result' };
  const again = h('button', { onclick: resetForAnother }, 'Flash another');
  if (o.kind === 'cancelled') return [h('div', { class: 'name warn' }, 'Cancelled'), h('div', { class: 'meta' }, 'The target holds a partial image and won\'t boot.'), again];
  if (o.kind === 'skipped') return [h('div', { class: 'name ok' }, 'Flash complete'), h('div', { class: 'meta warn' }, 'Verification was skipped.'), again];
  if (o.kind === 'error') return [h('div', { class: 'name err' }, 'Flash failed'), h('div', { class: 'meta' }, o.message), again];
  const r = o.results || {};
  const ok = r.devices?.successful ?? 0;
  const failed = r.devices?.failed ?? (r.errors?.length || 0);
  const items = [
    ...selectedDrives().filter(d => !(r.errors || []).some(e => e.device === d.device)).map(d => h('li', { class: 'ok' }, `✓ ${d.device}`)),
    ...(r.errors || []).map(e => h('li', { class: 'err', title: e.message }, `✗ ${e.device || 'image'}: ${e.message}`)),
  ];
  return [
    h('div', { class: `name ${failed ? 'err' : 'ok'}` }, failed ? (ok ? `${failed} of ${ok + failed} failed` : 'Flash failed') : 'Flash complete!'),
    r.bytesWritten != null && h('div', { class: 'meta' }, `${bytes(r.bytesWritten)} written and verified`),
    h('ul', { class: 'results' }, items),
    again,
  ];
}

function render() {
  const steps = {
    'step-image': { body: 'image-body', fn: renderImage, done: !!state.image, active: !state.image },
    'step-target': { body: 'target-body', fn: renderTarget, done: state.selected.length > 0, active: !!state.image && state.selected.length === 0 },
    'step-flash': { body: 'flash-body', fn: renderFlash, done: state.phase === 'finished', active: state.phase === 'flashing' },
  };
  for (const [id, s] of Object.entries(steps)) {
    const section = document.getElementById(id);
    section.classList.toggle('done', s.done);
    section.classList.toggle('active', s.active);
    document.getElementById(s.body).replaceChildren(...s.fn().filter(Boolean));
  }
  document.getElementById('drop-hint').hidden = state.phase !== 'select';
}

// ---- drive dialog -----------------------------------------------------------------

let pending = [];          // selection being edited in the dialog
let confirmed = new Set(); // drives whose warnings the user acknowledged

function openDriveDialog() {
  pending = [...state.selected];
  confirmed = new Set(state.selected);
  document.getElementById('show-hidden').checked = state.showHidden;
  document.getElementById('drive-confirm').hidden = true;
  renderDriveList();
  document.getElementById('drive-dialog').showModal();
  refreshDrives().then(renderDriveList);
}

function renderDriveList() {
  const list = document.getElementById('drive-list');
  const visible = state.drives.filter(d => state.showHidden || (!d.is_system && !d.is_virtual) || pending.includes(d.device));
  const hiddenCount = state.drives.length - visible.length;
  if (visible.length === 0) {
    list.replaceChildren(h('div', { class: 'empty' }, 'Plug in an SD card or USB drive.', hiddenCount ? ` (${hiddenCount} hidden)` : ''));
  } else {
    list.replaceChildren(...visible.map(d => {
      const checked = pending.includes(d.device);
      const toggle = () => {
        if (!d.selectable) return;
        pending = checked ? pending.filter(x => x !== d.device) : [...pending, d.device];
        renderDriveList();
      };
      return h('div', { class: `drive${d.selectable ? '' : ' disabled'}`, role: 'option', 'aria-selected': String(checked), onclick: toggle },
        h('input', { type: 'checkbox', checked, disabled: !d.selectable, tabindex: '-1', 'aria-hidden': 'true' }),
        h('div', { class: 'name' }, d.description || d.device),
        h('div', { class: 'size' }, bytes(d.size)),
        h('div', { class: 'sub' }, d.device, d.mountpoints.length ? ` · ${d.mountpoints.join(', ')}` : '', d.is_usb ? ' · USB' : ''),
        d.statuses.length > 0 && h('div', { class: 'badges' }, d.statuses.map(s => h('span', { class: `badge ${s.severity === 'error' ? 'err' : 'warn'}`, title: s.message }, s.message))));
    }));
  }
  document.getElementById('drive-count').textContent =
    `${pending.length} selected${hiddenCount ? ` · ${hiddenCount} hidden` : ''}`;
  document.getElementById('drive-ok').disabled = pending.length === 0;
}

document.getElementById('show-hidden').addEventListener('change', e => { state.showHidden = e.target.checked; renderDriveList(); });
document.getElementById('drive-cancel').addEventListener('click', () => document.getElementById('drive-dialog').close());
document.getElementById('drive-ok').addEventListener('click', () => {
  const risky = pending.map(d => state.drives.find(x => x.device === d)).filter(d => d?.needs_confirmation && !confirmed.has(d.device));
  const box = document.getElementById('drive-confirm');
  if (risky.length > 0 && box.hidden) {
    // Etcher's "are you sure?" step for system and very large drives.
    box.replaceChildren(
      h('strong', {}, 'Are you sure? '),
      risky.map(d => `${d.device}: ${d.statuses.filter(s => s.severity === 'warning').map(s => s.message).join('; ')}. `),
      'Press Select again to use ', risky.length > 1 ? 'these drives' : 'this drive', ' anyway.');
    box.hidden = false;
    return;
  }
  risky.forEach(d => confirmed.add(d.device));
  state.selected = [...pending];
  document.getElementById('drive-dialog').close();
  render();
});

document.getElementById('quit-no').addEventListener('click', () => document.getElementById('quit-dialog').close());
document.getElementById('quit-yes').addEventListener('click', () => invoke('cancel_and_quit'));

// Keep the drive list fresh (hot-plug) while choosing.
setInterval(() => {
  if (state.phase === 'select') refreshDrives().then(() => {
    if (document.getElementById('drive-dialog').open) renderDriveList();
    render();
  });
}, 2000);

// ---- start -----------------------------------------------------------------

render();
refreshDrives().then(render);

// ETCHER_RS_AUTOTEST="<image>|<dev>,<dev>": drive the UI by itself.
invoke('autotest').then(async t => {
  if (!t) return;
  await loadImage(t.image);
  await refreshDrives();
  state.selected = t.devices.map(n => state.drives.find(d => d.device === n || d.device === `/dev/${n}`)?.device).filter(Boolean);
  render();
  if (state.selected.length === t.devices.length) setTimeout(startFlash, 1500);
  else toast(`autotest: drives not found: ${t.devices.join(', ')}`);
});
