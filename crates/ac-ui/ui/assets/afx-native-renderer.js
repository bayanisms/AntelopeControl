(() => {
  'use strict';

  const MANIFEST = (window.AFX_AUTHORITATIVE_MANIFEST && window.AFX_AUTHORITATIVE_MANIFEST.plugins) || {};
  let nativeWindow = null;
  let nativeResizeObserver = null;
  let nativeMeterFrame = 0;
  function escapeHtml(value) { return String(value).replace(/[&<>"']/g, char => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[char]); }

  function rejectNativeAfxMutation(label = 'AFX parameter') {
    if (!window.acDevice?.isNative) return false;
    window.acDevice.unsupported(label, 'AFX state and peripheral mapping are not qualified');
    return true;
  }

  const css = document.createElement('style');
  css.textContent = `
    .afx-native-faceplate{position:relative;display:flex;align-items:center;justify-content:center;min-width:0;min-height:0;overflow:hidden;background:#17191c}
    .afx-native-art-shell{position:relative;flex:0 0 auto;overflow:hidden;line-height:0}
    .afx-native-artboard{position:absolute;left:0;top:0;transform-origin:top left;overflow:hidden;background:#111}
    .afx-native-control{position:absolute;margin:0;padding:0;border:0;background:transparent;line-height:0;overflow:hidden;cursor:ns-resize;touch-action:none;user-select:none}
    .afx-native-control.switch{cursor:pointer}
    .afx-native-control:focus-visible{outline:2px solid #c9a45f;outline-offset:1px}
    .afx-native-controls{position:absolute;inset:0;pointer-events:none;will-change:transform}
    .afx-native-control{pointer-events:auto}
    .afx-native-diagnostic{grid-column:1/-1;color:#c9a45f;font:10px/1.4 ui-monospace,SFMono-Regular,Menlo,monospace}
    .plugin-window.native-plugin-window{resize:both}
    .native-plugin-window .plugin-window-body{display:grid;grid-template-columns:32px minmax(0,1fr) 32px;flex:1 1 auto;min-height:0}
    .native-plugin-window .afx-native-faceplate{height:100%;min-width:0;min-height:0}
    .native-plugin-controls{display:grid;grid-template-columns:repeat(auto-fit,minmax(126px,1fr));gap:8px;padding:10px 12px 12px;background:#2a2c31;border-top:1px solid #3a3d44;max-height:150px;overflow:auto}
    .native-plugin-control{display:grid;gap:4px;min-width:0}
    .native-plugin-control label{overflow:hidden;text-overflow:ellipsis;white-space:nowrap;color:#a6a9af;font:9px ui-monospace,SFMono-Regular,Menlo,monospace;letter-spacing:.05em;text-transform:uppercase}
    .native-plugin-control output{color:#e6e6e6;font:10px ui-monospace,SFMono-Regular,Menlo,monospace}
    .native-plugin-control input{width:100%}
    .native-plugin-switch{height:24px;border:1px solid #3a3d44;border-radius:3px;background:#1f2125;color:#e6e6e6;font:10px ui-monospace,SFMono-Regular,Menlo,monospace;cursor:pointer}
    .native-plugin-switch.on{border-color:#c9a45f;color:#c9a45f}
  `;
  document.head.appendChild(css);

  function clamp(value, min, max) { return Math.max(min, Math.min(max, value)); }
  function protocolEffect(plugin) {
    return window.AFX_PROTOCOL_MAP?.effects?.find(effect => effect.type_id === Number(plugin?.type_id));
  }
  // Plugin state is built while window.state is still being assigned, so never touch bare `state` here.
  function editorMeta(typeId) { return window.state?.afx_editors?.[typeId] || null; }
  const HIDDEN_FIELDS = new Set(['strip_id', 'ctrl', 'linked', 'side_channel_uid']);
  function choicesFor(plugin, name) {
    const typeId = Number(plugin.type_id);
    const meta = editorMeta(typeId);
    if (typeId === 4) return name === 'model' ? meta?.models : name.endsWith('_model') ? meta?.mic_models : null;
    const views = modelViews(typeId);
    if (views && name === 'model') return views.map((_, index) => `Model ${index + 1}`);
    return THREE_WAY[plugin.art]?.includes(name) ? THREE_WAY_NAMES : null;
  }
  const viewCache = new Map();
  function viewFor(plugin) {
    const typeId = Number(plugin.type_id);
    const meta = editorMeta(typeId);
    const cacheKey = `${typeId}:${plugin.art}:${Boolean(meta)}`;
    if (viewCache.has(cacheKey)) return viewCache.get(cacheKey);
    const views = modelViews(typeId);
    const editor = new Map((meta?.fields || []).map(field => [field[0], field]));
    let fields = (protocolEffect(plugin)?.description || []).filter(field => !HIDDEN_FIELDS.has(field.name)).map(field => {
      const known = editor.get(field.name);
      const low = Number(known?.[2] ?? field.minimum ?? 0);
      const high = Number(known?.[3] ?? field.maximum ?? 255);
      const range = views ? modelRange(typeId, plugin.art, field.name, field.type) : null;
      return { name: field.name, type: field.type, min: range ? Math.max(low, range[0]) : low, max: range ? Math.min(high, range[1]) : high, default: field.default };
    });
    // A multi-model processor shows only the fields its current model uses.
    if (views) {
      const keys = new Set((MANIFEST[plugin.art]?.controls || []).map(control => control.parameterKey || control.id));
      const shown = fields.filter(field => field.name === 'model' || keys.has(field.name));
      if (shown.length >= 2) fields = shown;
    }
    const view = { ...window.AfxFaceplates.layout(typeId, fields, plugin.name), fields };
    viewCache.set(cacheKey, view);
    return view;
  }
  function faceplateSize(plugin) {
    const view = viewFor(plugin);
    return { width: view.width, height: view.height };
  }
  function controlsFor(plugin) {
    if (!plugin) return [];
    const view = viewFor(plugin);
    const byName = new Map(view.fields.map(field => [field.name, field]));
    return view.controls.map(control => {
      const field = byName.get(control.name);
      return {
        ...control, id: control.name, key: control.name,
        min: field.min, max: field.max,
        step: field.type === 'float' ? (field.max - field.min) / 1000 : 1,
        defaultValue: Number(field.default ?? field.min),
        choices: choicesFor(plugin, control.name),
        faceplate: true, raw: true
      };
    });
  }
  function ensureSlotParams(slot, controls) {
    slot.params ||= {};
    for (const control of controls) {
      if (!Number.isFinite(Number(slot.params[control.id]))) slot.params[control.id] = control.defaultValue;
    }
  }
  function quantize(control, value) {
    const clamped = clamp(Number(value), control.min, control.max);
    const steps = Math.round((clamped - control.min) / control.step);
    return Number((control.min + steps * control.step).toFixed(5));
  }
  function controlValue(slot, control) {
    const value = Number(slot.params?.[control.id] ?? NaN);
    return quantize(control, Number.isFinite(value) ? value : control.defaultValue);
  }
  function safeId(value) { return String(value).replace(/[^a-zA-Z0-9_-]/g, '-'); }
  function formatValue(control, value) {
    const choice = control.choices?.[Number(value)];
    if (choice != null) return choice.length > 12 ? `${choice.slice(0, 11)}…` : choice;
    if (control.type === 'switch') return Number(value) ? 'ON' : 'OFF';
    // Live device fields are protocol units, not the faceplate's display scale.
    if (control.raw) return String(Number(value).toFixed(Number.isInteger(control.step) ? 0 : 2));
    if (/freq/i.test(control.label)) return `${Math.round(value)} Hz`;
    if (/ratio/i.test(control.label)) return `${Number(value).toFixed(1)}:1`;
    return String(Number(value).toFixed(Number.isInteger(control.step) ? 0 : 2));
  }
  function setControlValue(channelId, slotIndex, control, value, sourceName = 'faceplate') {
    const slot = state.afx_channels[channelId]?.slots[slotIndex];
    if (!slot) return 0;
    if (rejectNativeAfxMutation()) return controlValue(slot, control);
    const next = quantize(control, value);
    slot.params ||= {};
    slot.params[control.id] = next;
    const output = document.getElementById(`native-param-out-${safeId(control.id)}`);
    if (output) output.textContent = formatValue(control, next);
    const input = document.getElementById(`native-param-${safeId(control.id)}`);
    if (input && input.value !== String(next)) input.value = String(next);
    const visual = nativeWindow?.querySelector(`[data-control-id="${CSS.escape(control.id)}"]`);
    if (visual && visual !== dragNode) renderVisual(visual, control, next);
    const name = state.channels.find(channel => channel.id === channelId)?.name || `Input ${channelId + 1}`;
    if (typeof log === 'function') log(`${name} ${AFX_PLUGINS[slot.type_id]} ${control.label} ${formatValue(control, next)} (${sourceName})`);
    return next;
  }
  function renderVisual(node, control, value) {
    window.AfxFaceplates.paint(node, control, value, formatValue(control, quantize(control, value)));
    if (control.choices) node.title = `${control.label}: ${control.choices[Math.round(Number(value))] ?? ''}`;
  }
  const DRAG_PX = 260;
  // The knob under the hand paints itself, so nothing else may repaint it mid-drag.
  let dragNode = null;
  // One wheel notch or arrow key: 1% of the travel, or one step when that rounds to nothing.
  function nudged(control, value, direction) {
    const next = window.AfxFaceplates.fromRatio(control, window.AfxFaceplates.toRatio(control, value) + direction / 100);
    return Math.abs(next - value) < control.step ? value + direction * control.step : next;
  }
  function makeControlNode(control, channelId, slotIndex, slot, setter) {
    const set = setter || ((value, sourceName) => setControlValue(channelId, slotIndex, control, value, sourceName));
    const node = document.createElement('button');
    node.type = 'button';
    node.className = `afx-native-control ${control.type === 'switch' ? 'switch' : 'knob'}`;
    node.dataset.controlId = control.id;
    node.style.left = `${control.x}px`;
    node.style.top = `${control.y}px`;
    node.style.width = `${control.width}px`;
    node.style.height = `${control.height}px`;
    node.setAttribute('aria-label', control.label);
    node.title = control.label;
    node.innerHTML = window.AfxFaceplates.controlMarkup(control, window.AfxFaceplates.theme(slot.type_id));
    const initial = controlValue(slot, control);
    renderVisual(node, control, initial);
    if (control.readOnly || (!setter && window.acDevice?.isNative)) {
      node.disabled = true;
      node.title = control.readOnly ? `${control.label} — display only` : `${control.label} — read only until AFX transport is qualified`;
      return node;
    }

    if (control.type === 'switch') {
      node.addEventListener('click', event => {
        event.preventDefault();
        event.stopPropagation();
        set(initialValue(slot, control) ? control.min : control.max, 'switch');
      });
      return node;
    }

    let dragging = false;
    let startY = 0;
    let startRatio = 0;
    let ratio = 0;
    // Full travel is a fixed DRAG_PX on screen whatever the faceplate zoom, and Shift
    // re-anchors at the current position for fine moves, so the knob never leaps. The
    // drag runs in ratio space and paints the unquantized value, so the pointer glides
    // between the protocol steps that writes are rounded to.
    let fine = false;
    let frame = 0;
    let shown = 0;
    const move = event => {
      if (!dragging) return;
      event.preventDefault();
      if (event.shiftKey !== fine) { fine = event.shiftKey; startY = event.clientY; startRatio = ratio; }
      ratio = clamp(startRatio + (startY - event.clientY) / (DRAG_PX * (fine ? 5 : 1)), 0, 1);
      shown = window.AfxFaceplates.fromRatio(control, ratio);
      set(shown);
      // Pointer events can outrun the display; each frame paints only the latest position.
      frame ||= requestAnimationFrame(() => { frame = 0; renderVisual(node, control, shown); });
    };
    const ENDS = ['pointerup', 'pointercancel', 'blur'];
    const up = () => {
      if (!dragging) return;
      dragging = false;
      dragNode = null;
      cancelAnimationFrame(frame);
      frame = 0;
      window.removeEventListener('pointermove', move);
      ENDS.forEach(type => window.removeEventListener(type, up));
      node.removeEventListener('lostpointercapture', up);
      renderVisual(node, control, controlValue(slot, control));
    };
    node.addEventListener('pointerdown', event => {
      if (event.button || event.ctrlKey) return;
      event.preventDefault();
      event.stopPropagation();
      dragging = true;
      dragNode = node;
      fine = event.shiftKey;
      startY = event.clientY;
      ratio = startRatio = window.AfxFaceplates.toRatio(control, controlValue(slot, control));
      node.setPointerCapture?.(event.pointerId);
      window.addEventListener('pointermove', move);
      ENDS.forEach(type => window.addEventListener(type, up));
      node.addEventListener('lostpointercapture', up);
    });
    node.addEventListener('wheel', event => {
      event.preventDefault();
      event.stopPropagation();
      set(nudged(control, controlValue(slot, control), event.deltaY < 0 ? 1 : -1), 'wheel');
    }, { passive: false });
    node.addEventListener('dblclick', event => {
      event.preventDefault();
      set(control.defaultValue, 'reset');
    });
    node.addEventListener('keydown', event => {
      if (!['ArrowUp', 'ArrowDown', 'Home', 'End'].includes(event.key)) return;
      event.preventDefault();
      const current = controlValue(slot, control);
      const next = event.key === 'Home' ? control.min : event.key === 'End' ? control.max : nudged(control, current, event.key === 'ArrowUp' ? 1 : -1);
      set(next, 'key');
    });
    return node;
  }
  function initialValue(slot, control) { return controlValue(slot, control); }
  function updateNativeScale(win) {
    const shell = win.querySelector('.afx-native-art-shell');
    const artboard = win.querySelector('.afx-native-artboard');
    const faceplate = win.querySelector('.afx-native-faceplate');
    if (!shell || !artboard || !faceplate) return;
    const nativeW = Number(artboard.dataset.nativeWidth);
    const nativeH = Number(artboard.dataset.nativeHeight);
    const scale = Math.max(0.1, Math.min(faceplate.clientWidth / nativeW, faceplate.clientHeight / nativeH));
    if (shell.style.width && artboard.dataset.scale === String(scale)) return;
    artboard.style.width = `${nativeW}px`;
    artboard.style.height = `${nativeH}px`;
    shell.style.width = `${Math.floor(nativeW * scale)}px`;
    shell.style.height = `${Math.floor(nativeH * scale)}px`;
    artboard.dataset.scale = String(scale);
    artboard.style.transform = `scale(${scale})`;
  }
  function placeWindow(win, view) {
    const scale = clamp(Math.min((innerWidth - 130) / view.width, (innerHeight - 300) / view.height), 0.35, 1);
    const artW = Math.max(420, Math.round(view.width * scale));
    const artH = Math.round(view.height * (artW / view.width));
    win.style.width = `${Math.min(innerWidth - 24, artW + 68)}px`;
    win.style.height = `${Math.min(innerHeight - 60, 34 + artH + 150)}px`;
    win.style.left = `${Math.max(12, Math.round((innerWidth - (artW + 68)) / 2))}px`;
    win.style.top = '58px';
    return artH;
  }
  // Trim the window once the lower editor's real height is known, so no blank band is left.
  function fitWindowHeight(win, artH) {
    const chrome = win.offsetHeight - win.querySelector('.afx-native-faceplate').clientHeight;
    win.style.height = `${Math.min(innerHeight - 60, chrome + artH)}px`;
  }
  function artboardMarkup(view) {
    const { themeVars, panelMarkup, meterMarkup } = window.AfxFaceplates;
    return `<div class="afx-native-artboard" data-native-width="${view.width}" data-native-height="${view.height}" data-scale="1" style="${themeVars(view.theme)}">${panelMarkup(view)}<div class="afx-native-controls"></div><div class="afx-fp-meters">${view.meters.map(meter => meterMarkup(meter)).join('')}</div></div>`;
  }
  // Meters paint every display frame while their window is open, and stop with it.
  function runMeterLoop(win, paint, closed) {
    stopMeterLoop();
    const frame = () => {
      nativeMeterFrame = 0;
      if (!win.isConnected) { closed?.(); return; }
      paint();
      nativeMeterFrame = requestAnimationFrame(frame);
    };
    frame();
  }
  function stopMeterLoop() {
    cancelAnimationFrame(nativeMeterFrame);
    nativeMeterFrame = 0;
  }
  // Illustrative motion for the browser demo; a native build never shows fabricated readings.
  function startDemoMeters(win, slot) {
    stopMeterLoop();
    if (window.acDevice?.isNative) return;
    const meters = [...win.querySelectorAll('.afx-fp-meter')];
    runMeterLoop(win, () => {
      const time = performance.now() / 1000;
      const wave = (speed, low, span) => ({ level: low + span * (0.5 + 0.5 * Math.sin(time * speed)) });
      const reading = { bypassed: Boolean(slot.bypass), clipped: false, meters: { peakmeter: wave(1.7, 0.4, 0.45), gain_reduction: wave(1.1, 0.1, 0.4), exp_meter: wave(0.8, 0.05, 0.3) } };
      meters.forEach(element => window.AfxFaceplates.paintMeter(element, reading));
    });
  }
  function nativeOpenPluginWindow(channelId, slotIndex) {
    const channel = state.channels.find(item => item.id === channelId);
    const slot = state.afx_channels[channelId]?.slots[slotIndex];
    const plugin = AFX_PLUGIN_CATALOG[slot?.type_id];
    if (!channel || !slot || !plugin) return;
    const view = viewFor(plugin);
    const controls = controlsFor(plugin);
    ensureSlotParams(slot, controls);
    if (nativeWindow) nativeWindow.remove();
    nativeWindow = document.createElement('section');
    nativeWindow.className = 'plugin-window native-plugin-window';
    nativeWindow.dataset.odId = `plugin-native-faceplate-${channelId}-${slotIndex}`;
    const artH = placeWindow(nativeWindow, view);
    const options = AFX_PLUGIN_CATALOG.slice(1).map((entry, index) => entry ? `<option value="${index + 1}" ${slot.type_id === index + 1 ? 'selected' : ''}>${entry.category} — ${entry.name}</option>` : '').join('');
    nativeWindow.innerHTML = `
      <header class="plugin-window-hdr"><span class="plugin-window-title">${escapeHtml(channel.name)} · AFX ${slotIndex + 1} · ${escapeHtml(plugin.name)}</span><select class="plugin-replace" aria-label="Replace plugin">${options}</select><button class="plugin-window-close" aria-label="Close plugin">×</button></header>
      <div class="plugin-window-body"><aside class="plugin-signal-rail"><span class="plugin-signal-label">INPUT</span><div class="plugin-meter"><div class="plugin-meter-fill" style="--plugin-level:${slot.inputLevel}%"></div></div></aside>
        <div class="afx-native-faceplate"><div class="afx-native-art-shell">${artboardMarkup(view)}</div></div>
        <aside class="plugin-signal-rail output"><span class="plugin-signal-label">OUTPUT</span><div class="plugin-meter"><div class="plugin-meter-fill" style="--plugin-level:${slot.outputLevel}%"></div></div></aside>
      </div>
      <div class="native-plugin-controls" data-od-id="native-plugin-controls"><button class="plugin-bypass ${slot.bypass ? 'on' : ''}">${slot.bypass ? 'BYPASSED' : 'ACTIVE'}</button></div>
      <footer class="plugin-window-footer"><span><strong>${plugin.category}</strong></span><span>${controls.length} controls</span></footer>`;
    document.body.appendChild(nativeWindow);
    const win = nativeWindow;
    const controlsHost = win.querySelector('.afx-native-controls');
    controls.forEach(control => controlsHost.appendChild(makeControlNode(control, channelId, slotIndex, slot)));
    win.querySelector('.plugin-window-close').onclick = () => { win.remove(); nativeWindow = null; };
    win.querySelector('.plugin-replace').onchange = event => {
      if (rejectNativeAfxMutation('AFX replace')) return;
      replaceAfxPlugin(channelId, slotIndex, event.target.value);
    };
    win.querySelector('.plugin-bypass').onclick = () => {
      if (rejectNativeAfxMutation('AFX bypass')) return;
      slot.bypass = !slot.bypass;
      nativeOpenPluginWindow(channelId, slotIndex);
    };
    fitWindowHeight(win, artH);
    updateNativeScale(win);
    startDemoMeters(win, slot);
    nativeResizeObserver?.disconnect();
    nativeResizeObserver = new ResizeObserver(() => updateNativeScale(win));
    nativeResizeObserver.observe(win);
    nativeResizeObserver.observe(win.querySelector('.afx-native-faceplate'));
    nativeMakeDraggable(win);
  }
  // Live device editing: faceplate controls map onto protocol fields and every edit goes through AfxEditor.
  function signedValue(kind, low, value) { return low < 0 && ['uint8', 'ubyte'].includes(kind) && value > 127 ? value - 256 : value; }
  function liveTransport() {
    return {
      state: () => state,
      ready: () => window.__deviceControlReady,
      busy: () => Boolean(window.__sessionBusy),
      read: (type, id) => acDevice.readAfxParameters(type, id),
      write: (type, id, values, plugin) => type === 4 ? acDevice.setCabinetConf(id, values) : acDevice.setAfxConf(plugin, id, values)
    };
  }
  // Multi-model processors (the guitar amp) keep one faceplate per model; the live model field picks it.
  const THREE_WAY = { GA_Modern: ['mode1'], GA_BassSuperTubeVr: ['mode3', 'mode4'] };
  const THREE_WAY_NAMES = ['Raw', 'Vintage', 'Modern'];
  function modelViews(typeId) {
    const views = protocolEffect({ type_id: typeId })?.manifest_views || [];
    return views.length > 1 ? views : null;
  }
  function modelPlugin(base, typeId, model) {
    const art = modelViews(typeId)?.[Number(model)];
    return art && MANIFEST[art] ? { ...base, art, file: MANIFEST[art].faceplate?.file || base.file } : base;
  }
  // Stock widget ranges for a field across every model view; the protocol's 0–255 byte range is wider than the plugin accepts.
  function modelRange(typeId, art, name, kind) {
    if (THREE_WAY[art]?.includes(name)) return [0, 2];
    let range = null;
    for (const view of modelViews(typeId) || []) {
      for (const control of MANIFEST[view]?.controls || []) {
        if (control.parameterKey !== name) continue;
        range = range ? [Math.min(range[0], control.min), Math.max(range[1], control.max)] : [Number(control.min), Number(control.max)];
      }
    }
    if (range) return range;
    if (/^mode\d$/.test(name)) return [0, 1];
    if (name === 'model') return [0, modelViews(typeId).length - 1];
    return kind !== 'ubyte' ? null : [0, 100];
  }
  // One queue for every live processor write: edits to the same instance merge
  // while they wait, and only one device command is in flight at a time, so a
  // knob drag or a reopened faceplate never collides with the previous write.
  const LIVE_TRUST_MS = 5000;
  const liveQueue = new Map();
  const liveConfirmed = new Map();
  let liveRunning = false;
  // The key whose write is on the wire: drainLive has already dequeued it, so the
  // queue alone cannot tell a faceplate that its readback is about to change.
  let liveActive = '';
  function liveFail(error) { if (typeof log === 'function') log(`AFX control failed: ${error?.message || error}`); }
  async function drainLive() {
    if (liveRunning) return;
    liveRunning = true;
    try {
      while (liveQueue.size) {
        const [key, task] = liveQueue.entries().next().value;
        liveQueue.delete(key);
        liveActive = key;
        try { await task.run(); } catch (error) { liveFail(error); } finally { liveActive = ''; }
        nativeWindow?.liveSync?.(key);
      }
    } finally { liveRunning = false; }
  }
  function queueLive(key, task) { liveQueue.set(key, task); return drainLive(); }
  const liveDelay = ms => new Promise(resolve => setTimeout(resolve, ms));
  // A routing or mixer write elsewhere briefly holds the session; wait it out instead of dropping the edit.
  async function liveIdle(limitMs = 3000) {
    for (const end = Date.now() + limitMs; window.__sessionBusy && Date.now() < end;) await liveDelay(40);
  }
  async function writeLiveOnce(typeId, instance, edits, allowTrust) {
    const key = `${typeId}#${instance}`;
    const confirmed = liveConfirmed.get(key);
    let trusted = allowTrust && Boolean(confirmed && confirmed.epoch === state.read_hydration_epoch && Date.now() - confirmed.at < LIVE_TRUST_MS);
    await liveIdle();
    // Only amp banks are hydrated at startup; other processors need a parameter read before the first edit.
    if (!state.afx_config_readbacks?.[key]) { await acDevice.readAfxParameters(typeId, instance); trusted = true; }
    await liveIdle();
    const plan = window.AfxEditor.prepare(state, typeId, instance);
    const baseline = Object.fromEntries(plan.meta.fields.map(([name, kind, low]) => [name, signedValue(kind, low, plan.values[name])]));
    liveConfirmed.delete(key);
    await window.AfxEditor.apply(plan, { ...baseline, ...edits }, liveTransport(), { trustReadback: trusted });
    liveConfirmed.set(key, { epoch: plan.epoch, at: Date.now() });
  }
  // A transient refusal (a concurrent change, a stale readback) retries against a
  // fresh read, so a knob move is never silently lost mid-drag.
  async function writeLiveEdits(typeId, instance, edits) {
    const key = `${typeId}#${instance}`;
    for (let attempt = 0; ; attempt++) {
      try { return await writeLiveOnce(typeId, instance, edits, attempt === 0); } catch (error) {
        const newer = liveQueue.get(key);
        // A newer edit for this processor is already waiting: fold this one into it and let that write carry both.
        if (newer?.edits) { newer.edits = { ...edits, ...newer.edits }; return; }
        if (attempt >= 2) throw error;
        await liveDelay(120 * (attempt + 1));
      }
    }
  }
  function queueLiveEdits(typeId, instance, edits) {
    const key = `${typeId}#${instance}`;
    const waiting = liveQueue.get(key);
    if (waiting?.edits) { Object.assign(waiting.edits, edits); return drainLive(); }
    const task = { edits: { ...edits }, run: () => writeLiveEdits(typeId, instance, task.edits) };
    return queueLive(key, task);
  }
  // Returns false when the device publishes no editor for this processor, or for ClearQ, whose bands live in openLiveEq, so the caller can fall back.
  function nativeOpenLivePluginWindow({ stripId, slotIndex, typeId, instance, observed }) {
    if (typeId === 4 && window.CabinetSetup?.available === false) {
      window.CabinetSetup.open().catch(liveFail);
      return true;
    }
    const views = modelViews(typeId);
    const plugin = views ? modelPlugin(AFX_PLUGIN_CATALOG[typeId], typeId, observed?.model) : AFX_PLUGIN_CATALOG[typeId];
    const meta = state.afx_editors?.[typeId];
    if (!plugin || !meta || !observed || typeId === 1) return false;
    const fields = window.AfxEditor.editable(meta).filter(([name]) => name !== 'strip_id');
    const defaults = Object.fromEntries((protocolEffect(plugin)?.description || []).filter(field => field.default != null).map(field => [field.name, Number(field.default)]));
    const slot = { type_id: typeId, params: {} };
    const fieldControl = ([name, kind, low, high], base = {}) => {
      const range = views ? modelRange(typeId, plugin.art, name, kind) : null;
      const min = range ? Math.max(Number(low), range[0]) : Number(low);
      const max = range ? Math.min(Number(high), range[1]) : Number(high);
      const integer = kind !== 'float';
      const read = Number(signedValue(kind, Number(low), observed[name]));
      slot.params[name] = Number.isFinite(read) ? read : clamp(Number.isFinite(defaults[name]) ? defaults[name] : min, min, max);
      return {
        label: name.replaceAll('_', ' '), ...base, id: name, key: name, min, max,
        step: integer ? 1 : (max - min) / 1000,
        type: base.type || (integer && max - min <= 1 ? 'switch' : 'knob'),
        defaultValue: Number.isFinite(defaults[name]) ? defaults[name] : slot.params[name],
        faceplate: Boolean(base.faceplate), raw: true
      };
    };
    const faceplate = controlsFor(plugin).map(control => {
      const field = fields.find(item => item[0] === control.key);
      return field ? fieldControl(field, control) : { ...control, readOnly: true };
    });
    const editor = fields.map(field => fieldControl(field));
    ensureSlotParams(slot, faceplate.filter(control => control.readOnly));
    const mapped = new Set(faceplate.filter(control => !control.readOnly).map(control => control.id));

    const row = state.afx_channels?.find(item => item.strip_id === stripId);
    const view = viewFor(plugin);
    nativeClosePluginWindow();
    window.closeModal?.();
    const win = nativeWindow = document.createElement('section');
    win.className = 'plugin-window native-plugin-window live';
    win.dataset.odId = `plugin-live-faceplate-${stripId}-${slotIndex}`;
    const artH = placeWindow(win, view);
    const lowerEditor = editor.filter(control => !mapped.has(control.id) || choicesFor(plugin, control.id)).map(control => {
      const id = safeId(control.id);
      const value = controlValue(slot, control);
      const choices = choicesFor(plugin, control.id);
      if (choices) return `<div class="native-plugin-control"><label for="native-param-${id}">${control.label}</label><select id="native-param-${id}">${choices.map((name, index) => `<option value="${index}" ${index === value ? 'selected' : ''}>${name}</option>`).join('')}</select></div>`;
      if (control.type === 'switch') return `<button class="native-plugin-switch ${value ? 'on' : ''}" id="native-param-${id}">${control.label}: <span id="native-param-out-${id}">${formatValue(control, value)}</span></button>`;
      return `<div class="native-plugin-control"><label for="native-param-${id}">${control.label}</label><output id="native-param-out-${id}">${formatValue(control, value)}</output><input id="native-param-${id}" type="range" min="${control.min}" max="${control.max}" step="${control.step}" value="${value}"></div>`;
    }).join('');
    const enabled = () => state.afx_config_readbacks?.[`${typeId}#${instance}`]?.enabled ?? observed.enabled;
    win.innerHTML = `
      <header class="plugin-window-hdr"><span class="plugin-window-title">${escapeHtml(row?.ch_name || `AFX strip ${stripId}`)} · AFX ${slotIndex + 1} · ${escapeHtml(plugin.name)}</span><button class="plugin-numeric" title="Edit exact values">Numeric</button><button class="plugin-window-close" aria-label="Close plugin">×</button></header>
      <div class="plugin-window-body"><aside class="plugin-signal-rail"><span class="plugin-signal-label">INPUT</span><div class="plugin-meter"><div class="plugin-meter-fill"></div></div></aside>
        <div class="afx-native-faceplate"><div class="afx-native-art-shell">${artboardMarkup(view)}</div></div>
        <aside class="plugin-signal-rail output"><span class="plugin-signal-label">OUTPUT</span><div class="plugin-meter"><div class="plugin-meter-fill"></div></div></aside>
      </div>
      <div class="native-plugin-controls">${lowerEditor}<button class="plugin-bypass"></button></div>
      <footer class="plugin-window-footer"><span><strong>${plugin.category}</strong> · live on the device</span><span>${mapped.size} faceplate controls · ${editor.length} parameters</span></footer>`;
    document.body.appendChild(win);
    fitWindowHeight(win, artH);
    startLiveMeters(win, stripId, slotIndex);

    const pending = {};
    let timer = 0;
    let lastEdit = 0;
    let syncTimer = 0;
    let held = false;
    let meterHold = null;
    const SETTLE_MS = 700;
    // How long a write may take to come back. Until then a readback that disagrees with what was
    // sent predates the write, and showing it would throw the knob back to its old position.
    const ECHO_MS = 2500;
    const sent = {};
    const key = `${typeId}#${instance}`;
    const shownModel = Number(slot.params.model);
    // After a write settles (or fails), controls nobody is still moving follow the device readback.
    // While the user is still turning a control the readback lags the hand, so wait until they pause.
    win.liveSync = settled => {
      if (settled !== key || nativeWindow !== win || timer || held || liveQueue.has(key) || liveActive === key) return;
      const quiet = Date.now() - lastEdit;
      if (quiet < SETTLE_MS) { clearTimeout(syncTimer); syncTimer = setTimeout(() => win.liveSync(key), SETTLE_MS - quiet); return; }
      const readback = state.afx_config_readbacks?.[key];
      if (!readback) return;
      const echoed = id => {
        const field = fields.find(item => item[0] === id);
        return Number(signedValue(field?.[1], Number(field?.[2]), readback[id]));
      };
      if (quiet < ECHO_MS && Object.keys(sent).some(id => id in readback && echoed(id) !== sent[id])) {
        clearTimeout(syncTimer);
        syncTimer = setTimeout(() => win.liveSync(key), ECHO_MS - quiet);
        return;
      }
      if (views && Number.isFinite(readback.model) && readback.model !== Number(slot.params.model)) {
        nativeOpenLivePluginWindow({ stripId, slotIndex, typeId, instance, observed: readback });
        return;
      }
      editor.forEach(control => {
        if (!(control.id in readback)) return;
        const value = echoed(control.id);
        if (Number.isFinite(value) && value !== slot.params[control.id]) show(control, value);
      });
    };
    // A new amp model has its own faceplate and widget set, so it swaps in once the hand lets go.
    const swapModel = () => {
      if (!views || nativeWindow !== win || Number(slot.params.model) === shownModel) return false;
      const current = state.afx_config_readbacks?.[key] || observed;
      nativeOpenLivePluginWindow({ stripId, slotIndex, typeId, instance, observed: { ...current, ...slot.params } });
      return true;
    };
    const flush = () => {
      timer = 0;
      const edits = { ...pending };
      Object.keys(pending).forEach(name => delete pending[name]);
      Object.assign(sent, edits);
      queueLiveEdits(typeId, instance, edits);
      if (!held) swapModel();
    };
    const show = (control, value) => {
      slot.params[control.id] = value;
      win.querySelectorAll(`[data-control-id="${CSS.escape(control.id)}"]`).forEach(node => {
        if (node !== dragNode) renderVisual(node, faceplate.find(item => item.id === control.id) || control, value);
      });
      const output = win.querySelector(`#native-param-out-${safeId(control.id)}`);
      if (output) output.textContent = formatValue(control, value);
      const input = win.querySelector(`#native-param-${safeId(control.id)}`);
      if (input?.matches('input,select') && input.value !== String(value)) input.value = String(value);
      input?.classList.toggle('on', control.type === 'switch' && Boolean(value));
    };
    const setter = control => value => {
      if (!window.__deviceControlReady) return controlValue(slot, control);
      const next = quantize(control, value);
      if (next === slot.params[control.id]) return next;
      show(control, next);
      lastEdit = Date.now();
      pending[control.id] = next;
      // Sent on the next tick, not after a pause: the write queue runs one at a time
      // and folds newer edits together, so the device itself paces a long drag.
      if (timer) return next;
      timer = setTimeout(flush, 0);
      return next;
    };
    // A held knob or slider follows the hand only; the readback catches up once it is let go.
    // A select's native popup can swallow pointerup, so it never counts as held.
    win.addEventListener('pointerdown', event => {
      if (event.button || event.ctrlKey || event.target.tagName === 'SELECT') return;
      held = true;
      // Meter rotation writes to the same device queue, so it waits for the hand.
      meterHold ||= window.acDevice?.holdMeterBank?.();
    }, true);
    const RELEASES = ['pointerup', 'pointercancel', 'blur'];
    const release = event => {
      if (event.type === 'blur' && event.target !== window) return;
      meterHold?.release();
      meterHold = null;
      if (nativeWindow !== win) { RELEASES.forEach(type => window.removeEventListener(type, release, true)); return; }
      if (!held) return;
      held = false;
      if (timer || !swapModel()) win.liveSync(key);
    };
    RELEASES.forEach(type => window.addEventListener(type, release, true));
    const controlsHost = win.querySelector('.afx-native-controls');
    faceplate.forEach(control => controlsHost.appendChild(makeControlNode(control, stripId, slotIndex, slot, control.readOnly ? null : setter(control))));
    editor.forEach(control => {
      const input = win.querySelector(`#native-param-${safeId(control.id)}`);
      if (!input) return;
      const set = setter(control);
      if (input.tagName === 'BUTTON') input.onclick = () => set(controlValue(slot, control) ? control.min : control.max);
      else if (input.tagName === 'SELECT') input.onchange = event => set(Number(event.target.value));
      else input.oninput = event => set(event.target.value);
    });
    const bypass = win.querySelector('.plugin-bypass');
    const paintBypass = () => { const off = enabled() === 0; bypass.classList.toggle('on', off); bypass.textContent = off ? 'BYPASSED' : 'ACTIVE'; };
    paintBypass();
    bypass.onclick = () => {
      queueLive(`bypass:${key}`, { run: async () => {
        try { await acDevice.setAfxBypass(typeId, instance, enabled() !== 0); } finally { if (nativeWindow === win) paintBypass(); }
      } });
    };
    win.querySelector('.plugin-numeric').onclick = () => { nativeClosePluginWindow(); window.openLiveAfx?.(typeId, instance, state.afx_config_readbacks?.[`${typeId}#${instance}`] || observed); };
    win.querySelector('.plugin-window-close').onclick = nativeClosePluginWindow;
    updateNativeScale(win);
    nativeResizeObserver = new ResizeObserver(() => updateNativeScale(win));
    nativeResizeObserver.observe(win);
    nativeResizeObserver.observe(win.querySelector('.afx-native-faceplate'));
    nativeMakeDraggable(win);
    return true;
  }
  // OUTPUT is this processor's own peak meter. INPUT is whatever feeds it:
  // the previous processor in the chain, or the routed source's input meter
  // for the first slot. Rails go empty and dim when no fresh reading exists.
  function slotReading(stripId, slotIndex) {
    return window.AfxMeterPanel?.tracker?.reading(stripId, slotIndex, state.afx_channels, window.AfxMeters?.monotonicNow?.()) || null;
  }
  function railReading(row, stripId, slotIndex) {
    const spec = window.AfxMeterCatalog?.effects?.[row?.slots?.[slotIndex]?.type_id]?.peakmeter;
    const reading = slotReading(stripId, slotIndex), level = reading?.meters?.peakmeter?.level;
    return { level: Number.isFinite(level) ? level : null, span: Math.abs(spec?.max - spec?.min) || 60, clipOnly: Boolean(reading && spec?.clip_only) };
  }
  function sourceLevel(row) {
    const uid = row?.source?.status === 'observed_get' ? row.source.source_uid : null;
    const input = uid && typeof window.inputLabelUid === 'function' ? state.channels?.find(ch => window.inputLabelUid(ch) === uid) : null;
    if (!input || (input.type !== 'pre' && input.meterBanked === false)) return null;
    return Number.isFinite(Number(input.meter)) ? Number(input.meter) : null;
  }
  function liveLevels(stripId, slotIndex) {
    const row = state.afx_channels?.find(item => item.strip_id === stripId);
    let input = null;
    for (let index = slotIndex - 1; index >= 0; index--) {
      if (!row?.slots?.[index]?.type_id) continue;
      input = railReading(row, stripId, index);
      break;
    }
    return { input: input || { level: sourceLevel(row), span: 60, clipOnly: false }, output: railReading(row, stripId, slotIndex) };
  }
  function paintRail(rail, { level, span, clipOnly }) {
    if (!rail) return;
    rail.classList.toggle('unavailable', level === null && !clipOnly);
    rail.querySelector('.plugin-meter-fill')?.style.setProperty('--plugin-level', `${Math.round(clamp(level ?? 0, 0, 1) * 1000) / 10}%`);
    rail.title = level !== null ? `${Math.round((level - 1) * span)} dBFS` : clipOnly ? 'Clip indicator only · this processor reports no level' : 'No live meter reading';
  }
  // Only Computer playback needs a meter bank; ADAT and S/PDIF inputs have
  // their own peak arrays.
  const BANK_SOURCES = [['COM_PLAY', 1]];
  function setInputMeterSource(source) {
    if (window.__afxInputMeterSource === source) return;
    window.__afxInputMeterSource = source;
    window.updateMeterPlan?.();
  }
  // Every plugin write clears the device's meter sample until its next frame.
  // The last reading rides out that gap, so a turned knob doesn't drop the needles.
  const METER_GAP_MS = 350;
  function gapHold(isLive) {
    let last = null, at = 0;
    return (value, now) => {
      if (isLive(value)) { last = value; at = now; return value; }
      return last && now - at < METER_GAP_MS ? last : value;
    };
  }
  function startLiveMeters(win, stripId, slotIndex) {
    const row = state.afx_channels?.find(item => item.strip_id === stripId);
    const uid = row?.slots?.slice(0, slotIndex).some(slot => slot.type_id) ? null : row?.source?.source_uid;
    setInputMeterSource(BANK_SOURCES.find(([prefix]) => String(uid || '').startsWith(prefix))?.[1] ?? null);
    const [inputRail, outputRail] = win.querySelectorAll('.plugin-signal-rail');
    const meters = [...win.querySelectorAll('.afx-fp-meter')];
    // A clip latches until acknowledged, so clicking its lamp clears it.
    win.querySelectorAll('.afx-fp-clip').forEach(lamp => {
      lamp.title = 'Clear clip';
      lamp.onclick = () => {
        const reading = slotReading(stripId, slotIndex);
        if (reading) window.AfxMeterPanel.tracker.reset(stripId, slotIndex, state.afx_channels, reading.context);
      };
    });
    const railLive = rail => rail.level !== null || rail.clipOnly;
    const holdInput = gapHold(railLive), holdOutput = gapHold(railLive), holdReading = gapHold(Boolean);
    runMeterLoop(win, () => {
      const now = performance.now(), levels = liveLevels(stripId, slotIndex);
      paintRail(inputRail, holdInput(levels.input, now));
      paintRail(outputRail, holdOutput(levels.output, now));
      const reading = holdReading(slotReading(stripId, slotIndex), now);
      meters.forEach(element => window.AfxFaceplates.paintMeter(element, reading));
    }, () => setInputMeterSource(null));
  }
  function nativeClosePluginWindow() {
    stopMeterLoop();
    setInputMeterSource(null);
    nativeResizeObserver?.disconnect();
    nativeResizeObserver = null;
    if (nativeWindow) nativeWindow.remove();
    nativeWindow = null;
  }
  function nativeMakeDraggable(win) {
    const handle = win.querySelector('.plugin-window-hdr');
    let dragging = false; let x0 = 0; let y0 = 0; let left = 0; let top = 0;
    const move = event => {
      if (!dragging) return;
      win.style.left = `${clamp(left + event.clientX - x0, 0, Math.max(0, innerWidth - win.offsetWidth))}px`;
      win.style.top = `${clamp(top + event.clientY - y0, 44, Math.max(44, innerHeight - win.offsetHeight))}px`;
    };
    const up = () => { dragging = false; removeEventListener('pointermove', move); removeEventListener('pointerup', up); };
    handle.onpointerdown = event => {
      if (event.target.closest('select,button')) return;
      dragging = true; x0 = event.clientX; y0 = event.clientY; left = win.offsetLeft; top = win.offsetTop;
      addEventListener('pointermove', move); addEventListener('pointerup', up);
    };
  }
  window.nativeAFXControlsFor = controlsFor;
  window.escapeHtml = escapeHtml;
  window.__AFX_NATIVE_TEST__ = { controlsFor, renderVisual, quantize, faceplateSize };
  window.openPluginWindow = nativeOpenPluginWindow;
  window.openLivePluginWindow = nativeOpenLivePluginWindow;
  window.closePluginWindow = nativeClosePluginWindow;
  window.makePluginWindowDraggable = nativeMakeDraggable;
  window.makePluginWindowResizable = () => {};
})();

function replaceAfxPlugin(channelId, slotIndex, typeId) {
  if (window.acDevice?.isNative) {
    window.acDevice.unsupported('AFX replace', 'AFX state and peripheral mapping are not qualified');
    return;
  }
  const slot = state.afx_channels[channelId]?.slots[slotIndex];
  if (!slot) return;
  slot.type_id = Number(typeId);
  slot.inputLevel = 32 + Math.round(Math.random() * 52);
  slot.outputLevel = 28 + Math.round(Math.random() * 55);
  slot.params = {};
  renderInputs();
  if (typeof renderAfx === 'function') renderAfx();
  window.openPluginWindow(channelId, slotIndex);
  log(`${state.channels.find(channel => channel.id === channelId)?.name || 'Input'} AFX ${slotIndex + 1} replaced`);
}
