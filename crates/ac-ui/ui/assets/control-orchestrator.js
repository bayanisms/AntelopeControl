/**
 * control-orchestrator.js — Pure orchestration adapter between Tauri invoke
 * and the ControlStore state machine.
 *
 * No DOM, no timers, no global state. Testable under plain Node with a mock
 * invoke function. Encodes the exact sequence (Reference 1 step 4):
 *
 *   user input → INTENT_SUBMIT (committed value unchanged)
 *             → invoke SET
 *             → RECEIPT_APPLY (AWAITING_SNAPSHOT only — never COMMITTED here)
 *             → invoke get_state
 *             → SNAPSHOT_HYDRATE (matching epoch/revision promotes to COMMITTED)
 *             → render from store entry
 *
 * The receipt alone never renders a committed value; only a matching fresh
 * snapshot does. That invariant lives in runtime-store.js and is enforced
 * here by using ONLY its public dispatch vocabulary:
 *
 *   dispatch({ type: 'INTENT_SUBMIT',    command, fields })
 *   dispatch({ type: 'RECEIPT_APPLY',    receipt })          // Receipt object
 *   dispatch({ type: 'SNAPSHOT_HYDRATE', controlReadbacks, deviceEpoch })
 */
'use strict';

const runtimeStore = typeof require !== 'undefined'
  ? require('./runtime-store.js')
  : window.RuntimeStore;
// NOTE: use aliased names to avoid collisions with runtime-store.js's top-level
// `class Receipt` / `const RuntimeMode` in the shared browser global lexical scope.
const StoreReceipt = runtimeStore.Receipt;
const StoreRuntimeMode = runtimeStore.RuntimeMode;

/**
 * Normalize daemon field names to the store's canonical display names.
 * Daemon schema names: { id, gain }. Store/UI expected: { gainRaw }.
 * This lives at the adapter boundary — the reducer stays generic.
 */
function normalizeReadbackFields(fields) {
  if (!fields || typeof fields !== 'object') return {};
  const normalized = Object.assign({}, fields);
  // Schema name → display name mapping for this slice.
  if (normalized.gainRaw == null && normalized.gain != null) {
    normalized.gainRaw = normalized.gain;
  }
  if (normalized.gainRaw == null && normalized.gain_raw != null) {
    normalized.gainRaw = normalized.gain_raw;
  }
  return normalized;
}

/**
 * Normalize a full control_readbacks map before passing to SNAPSHOT_HYDRATE.
 */
function normalizeControlReadbacks(readbacks) {
  if (!readbacks || typeof readbacks !== 'object') return {};
  const out = {};
  for (const [key, entry] of Object.entries(readbacks)) {
    out[key] = {
      ...entry,
      fields: normalizeReadbackFields(entry.fields),
    };
  }
  return out;
}

/**
 * Map the daemon's transport_mode string onto the store's RuntimeMode.
 * This is what keeps the real browser path in sync with the daemon instead of
 * relying on tests to hand-set the mode. Unknown modes leave the store in its
 * current state rather than guessing.
 */
function transportModeToRuntime(transportMode) {
  switch (transportMode) {
    case 'fake_transport':
      return StoreRuntimeMode.FAKE_TRANSPORT;
    case 'encode_only':
    case 'read_only':
      return StoreRuntimeMode.CONNECTED_READ_ONLY;
    default:
      return null;
  }
}

class ControlOrchestrator {
  constructor(invokeFn, store, commandName, channelId, key) {
    this.invoke = invokeFn;
    this.store = store;
    this.command = commandName;
    this.channelId = channelId;
    this.key = key != null ? key : commandName;
    // Defense-in-depth: enforce the slice's channel qualification in JS as well
    // as Rust. Channels 1–7 must not show fake-write success.
    this._qualified = commandName === 'set_adat_gain' && channelId === 0;
  }

  /**
   * Normalize daemon field names AND enforce channel scoping. All ADAT controls
   * share the daemon key `set_adat_gain`, so an entry may confirm THIS writer
   * only if its channel discriminator exactly matches this.channelId. Both an
   * absent id and a mismatched id are dropped (fail closed) — never aliased to
   * another channel under the shared key.
   */
  prepareReadbacks(readbacks) {
    const normalized = normalizeControlReadbacks(readbacks);
    const out = {};
    for (const [key, entry] of Object.entries(normalized)) {
      const fid = entry && entry.fields ? entry.fields.id : undefined;
      if (typeof fid === 'number' && Number.isInteger(fid) && fid === this.channelId) out[key] = entry;
    }
    return out;
  }

  /**
   * Full commit lifecycle for a user-driven value change.
   * Returns the final store entry (state may be COMMITTED, AWAITING_SNAPSHOT,
   * FAILED, or STALE — never PENDING).
   *
   * If this orchestrator instance is not qualified (wrong command or channel),
   * it returns a typed locked result without touching the store or invoking
   * the transport at all.
   */
  async commit(value, onStage) {
    const emit = typeof onStage === 'function' ? onStage : () => {};
    // Defense-in-depth: non-qualifying channels must not show fake-write success.
    if (!this._qualified) {
      return {
        state: 'encode_only_locked',
        reason: `${this.command} channel ${this.channelId} is not qualified for fake-write in this slice`,
      };
    }

    // 1. Record pending intent. Committed fields untouched by the store.
    this.store.dispatch({ type: 'INTENT_SUBMIT', command: this.key, fields: { gainRaw: value } });
    emit(this._stage());

    let receipt;
    try {
      // 2. Send the SET through the real Tauri → IPC path.
      // Tauri v2 default JS convention is camelCase for snake_case Rust params.
      const raw = await this.invoke(this.command, { id: this.channelId, gainRaw: value });
      receipt = new StoreReceipt(raw || {});
    } catch (err) {
      // Transport-level failure (daemon down / typed error): record, rethrow
      // so the caller can surface it; store keeps prior committed value.
      this.store.dispatch({ type: 'FAILURE_RECORD', command: this.key, reason: String(err && err.message || err) });
      emit(this._stage());
      throw err;
    }

    // 3. Apply the canonical receipt. Even state_committed=true only reaches
    //    AWAITING_SNAPSHOT here — promotion is the snapshot's job.
    this.store.dispatch({ type: 'RECEIPT_APPLY', receipt });
    emit(this._stage()); // awaiting_snapshot

    // 4. Immediately request a fresh snapshot for confirmation.
    const snapshotTicket = this.store.beginSnapshot();
    const snapshot = await this.invoke('get_state');

    // 5. Hydrate from authoritative readbacks. Only an entry matching the
    //    expected (epoch, revision) promotes this control to COMMITTED.
    this.store.dispatch({
      type: 'SNAPSHOT_HYDRATE',
      controlReadbacks: this.prepareReadbacks(snapshot.control_readbacks),
      deviceEpoch: snapshot.device_epoch != null ? snapshot.device_epoch : 0,
      snapshotTicket,
    });
    emit(this._stage()); // committed | failed | stale

    return this.store.getControl(this.key);
  }

  /** Current store-derived lifecycle stage for this control (for UI observability). */
  _stage() {
    const c = this.store.getControl(this.key);
    return c ? c.state : 'unknown';
  }

  /**
   * Initial hydration at startup: derive the runtime mode from the daemon's
   * transport_mode, then apply the first snapshot.
   */
  hydrate(snapshot) {
    const mode = snapshot.device?.connected === false ? StoreRuntimeMode.DISCONNECTED : transportModeToRuntime(snapshot.transport_mode);
    if (mode) this.store.dispatch({ type: 'SET_MODE', mode });
    this.store.dispatch({
      type: 'SNAPSHOT_HYDRATE',
      controlReadbacks: this.prepareReadbacks(snapshot.control_readbacks),
      deviceEpoch: snapshot.device?.connected === false ? '0' : snapshot.device_epoch ?? '0',
    });
    return this.store.getControl(this.key);
  }

  /** Display value: only committed/readback-confirmed values are renderable. */
  getDisplayValue() {
    const entry = this.store.getControl(this.key);
    if (!entry) return null;
    if (entry.state !== 'committed' && entry.state !== 'readback_confirmed') return null;
    return entry.fields.gainRaw != null ? entry.fields.gainRaw : null;
  }

  isPending() {
    return this.store.isPending(this.key);
  }
}

if (typeof module !== 'undefined' && module.exports) {
  module.exports = { ControlOrchestrator };
}
if (typeof window !== 'undefined') {
  window.ControlOrchestrator = ControlOrchestrator;
}
