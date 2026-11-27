(() => {
  'use strict';

  const invoke = window.__TAURI__?.core?.invoke
    || window.__TAURI_INTERNALS__?.invoke
    || null;
  let backendState = null;
  let connectionStateValid = false;
  let inspectionInFlight = null;
  let hydrateInFlight = null;
  let nativeReadReady = !invoke;
  let nativeWriteReady = false;
  let connectionRetry = null;
  let lastLifecycle = null;
  const monotonicNow = () => {
    try { const time=window.performance?.now?.(); return Number.isFinite(time)&&time>=0?time:null; }
    catch (_) { return null; }
  };
  const pending = new Map();
  const followers = new Map();
  const mixerEdits = new Map();
  const mixerInFlight = new Map();

  // ─── Shared runtime store + channel-0 orchestrator ────────────────────────
  // One store for all controls; one orchestrator per qualified channel (slice:
  // ADAT id=0 only). Created lazily on first authoritative snapshot to avoid
  // constructing against an empty daemon before hydration.
  let _store = null;
  let _orchCh0 = null;
  let _runtimeMode = null; // mirrors RuntimeMode enum value from store
  let activeEpoch = '0';
  const epochToken = value => window.RuntimeStore?.normalizeEpoch(value) ?? null;
  // Stock USB metering reports two banks (0: USER_BANK_A, 1: MIXER) but only
  // ever switches bank 0, so that is the only bank this app writes. Bank 0
  // rotates between the sources the visible tab needs and holds each one's
  // last settled reading. Bank 1 is read as the device reports it and is
  // never switched: writing /pm_bank_src/1 faulted the firmware. Switches are
  // view settings, so they bypass the command log and the fresh-hydration
  // round trip.
  const makeBank = bank => window.MeterBank.create({
    bank,
    now: () => monotonicNow() ?? Date.now(),
    select: async source => {
      if (bank !== 0) throw Error('Only meter bank 0 can be switched');
      const epoch = activeEpoch;
      const receipt = await invoke('apply_control', { deviceEpoch: epoch, intent: { type: 'set_meter_source', bank, source } });
      if (!receipt?.state_committed || !receipt?.transmitted || epochToken(receipt.device_epoch) !== epoch) throw Error('Meter source change was not confirmed');
    }
  });
  const meterBank = invoke && window.MeterBank ? makeBank(0) : null;
  // Observe-only: no plan and no ticks, so it never asks for a switch.
  const mixerBank = invoke && window.MeterBank ? makeBank(1) : null;
  const meterBanks = [meterBank, mixerBank].filter(Boolean);
  const MONITOR_SOURCE = window.MeterBank?.DEFAULT ?? 14;
  // What the open page needs: sources it names itself and the outputs whose
  // VUs it shows. pagePlan is the two resolved against the current routing.
  let pageSources = [], pageOutputs = [0];
  let pagePlan = [MONITOR_SOURCE];
  let pinnedSource = null;
  // Last metering from the 30 Hz poll, so the slower state read never paints
  // older levels over newer ones.
  let lastMetering = null;
  // Set by the state read: the session can send set_meter_source at all.
  let meterCommandReady = false;
  // An output's routing rows (one per channel), or null before routing is known.
  function outputRouting(index) {
    const out = window.MeterBank?.OUTPUTS?.[index];
    if (!out) return null;
    const rows = window.__deviceControlReady ? backendState?.read_hydration?.routing_banks?.[out.bank] : (window.state?.routing || [])[out.bank];
    return Array.isArray(rows) ? rows.slice(0, out.channels) : null;
  }
  // The source and positions an output's VU reads: its routed source when
  // that is known, else its own bank source.
  const outputTap = index => window.MeterBank?.outputTap?.(index, outputRouting(index)) || null;
  // Outputs fed by one source share one entry, so they are read together.
  function syncPlans() {
    const next = [...new Set([...pageSources, ...pageOutputs.map(index => outputTap(index)?.source).filter(Number.isInteger)])];
    pagePlan = next.length ? next : [MONITOR_SOURCE];
    const plan = pinnedSource !== null ? [pinnedSource] : pagePlan;
    meterBank?.setPlan(plan);
    return plan.slice();
  }
  function setMeterPlan(sources, outputs) {
    const list = value => Array.isArray(value) ? value : value === null || value === undefined ? [] : [value];
    pageSources = [...new Set(list(sources).map(Number).filter(v => Number.isInteger(v) && v >= 0 && v <= 22))];
    pageOutputs = [...new Set(list(outputs).map(Number).filter(v => Number.isInteger(v) && v >= 0 && v <= 5))];
    return syncPlans();
  }
  function pinMeterSource(source) {
    const value = source === null || source === undefined || source === '' ? null : Number(source);
    pinnedSource = Number.isInteger(value) && value >= 0 && value <= 22 ? value : null;
    syncPlans();
    return pinnedSource;
  }
  const meterTickReady = () => Boolean(meterCommandReady && activeEpoch !== '0'
    && !connectionRetry && !closingSession && !sessionBusy && !liveWriteActivation && !activeCommands
    && !activeAfxRead && !mixerInFlight.size && !meterHolds);
  function tickMeterBanks() {
    if (meterBank) void meterBank.tick(meterTickReady());
  }
  // A switch moves the daemon's mutation revision, so session activity holds
  // the rotation while it reads an observation and publishes its verdict.
  let meterHolds = 0;
  // The device reports levels ~125 times a second; 30 Hz is what the eye and
  // the needle ballistics can use.
  const METER_POLL_MS = 33;
  let meterPollInFlight = null;
  // Time of the last 33 ms meter reading. While it is fresh, the slower state read
  // must not put its own (older) meter values back on screen.
  let meterPollAt = 0;
  const METER_POLL_FRESH_MS = 500;
  const meterPollFresh = () => meterPollAt > 0 && performance.now() - meterPollAt < METER_POLL_FRESH_MS;
  // Values that change on every reading without changing what the console shows outside
  // the meters. They are left out when deciding whether the console needs a rebuild.
  const REFRESH_VOLATILE = new Set(['meter','peak','meterBanked','meterLive','metering','preamp_meters','afx_meters',
    'decoded_frames','afx_0x83_frames','afx_0x83_payload_bytes','afx_0x83_unmodeled_trailing_bytes','rejected_frames',
    'unmodeled_trailing_bytes','pm_bank_src','cpu_load','age_ms']);
  const REFRESH_BULKY = new Set(['afx_editors','routing_sources']);
  const REFRESH_FLAGS = ['__adatGain0Ready','__adatGain0Stage','__closingSession','__deviceControlReady',
    '__deviceControlTransportReady','__deviceSerial','__mixerEditReady','__readbackAuthority','__routingEditReady',
    '__sessionActivityReady','__sessionBusy','__writeCapabilities'];
  const REFRESH_FORCE_MS = 1000;
  let refreshSignature = null, refreshAt = 0;
  const refreshStats = { full: 0, skipped: 0, changed: [] };
  function refreshReplacer(key, value) {
    if (REFRESH_VOLATILE.has(key) || key.startsWith('peaks_')) return undefined;
    // Each output carries its own left/right meter pair under "channels"; the strip list of the same name stays.
    if (key === 'channels' && Array.isArray(value) && typeof value[0] === 'number') return undefined;
    return value;
  }
  function consoleSignature() {
    const state = window.state || {}, signature = {};
    for (const key of Object.keys(state)) {
      if (REFRESH_VOLATILE.has(key) || key.startsWith('peaks_')) continue;
      const value = state[key];
      if (REFRESH_BULKY.has(key)) { signature[key] = value && typeof value === 'object' ? Object.keys(value).length : String(value); continue; }
      try { signature[key] = JSON.stringify(value, refreshReplacer); } catch (_) { signature[key] = String(Math.random()); }
    }
    for (const flag of REFRESH_FLAGS) { try { signature[flag] = JSON.stringify(window[flag]); } catch (_) { signature[flag] = String(Math.random()); } }
    return signature;
  }
  /* The state read runs ten times a second. Rebuilding every strip each time stalls the meters,
     so the console is rebuilt only when something it shows changed (or once a second as a safety net). */
  function refreshConsole() {
    if (typeof window.renderAll === 'function') { window.renderAll(); return; }
    if (typeof window.refresh !== 'function') return;
    const now = performance.now(), next = consoleSignature();
    const keys = new Set([...Object.keys(next), ...Object.keys(refreshSignature || {})]);
    const changed = refreshSignature ? [...keys].filter(key => next[key] !== refreshSignature[key]) : ['first'];
    if (changed.length || now - refreshAt >= REFRESH_FORCE_MS) {
      if (changed.length) refreshStats.changed = changed;
      refreshStats.full += 1;
      // refresh() answers false when it put the rebuild off (a control is being held); try again next time.
      if (window.refresh(true) !== false) { refreshSignature = next; refreshAt = now; }
      return;
    }
    refreshStats.skipped += 1;
    window.updateTopbar?.();
    window.renderMeters?.();
  }

  function ensureRuntime() {
    if (_store) return;
    const RS = window.RuntimeStore;
    // Fail closed if either script is missing OR invoke is unavailable.
    if (!RS || typeof window.ControlOrchestrator !== 'function' || typeof invoke !== 'function') return;
    _store = new RS.ControlStore();
    // Channel 0 is the only fake-write-qualified ADAT channel in this slice.
    _orchCh0 = new window.ControlOrchestrator(invoke, _store, 'set_adat_gain', 0);
  }

  // ── Scoped write capabilities (field/address-scoped T4 evidence) ────────────
// MUST mirror GOVERNED_PLANS in crates/ac-device/src/qualification.rs and the
// TRUSTED_QUALIFICATION_CEILINGS in tools/build_control_contract.py. A UI click
// may only mutate exactly what supervised hardware qualification proved.
const SCOPED_CAPABILITIES = {
  set_panning_law: {
    kind: 'scalar', field: 'panning', min: 0, max: 3,
  },
  set_reverb_config: {
    kind: 'reverb_field', mixer_id: 0,
    mutable_fields: ['predelay'], min: 0, max: 255,
  },
  set_routing_bank: {
    kind: 'routing_entry', bank: 0, entry: 3,
    mutable_field: 'in_chann', min: 0, max: 3,
  },
};

/// Translate a daemon WriteCapability (serde-tagged) into the internal scope
/// shape used by assertScopedCapability. Returns null when absent/not ready.
function resolveScopeCap(name, caps) {
  // With a backend attached, the daemon's capability list is AUTHORITATIVE.
  // An intent missing from it (or present but not ready this epoch) has NO
  // scope and must never fall back to the static demo set.
  if (!Array.isArray(caps)) return { kind: 'none' };
  const c = caps.find((x) => x.intent === name);
  if (!c || !c.ready) return { kind: 'none' };
  const sc = c.scope || {};
  switch (sc.kind) {
    case 'scalar':
      return { kind: 'scalar', field: sc.field, min: sc.min, max: sc.max };
    case 'reverb_field':
      return { kind: 'reverb_field', mixer_id: sc.mixer_id,
        mutable_fields: sc.mutable_fields, min: sc.min, max: sc.max };
    case 'routing_entry':
      return { kind: 'routing_entry', bank: sc.bank, entry: sc.entry,
        mutable_field: sc.mutable_field, min: sc.min, max: sc.max };
    default:
      return { kind: 'none' };
  }
}

function resolveScopeCap_inner(c) {
  const sc = c.scope || {};
  switch (sc.kind) {
    case 'scalar':
      return { kind: 'scalar', field: sc.field, min: sc.min, max: sc.max };
    case 'reverb_field':
      return { kind: 'reverb_field', mixer_id: sc.mixer_id,
        mutable_fields: sc.mutable_fields, min: sc.min, max: sc.max };
    case 'routing_entry':
      return { kind: 'routing_entry', bank: sc.bank, entry: sc.entry,
        mutable_field: sc.mutable_field, min: sc.min, max: sc.max };
    default:
      return null;
  }
}

/// Refuse any write whose changed fields/addresses exceed the qualified scope.
function assertScopedCapability(name, args) {
  // With a backend attached, the daemon's capability list is the ONLY
  // authority. No list published, intent absent, or not-ready-this-epoch
  // must fail closed — static demo capabilities never authorize writes.
  const caps = Array.isArray(window.__writeCapabilities)
    ? window.__writeCapabilities : [];
  const cap = resolveScopeCap(name, caps);
  if (!cap || cap.kind === 'none') {
    throw new Error(`${name} is not ready for this device epoch (no qualified capability)`);
  }
  if (cap.kind === 'scalar') {
    const v = Number(args[cap.field]);
    if (!(v >= cap.min && v <= cap.max)) {
      throw new Error(`${name}.${cap.field}=${v} outside qualified scope ${cap.min}..=${cap.max}`);
    }
    return;
  }
  if (cap.kind === 'reverb_field') {
    if (cap.mixer_id === undefined) cap.mixer_id = cap.mixerId ?? cap.mixer_id;
    if (Number(args.mixerId) !== Number(cap.mixer_id)) {
      throw new Error(`set_reverb_config qualified for mixer ${cap.mixer_id} only (got ${args.mixerId})`);
    }
    const live = _store_authoritative_reverb(cap.mixer_id);
    const camelToSnake = {
      roomSize: 'room_size', color: 'color', predelay: 'predelay',
      density: 'density', earlyRefGain: 'early_ref_gain',
      lateRefDelay: 'late_ref_delay', richness: 'richness',
      reverbTime: 'reverb_time', reverbLevel: 'reverb_level',
    };
    for (const [camel, snake] of Object.entries(camelToSnake)) {
      if (args[camel] === undefined) continue;
      const liveV = typeof live[snake] === 'boolean' ? Number(live[snake]) : Number(live[snake]);
      if (Number(args[camel]) !== liveV && !cap.mutable_fields.includes(snake)) {
        throw new Error(`set_reverb_config.${snake} is outside the qualified scope (mutable: ${cap.mutable_fields.join(', ')})`);
      }
      const n = Number(args[camel]);
      if (cap.mutable_fields.includes(snake) && !(n >= cap.min && n <= cap.max)) {
        throw new Error(`set_reverb_config.${snake}=${n} outside qualified range ${cap.min}..=${cap.max}`);
      }
    }
    return;
  }
  if (cap.kind === 'routing_entry') {
    if (Number(args.bank) !== cap.bank) {
      throw new Error(`set_routing_bank qualified for bank ${cap.bank} only (got ${args.bank})`);
    }
    const live = _store_authoritative_routing_bank(cap.bank);
    const cfgs = args.configs || [];
    const changed = [];
    for (let i = 0; i < 32; i++) {
      const c = cfgs[i] || [];
      const l = live ? live[i] : { in_periph_id: 0, in_chann: 0 };
      if (Number(c[0]) !== l.in_periph_id || Number(c[1]) !== l.in_chann) changed.push(i);
    }
    if (changed.length !== 1 || changed[0] !== cap.entry) {
      throw new Error(`set_routing_bank qualified for entry ${cap.entry} only (changed: ${changed.join(', ') || 'none'})`);
    }
    const e = cfgs[cap.entry];
    if (Number(e[0]) !== live[cap.entry].in_periph_id) {
      throw new Error('set_routing_bank: in_periph_id changes are outside the qualified scope');
    }
    if (!(Number(e[1]) >= cap.min && Number(e[1]) <= cap.max)) {
      throw new Error(`set_routing_bank in_chann=${e[1]} outside qualified range ${cap.min}..=${cap.max}`);
    }
  }
}

// ── Bulk-clobber guards: authoritative-state accessors ──────────────────────
// These read ONLY hydrated authoritative state (never optimistic local edits)
// so partial UI commits preserve live sibling values.

const REVERB_FIELDS = ['room_size','color','predelay','density','early_ref_gain',
  'late_ref_delay','richness','reverb_time','reverb_level'];

function _store_authoritative_reverb(mixerId) {
  if(window.__deviceControlReady && mixerId===0) return backendState?.read_hydration?.reverb_config || null;
  // Hydration writes the decoded reverb config into state.mixers[mi].reverb
  // (see mergeBackend's mixer family). That is authoritative hydrated state.
  const mix = (window.state.mixers || [])[Number(mixerId) || 0];
  return (mix && mix.reverb) || {};
}

/// Live reverb return/send record used to fill fields a caller leaves out.
/// Missing authority returns null so the setter refuses instead of writing defaults.
function _store_authoritative_reverb_return(mixerId) {
  const mi = Number(mixerId);
  if (window.__deviceControlReady) { const v = backendState?.read_hydration?.reverb_returns?.[mi]; return v ? { level: v.level, muted: v.mute } : null; }
  return (window.state.mixers || [])[mi]?.reverb_return || null;
}
function _store_authoritative_reverb_send(mixerId, channel) {
  const mi = Number(mixerId), ci = Number(channel);
  if (window.__deviceControlReady) { const v = mi === 0 ? backendState?.read_hydration?.reverb_sends?.[ci] : null; return v ? { level: v.level, pan: v.pan, muted: v.mute, soloed: v.solo } : null; }
  return (window.state.mixers || [])[mi]?.sends?.[ci]?.reverb_send || null;
}
function _merge_reverb_record(what, edit, live, fields) {
  const out = {};
  for (const f of fields) {
    const v = edit?.[f] ?? live?.[f];
    if (v == null) throw new Error(`${what}: ${f} has no current device value; refusing to write a default`);
    out[f] = v;
  }
  return out;
}

/// Bulk writes are only safe when the mixer has a current-epoch CONFIRMED
/// full reverb readback (all schema fields present). Partial/missing authority
/// must fail closed — merging with defaults would clobber live siblings.
function _store_reverb_authority_ok(mixerId) {
  if(window.__deviceControlReady) return mixerId===0 && backendState?.read_hydration?.reverb_config?.mixer_id===0;
  const mix = (window.state.mixers || [])[Number(mixerId) || 0];
  if (!mix || !mix._reverbConfirmed) return false;
  const rev = mix.reverb;
  if (!rev) return false;
  return REVERB_FIELDS.every((f) => typeof rev[f] === 'number');
}

/// Bulk bank writes are only safe with a current-epoch CONFIRMED COMPLETE
/// authoritative bank (all 32 entries). Missing/truncated authority must
/// fail closed — padding [0,0] would erase live routes.
function _store_authoritative_routing_bank(bank) {
  if (window.__deviceControlReady) { const rows=backendState?.read_hydration?.routing_banks?.[bank]; return Array.isArray(rows)&&rows.length===64?rows.slice(0,32):null; }
  const b = Number(bank) || 0;
  const entries = (window.state.routing || [])[b];
  if (!Array.isArray(entries) || entries.length !== 32) return null;
  return entries.map(e => Array.isArray(e)
    ? { in_periph_id: Number(e[0]) || 0, in_chann: Number(e[1]) || 0 }
    : { in_periph_id: 0, in_chann: 0 });
}

function currentRuntimeMode() {
    return _store ? _store.mode : null;
  }

  const readOnlyLocks = new Map();
  function releaseReadOnlyControls() {
    for(const [el,previous] of readOnlyLocks) {
      if(previous.disabled!==undefined)el.disabled=previous.disabled;
      for(const [name,value] of Object.entries(previous.attributes)) {
        if(value==null)el.removeAttribute(name);else el.setAttribute(name,value);
      }
      el.style.pointerEvents=previous.pointerEvents;
    }
    readOnlyLocks.clear();
  }
  function lockReadOnlyControls() {
    if(typeof document.querySelectorAll!=='function')return;
    document.querySelectorAll('[role="slider"],.rotary,.fader-col,input,select,button').forEach(el=>{
      const handler=el.getAttribute('onclick')||el.getAttribute('onchange')||el.getAttribute('oninput')||'';
      // These markers exempt local UI/file work and cached observation reads,
      // never hardware writes. Component readiness and busy predicates remain
      // in force; an exemption does not enable an already disabled control.
      if(el.closest?.('[data-local-only],[data-no-device-write]')||/^(showTab|selectMixer|renderPatchbay|refreshState|openAfxSlot|closeModal|closePluginWindow)/.test(handler))return;
      readOnlyLocks.set(el,{disabled:'disabled' in el?el.disabled:undefined,
        attributes:{'aria-disabled':el.getAttribute('aria-disabled'),tabindex:el.getAttribute('tabindex')},pointerEvents:el.style.pointerEvents});
      el.setAttribute('aria-disabled','true');el.setAttribute('tabindex','-1');el.style.pointerEvents='none';
      if('disabled' in el)el.disabled=true;
    });
  }

  function setNativeAvailability(readReady, writeReady = false) {
    if (!invoke) return;
    nativeReadReady = Boolean(readReady);
    nativeWriteReady = Boolean(writeReady);
    if (!nativeWriteReady) meterCommandReady = false;
    if(!nativeReadReady){window.__deviceControlReady=false;window.__deviceControlTransportReady=false;window.__mixerEditReady=false;window.__routingEditReady=false;cancelMixerEdits();cancelRoutingEdits();}
    if (!nativeReadReady && window.state) {
      window.state.driver_settings = window.DriverSettings?.unknown;
      window.state.routing_availability = null;
      window.state.afx_meters = null;
      window.AfxMeterPanel?.update(window.state,null);
      const status = document.getElementById('deviceSettingsDriverStatus');
      if (status) status.textContent = 'Connection details unavailable.';
    }
    let guard = document.getElementById('deviceBridgeGuard');
    if (!guard) {
      guard = document.createElement('div');
      guard.id = 'deviceBridgeGuard';
      guard.style.cssText = [
        'position:fixed', 'left:12px', 'bottom:12px', 'z-index:9999', 'display:none',
        'max-width:350px', 'padding:8px 11px', 'pointer-events:none',
        'background:#090b0ed9', 'color:#e6e6e6',
        'font:12px/1.5 ui-monospace,SFMono-Regular,Menlo,monospace'
      ].join(';');
      guard.textContent = 'ANTELOPED OFFLINE — native controls are disabled';
      document.body.appendChild(guard);
    }
    guard.style.display = nativeReadReady ? 'none' : 'grid';
    renderAfxReadState();
  }

  function schedule(key, operation, delay = 60) {
    if(closingSession||connectionRetry)return;
    clearTimeout(pending.get(key));
    pending.set(key, setTimeout(() => {
      pending.delete(key);
      operation().catch(() => {});
    }, delay));
  }

  // Latest value wins: one write per key in flight, so a long drag follows the knob.
  // The first move goes out at once, and each write's own round trip paces the next.
  // Each call's promise settles with its own write's result; a value skipped by a newer move settles null.
  function follow(key, operation) {
    if(closingSession||connectionRetry)return Promise.resolve(null);
    let resolve,reject;
    const done=new Promise((res,rej)=>{resolve=res;reject=rej;});
    done.catch(()=>{});
    const entry={operation,resolve,reject};
    const active=followers.get(key);
    if(active){active.next?.resolve(null);active.next=entry;return done;}
    const slot={next:entry,timer:0};
    followers.set(key,slot);
    const turn=()=>{slot.timer=setTimeout(async()=>{
      const run=slot.next;
      slot.next=null;
      try{run.resolve(await run.operation());}catch(error){run.reject(error);}
      if(followers.get(key)!==slot)return;
      if(slot.next)turn();else followers.delete(key);
    },0);};
    turn();
    return done;
  }

  function dropFollowers(){
    for(const slot of followers.values()){clearTimeout(slot.timer);slot.next?.resolve(null);}
    followers.clear();
  }

  function writeStatus(message, kind = 'info') {
    let bar = document.getElementById('deviceBridgeStatus');
    if (!bar) {
      bar = document.createElement('div');
      bar.id = 'deviceBridgeStatus';
      bar.style.cssText = [
        'position:fixed', 'right:12px', 'bottom:12px', 'z-index:10000',
        'max-width:520px', 'padding:8px 11px', 'border:1px solid #4d5158',
        'border-radius:4px', 'background:#14171b', 'color:#d6d8da',
        'font:10px/1.35 ui-monospace,SFMono-Regular,Menlo,monospace',
        'box-shadow:0 4px 18px #0008'
      ].join(';');
      document.body.appendChild(bar);
    }
    bar.style.borderColor = kind === 'error' ? '#b33a30' : kind === 'warn' ? '#c9a45f' : '#4d5158';
    bar.textContent = message;
    // Routine status stays out of view; only warnings and errors surface.
    bar.hidden = kind !== 'error' && kind !== 'warn';
  }

  let sessionBusy = false;
  let closingSession = false,activeCommands=0;
  let activeAfxRead = null,liveWriteActivation=null;
  let afxReadScope = {epoch:'0',serial:null},afxOpenRead=null,afxTabSelected=false,afxTabAtClose=false;
  const afxConfigAttempts=new Map();
  const currentAfxRecord = record => record===afxOpenRead&&record?.scope===afxReadScope;
  const afxOwnerBusy = () => connectionRetry||sessionBusy||refreshInFlight||inspectionInFlight||activeCommands||activeAfxRead||mixerInFlight.size;
  function resetAfxReadScope(epoch='0',serial=null) {
    // Which tab is on screen is view state: a new device scope keeps it, so a
    // reconnect while the AFX tab is open reads the new rack on its own.
    afxReadScope={epoch,serial};afxOpenRead=null;afxConfigAttempts.clear();
    // This retires only a waiting UI intent. Actual owner work stays busy
    // until the existing explicit read and its fresh cached snapshot settle.
    renderAfxReadState();
  }
  function afxReadRecord() {
    if(!afxOpenRead||afxOpenRead.scope!==afxReadScope)afxOpenRead={scope:afxReadScope,phase:'idle',attempted:false,error:null,failures:0,retryAt:null,failedAt:0};
    return afxOpenRead;
  }
  // Rack reads retry on their own while the AFX tab is showing. A refusal
  // (the device was busy, asleep or still starting) made no device call, so it
  // is rechecked on the next state poll. A read that reached the device and
  // failed backs off and stops after three retries; reopening the tab allows
  // another three, no sooner than the shortest backoff.
  const AFX_RETRY_DELAYS_MS=[2000,5000,10000];
  const afxClock = () => monotonicNow() ?? Date.now();
  const afxRetryDue = record => record?.phase==='failed'&&record.retryAt!=null&&afxClock()>=record.retryAt;
  function afxReadState() {
    return Object.freeze({epoch:afxReadScope.epoch,serial:afxReadScope.serial,phase:afxOpenRead?.phase||'idle',attempted:afxOpenRead?.attempted||false,error:afxOpenRead?.error||null});
  }
  function fullAddressedAfxRack() {
    const state=backendState?.read_hydration,epoch=afxReadScope.epoch;
    if(!connectionStateValid||!backendState?.device?.connected||epoch==='0'||epochToken(state?.device_epoch)!==epoch
      ||state.fixture_origin!=null||!['ready','partial'].includes(state.progress?.phase))return false;
    const addressed=state.afx_addressed,strips=state.afx_strips,channels=window.state?.afx_channels;
    if(!Array.isArray(addressed)||addressed.length!==36||new Set(addressed).size!==36
      ||addressed.some(id=>!Number.isInteger(id)||id<0||id>=36)||!strips||Array.isArray(strips)||Object.keys(strips).length!==36
      ||!Array.isArray(channels)||channels.length!==36||channels.some(row=>!row||typeof row!=='object'||Array.isArray(row))
      ||new Set(channels.map(row=>row.strip_id)).size!==36)return false;
    if(Object.keys(state.errors||{}).some(key=>key==='get_afx_order'||key.startsWith('get_afx_strip_order#')))return false;
    return channels.every(channel=>{
      const id=channel.strip_id,slots=strips[id];
      return Number.isInteger(id)&&id>=0&&id<36&&Array.isArray(slots)&&slots.length===4
        &&Array.isArray(channel.slots)&&channel.slots.length===4&&slots.every((slot,index)=>
          slot&&[slot.type_id,slot.inst].every(v=>Number.isInteger(v)&&v>=0&&v<=255)
          &&channel.slots[index]?.type_id===slot.type_id&&channel.slots[index]?.inst===slot.inst);
    });
  }
  function failAfxOpenRead(record,error) {
    if(!currentAfxRecord(record))return;
    const reached=record.phase==='reading';
    record.phase='failed';record.error=String(error?.message||error||'AFX rack read failed');
    if(reached){record.failures++;record.failedAt=afxClock();record.retryAt=record.failures<=AFX_RETRY_DELAYS_MS.length?record.failedAt+AFX_RETRY_DELAYS_MS[record.failures-1]:null;}
    else if(record.failures<=AFX_RETRY_DELAYS_MS.length)record.retryAt=Math.max(afxClock(),record.retryAt??0);
    renderAfxReadState();
  }
  function startFirstAfxRead(record) {
    const fresh=!record?.attempted&&['idle','waiting'].includes(record?.phase);
    if(!currentAfxRecord(record)||!afxTabSelected||!(fresh||afxRetryDue(record)))return Promise.resolve(afxReadState());
    if(!invoke||!connectionStateValid||activeEpoch==='0'||!afxReadScope.serial||afxReadScope.serial==='unknown'
      ||!/^[A-Za-z0-9_-]{1,80}$/.test(afxReadScope.serial)){
      failAfxOpenRead(record,Error('Connect the interface before reading the AFX rack'));return Promise.resolve(afxReadState());
    }
    // A full cache stands in for the first read only: once a read has reached
    // the device and failed, the retry must be a real read.
    if(!record.attempted&&fullAddressedAfxRack()){record.phase='ready';record.error=null;renderAfxReadState();return Promise.resolve(afxReadState());}
    const device=backendState.device,state=backendState.read_hydration,phase=state?.progress?.phase;
    let reason;
    if(closingSession)reason='Cancel closing before reading the AFX rack';
    else if(afxOwnerBusy())reason='Device operation in progress; the rack read starts when it finishes';
    else if(backendState.transport_mode!=='device_control'||!device.writes_enabled)reason='AFX rack reads require the ready device-control owner';
    else if(device.power_on===false)reason='Wake the interface before reading the AFX rack';
    else if(epochToken(state?.device_epoch)!==activeEpoch||state?.fixture_origin!=null)reason='A current live AFX observation is required';
    else if(phase==='hydrating'||backendState.read_refresh?.phase==='startup'){
      record.phase='waiting';record.error=null;renderAfxReadState();return Promise.resolve(afxReadState());
    }else if(phase!=='ready'||!nativeReadReady||!nativeWriteReady||!window.__deviceControlReady)reason='Waiting for device hydration to finish before reading the AFX rack';
    if(reason){failAfxOpenRead(record,Error(reason));return Promise.resolve(afxReadState());}
    return explicitAfxRead('rack',{}).then(()=>afxReadState(),()=>afxReadState());
  }
  function openAfxTab() {
    afxTabSelected=true;
    const record=afxReadRecord();
    if(record.phase==='reading'&&activeAfxRead?.scope===afxReadScope&&activeAfxRead.kind==='rack')return activeAfxRead.promise.then(()=>afxReadState(),()=>afxReadState());
    // Reopening keeps a running backoff; once retries are spent it starts a fresh round.
    if(record.phase==='failed'&&record.retryAt==null){record.failures=0;record.retryAt=Math.max(afxClock(),record.failedAt!=null?record.failedAt+AFX_RETRY_DELAYS_MS[0]:afxClock());}
    return startFirstAfxRead(record);
  }
  function leaveAfxTab() {
    afxTabSelected=false;afxTabAtClose=false;afxConfigAttempts.clear();
    if(afxOpenRead?.phase==='waiting'){afxOpenRead.phase='idle';afxOpenRead.error=null;}
    renderAfxReadState();
  }
  // Rack meters draw from each effect's cached config, which only a parameter
  // read fills and a rack read or edit clears. While the AFX tab is showing,
  // read one missing effect per state poll: a read also fills its siblings on
  // the same page, and the gap between reads lets operations that refuse during
  // a read get in. An effect that stays missing stops after three reads until
  // the tab is reopened or the rack is read again.
  function readMissingAfxConfig() {
    if(!afxTabSelected||afxOpenRead?.phase==='waiting'||closingSession||afxOwnerBusy())return;
    const device=backendState.device;
    if(backendState.transport_mode!=='device_control'||!device?.writes_enabled||device.power_on===false)return;
    if(backendState.read_hydration?.progress?.phase!=='ready'||!nativeReadReady||!nativeWriteReady||!window.__deviceControlReady||!fullAddressedAfxRack())return;
    const readbacks=window.state.afx_config_readbacks;
    for(const key of afxConfigAttempts.keys())if(readbacks[key])afxConfigAttempts.delete(key);
    for(const channel of window.state.afx_channels)for(const slot of channel.slots){
      if(!slot.type_id)continue;
      const key=`${slot.type_id}#${slot.inst}`,attempts=afxConfigAttempts.get(key)||0;
      if(readbacks[key]||attempts>=3)continue;
      afxConfigAttempts.set(key,attempts+1);
      void explicitAfxRead('parameters',{typeId:slot.type_id,instId:slot.inst},{quiet:true}).catch(()=>{});
      return;
    }
  }
  let routingFlow = {tail:Promise.resolve(),pending:0};
  function cancelRoutingEdits(){routingFlow={tail:Promise.resolve(),pending:0};}
  function editRouting(bank,assignments){
    if(closingSession)throw Error('Cancel closing before editing the interface');
    if(liveWriteActivation)throw Error('Live-write activation is in progress; wait before editing the interface');
    if(!window.__routingEditReady)throw Error('Routing entry editing requires the current device-control daemon');
    const changes=[];
    assignments.forEach((pair,entry_index)=>{
      if(!Array.isArray(pair)||pair.length!==2||!pair.every(v=>Number.isInteger(v)&&v>=0&&v<=255))throw Error(`Invalid routing assignment ${entry_index}`);
      changes.push({entry_index,in_periph_id:pair[0],in_chann:pair[1]});
    });
    if(!changes.length)throw Error('Routing edit requires at least one assignment');
    const flow=routingFlow,epoch=activeEpoch;
    if(flow.pending>=32)throw Error('Routing changes are busy; wait for confirmation');
    flow.pending++;
    const result=flow.tail.then(()=>{
      if(flow!==routingFlow||epoch!==activeEpoch||!window.__routingEditReady)throw Error('Routing connection or permission changed; select the route again');
      const destination=window.state.routing_banks?.find(value=>value.bank===bank);
      if(!destination?.observed)throw Error('Routing bank unavailable; refresh required');
      for(const change of changes){
        if(!destination.entries.some(entry=>entry.entry_index===change.entry_index))throw Error('Routing entry unavailable');
        const source=window.state.routing_sources?.find(group=>group.wire_index===change.in_periph_id);
        if(!source?.channels[change.in_chann])throw Error('Routing source unavailable');
        window.RoutingAvailability.requireRoute(window.state,epoch,destination.group_id,change.entry_index,source.group_id,change.in_chann);
      }
      return command('edit_routing',{bank,changes});
    }).finally(()=>{flow.pending--;});
    // A failed user change is never retried; later independent changes may run.
    flow.tail=result.catch(()=>{});
    return result;
  }
  function renderAfxReadState() {
    const status=document.getElementById('afxReadStatus'),record=afxOpenRead,phase=record?.phase;
    if(!status)return;
    const failed=phase==='failed'?record.error+(record.retryAt!=null?' · retrying automatically':' · reopen the AFX tab to try again'):'';
    status.textContent=phase==='waiting'?'Waiting for device startup before reading the rack…':phase==='reading'?'Reading the current rack…':phase==='failed'?failed:phase==='ready'?'Rack observed · meters follow live samples':'';
    status.setAttribute('role','status');status.setAttribute('aria-live','polite');
    status.setAttribute('aria-busy',String(activeAfxRead?.kind==='rack'));
  }
  function operationBusy(value) {
    sessionBusy=Boolean(value||liveWriteActivation);window.__sessionBusy=sessionBusy;
    renderRetryButton();
    window.DeviceConnection?.render?.();
    window.StockSettings?.render?.();renderAfxReadState();window.renderAll?.();
  }
  function explicitAfxRead(kind,args,{quiet=false}={}) {
    if(kind==='parameters'&&(args.typeId===0||![args.typeId,args.instId].every(v=>Number.isInteger(v)&&v>=0&&v<=255)))return Promise.reject(new Error('Invalid processor address'));
    const epoch=activeEpoch,key=JSON.stringify([kind,args]);
    if(activeAfxRead&&activeAfxRead.scope===afxReadScope&&activeAfxRead.epoch===epoch&&activeAfxRead.key===key)return activeAfxRead.promise;
    const refuse=message=>{const error=new Error(message);if(kind==='rack')failAfxOpenRead(afxReadRecord(),error);return Promise.reject(error);};
    if(closingSession)return refuse('Cancel closing before reading the interface');
    if(sessionBusy)return refuse('Device operation in progress; wait for it to finish');
    if(!invoke||!nativeReadReady||!nativeWriteReady||!window.__deviceControlReady||epoch==='0')return refuse('AFX read requires a ready device');
    const scope=afxReadScope,record=kind==='rack'?afxReadRecord():null;
    if(record){record.phase='reading';record.attempted=true;record.error=null;afxConfigAttempts.clear();}
    const operation={kind,key,epoch,scope,promise:null};
    operation.promise=Promise.resolve().then(async()=>{
      let value,error;
      try {
        value=await invoke(kind==='rack'?'read_afx_rack':'read_afx_parameters',{deviceEpoch:epoch,...args});
        if(activeEpoch!==epoch||scope!==afxReadScope)throw new Error('Device changed during AFX read');
        if(kind==='rack'&&(value?.strips!==36||epochToken(value?.device_epoch)!==epoch))throw new Error('Incomplete AFX rack response');
      }catch(reason){error=new Error(String(reason?.message||reason||'AFX read failed'));}
      try {
        // A state poll may have started before the device read completed.
        // Join that poll, then request one fresh cached snapshot before the
        // editor continues or another hardware operation is permitted.
        await hydrateFresh();
        if(error)throw error;
        if(activeEpoch!==epoch||scope!==afxReadScope||!nativeReadReady||!nativeWriteReady||!window.__deviceControlReady)throw new Error('Device state changed during AFX read');
        if(record&&!fullAddressedAfxRack())throw new Error('Fresh AFX rack observation is incomplete');
        if(currentAfxRecord(record)){record.phase='ready';record.error=null;}
        return value;
      }catch(reason){if(scope===afxReadScope&&!quiet)writeStatus(String(reason),'error');if(record)failAfxOpenRead(record,reason);throw reason;}
      finally{if(activeAfxRead===operation){activeAfxRead=null;if(kind==='rack')operationBusy(false);else renderAfxReadState();}}
    });
    // Only a rack read locks the session. A parameter read is a short GET the live
    // plugin editor issues while the user drags, so it must not disable routing,
    // mixer and input controls or make concurrent writes fail as busy.
    activeAfxRead=operation;if(kind==='rack')operationBusy(true);else renderAfxReadState();
    return operation.promise;
  }
  async function sessionOperation(action) {
    if(connectionRetry)throw Error('Connection recovery is in progress');
    if(closingSession)throw Error('Cancel closing before starting a device operation');
    if(invoke&&window.SessionLifecycle&&window.__sessionActivityReady===false)throw Error('Session observation is starting; try again shortly');
    if(!invoke||!nativeReadReady||!nativeWriteReady||!window.__deviceControlReady||activeEpoch==='0')throw new Error('Session operation requires a ready device with writes enabled');
    if(sessionBusy)throw new Error('A session operation is already running');
    operationBusy(true);
    const transport={snapshot:()=>invoke('get_session_snapshot'),refresh:epoch=>invoke('refresh_reads',{deviceEpoch:epoch}),control:(intent,epoch)=>invoke('apply_control',{deviceEpoch:epoch,intent}),
      readRack:epoch=>invoke('read_afx_rack',{deviceEpoch:epoch}),readParameters:(typeId,instId,epoch)=>invoke('read_afx_parameters',{deviceEpoch:epoch,typeId,instId}),labels:saveLocalNames};
    try{return await action(transport);}finally{try{await hydrateFresh();}finally{operationBusy(false);}}
  }
  // Errors performCommand already put in the status bar; every other refusal
  // (guards, readiness, intent validation) is surfaced once by command().
  const reportedErrors=new WeakSet();
  function reportError(error){
    if(error&&typeof error==='object')reportedErrors.add(error);
    // A knob dragged back to the value the device holds asks for nothing new.
    if(!String(error).includes('already has this value'))writeStatus(String(error),'error');
  }
  async function command(name, args = {}) {
    try{
      if(connectionRetry)throw Error('Connection recovery is in progress');
      if(liveWriteActivation)throw Error('Live-write activation is in progress; wait before editing the interface');
      if(closingSession)throw Error('Cancel closing before editing the interface');
      if(invoke&&window.SessionLifecycle&&window.__sessionActivityReady===false)throw Error('Session observation is starting; try again shortly');
      activeCommands++;try{return await performCommand(name,args);}finally{activeCommands--;}
    }catch(error){
      if(!(error&&typeof error==='object'&&reportedErrors.has(error)))reportError(error);
      throw error;
    }
  }
  async function performCommand(name, args = {}) {
    if(sessionBusy)throw new Error('Session operation in progress; wait or cancel it first');
    if (!invoke) {
      writeStatus('DEVICE NOT FOUND — no Tauri backend is attached; controls are local', 'warn');
      return null;
    }
    if (!nativeWriteReady) throw new Error('Native writes are not qualified until hydration completes');
    if (backendState?.transport_mode === 'device_control') {
      const epoch = activeEpoch;
      if (!(window.__deviceControlReady || (name==='set_power' && window.__deviceControlTransportReady)) || !(backendState.device?.control_commands || []).includes(name)) throw new Error(`Device control unavailable: ${name}`);
      const intent = window.ControlIntents.fromCommand(name,args);
      window.AfxOwnership?.requireIntent(window.state,intent);
      try {
        const receipt=await invoke('apply_control',{deviceEpoch:epoch,intent});
        if (!receipt?.state_committed || !receipt?.transmitted || epochToken(receipt.device_epoch)!==epoch) throw new Error(receipt?.reason || 'Hardware write was not confirmed');
        if(activeEpoch!==epoch)throw new Error('Device changed before control confirmation');
        if(name==='edit_mixer'){const host=document.getElementById('mixerStrips');if(host)delete host.dataset.readKey;}
        await hydrateFresh();
        if(activeEpoch!==epoch||!nativeReadReady)throw new Error('Device state changed during control confirmation');
        if(typeof window.log==='function') window.log(`Applied ${receipt.name} · hardware readback confirmed`);
        return receipt;
      } catch(error) {
        reportError(error);
        if(typeof window.log==='function') window.log(`Control failed: ${error}`);
        if(name==='edit_mixer'){const host=document.getElementById('mixerStrips');if(host)delete host.dataset.readKey;}
        await hydrateFresh();
        throw error;
      }
    }
    // Per-command evidence gating: even with the daemon's write gate open,
    // only setters promoted to T4_WRITE_QUALIFIED (supervised reversible
    // hardware qualification, recorded in the governed contract) may reach
    // invoke. Everything else fails closed here — a UI click can never
    // transmit an unqualified write.
    const T4_SETTERS = new Set(['set_panning_law', 'set_reverb_config', 'set_routing_bank']);
    if (!T4_SETTERS.has(name)) {
      throw new Error(`'${name}' is not hardware-write-qualified; control stays disabled until supervised qualification`);
    }
    // Field/address-scoped enforcement: even a T4-qualified command may only
    // mutate exactly what supervised qualification proved.
    assertScopedCapability(name, args);
    try {
      const receipt = await invoke(name, args);
      if (receipt?.transmitted === false) {
        writeStatus(`NOT APPLIED — ${receipt.name}; ${receipt.reason || 'HID transmission is locked'}`, 'warn');
        await hydrate();
      }
      return receipt;
    } catch (error) {
      reportError(error);
      if (typeof window.log === 'function') window.log(`ERROR: ${error}`);
      await hydrate();
      throw error;
    }
  }

  function renderRetryButton() {
    const retry=document.getElementById('daemonRetry');
    const allowed=['failed','stopped'].includes(lastLifecycle?.phase)||(connectionStateValid&&backendState?.device_retry_available===true);
    if(retry){retry.disabled=!invoke||Boolean(connectionRetry)||Boolean(inspectionInFlight)||closingSession||sessionBusy||!allowed;retry.setAttribute('aria-busy',String(Boolean(connectionRetry)));retry.textContent=connectionRetry?'Reconnecting…':'Retry connection';}
  }
  function renderDaemonLifecycle(lc) {
    lastLifecycle=lc;renderRetryButton();
    let badge = document.getElementById('daemonLifecycleBadge');
    if (!badge) {
      badge = document.createElement('span');
      badge.id = 'daemonLifecycleBadge';
      badge.setAttribute('role', 'status');
      badge.setAttribute('aria-live', 'polite');
      // Insert next to #modeBadge in the topbar when resolvable; fall back to body.
      let inserted = false;
      try {
        const modeBadge = document.getElementById('modeBadge');
        const parent = (modeBadge && modeBadge.parentElement) || (document.body && document.body.parentElement) || null;
        if (modeBadge && parent && Array.isArray(parent.children)) {
          const idx = parent.children.indexOf(modeBadge);
          if (idx >= 0) { parent.children.splice(idx + 1, 0, badge); inserted = true; }
        }
      } catch (_) { /* non-fatal: fall through to body append */ }
      if (!inserted && document.body && typeof document.body.appendChild === 'function') document.body.appendChild(badge);
    }

    if (!lc || typeof lc !== 'object' || !lc.phase) {
      badge.dataset.phase = 'unknown';
      badge.textContent = 'Daemon Unknown';
      badge.className = 'lifecycle-badge lifecycle-unknown';
      badge.title = 'No daemon_lifecycle field in backend response';
      badge.removeAttribute('aria-label');
      return;
    }

    const phase = String(lc.phase);
    badge.dataset.phase = phase;

    let label;
    let severity; // controls border color class only — fixed mapping, not backend-controlled
    switch (phase) {
      case 'starting':   label = 'Daemon Starting';   severity = 'pending'; break;
      case 'attached':   label = 'Daemon Attached';   severity = 'healthy'; break;
      case 'running':    label = 'Daemon Ready';      severity = 'healthy'; break;
      case 'recovering':
        label = 'Daemon Recovering' + (lc.restart_attempt ? ` · attempt ${lc.restart_attempt}` : '');
        severity = 'warning';
        break;
      case 'failed':     label = 'Daemon Failed';     severity = 'error'; break;
      case 'stopped':    label = 'Daemon Stopped';    severity = 'neutral'; break;
      default:           label = `Daemon ${phase.charAt(0).toUpperCase() + phase.slice(1)}`; severity = 'unknown';
    }

    badge.textContent = label;
    // Fixed severity → CSS class mapping; never use a backend-supplied class name.
    badge.className = 'lifecycle-badge lifecycle-' + severity;

    const err = typeof lc.error === 'string' && lc.error.length > 0 ? lc.error : null;
    // Set-or-clear BOTH the DOM property and the attribute so no harness or
    // real-DOM variant can retain a stale tooltip across transitions.
    if (err) {
      badge.title = err;
      badge.setAttribute('title', err);
      badge.setAttribute('aria-label', `${label}: ${err}`);
    } else {
      badge.title = '';
      badge.removeAttribute('title');
      badge.removeAttribute('aria-label');
    }
  }

  function inputLevelToDb(level) {
    return Math.round((Number(level || 0) / 255) * 120 - 60);
  }

  function dbToInputLevel(db) {
    return Math.max(0, Math.min(255, Math.round(((Number(db) + 60) / 120) * 255)));
  }

  function clearInputObservation(channel) {
    Object.assign(channel,{hardwareObserved:false,gainRaw:null,gainDb:null,meter:0,peak:0});
    delete channel._runtimeConfirmed;
    if(channel.type==='pre')Object.assign(channel,{pre_type:null,phantom:null,phase_inv:null,hpf:null,emuConfirmed:false,emu:null});
  }
  function clearNativeBootstrap() {
    const state=window.state;if(!state)return;
    for(const name of ['routing','originalRouting','routing_sources','routing_banks','afx_channels','afx_slots','afx_order','afx_available','mixers','volumes','mic_emulation_readbacks','trim_readbacks'])state[name]=[];
    for(const name of ['afx_editors','stereo_link_readbacks','stereo_link_mappings','reverb_readbacks','device_config_readbacks','read_hydration_errors','read_hydration_progress'])state[name]={};
    for(const channel of state.channels||[])clearInputObservation(channel);
    Object.assign(state,{device_epoch:'0',read_hydration_epoch:'0',read_fixture_origin:null,afx_config_readbacks:{},afx_limits:null,afx2daw_ownership:null,afx2daw_host:null,metering:null,power_on:null,oscillator:null,cpu_load:null,locked:null,sample_rate_idx:undefined});
  }

  // The live-meter panel shows the display source from whichever bank holds
  // it. The raw `mixer` group follows whatever bank 1 reports, so it is not shown as is;
  // every other group is a dedicated peak array and stays live.
  function displayMetering(metering, reader) {
    if (!metering || !meterBank) return metering || null;
    const source = pinnedSource ?? pageSources[0] ?? pagePlan[0] ?? MONITOR_SOURCE, rows = reader.meters(source);
    const groups = [];
    for (const group of metering.groups || []) {
      if (group.id === 'mixer') continue;
      if (group.id === 'dynamic') { if (rows) groups.push({ ...group, meters: rows }); continue; }
      groups.push(group);
    }
    if (rows && !groups.some(group => group.id === 'dynamic')) groups.splice(Math.min(1, groups.length), 0, { id: 'dynamic', label: 'Selected meter bank', meters: rows });
    const name = (metering.sources || []).find(entry => entry.id === source)?.name || null;
    return { ...metering, source, source_name: name, groups };
  }

  // Output VUs: each output reads the source routed to it (see outputTap), so
  // outputs sharing a source show one reading. These are the outputs' own bank
  // sources — Monitor (14), HP1–4 (10–13), line outputs (9) — used when the
  // routing is unknown. `channels` keeps each position apart so the master
  // section can show Monitor L and R on their own VUs.
  const OUTPUT_BANKS = [[14, [0, 1]], ...[10, 11, 12, 13].map(source => [source, [0, 1]]), [9, [0, 1, 2, 3]]];

  // A source's rows come from a bank currently sitting on it when there is
  // one, otherwise from the most recent held reading. Without banks (tests,
  // browser preview) only the sources the snapshot's selectors name are known.
  function sourceReader(metering) {
    const group = id => metering?.groups?.find(entry => entry.id === id)?.meters || null;
    const meters = source => {
      if (!meterBanks.length) return metering?.source === source ? group('dynamic') : metering?.mixer_source === source ? group('mixer') : null;
      const current = meterBanks.find(bank => bank.live(source));
      if (current) return current.meters(source);
      let rows = null, age = Infinity;
      for (const bank of meterBanks) { const held = bank.meters(source); if (held && bank.age(source) < age) { rows = held; age = bank.age(source); } }
      return rows;
    };
    const live = source => meterBanks.length ? meterBanks.some(bank => bank.live(source))
      : Boolean(meters(source));
    const level = (source, positions) => {
      const rows = meters(source);if (!rows) return null;
      let best = null;
      for (const row of rows) if (positions.includes(row.position)) best = Math.max(best ?? 0, Number(row.level) || 0);
      return best;
    };
    return { meters, live, level };
  }

  // USB playback has no direct peak array: its levels arrive only while a
  // bank selects Computer playback (1). ADAT and S/PDIF inputs have their own
  // peak arrays (adat_in, spdif_in), so they never wait on a bank. Position p
  // is the channel's index within its interface.
  const STRIP_OFFSETS = { adat: 4, spdif: 12, usb: 14 };
  function applyStripMeters(reader, metering, observedTransport) {
    const group = id => metering?.groups?.find(entry => entry.id === id)?.meters || null;
    const rows = { usb: reader.meters(1), adat: group('adat_in'), spdif: group('spdif_in') };
    const live = { usb: reader.live(1), adat: Boolean(rows.adat), spdif: Boolean(rows.spdif) };
    window.state.channels.forEach(channel => {
      if (channel.type === 'pre') return;
      const meter = rows[channel.type]?.find(m => m.position === channel.id - STRIP_OFFSETS[channel.type]) || null;
      channel.meterBanked = Boolean(meter);
      channel.meterLive = Boolean(meter) && Boolean(live[channel.type]);
      if (meter) { channel.meter = Number(meter.level) || 0; channel.peak = channel.meter; }
      else if (observedTransport) { channel.meter = 0; channel.peak = 0; }
    });
  }

  function outputMeter(reader, index) {
    const tap = outputTap(index);
    const [source, positions] = tap ? [tap.source, tap.positions] : OUTPUT_BANKS[index] || [null, []];
    const level = source === null ? null : reader.level(source, positions);
    const channels = positions.map(position => reader.level(source, [position]) ?? 0);
    return { meter: level ?? 0, peak: level ?? 0, channels, meterBanked: level != null, meterLive: level != null && reader.live(source) };
  }

  // The backend age is rounded down to milliseconds. Charging the complete
  // monotonic RPC duration plus one millisecond bounds age at receipt even
  // when the snapshot was taken before a delayed reply was delivered.
  function applyAfxMeters(data, requestAgeMs, indexedReady) {
    const meterAge = Number.isInteger(data.afx_meters?.age_ms) && data.afx_meters.age_ms>=0
      && Number.isFinite(requestAgeMs) && requestAgeMs>=0 ? data.afx_meters.age_ms+requestAgeMs+1 : NaN;
    window.state.afx_meters = indexedReady && !window.state.read_fixture_origin
      && ['read_only','device_control'].includes(data.transport_mode) && data.afx_meters?.epoch===activeEpoch
      && meterAge<750 ? {...data.afx_meters,age_ms:meterAge} : null;
    window.AfxMeterPanel?.update(window.state,window.state.afx_meters,()=>{
      window.state.afx_meters=null;
      if(typeof window.renderAfx==='function')window.renderAfx();
    });
  }

  // Meters only, at display rate. Every bank observation and rotation step
  // happens here, so a switch is seen within one 33 ms frame instead of
  // waiting for the slower state read.
  function applyMeters(data, requestAgeMs) {
    const dynamicMetering = data.main_status ? data.metering : null;
    lastMetering = dynamicMetering;
    meterPollAt = performance.now();
    if (dynamicMetering) { for (const bank of meterBanks) bank.observe(dynamicMetering); syncPlans(); tickMeterBanks(); }
    const bank = sourceReader(dynamicMetering);
    const observedTransport = ['read_only','device_control','encode_only'].includes(data.transport_mode);
    window.state.channels.forEach(channel => {
      const level = channel.type === 'pre' && channel.hardwareObserved ? data.preamp_meters?.[channel.id] : null;
      if (typeof level === 'number') { channel.meter = level; channel.peak = level; }
    });
    applyStripMeters(bank, dynamicMetering, observedTransport);
    if (backendState?.state_authority?.outputs) {
      (window.state.volumes || []).forEach((output, index) => Object.assign(output, outputMeter(bank, index)));
    }
    window.state.metering = data.main_status ? displayMetering(data.metering, bank) : null;
    applyAfxMeters(data, requestAgeMs, window.state.read_hydration_epoch === activeEpoch);
    window.renderMeters?.();
  }

  function pollMeters() {
    const hidden = document.visibilityState === 'hidden';
    if (!invoke || meterPollInFlight || hidden || !connectionStateValid || activeEpoch === '0') return meterPollInFlight;
    const task = Promise.resolve().then(async () => {
      try {
        const started = monotonicNow(), data = await invoke('get_meters'), finished = monotonicNow();
        const elapsed = started !== null && finished !== null && finished >= started ? Math.ceil(finished - started) : null;
        if (!connectionStateValid || activeEpoch === '0' || epochToken(data?.device_epoch) !== activeEpoch) return;
        if (data.transport_mode !== backendState?.transport_mode) return;
        applyMeters(data, elapsed);
      } catch (_) {
        // A dropped connection is reported by the state read; a missed meter
        // frame is not worth a status line.
      } finally {
        meterPollInFlight = null;
      }
    });
    meterPollInFlight = task;
    return task;
  }

  // Topbar badge for one get_state payload. Ordinary working states hide the
  // badge (alert false); anything that leaves hardware out of reach shows it.
  // A disconnected owner says why: no interface on USB, an interface that
  // could not be opened, or a connection that is still starting.
  function modeBadgeState(data, device, transportMode, readyCaps) {
    if (window.__deviceControlReady) return {text:'LIVE · HARDWARE CONTROLS', alert:false};
    if (transportMode === 'live_write' && device.writes_enabled && readyCaps > 0) {
      return {text:`LIVE · ${readyCaps} QUALIFIED WRITE${readyCaps === 1 ? '' : 'S'}`, alert:false};
    }
    if (transportMode === 'fake_transport') return {text:'FAKE TRANSPORT · TEST ONLY', alert:false};
    if (device.connected !== true) {
      if (data.device_snapshot_available === false) return {text:'DEVICE STATE UNAVAILABLE', alert:true};
      if (device.hydration_state === 'device_absent') return {text:'DEVICE NOT FOUND', alert:true};
      if (typeof data.device_connection_error === 'string' && data.device_connection_error) return {text:'DEVICE UNAVAILABLE', alert:true};
      return {text:'CONNECTING TO DEVICE', alert:true};
    }
    return {text:transportMode === 'read_only' ? 'LIVE READ · WRITES DISABLED' : 'LIVE READ · WRITES LOCKED', alert:true};
  }

  function mergeBackend(data, requestAgeMs = null) {
    if (!data || !window.state) throw Error('Device state is unavailable');
    connectionStateValid=false;
    // Remove only the previous temporary overlay before domain renderers
    // compute their current locks. Repeated polls must not save our own forced
    // disabled state as a component's original state.
    releaseReadOnlyControls();
    backendState = data;
    const authority = data.state_authority || {};
    // Machine-readable scoped write capabilities come from ONE governed Rust
    // source (WRITE_QUALIFIED_CAPABILITIES → DaemonSnapshot.write_capabilities).
    // Storage is UNCONDITIONAL and transport-mode-independent: a snapshot
    // without them clears any previously stored set, and a top-level lookalike
    // is never trusted.
    window.__writeCapabilities = Array.isArray(data.device?.write_capabilities)
      ? data.device.write_capabilities
      : [];
    const device = data.device || {};
    window.state.driver_settings = window.DriverSettings?.fromSnapshot(data);
    const nextEpoch = device.connected ? epochToken(data.device_epoch) ?? '0' : '0';
    const nextSerial=device.connected&&typeof device.serial==='string'?device.serial:null;
    if(nextEpoch==='0'||nextEpoch!==afxReadScope.epoch||nextSerial!==afxReadScope.serial)resetAfxReadScope(nextEpoch,nextSerial);
    if (nextEpoch !== activeEpoch || nextEpoch === '0') {
      activeEpoch = nextEpoch;
      cancelRoutingEdits();
      window.__readbackAuthority = {};
      window.state.routing = [];
      window.state.originalRouting = [];
      window.state.afx_conf = {};
      window.state.spdif_src_confirmed = false;
      for (const object of [...(window.state.volumes || []), ...(window.state.mixers || [])]) {
        if (!object) continue;
        object._confirmed = false;
        object._reverbConfirmed = false;
        for (const key of Object.keys(object)) if (key.startsWith('_rev_')) delete object[key];
        for (const send of object.sends || []) delete send._rev_revsend;
      }
      for (const timeout of pending.values()) clearTimeout(timeout);
      pending.clear();
      dropFollowers();
      mixerEdits.clear();
      mixerInFlight.clear();
      for (const bank of meterBanks) bank.reset();
      lastMetering = null;
      meterPollAt = 0;
      syncPlans();
    }
    // Opaque invalid/missing sessions can never carry write authority.
    if (nextEpoch === '0') window.__writeCapabilities = [];
    // Last observed serial pre-fills the live-write activation modal.
    if (device.serial) window.__deviceSerial = String(device.serial);
    // Ready capabilities are the ONLY write authority signal; a global
    // write-ready boolean never authorizes anything by itself.
    const readyCaps = window.__writeCapabilities.filter((c) => c && c.ready).length;
    const modeBadge = document.getElementById('modeBadge');
    const transportMode = data.transport_mode || device.transport_mode || '';
    const readOnlyMode = transportMode === 'read_only';
    const deviceControlMode = transportMode === 'device_control';
    const observedTransport = readOnlyMode || deviceControlMode || transportMode === 'encode_only';
    window.__deviceControlTransportReady = Boolean(deviceControlMode && device.connected && device.writes_enabled && activeEpoch !== '0');
    window.__deviceControlReady = window.__deviceControlTransportReady && device.power_on!==false;
    window.__mixerEditReady = Boolean(window.__deviceControlReady && device.control_commands?.includes('edit_mixer'));
    if(!window.__mixerEditReady)cancelMixerEdits();
    window.__routingEditReady = Boolean(window.__deviceControlReady && device.control_commands?.includes('edit_routing'));
    if(!window.__routingEditReady)cancelRoutingEdits();
    if(typeof document.querySelector==='function') {
      for(const name of ['parity-selectors','parity-reverb','parity-afx-conf']) {
        const panel=document.querySelector(`[data-od-id="${name}"]`);if(panel) panel.hidden=observedTransport;
      }
    }
    if (modeBadge) {
      const badge = modeBadgeState(data, device, transportMode, readyCaps);
      modeBadge.textContent = badge.text;
      modeBadge.dataset.alert = String(badge.alert);
    }
    const mixerIndex = Number(window.state.focused_mixer ?? data.focused_mixer ?? 0);
    const indexedReads = Object.prototype.hasOwnProperty.call(data, 'read_hydration');
    const indexedReady = indexedReads && device.connected
      && activeEpoch !== '0'
      && epochToken(data.read_hydration?.device_epoch) === activeEpoch;
    // GET record 0 is master; records 1..32 are routed MIXER_IN destinations.
    // They never share the physical-input display order. The Rust DTO carries
    // confirmed identities and sources resolved from same-epoch routing GETs.
    const sends = !indexedReads && authority.mixers ? (data.mixers?.[mixerIndex]?.sends || []) : [];
    const groups = [data.preamps || [], data.adat || [], data.spdif || [], data.usb_play || []];
    const byType = { pre: groups[0], adat: groups[1], spdif: groups[2], usb: groups[3] };
    window.state.channels.forEach((channel, channelIndex) => {
      const sourceIndex = channel.type === 'pre' ? channel.id
        : channel.type === 'adat' ? channel.id - 4
        : channel.type === 'spdif' ? channel.id - 12
        : channel.id - 14;
      const source = byType[channel.type]?.[sourceIndex];
      if(observedTransport)channel.hardwareObserved=Boolean(source&&typeof source.gain_raw==='number'&&Number.isFinite(source.gain_raw));
      if (source) {
        channel.gainRaw = Number(source.gain_raw ?? channel.gainRaw ?? 0);
        channel.gainDb = channel.gainRaw;
        // The faster meter reading owns these while it is running; this copy is older.
        if (!(meterPollFresh() && (channel.type !== 'pre' || channel.hardwareObserved))) {
          channel.meter = Number(source.meter ?? channel.meter);
          channel.peak = Number(source.peak ?? channel.peak);
        }
        if (channel.type === 'pre') {
          channel.phantom = Boolean(source.phantom);
          channel.hpf = Boolean(source.hpf);
          channel.phase_inv = Boolean(source.phase_inv);
          channel.pre_type = Number(source.pre_type ?? channel.pre_type);
          const emu=data.mic_emulation_readbacks?.[sourceIndex];
          channel.emuConfirmed=Boolean(indexedReady&&emu);
          if(emu) channel.emu={...emu};

        }
      }
      if(!source&&observedTransport)clearInputObservation(channel);
      const send = sends[channelIndex];
      if (send) {
        channel.mixDb = inputLevelToDb(send.level);
        channel.pan = (Number(send.pan ?? 32) / 63) * 2 - 1;
        channel.muted = Boolean(send.mute);
        channel.soloed = Boolean(send.solo);
      }
    });
    const dynamicMetering = authority.main_status ? data.metering : null;
    const stripMetering = lastMetering ?? dynamicMetering;
    const bank = sourceReader(stripMetering);
    applyStripMeters(bank, stripMetering, observedTransport);
    // Fake transport has no authoritative 0x73 outputs/mixers: PRESERVE the
    // existing UI arrays (seeded or previously hydrated) instead of resetting
    // to empty, so committed readback values survive snapshot polling.
    if (authority.outputs) {
      window.state.volumes = (data.volumes || []).map((output, i) => ({ ...output, ...outputMeter(bank, i) }));
    } else if (observedTransport || !window.state.volumes) {
      window.state.volumes = [];
    }
    window.state.focused_mixer = mixerIndex;
    if (indexedReads || authority.mixers) {
      window.state.mixers = (indexedReads && !indexedReady ? [] : (data.mixers || [])).map(mixer => mixer
        ? ({ ...mixer, sends: (mixer.sends || []).map(send => ({ ...send })) }) : null);
    } else if (observedTransport || !window.state.mixers) {
      window.state.mixers = [];
    }
    window.state.afx_editors = indexedReady ? (data.afx_editors || {}) : {};
    window.state.routing_sources = indexedReady ? (data.routing_sources || []) : [];
    window.state.routing_banks = indexedReady ? (data.routing_banks || []) : [];
    window.state.routing_availability = authority.main_status ? (data.routing_availability || null) : null;
    window.state.stereo_link_readbacks = indexedReady ? (data.stereo_link_readbacks || {}) : {};
    window.state.stereo_link_mappings = indexedReady ? (data.stereo_link_mappings || {}) : {};
    window.state.reverb_readbacks = indexedReady ? (data.reverb_readbacks || {}) : {};
    window.state.mic_emulation_readbacks = indexedReady ? (data.mic_emulation_readbacks || []) : [];
    window.state.trim_readbacks = indexedReady ? (data.trim_readbacks || []) : [];
    window.state.metering = authority.main_status ? displayMetering(stripMetering, bank) : null;
    window.state.device_config_readbacks = indexedReady ? (data.device_config_readbacks || {}) : {};
    window.state.read_fixture_origin = indexedReady ? (data.read_hydration?.fixture_origin || null) : null;
    window.state.device_epoch = activeEpoch;
    window.state.read_hydration_epoch = indexedReady ? activeEpoch : '0';
    window.state.afx2daw_ownership = device.afx2daw_ownership ?? null;
    window.state.afx2daw_host = device.afx2daw_host ?? null;
    if (indexedReads) {
      // Rust filters disconnected/stale epochs before publishing this DTO.
      // Missing targets clear their prior display authority on every refresh.
      window.state.afx_channels = (indexedReady ? (data.afx_channels || []) : []).map(ch => ({
        ...ch, ch_name: ch.ch_name || ch.name,
        slots: (ch.slots || []).map(slot => ({ ...slot }))
      }));
      window.state.afx_available = indexedReady ? (data.afx_available || []) : [];
      window.state.afx_remaining_featured = indexedReady ? (data.read_hydration?.afx_remaining_featured || []) : [];
      window.state.afx_limits = indexedReady ? (data.read_hydration?.afx_limits || null) : null;
      window.state.afx_config_readbacks = indexedReady ? (data.read_hydration?.afx_configs || {}) : {};
      window.state.afx_rack_addressed = indexedReady ? (data.read_hydration?.afx_addressed || []) : [];
      const loadedAmps = new Set(window.state.afx_channels.flatMap(ch => (ch.slots || [])
        .filter(slot => slot.type_id === 3 && [0,1].includes(slot.inst)).map(slot => `3#${slot.inst}`)));
      window.state.afx_config_readbacks = Object.fromEntries(Object.entries(window.state.afx_config_readbacks)
        .filter(([key]) => !key.startsWith('3#') || loadedAmps.has(key)));
      window.state.read_hydration_errors = data.read_hydration?.errors || {};
      window.state.read_hydration_progress = indexedReady ? (data.read_hydration?.progress || {}) : {};
    }
    if (!meterPollFresh()) applyAfxMeters(data, requestAgeMs, indexedReady);
    window.state.current_preset = Number(data.device?.current_preset ?? window.state.current_preset);
    window.state.sample_rate_idx = authority.main_status && typeof data.device?.sample_rate_idx==='number' ? data.device.sample_rate_idx : undefined;
    window.state.clock_status = authority.main_status && data.clock_status ? {...data.clock_status} : null;
    window.state.sync_source_idx = Number(data.device?.sync_source_idx ?? window.state.sync_source_idx);
    window.state.brightness = Number(data.device?.brightness ?? window.state.brightness);
    window.state.usb_mode = Number(data.device?.usb_mode ?? window.state.usb_mode);
    window.state.cpu_load = authority.main_status ? Number(data.cpu_load ?? 0) : null;
    // Unread trims stay null: 0 is a real setting and must not stand in for "unknown".
    const trimOrNull = (v) => (v == null || !Number.isFinite(Number(v)) ? null : Number(v));
    window.state.monitor_trim = trimOrNull(data.monitor_trim);
    window.state.line_out_trim = trimOrNull(data.line_out_trim);
    window.state.adc_trim = trimOrNull(data.adc_trim);
    window.state.power_on = authority.main_status ? Boolean(device.power_on) : null;
    window.state.oscillator = authority.main_status && data.oscillator ? {...data.oscillator} : null;
    window.state.locked = authority.main_status ? Boolean(device.locked) : null;
    window.state.oven = Boolean(device.oven);
    // Fake-transport daemon exposes transport_mode/device_epoch/control_readbacks at
    // TOP LEVEL but has NO live 0x73, so the generic adat merge above may be empty.
    // Reference 1 traps 1/2: render the shell in fake mode, hydrate the ONE shared
    // channel-0 orchestrator from every snapshot, then overlay ONLY channel 0's
    // confirmed value on top of the generic merge — never the pending intent.
    const fakeTransportActive = (data.transport_mode || device.transport_mode) === 'fake_transport';
    // Committed readbacks are authoritative in BOTH the fake test backend and
    // live-write mode: the daemon publishes the same keyed control_readbacks
    // map after a hardware-verified commit. Gating hydration on fake mode
    // alone would leave live commits invisible to the UI.
    const readbacksActive = fakeTransportActive
      || (data.transport_mode || device.transport_mode) === 'live_write';
    let ch0ConfirmedValue = null;
    if (invoke) {
      ensureRuntime();
      if (_orchCh0) _orchCh0.hydrate(activeEpoch === '0'
        ? {...data, device_epoch:'0', control_readbacks:{}} : data);
    }
    if (fakeTransportActive && invoke) {
      if (_orchCh0) {
        ch0ConfirmedValue = _orchCh0.getDisplayValue();
        if (ch0ConfirmedValue != null) {
          for (const c of window.state.channels) {
            if (c.type === 'adat' && Number(c.id - 4) === 0) {
              c.gainRaw = ch0ConfirmedValue;
              c.gainDb = ch0ConfirmedValue;
              c.hardwareObserved = true;
              c._runtimeConfirmed = true;
            }
          }
        } else {
          // Later snapshot invalidated/lost the ch0 readback → clear authority.
          for (const c of window.state.channels) {
            if (c.type === 'adat' && Number(c.id - 4) === 0) {
              c._runtimeConfirmed = false;
            }
          }
        }
      }
    }
    // ── Authoritative keyed/bare readback hydration ──────────────────────
    // Daemon-committed readbacks are authoritative per instance
    // (`set_volume#3`, `set_reverb_send#0:2`, `set_routing#1`,
    // `set_neve_1073_conf#0`, plus bare keys like `set_panning_law`).
    // Trust rules:
    //   - readback.device_epoch must equal snapshot device_epoch;
    //   - a family's committed revision may never regress;
    //   - an epoch change clears prior authority.
    if (readbacksActive && device.connected) {
      const rbNum = (f, k) => {
        const raw = f[k];
        if (raw == null) return null;
        if (typeof raw === 'number') return raw;
        if (typeof raw === 'boolean') return raw ? 1 : 0;
        if (typeof raw === 'object' && 'value' in raw) {
          const v = raw.value;
          return typeof v === 'number' ? v : null;
        }
        return null;
      };
      const rbBool = (f, k) => {
        const n = rbNum(f, k);
        if (n != null) return n !== 0;
        return typeof f[k] === 'boolean' ? f[k] : null;
      };
      const epochOk = rb => activeEpoch !== '0' && rb && epochToken(rb.device_epoch) === activeEpoch;
      // Monotonic revision guard, tracked on the UI object itself.
      const fresher = (holder, flagKey, rb) => {
        if (!epochOk(rb)) return false;
        const rev = Number(rb.readback_revision ?? 0);
        if (holder[flagKey] != null && rev < holder[flagKey]) return false;
        holder[flagKey] = rev;
        return true;
      };

      window.__readbackAuthority = window.__readbackAuthority || {};
      const auth = window.__readbackAuthority;

      // Bare single-instance selectors.
      const bare = [
        ['set_spdif_src', 'spdif_src', 'src'],
        ['set_monitor_out', 'monitor_out', 'out'],
        ['set_panning_law', 'panning_law', 'panning'],
      ];
      for (const [cmd, prop, field] of bare) {
        const rb = data.control_readbacks?.[cmd];
        const key = `bare:${cmd}`;
        if (rb && rb.fields && fresher(auth, key, rb)) {
          const v = rbNum(rb.fields, field);
          if (v != null) window.state[prop] = v;
        }
      }

      // Output family (volume / mute / dim), per-output keyed.
      (window.state.volumes || []).forEach((out, i) => {
        const vol = data.control_readbacks?.[`set_volume#${i}`];
        if (vol && vol.fields && fresher(out, '_rev_volume', vol)) {
          const v = rbNum(vol.fields, 'volume');
          if (v != null) { out.volume = v; out._confirmed = true; }
        }
        const mut = data.control_readbacks?.[`set_mute#${i}`];
        if (mut && mut.fields && fresher(out, '_rev_mute', mut)) {
          const m = rbBool(mut.fields, 'mute');
          if (m != null) { out.mute = m; out._confirmed = true; }
        }
        const dim = data.control_readbacks?.[`set_dim#${i}`];
        if (dim && dim.fields && fresher(out, '_rev_dim', dim)) {
          const d = rbBool(dim.fields, 'dim');
          if (d != null) { out.dim = d; out._confirmed = true; }
        }
      });

      // Mixer families: reverb config/return per mixer, sends per mixer:channel.
      // Cold start: the daemon seeds `set_reverb_config#<id>` readbacks at
      // live-write startup, but this loop iterates EXISTING mixer holders.
      // Without creating holders from the readback keys first, a fresh UI
      // (state.mixers = []) would drop the seeds and the first reverb write
      // would stay blocked by the bulk-clobber guard forever.
      for (const key of Object.keys(data.control_readbacks || {})) {
        if (!key.startsWith('set_reverb_config#')) continue;
        const mi = Number(key.split('#')[1]);
        if (!Number.isInteger(mi) || Number.isNaN(mi)) continue;
        window.state.mixers = window.state.mixers || [];
        if (!window.state.mixers[mi]) window.state.mixers[mi] = { sends: [] };
        else if (!window.state.mixers[mi].sends) window.state.mixers[mi].sends = [];
      }
      (window.state.mixers || []).forEach((mix, mi) => {
        if (!mix) return;
        const cfg = data.control_readbacks?.[`set_reverb_config#${mi}`];
        if (cfg && cfg.fields && fresher(mix, '_rev_reverb_cfg', cfg)) {
          mix.reverb = mix.reverb || {};
          for (const k of ['room_size','color','predelay','density','early_ref_gain','late_ref_delay','richness','reverb_time','reverb_level']) {
            const v = rbNum(cfg.fields, k);
            if (v != null) mix.reverb[k] = v;
          }
          const onv = rbBool(cfg.fields, 'on');
          if (onv != null) mix.reverb.on = onv;
          mix._reverbConfirmed = true;
        }
        const ret = data.control_readbacks?.[`set_reverb_return#${mi}`];
        if (ret && ret.fields && fresher(mix, '_rev_reverb_ret', ret)) {
          mix.reverb_return = mix.reverb_return || {};
          const lv = rbNum(ret.fields, 'level');
          if (lv != null) mix.reverb_return.level = lv;
          const mu = rbBool(ret.fields, 'muted');
          if (mu != null) mix.reverb_return.muted = mu;
        }
        (mix.sends || []).forEach((send, ci) => {
          const snd = data.control_readbacks?.[`set_reverb_send#${mi}:${ci}`];
          if (snd && snd.fields && fresher(send, '_rev_revsend', snd)) {
            send.reverb_send = send.reverb_send || {};
            const lv = rbNum(snd.fields, 'level');
            if (lv != null) send.reverb_send.level = lv;
            const pn = rbNum(snd.fields, 'pan');
            if (pn != null) send.reverb_send.pan = pn;
            const mu = rbBool(snd.fields, 'muted');
            if (mu != null) send.reverb_send.muted = mu;
            const so = rbBool(snd.fields, 'soloed');
            if (so != null) send.reverb_send.soloed = so;
          }
        });
      });

      // Routing banks (`set_routing#<bank>`).
      // Every bank has its own key; apply all of them, not just the first.
      for (const routingRb of Object.keys(data.control_readbacks || {})
        .filter((k) => k.startsWith('set_routing#'))) {
        const bank = Number(routingRb.split('#')[1]);
        if (!Number.isInteger(bank) || bank < 0) continue;
        const rb = data.control_readbacks[routingRb];
        if (rb && rb.fields && fresher(auth, `routing:${bank}`, rb)) {
          window.state.routing = window.state.routing || [];
          // The daemon publishes `bank_configs` as the schema GET-return shape
          // (array of {in_periph_id, in_chann} objects, 64 entries — first 32
          // are the bank's rows) or as committed SET pairs ([periph, chann]).
          // Legacy flat periph_id_N/channel_N keys remain supported.
          let entries = null;
          const bankConfigs = rb.fields.bank_configs;
          if (Array.isArray(bankConfigs) && bankConfigs.length >= 32) {
            const parsed = bankConfigs.slice(0, 32).map((entry) => {
              if (Array.isArray(entry) && entry.length >= 2) {
                return [Number(entry[0]) || 0, Number(entry[1]) || 0];
              }
              if (entry && typeof entry === 'object') {
                const periph = rbNum(entry, 'in_periph_id');
                const chan = rbNum(entry, 'in_chann');
                if (periph != null && chan != null) return [periph, chan];
              }
              return null;
            });
            if (!parsed.some((e) => e == null)) entries = parsed;
          }
          if (!entries) {
            entries = [];
            for (let i = 0; i < 32; i++) {
              const periph = rbNum(rb.fields, `periph_id_${i}`);
              const chan = rbNum(rb.fields, `channel_${i}`);
              entries.push(periph != null && chan != null ? [periph, chan] : [0, 0]);
            }
          }
          window.state.routing[bank] = entries;
        }
      }

      // AFX plugin confs (`set_<plugin>_conf#<inst>`). Key format:
      //   bare discovery:  set_<stem>_conf        (no instance suffix)
      //   committed write: set_<stem>_conf#<inst>
      for (const rawKey of Object.keys(data.control_readbacks || {})) {
        if (!rawKey.startsWith('set_')) continue;
        const [base, instPart] = rawKey.split('#');
        if (!base.endsWith('_conf')) continue;
        const stem = base.slice(4, -5); // strip set_ … _conf
        const inst = Number(instPart ?? 0);
        if (!Number.isFinite(inst) || Number.isNaN(inst)) continue;
        const key = rawKey;
        const rb = data.control_readbacks[key];
        const authKey = `afx:${stem}:${inst}`;
        if (rb && rb.fields && fresher(auth, authKey, rb)) {
          window.state.afx_conf = window.state.afx_conf || {};
          window.state.afx_conf[`${stem}#${inst}`] =
            window.state.afx_conf[`${stem}#${inst}`] || { values: {} };
          for (const [fname, fv] of Object.entries(rb.fields)) {
            const n = rbNum(rb.fields, fname);
            if (n != null) window.state.afx_conf[`${stem}#${inst}`].values[fname] = n;
          }
        }
      }

      // Session changes explicitly clear holders before processing readbacks.
      if (!Object.keys(data.control_readbacks || {}).length) {
        window.__readbackAuthority = {};
        (window.state.volumes || []).forEach((o) => { o._confirmed = false; });
        window.state.spdif_src_confirmed = false;
      } else {
        window.state.spdif_src_confirmed = true;
      }
    }
    // Scoped capability: require confirmed hydration, not just orchestrator existence.
    window.__adatGain0Ready = !!(fakeTransportActive && device.connected && _orchCh0 && ch0ConfirmedValue != null);
    refreshConsole();
    if (readOnlyMode && typeof document.querySelectorAll === 'function') {
      const enable = document.querySelector('[data-od-id="btn-enable-live-write"]');
      if (enable) { enable.disabled = true; enable.title = 'Hardware writes disabled in GET-only mode'; }
      lockReadOnlyControls();
    }
    setNativeAvailability(
      Boolean(device.connected && (device.hydrated || fakeTransportActive || readOnlyMode)),
      Boolean(activeEpoch !== '0' && !readOnlyMode && device.writes_enabled && (
        window.__deviceControlTransportReady
        || device.hydration_state === 'fully_hydrated'
        || device.hydration_state === 'qualified_write_baselines_hydrated'
      ))
    );
    // The 30 Hz meter poll observes and rotates the banks; the state read
    // only says whether this session may switch them.
    meterCommandReady = Boolean(nativeWriteReady && window.__deviceControlReady
      && device.control_commands?.includes('set_meter_source') && dynamicMetering);
    if (readOnlyMode && device.connected) {
      const current = indexedReady ? data.read_hydration : {};
      const p = current.progress || {};
      const reads = Object.keys(current.mixers || {}).length;
      const strips = Object.keys(current.afx_strips || {}).length;
      const routes = Object.keys(current.routing_banks || {}).length;
      const links = Object.keys(current.stereo_links || {}).length;
      const reverb = [current.reverb_config,current.reverb_returns,current.reverb_sends].filter(v=>v!=null).length;
      const mic = current.mic_emulations?.length || 0;
      const trims = current.trim_configs?.length || 0;
      const config = [current.panning_law,current.feature_mask].filter(v=>v!=null).length;
      const errors = Object.values(current.errors || {});
      writeStatus(`LIVE READ — ${p.phase || 'hydrating'} · GET ${p.completed_gets || 0}/${p.planned_gets || 0} · mixers ${reads}/4 · AFX ${strips}/36 · routing ${routes}/14 · links ${links}/5 · reverb ${reverb}/3 · mic ${mic}/4 · trim ${trims}/1 · config ${config}/2 · DAW excluded · epoch ${activeEpoch} · writes disabled${errors.length ? ' · ' + errors[0] : ''}`, errors.length ? 'warn' : 'info');
    } else if (window.__deviceControlReady) {
      writeStatus(`LIVE CONTROL — ${device.serial || 'Discrete4'} · writes enabled · readback verified · epoch ${activeEpoch}`, 'info');
    } else if (fakeTransportActive && indexedReady && data.read_hydration?.fixture_origin) {
      const p = data.read_hydration.progress || {};
      writeStatus(`OFFLINE STOCK REPLAY — ${p.completed_gets || 0}/${p.planned_gets || 0} simulated GETs · no hardware access · writes disabled`, 'info');
    } else if (device.connected && device.hydrated) {
      if (transportMode === 'live_write' && device.writes_enabled && readyCaps > 0) {
        writeStatus(
          `LIVE WRITE — ${device.serial || 'Discrete4'}; ${readyCaps} hardware-qualified control${readyCaps === 1 ? '' : 's'} enabled (scoped); epoch ${data.device_epoch ?? 0}; 0x73 ${device.decoded_frames || 0}`,
          'info'
        );
      } else {
        writeStatus(
          `LIVE DEVICE STATE — ${device.serial || 'Discrete4'}; ${device.hydration_state || 'hydrated'}; 0x73 ${device.decoded_frames || 0}; opaque 0x83 ${device.afx_0x83_frames || 0} (${device.afx_0x83_payload_bytes || 0}+${device.afx_0x83_unmodeled_trailing_bytes || 0} bytes); writes locked`,
          'warn'
        );
      }
    } else if (fakeTransportActive && device.connected) {
      writeStatus(
        `FAKE TRANSPORT — ADAT ch0 write-qualified; epoch ${data.device_epoch ?? 0}; readbacks ${Object.keys(data.control_readbacks || {}).length}`,
        'info'
      );
    } else if (device.connected) {
      writeStatus(
        `ANTELOPED CONNECTED — awaiting authoritative state (${device.hydration_state || 'hydrating'})`,
        'warn'
      );
    } else if (data.device_snapshot_available !== false && device.hydration_state === 'device_absent') {
      writeStatus('DEVICE NOT FOUND — no Discrete 4 control interface on USB; connect the interface and power it on', 'error');
    } else {
      writeStatus('ANTELOPED OFFLINE — no live device state', 'error');
    }

    // Surface daemon lifecycle status on the topbar badge for EVERY hydrated payload.
    renderDaemonLifecycle(data.daemon_lifecycle);
    const refresh = data.read_refresh;
    const validRefresh = (readOnlyMode || deviceControlMode) && device.connected && activeEpoch !== '0'
      && epochToken(refresh?.device_epoch) === activeEpoch;
    window.state.read_refresh = validRefresh ? {...refresh} : {phase:'unavailable'};
    const refreshButton = document.querySelector?.('[data-od-id="btn-refresh"]');
    if (refreshButton) {
      const busy = !validRefresh || !['ready','partial'].includes(refresh.phase) || refresh.retry_after_ms > 0;
      refreshButton.disabled = busy;
      refreshButton.setAttribute('aria-busy', String(validRefresh && ['queued','running','startup'].includes(refresh.phase)));
      refreshButton.textContent = validRefresh && ['queued','running','startup'].includes(refresh.phase) ? 'Reading device…' : 'Refresh state';
      refreshButton.title = !validRefresh ? 'An active read-only owner is required' : refresh.retry_after_ms > 0 ? 'Wait five seconds after the previous refresh' : 'Read the verified domains once; writes stay disabled';
    }
    connectionStateValid=true;
    window.DeviceConnection?.observe?.(data);
    renderRetryButton();
    renderAfxReadState();
    if(afxTabSelected){
      const record=afxReadRecord();
      if((!record.attempted&&['idle','waiting'].includes(record.phase))||afxRetryDue(record))void startFirstAfxRead(record);
    }
    readMissingAfxConfig();
  }

  function hydrate() {
    if (!invoke) {
      writeStatus('DEVICE NOT FOUND — no Tauri backend is attached; controls are local', 'warn');
      // No backend means no device can be reached: keep the DEVICE NOT FOUND
      // badge visible (the badge is otherwise shown only on alerts).
      const badge=document.getElementById('modeBadge');
      if(badge){badge.textContent='DEVICE NOT FOUND';badge.dataset.alert='true';}
      renderDaemonLifecycle(null); // explicit unknown when no backend
      return Promise.resolve();
    }
    if (hydrateInFlight) return hydrateInFlight;
    const task=Promise.resolve().then(async()=>{
      try {
        const started=monotonicNow(),data=await invoke('get_state'),finished=monotonicNow();
        const elapsed=started!==null&&finished!==null&&finished>=started?Math.ceil(finished-started):null;
        mergeBackend(data,elapsed);
      } catch (error) {
        connectionStateValid=false;
        resetAfxReadScope();
        window.DeviceConnection?.unavailable?.(String(error));
        if(['read_only','device_control','encode_only'].includes(backendState?.transport_mode)){
          activeEpoch='0';window.__readbackAuthority={};window.__writeCapabilities=[];clearNativeBootstrap();
        }
        setNativeAvailability(false);
        const badge=document.getElementById('modeBadge');if(badge){badge.textContent='DEVICE STATE UNAVAILABLE';badge.dataset.alert='true';}
        if(typeof window.renderAll==='function')window.renderAll();else window.refresh?.(true);
        writeStatus(`Backend state failed: ${error}`, 'error');
        renderDaemonLifecycle({ phase: 'failed', error: String(error) });
      } finally {
        if(hydrateInFlight===task)hydrateInFlight=null;
      }
    });
    hydrateInFlight=task;
    return task;
  }
  async function hydrateFresh() {
    if(hydrateInFlight)await hydrateInFlight;
    return hydrate();
  }

  async function saveLocalNames(expected,desired,serial) {
    const L=window.RoutingLabels;
    const client=L.createClient({load:id=>invoke('get_routing_labels',{serial:id}),edit:(id,changes)=>invoke('edit_routing_labels',{serial:id,changes})});
    const before=await client.load(serial);
    if(window.SessionWorkflows.canonical({channels:before.channels,groups:before.groups})!==window.SessionWorkflows.canonical(expected))throw Error('Channel names changed since preview');
    return client.edit(before,desired);
  }

  async function localSessionOperation(action) {
    if(!invoke||activeEpoch==='0'||!window.__deviceSerial)throw Error('Connect the interface before applying channel names');
    if(closingSession||connectionRetry||sessionBusy||activeCommands||activeAfxRead||mixerInFlight.size)throw Error('Wait for the current operation before applying channel names');
    operationBusy(true);
    try{return await action({snapshot:()=>invoke('get_session_snapshot'),labels:saveLocalNames});}
    finally{try{await hydrateFresh();}finally{operationBusy(false);}}
  }

  function retryDaemonConnection() {
    if(connectionRetry)return connectionRetry;
    if(!invoke)return Promise.reject(Error('Connection recovery requires the native app'));
    if(closingSession||sessionBusy||inspectionInFlight||refreshInFlight||activeCommands||activeAfxRead||mixerInFlight.size)return Promise.reject(Error('Wait for the current operation before retrying the connection'));
    for(const timer of pending.values())clearTimeout(timer);pending.clear();dropFollowers();mixerEdits.clear();cancelRoutingEdits();
    connectionStateValid=false;window.DeviceConnection?.unavailable?.('Connection retry is in progress');
    activeEpoch='0';window.__sessionActivityReady=false;window.__readbackAuthority={};window.__writeCapabilities=[];clearNativeBootstrap();setNativeAvailability(false);
    const task=Promise.resolve().then(async()=>{
      operationBusy(true);renderDaemonLifecycle({phase:'recovering'});
      try{await invoke('retry_daemon_connection');writeStatus('Connection retry completed','info');}
      catch(error){writeStatus(`Connection retry failed: ${error.message||error}`,'error');throw error;}
      finally{connectionRetry=null;try{await hydrateFresh();}finally{operationBusy(false);window.SessionLifecycle?.poll();}}
    });
    connectionRetry=task;renderDaemonLifecycle({phase:'recovering'});return task;
  }

  function enableLiveWrite(serial,usage,token) {
    const args={serial:String(serial||''),usage:Number(usage)||1,token:String(token||'')},key=JSON.stringify(args);
    if(liveWriteActivation)return liveWriteActivation.key===key?liveWriteActivation.promise:Promise.reject(Error('A different live-write activation is already in progress'));
    if(backendState?.transport_mode==='read_only')return Promise.reject(Error('hardware writes disabled in GET-only hydration mode'));
    if(!invoke){writeStatus('DEVICE NOT FOUND — live-write activation requires the native app','warn');return Promise.resolve(null);}
    if(closingSession||connectionRetry||sessionBusy||inspectionInFlight||refreshInFlight||activeCommands||activeAfxRead||mixerInFlight.size||mixerEdits.size||pending.size||followers.size||routingFlow.pending)return Promise.reject(Error('Wait for the current operation before activating live writes'));
    const operation={key,promise:null};
    operation.promise=Promise.resolve().then(async()=>{
      let value,failure;
      try{value=await invoke('enable_live_write',args);}
      catch(reason){failure=new Error(String(reason?.message||reason||'Live-write activation failed'));}
      try{
        // The native worker owns replacement independently of its caller.
        // Keep the bridge reservation through that worker and a later cached
        // observation; neither close nor another operation can release it.
        await hydrateFresh();
        if(failure)throw failure;
        if(!connectionStateValid)throw Error('Live-write activation finished but fresh device state is unavailable; inspect the connection before continuing');
        const device=backendState?.device,epoch=epochToken(backendState?.device_epoch);
        if(backendState?.transport_mode!=='live_write'||device?.connected!==true||device.writes_enabled!==true
          ||device.serial!==args.serial||!epoch||epoch==='0'||epoch!==activeEpoch||!nativeWriteReady)throw Error('Live-write activation is not confirmed for the requested interface; inspect the connection before continuing');
        return value;
      }catch(reason){writeStatus(`Live-write activation: ${String(reason?.message||reason||'failed')}`,'error');throw reason;}
      finally{if(liveWriteActivation===operation){liveWriteActivation=null;operationBusy(false);}}
    });
    liveWriteActivation=operation;operationBusy(true);
    return operation.promise;
  }

  let refreshInFlight = false;
  async function refreshReads() {
    if(closingSession||connectionRetry||sessionBusy)throw new Error('Wait for the current operation before refreshing device reads');
    if (!invoke || !['read_only','device_control'].includes(backendState?.transport_mode) || activeEpoch === '0') {
      throw new Error('Read refresh requires an active read-only device connection');
    }
    if (refreshInFlight) throw new Error('Read refresh already requested');
    // A refresh replaces displayed values, so it waits until no write is in flight or queued.
    if (activeCommands || followers.size || mixerInFlight.size) throw new Error('Wait for current edits to finish before refreshing device reads');
    refreshInFlight = true;
    try {
      const result = await invoke('refresh_reads', {deviceEpoch:activeEpoch});
      await hydrateFresh();
      return result;
    } catch (error) {
      writeStatus(`Read refresh refused: ${error}`, 'error');
      throw error;
    } finally {
      refreshInFlight = false;
      renderRetryButton();window.DeviceConnection?.render?.();
    }
  }

  function inspectStockControl() {
    if(inspectionInFlight)return inspectionInFlight;
    if(!invoke)return Promise.reject(Error('Connection inspection requires the native app'));
    if(!connectionStateValid||closingSession||connectionRetry||sessionBusy||refreshInFlight||activeCommands||activeAfxRead||mixerInFlight.size)return Promise.reject(Error('Wait for current device state before inspecting the connection'));
    let timer;
    const task=Promise.race([
      Promise.resolve().then(()=>invoke('inspect_stock_control')),
      new Promise((_,reject)=>{timer=setTimeout(()=>reject(Error('Stock-control inspection timed out; inspect again for a fresh result')),4500);})
    ]).finally(()=>{
      if(timer!==undefined)clearTimeout(timer);
      if(inspectionInFlight===task)inspectionInFlight=null;
      renderRetryButton();window.DeviceConnection?.render?.();
    });
    inspectionInFlight=task;renderRetryButton();return task;
  }

  async function commitMixer(channel) {
    const mixer = Number(channel.mixerId ?? window.state?.focused_mixer ?? backendState?.focused_mixer ?? 0);
    const record = invoke ? channel.recordIndex : channel.id;
    if (invoke && (!Number.isInteger(mixer) || mixer < 0 || mixer > 3 || !Number.isInteger(record) || record < 0 || record > 32)) {
      throw new Error('native mixer edits require an explicit bank 0..3 and wire record 0..32; physical input IDs are not mixer records');
    }
    return command('set_mixer', {
      mixer,
      channel: record,
      level: invoke ? Number(channel.levelRaw) : dbToInputLevel(channel.mixDb),
      pan: invoke ? Number(channel.panRaw) : Math.max(0, Math.min(63, Math.round(((Number(channel.pan || 0) + 1) / 2) * 63))),
      muted: Boolean(channel.muted),
      soloed: Boolean(channel.soloed)
    });
  }

  function cancelMixerEdits() {
    for(const key of mixerEdits.keys()){clearTimeout(pending.get(key));pending.delete(key);}
    mixerEdits.clear();
  }

  function editMixer({mixer,channel,changes}) {
    if(closingSession)throw Error('Cancel closing before editing the interface');
    if(liveWriteActivation)throw Error('Live-write activation is in progress; wait before editing the interface');
    if(!invoke || !window.__mixerEditReady) throw new Error('Mixer field editing requires the current device-control daemon');
    if(!Number.isInteger(mixer)||mixer<0||mixer>3||!Number.isInteger(channel)||channel<0||channel>32)throw new Error('Invalid mixer field address');
    const fields=Object.keys(changes||{});
    if(!fields.length||fields.some(name=>!['level','pan','mute','solo'].includes(name)))throw new Error('Invalid mixer edit fields');
    for(const field of fields){const value=changes[field];if(['mute','solo'].includes(field)?typeof value!=='boolean':!Number.isInteger(value)||(field==='level'?(value!==96&&(value<0||value>90)):(value<2||value>62)))throw new Error('Invalid mixer edit value');}
    if(channel===0&&fields.some(field=>field!=='level'))throw new Error('Mixer master supports level only');
    const key=`mixer-edit:${mixer}:${channel}`,epoch=activeEpoch;
    const current=mixerEdits.get(key);
    const entry=current?.epoch===epoch?current:{epoch,changes:{}};
    Object.assign(entry.changes,changes);mixerEdits.set(key,entry);
    entry.mixer=mixer;entry.channel=channel;
    // Queued edits merge into this entry, so a drag only needs one drain armed.
    if(!pending.has(key))schedule(key,()=>drainMixerEdit(key),0);
  }

  async function drainMixerEdit(key) {
    if(mixerInFlight.size)return;
    const entry=mixerEdits.get(key);if(!entry)return;
    mixerEdits.delete(key);
    if(activeEpoch!==entry.epoch||!window.__mixerEditReady)return;
    mixerInFlight.set(key,entry);
    try{return await command('edit_mixer',{mixer:entry.mixer,channel:entry.channel,changes:{...entry.changes}});}
    finally{
      if(mixerInFlight.get(key)===entry){
        mixerInFlight.delete(key);
        // Only another user edit is drained. The completed/failed intent is
        // never retried, and a drain already armed runs on its own.
        for(const next of mixerEdits.keys())if(!pending.has(next)){schedule(next,()=>drainMixerEdit(next),0);break;}
      }
    }
  }

  function toggleMixerField({mixer,channel,field,observed}) {
    if(!['mute','solo'].includes(field)||typeof observed!=='boolean')throw new Error('Invalid mixer toggle');
    if(!window.__mixerEditReady)throw new Error('Mixer field editing requires the current device-control daemon');
    const key=`mixer-edit:${mixer}:${channel}`,entry=mixerEdits.get(key),flight=mixerInFlight.get(key);
    const base=flight?.epoch===activeEpoch&&Object.hasOwn(flight.changes,field)?flight.changes[field]:observed;
    const next=!(entry&&Object.hasOwn(entry.changes,field)?entry.changes[field]:base);
    // A second click can cancel a queued toggle without publishing optimistic
    // state or sending a needless full-record write.
    if(entry?.epoch===activeEpoch&&next===base){
      delete entry.changes[field];
      if(!Object.keys(entry.changes).length){clearTimeout(pending.get(key));pending.delete(key);mixerEdits.delete(key);}
      return;
    }
    return editMixer({mixer,channel,changes:{[field]:next}});
  }

  window.acDevice = {
    refreshStats,
    isNative: Boolean(invoke),
    setDevicePower:enabled=>command('set_power',{enabled:Boolean(enabled)}),
    setMonitorTrim:attenuationDb=>command('set_monitor_trim',{attenuationDb:Number(attenuationDb)}),
    setOscillator:value=>command('set_oscillator',{freqLeft:Number(value.freq_left),freqRight:Number(value.freq_right),level:Number(value.level),muteLeft:Boolean(value.mute_left),muteRight:Boolean(value.mute_right)}),
    command,
    setNamed: () => Promise.reject(new Error('SetNamed is offline-only; use a typed qualified intent')),
    hydrate,
    refreshReads,
    retryDaemonConnection,
    inspectStockControl,
    connectionState:()=>connectionStateValid&&backendState?JSON.parse(JSON.stringify(backendState)):null,
    connectionBusy:()=>Boolean(closingSession||connectionRetry||liveWriteActivation||sessionBusy||refreshInFlight||activeCommands||activeAfxRead||mixerInFlight.size),
    afx2dawService:async action=>{
      if(!invoke)throw new Error('AFX2DAW requires the native app');
      const request=async()=>invoke('afx2daw_service_action',{deviceEpoch:activeEpoch,action});
      if(action?.action!=='stop')return sessionOperation(request);
      if(sessionBusy)throw new Error('Session operation in progress');
      try{return await request();}finally{await hydrate();}
    },
    listAfx2dawSessions:async()=>{
      if(!invoke)throw new Error('AFX2DAW requires the native app');
      if(sessionBusy)throw new Error('Session operation in progress');
      return invoke('afx2daw_saved_sessions');
    },
    captureSession:(name,options={})=>sessionOperation(t=>window.SessionWorkflows.capture(t,{...options,name})),
    prepareSession:(document,categories)=>categories?.length===1&&categories[0]==='labels'?localSessionOperation(async t=>window.SessionWorkflows.prepare(document,await t.snapshot(),categories)):sessionOperation(async t=>{await window.SessionWorkflows.capture(t,{name:'Current setup for recall preview'});return window.SessionWorkflows.prepare(document,await t.snapshot(),categories);}),
    recallSession:(plan,options={})=>plan.categories?.length===1&&plan.categories[0]==='labels'?localSessionOperation(t=>window.SessionWorkflows.execute(plan,t,options)):sessionOperation(t=>window.SessionWorkflows.execute(plan,t,options)),
    prepareAfxPreset:(document,strip)=>sessionOperation(async t=>{await window.SessionWorkflows.capture(t,{name:'Current AFX setup'});return window.AfxPresets.prepare(document,strip,await t.snapshot());}),
    applyAfxPreset:(plan,options={})=>sessionOperation(t=>window.AfxPresets.execute(plan,t,options)),
    prepareAfxLink:(pair,linked)=>sessionOperation(async t=>{await window.SessionWorkflows.capture(t,{name:'Current AFX pair'});return window.AfxLinks.prepare(pair,linked,await t.snapshot());}),
    applyAfxLink:(plan,options={})=>sessionOperation(t=>window.AfxLinks.execute(plan,t,options)),
    recoverAfxLink:(backup,options={})=>sessionOperation(async t=>{await window.SessionWorkflows.capture(t,{name:'AFX pair recovery preflight'});return window.AfxLinks.recover(backup,t,options);}),
    captureAfxPreset:strip=>sessionOperation(async t=>{await window.SessionWorkflows.capture(t,{name:'Current AFX setup'});return window.AfxPresets.encode(strip,await t.snapshot());}),
    prepareReverb:proposal=>sessionOperation(async t=>window.ReverbControls.prepare(await t.snapshot(),proposal)),
    prepareDeviceSettings:proposal=>sessionOperation(async t=>window.DeviceSettings.prepare(await t.snapshot(),proposal)),
    applyDeviceSettings:(plan,options={})=>sessionOperation(t=>window.DeviceSettings.execute(plan,t,options)),
    applyReverb:(plan,options={})=>sessionOperation(t=>window.ReverbControls.execute(plan,t,options)),
    sessionSnapshot: () => invoke ? invoke('get_session_snapshot') : Promise.reject(new Error('Session capture requires the native app')),
    sessionActivitySnapshot: () => invoke ? invoke('get_session_activity_snapshot') : Promise.reject(new Error('Session observation requires the native app')),
    prepareSessionCloseSnapshot: requestId => invoke ? invoke('prepare_session_close_snapshot',{requestId}) : Promise.reject(new Error('Native close preparation unavailable')),
    pendingSessionClose: () => invoke ? invoke('get_session_close_request') : Promise.resolve(null),
    releaseSessionCloseSnapshot: (requestId,closeCapture=null) => invoke ? invoke('release_session_close_snapshot',{requestId,closeCapture}) : Promise.reject(new Error('Native close release unavailable')),
    loadRoutingLabels:serial=>invoke?invoke('get_routing_labels',{serial}):Promise.reject(Error('Native channel-name storage unavailable')),
    editRoutingLabels:async(serial,changes)=>{if(!invoke)throw Error('Native channel-name storage unavailable');if(closingSession||connectionRetry||sessionBusy)throw Error('Wait for the current operation before editing channel names');activeCommands++;try{return await invoke('edit_routing_labels',{serial,changes});}finally{activeCommands--;}},
    loadSessionLibrary: serial => invoke ? invoke('get_session_library',{serial}) : Promise.reject(new Error('Native session library unavailable')),
    saveLastSession: (serial,expected,value,close=null) => invoke ? invoke('save_last_session',{serial,expected,value,closeRequest:close?.request_id||null,activity:close?.activity||null,closeCapture:close?.capture_id||null}) : Promise.reject(new Error('Native session recovery unavailable')),
    rememberSessionFile: (serial,path) => invoke ? invoke('remember_session_file',{serial,path}) : Promise.reject(new Error('Native recent files unavailable')),
    readRecentSession: (serial,path) => invoke ? invoke('read_recent_session',{serial,path}) : Promise.reject(new Error('Native recent files unavailable')),
    openSessionDocument: () => invoke ? invoke('open_session_document') : Promise.reject(new Error('Native file picker unavailable')),
    saveSessionDocument: (document,name) => invoke ? invoke('save_session_document',{document,name}) : Promise.reject(new Error('Native file picker unavailable')),
    setSessionActivity: activity => invoke ? invoke('set_session_activity',{activity}) : Promise.reject(new Error('Native close recovery unavailable')),
    cancelSessionClose: requestId => invoke ? invoke('cancel_session_close',{requestId}) : Promise.reject(new Error('Native close recovery unavailable')),
    isSessionCloseActive: requestId => invoke ? invoke('session_close_request_active',{requestId}) : Promise.resolve(false),
    completeSessionClose: (requestId,discard=false) => invoke ? invoke('complete_session_close',{requestId,discard}) : Promise.reject(new Error('Native close recovery unavailable')),
    beginSessionClose: () => {closingSession=true;window.__closingSession=true;const resumeAfxTab=afxTabSelected||afxTabAtClose;leaveAfxTab();afxTabAtClose=resumeAfxTab;for(const timer of pending.values())clearTimeout(timer);pending.clear();dropFollowers();mixerEdits.clear();cancelRoutingEdits();renderRetryButton();window.DeviceConnection?.render?.();},
    endSessionClose: () => {closingSession=false;window.__closingSession=false;afxTabSelected||=afxTabAtClose;afxTabAtClose=false;renderRetryButton();window.DeviceConnection?.render?.();},
    waitSessionIdle: async () => {const deadline=Date.now()+120000;while(activeCommands||sessionBusy||liveWriteActivation||activeAfxRead||mixerInFlight.size||meterBanks.some(bank=>bank.state().inflight)){if(Date.now()>=deadline)throw Error('The current device operation has not finished; cancel closing and review it');if(!closingSession)throw Error('Close cancelled');await new Promise(resolve=>setTimeout(resolve,25));}},
    loadLocalScenes: serial => invoke ? invoke('get_local_scenes', {serial}) : Promise.reject(new Error('Native local scene storage unavailable')),
    editLocalScenes: (serial, changes) => invoke ? invoke('edit_local_scenes', {serial,changes}) : Promise.reject(new Error('Native local scene storage unavailable')),
    migrateLocalScenes: (serial, legacy) => invoke ? invoke('migrate_local_scenes', {serial,legacy}) : Promise.reject(new Error('Native local scene storage unavailable')),
    exportSession: (document, name) => invoke ? invoke('export_session_document', {document,name}) : Promise.reject(new Error('Native session export unavailable')),
    commitMixer: channel => follow(`mixer:${channel.mixerId}:${channel.recordIndex ?? channel.id}`, () => commitMixer(channel)),
    editMixer,
    toggleMixerField,
    prepareStereoLink:(family,record,linked)=>sessionOperation(async t=>window.StereoLinks.prepare(family,record,linked,await t.snapshot())),
    applyStereoLink:(plan,options={})=>sessionOperation(t=>window.StereoLinks.execute(plan,t,options)),
    prepareMicConfiguration:(channel,configuration,history)=>sessionOperation(async t=>window.MicControls.prepare(await t.snapshot(),channel,configuration,history)),
    applyMicConfiguration:(plan,options={})=>sessionOperation(t=>window.MicControls.execute(plan,t,options)),
    setPreGain: channel => follow(`pre-gain:${channel.id}`, () => command('set_pre_gain', { id: Number(channel.id), gain: Number(channel.gainRaw ?? channel.gainDb) })),
    setPrePhantom: channel => command('set_pre_phantom', { id: Number(channel.id), phantom: Boolean(channel.phantom) }),
    setPrePhase: channel => command('set_pre_phase', { id: Number(channel.id), inverted: Boolean(channel.phase_inv) }),
    setPreHpf: channel => command('set_pre_hpf', { id: Number(channel.id), enabled: Boolean(channel.hpf) }),
    setPreType: channel => backendState?.transport_mode==='device_control'?sessionOperation(async t=>{
      const current=await t.snapshot();
      return window.SessionWorkflows.execute(window.SessionWorkflows.preparePreampMode(current,Number(channel.id),Number(channel.pre_type)),t);
    }):command('set_pre_type', { id: Number(channel.id), typ: Number(channel.pre_type) }),
    setOutputVolume: (id, output) => follow(`volume:${id}`, () => command('set_volume', { id: Number(id), vol: Number(output.volume) })),
    setOutputMute: (id, output) => command('set_output_mute', { id: Number(id), muted: Boolean(output.mute) }),
    setOutputDim: (id, output) => command('set_output_dim', { id: Number(id), dimmed: Boolean(output.dim) }),
    // ── Parity slice: routing / reverb / selectors / AFX conf ────────────
    // Bulk-clobber guard: a partial bank commit is merged with hydrated live
    // routes so unlisted entries keep their live paths instead of zeroing.
    setRoutingBank: (bank, assignments) => {
      if (!Number.isInteger(bank) || bank < 0 || bank > 13) throw new Error('routing destination bank must be 0..13');
      if (!Array.isArray(assignments) || assignments.length > 32) throw new Error('routing edits require at most 32 assignments');
      if(backendState?.transport_mode==='device_control')return editRouting(bank,assignments);
      const live = _store_authoritative_routing_bank(bank);
      if (!live) {
        throw new Error(`routing bank ${bank} has no complete current-epoch authoritative state; refusing to write (bulk-clobber guard)`);
      }
      const cfgs = Array.from({ length: 32 }, (_, i) => {
        const edited = (assignments || [])[i];
        if (edited) {
          if (!Array.isArray(edited) || edited.length !== 2 || !edited.every(v=>Number.isInteger(v)&&v>=0&&v<=255)) throw new Error(`invalid routing assignment ${i}`);
          return [...edited];
        }
        const l = live ? live[i] : null;
        if (l) return [l.in_periph_id, l.in_chann];
        return [0, 0];
      });
      return command('set_routing_bank', { bank: Number(bank), configs: cfgs });
    },
    setLineOutTrim: (control,levelsCentiDb)=>command('set_line_out_trim',{control,levelsCentiDb}),
    setMeterSource: source=>command('set_meter_source',{bank:0,source:Number(source)}),
    setMeterPlan: (sources, outputs)=>meterBank ? setMeterPlan(sources, outputs) : null,
    pinMeterSource: source=>meterBank ? pinMeterSource(source) : null,
    meterBankState: ()=>{
      if (!meterBank) return null;
      const banks = meterBanks.map(bank => bank.state());
      return { ...banks[0], inflight: banks.some(bank => bank.inflight), page: pagePlan.slice(), banks };
    },
    // Rows for one bank source (0–22), live when a bank sits on it, else held.
    sourceMeters: source=>sourceReader(lastMetering).meters(Number(source)),
    sourceMeterLive: source=>sourceReader(lastMetering).live(Number(source)),
    holdMeterBank: () => { meterHolds += 1; let held = true; return { idle: Promise.all(meterBanks.map(bank => bank.idle())).then(() => {}), release() { if (held) { held = false; meterHolds -= 1; } } }; },
    setSpdifSrc: src => command('set_spdif_src', { src: Number(src) }),
    setMonitorOut: out => command('set_monitor_out', { out: Number(out) }),
    setStereoLink: (family,record,linked)=>command('set_stereo_link',{family,record,linked}),
    editAfxRack: (strip,expected,edit)=>command('edit_afx_rack',{strip,expected:expected.map(({type_id,inst})=>({type_id,inst})),edit}),
    readAfxRack: ()=>{afxTabSelected=true;return explicitAfxRead('rack',{});},
    openAfxTab,leaveAfxTab,afxReadState,
    setAfxBypass: (typeId,instId,bypassed)=>command('set_afx_bypass',{typeId,instId,bypassed}),
    readAfxParameters: (typeId,instId)=>explicitAfxRead('parameters',{typeId,instId}),
    setPanningLaw: panning => command('set_panning_law', { panning: Number(panning) }),
    // Bulk-clobber guard: merge a partial UI commit with hydrated authoritative
    // state so unedited siblings keep their live values instead of defaults.
    setReverbConfig: (mixerId, r) => {
      if (!_store_reverb_authority_ok(mixerId)) {
        throw new Error(`reverb config for mixer ${mixerId} lacks a current-epoch confirmed full readback; refusing to write (bulk-clobber guard)`);
      }
      const live = _store_authoritative_reverb(mixerId);
      const merged = Object.assign({}, live, r);
      return command('set_reverb_config', {
        mixerId: Number(mixerId),
        roomSize: Number(merged.room_size ?? 0),
        color: Number(merged.color ?? 0),
        predelay: Number(merged.predelay ?? 0),
        density: Number(merged.density ?? 8),
        earlyRefGain: Number(merged.early_ref_gain ?? 0),
        lateRefDelay: Number(merged.late_ref_delay ?? 0),
        richness: Number(merged.richness ?? 0),
        reverbTime: Number(merged.reverb_time ?? 0),
        reverbLevel: Number(merged.reverb_level ?? 0),
        on: Boolean(merged.on)
      });
    },
    // Fields the caller leaves out come from the live readback, never from defaults.
    setReverbReturn: (mixerId, rv) => {
      const m = _merge_reverb_record(`Reverb return ${mixerId}`, rv, _store_authoritative_reverb_return(mixerId), ['level','muted']);
      return command('set_reverb_return', { mixerId: Number(mixerId), level: Number(m.level), muted: Boolean(m.muted) });
    },
    setReverbSend: (mixerId, channel, snd) => {
      const m = _merge_reverb_record(`Reverb send ${mixerId}:${channel}`, snd, _store_authoritative_reverb_send(mixerId, channel), ['level','pan','muted','soloed']);
      return command('set_reverb_send', { mixerId: Number(mixerId), channel: Number(channel), level: Number(m.level), pan: Number(m.pan), muted: Boolean(m.muted), soloed: Boolean(m.soloed) });
    },
    setCabinetConf:(instId,values)=>command('set_cabinet_conf',{instId,values}),
    setAfxConf: (plugin, instId, values) => command('set_afx_conf', {
      plugin: String(plugin),
      instId: Number(instId),
      values: values || {}
    }),
    setSampleRate: idx => command('set_samp_rate', { idx: Number(idx) }),
    setSync: src => command('set_sync_source', { src: Number(src) }),
    setBrightness: val => command('set_brightness', { val: Number(val) }),
    recallScene: preset => command('set_scene', { preset: Number(preset) }),
    saveScene: preset => command('save_scene', { preset: Number(preset) }),
    setMicEmulation: (preamp, emu) => command('set_mic_emulation', {
      preamp: Number(preamp),
      target: Number(emu.target || 0),
      emuModel: Number(emu.emu_model ?? emu.model ?? 0),
      chSwap: Boolean(emu.ch_swap),
      pattern: Number(emu.pattern || 0)
    }),
    // Guarded live-write activation. Never automatic: the user supplies the
    // exact serial, usage, and the risk authorization token in a modal. The
    // token is never persisted; it is retained in volatile app memory only
    // while live-write mode is active and passed to the daemon through its
    // child environment.
    enableLiveWrite,
    setAdatGain: async (channel, onStage) => {
      const notify = typeof onStage === 'function' ? onStage : () => {};
      const daemonId = Number(channel.id - 4);
      if(window.__deviceControlReady) return follow(`adat-gain:${daemonId}`, () => command('set_adat_gain',{id:daemonId,gainRaw:Number(channel.gainRaw ?? channel.gainDb)}));
      // Fail closed: only exactly daemon channel 0 is fake-write-qualified this slice.
      if (!Number.isInteger(daemonId) || daemonId !== 0) {
        writeStatus(`ADAT ch${daemonId} gain write locked — only channel 0 is qualified in this slice`, 'warn');
        return null;
      }
      ensureRuntime();
      if (!_store || !_orchCh0) throw new Error('runtime store/orchestrator unavailable');
      if (_store.mode !== window.RuntimeStore.RuntimeMode.FAKE_TRANSPORT) {
        writeStatus('ADAT ch0 gain write rejected — not in fake_transport mode', 'warn');
        notify('failed');
        return null;
      }
      const value = Number(channel.gainRaw ?? channel.gainDb);
      if (!Number.isFinite(value)) {
        writeStatus('ADAT ch0 gain rejected — non-finite value', 'warn');
        notify('failed');
        return null;
      }
      // Concurrency guard: coalesce while a prior commit is still in flight.
      if (_orchCh0.isPending()) {
        writeStatus('ADAT ch0 gain write coalesced — previous commit in flight', 'info');
        notify('pending');
        return _orchCh0.getDisplayValue();
      }
      try {
        // Persist stage in a bridge-scoped global so renderAll() polling
        // cannot erase the visible pending/awaiting state mid-commit.
        await _orchCh0.commit(value, (stage) => {
          window.__adatGain0Stage = stage;
          notify(stage);
        });
      } catch (err) {
        window.__adatGain0Stage = 'failed';
        writeStatus(`ADAT ch0 gain commit failed: ${err && err.message || err}`, 'error');
        notify('failed');
        // Failure: restore committed display from store.
        const restored = _orchCh0.getDisplayValue();
        if (restored != null) {
          for (const c of window.state.channels) {
            if (c.type === 'adat' && Number(c.id - 4) === 0) {
              c.gainRaw = restored;
              c.gainDb = restored;
            }
          }
          if (typeof window.renderAll === 'function') window.renderAll();
        }
        return null;
      }
      // Only a snapshot-confirmed value is returned/rendered — never the pending intent.
      const confirmed = _orchCh0.getDisplayValue();
      if (confirmed != null) {
        for (const c of window.state.channels) {
          if (c.type === 'adat' && Number(c.id - 4) === 0) {
            c.gainRaw = confirmed;
            c.gainDb = confirmed;
            c._runtimeConfirmed = true;
          }
        }
        if (typeof window.renderAll === 'function') window.renderAll();
      }
      return confirmed;
    },
    setSpdifGain: channel => follow(`spdif-gain:${channel.id}`, () => command('set_spdif_gain', { id: Number(channel.id - 12), gainRaw: Number(channel.gainRaw ?? channel.gainDb) })),
    unsupported: (label, reason) => writeStatus(`${label} fail-closed — ${reason}`, 'error')
  };

  window.addEventListener('DOMContentLoaded', () => {
    if (invoke) {
      // Run before the console's first renderer, rather than in the deferred
      // state request. Native mode must not paint the demo rack or values.
      clearNativeBootstrap();
      setNativeAvailability(false);
      const simulationButton = document.querySelector('[data-od-id="btn-cyclic"]');
      if (simulationButton) simulationButton.style.display = 'none';
      setTimeout(hydrate, 0);
    } else {
      setTimeout(hydrate, 0);
    }
    if (invoke) {
      window.setInterval(hydrate, 100);
      window.setInterval(pollMeters, METER_POLL_MS);
    }
  }, {once:true,capture:true});
})();
