/**
 * runtime-store.js — Pure frontend state reducer for control hydration.
 *
 * No DOM, no Tauri, no timers. Testable under plain Node.
 *
 * Core invariant (Reference 1): a committed daemon receipt proves the
 * lifecycle completed, but it does NOT by itself render a committed value.
 * A FRESH SNAPSHOT carrying the matching (epoch, revision) readback is what
 * promotes the control to COMMITTED. Receipts therefore carry an EXPECTED
 * (epoch, revision) that stays separate from the last CONFIRMED one, and only
 * authoritative snapshot hydration may modify confirmed device fields.
 *
 * Per-control record shape:
 *   {
 *     fields,            // last SNAPSHOT-confirmed fields (authoritative)
 *     epoch,             // confirmed device epoch
 *     revision,          // confirmed revision (0 when readback-only)
 *     expectedEpoch,     // set by a committed receipt, cleared on promotion
 *     expectedRevision,  // set by a committed receipt, cleared on promotion
 *     state              // ControlState
 *   }
 */
'use strict';

// ─── Types ───────────────────────────────────────────────────────────────────

const RuntimeMode = Object.freeze({
  STATIC_DEMO: 'static_demo',
  FAKE_TRANSPORT: 'fake_transport',
  CONNECTED_READ_ONLY: 'connected_read_only',
  CONNECTED_WRITE_QUALIFIED: 'connected_write_qualified',
  DISCONNECTED: 'disconnected',
});

const ControlState = Object.freeze({
  UNKNOWN: 'unknown',
  PENDING: 'pending',
  TRANSMITTED: 'transmitted',
  /** Daemon reported committed; awaiting matching snapshot confirmation. */
  AWAITING_SNAPSHOT: 'awaiting_snapshot',
  /** Initial GET/readback hydration confirmed by snapshot; no write revision. */
  READBACK_CONFIRMED: 'readback_confirmed',
  /** Write + converged readback confirmed by snapshot with matching epoch/revision. */
  COMMITTED: 'committed',
  FAILED: 'failed',
  STALE: 'stale',
});

// Epochs are equality tokens, never ordered generations. Unsafe numeric JSON
// has already lost identity and must not be converted to a plausible string.
function normalizeEpoch(value) {
  if (typeof value === 'number') return Number.isSafeInteger(value) && value >= 0 ? String(value) : null;
  if (typeof value !== 'string' || !/^(0|[1-9][0-9]{0,19})$/.test(value)) return null;
  return BigInt(value) <= 18446744073709551615n ? value : null;
}

class PendingIntent {
  constructor(command, fields, epoch) {
    this.command = command;
    this.fields = fields;
    this.epoch = normalizeEpoch(epoch) ?? '0';
    this.timestamp = Date.now();
  }
}

class Receipt {
  constructor({
    name, transmitted, state_committed, reason, operation_id,
    device_epoch, stage, readback_revision, failure_stage,
  }) {
    this.name = name;
    this.transmitted = Boolean(transmitted);
    this.state_committed = Boolean(state_committed);
    this.reason = reason || '';
    this.operation_id = operation_id || 0;
    this.device_epoch = normalizeEpoch(device_epoch);
    this.stage = stage || '';
    this.readback_revision = readback_revision != null ? readback_revision : null;
    this.failure_stage = failure_stage || null;
  }
}

function defaultControl() {
  return {
    fields: {},
    epoch: '0',
    revision: 0,
    expectedEpoch: null,
    expectedRevision: null,
    state: ControlState.UNKNOWN,
  };
}

// ─── Store ───────────────────────────────────────────────────────────────────

class ControlStore {
  constructor() {
    /** @type {Map<string, object>} command → control record (see shape above) */
    this.controls = new Map();
    /** @type {Map<string, PendingIntent>} command → active pending intent (max 1) */
    this.pending = new Map();
    /** Active known device epoch. */
    this.deviceEpoch = '0';
    this._snapshotSequence = 0;
    this._appliedSnapshot = 0;
    /** epoch → max confirmed revision (reporting only; promotion uses per-control). */
    this.revisionsByEpoch = new Map();
    /** Runtime mode. */
    this.mode = RuntimeMode.STATIC_DEMO;
    /** Recent failures for UI display. */
    this.failures = [];
    /** Action log for test assertions / debugging. */
    this._log = [];
  }

  // ─── Helpers ───────────────────────────────────────────────────────────────

  _bumpRevision(epoch, revision) {
    if (revision == null || revision < 0) return;
    const current = this.revisionsByEpoch.get(epoch) || 0;
    if (revision > current) this.revisionsByEpoch.set(epoch, revision);
  }

  _control(command) {
    return this.controls.get(command) || defaultControl();
  }

  beginSnapshot() { return ++this._snapshotSequence; }

  // ─── Dispatch ──────────────────────────────────────────────────────────────

  dispatch(action) {
    switch (action.type) {
      case 'SET_MODE':
        this.mode = action.mode;
        this._log.push({ type: 'SET_MODE', mode: action.mode });
        return null;

      case 'INTENT_SUBMIT':
        return this._submitIntent(action.command, action.fields);

      case 'RECEIPT_APPLY':
        return this._applyReceipt(action.receipt);

      case 'SNAPSHOT_HYDRATE':
        return this._hydrateFromSnapshot(
          action.controlReadbacks || {},
          action.deviceEpoch != null ? action.deviceEpoch : 0,
          action.snapshotTicket ?? this.beginSnapshot(),
        );

      case 'FAILURE_RECORD':
        return this._recordFailure(action.command, action.reason);

      default:
        throw new Error(`Unknown action type: ${action.type}`);
    }
  }

  // ─── Intent ────────────────────────────────────────────────────────────────

  _submitIntent(command, fields) {
    const intent = new PendingIntent(command, fields, this.deviceEpoch);
    this.pending.set(command, intent);
    const existing = this._control(command);
    const pending = {
      ...existing,
      expectedEpoch: null,
      expectedRevision: null,
      state: ControlState.PENDING,
    };
    this.controls.set(command, pending);
    this._log.push({ type: 'INTENT', command, epoch: this.deviceEpoch });
    return pending;
  }

  // ─── Receipt handling ──────────────────────────────────────────────────────

  /**
   * Apply a daemon receipt. Proves lifecycle completion but does NOT render a
   * committed value. A committed receipt records the EXPECTED (epoch, revision)
   * and moves to AWAITING_SNAPSHOT; promotion happens on snapshot hydration.
   */
  _applyReceipt(receipt) {
    const command = receipt.name;
    const existing = this._control(command);

    // A receipt cannot establish a session or disturb a newer session's intent.
    const receiptEpoch = normalizeEpoch(receipt.device_epoch);
    if (this.deviceEpoch === '0' || receiptEpoch !== this.deviceEpoch) {
      const stale = { ...existing, state: ControlState.STALE };
      this._log.push({ type: 'RECEIPT_STALE', command, epoch: receipt.device_epoch });
      return stale;
    }

    // 2. Pending-epoch mismatch (intent submitted under a different epoch than
    //    this receipt claims). Checked BEFORE the committed branch so a
    //    wrong-generation committed receipt cannot reach AWAITING_SNAPSHOT.
    const pending = this.pending.get(command);
    const mismatch =
      pending != null &&
      pending.epoch !== receiptEpoch;

    // Clear the pending intent for this command now that a receipt has arrived.
    this.pending.delete(command);

    // 3a. Committed lifecycle → record expected epoch/revision, await snapshot.
    if (receipt.state_committed) {
      if (mismatch) {
        const stale = { ...existing, state: ControlState.STALE };
        this.controls.set(command, stale);
        this._log.push({ type: 'PENDING_EPOCH_MISMATCH', command });
        return stale;
      }
      const awaiting = {
        ...existing,
        expectedEpoch: receiptEpoch,
        expectedRevision: receipt.readback_revision,
        state: ControlState.AWAITING_SNAPSHOT,
      };
      this.controls.set(command, awaiting);
      // NOTE: do NOT bump revisionsByEpoch here — only authoritative snapshot
      // hydration advances confirmed revision.
      this._log.push({
        type: 'AWAITING_SNAPSHOT', command,
        epoch: receipt.device_epoch, revision: receipt.readback_revision,
      });
      return awaiting;
    }

    // 3b. ACK / transmitted-only → in-flight, never promotes.
    if (receipt.transmitted && !receipt.failure_stage) {
      if (mismatch) {
        const stale = { ...existing, state: ControlState.STALE };
        this.controls.set(command, stale);
        this._log.push({ type: 'PENDING_EPOCH_MISMATCH', command });
        return stale;
      }
      const transmitted = { ...existing, state: ControlState.TRANSMITTED };
      this.controls.set(command, transmitted);
      this._log.push({ type: 'TRANSMITTED_ONLY', command });
      return transmitted;
    }

    // 3c. Explicit failure → retain prior confirmed fields/revision.
    const failed = { ...existing, state: ControlState.FAILED };
    this.controls.set(command, failed);
    this.failures.push({
      command, reason: receipt.reason, stage: receipt.failure_stage, timestamp: Date.now(),
    });
    this._log.push({ type: 'FAILED', command, reason: receipt.reason });
    return failed;
  }

  // ─── Snapshot hydration (the ONLY path that confirms device fields) ────────

  /** Only the top-level snapshot identifies the active session. Request tickets
   * reject late replies; nonce magnitude never says which session is newer. */
  _hydrateFromSnapshot(controlReadbacks, topLevelEpoch, ticket) {
    if (!Number.isSafeInteger(ticket) || ticket <= this._appliedSnapshot) return null;
    this._appliedSnapshot = ticket;
    const epoch = normalizeEpoch(topLevelEpoch) ?? '0';
    if (epoch !== this.deviceEpoch) {
      this.deviceEpoch = epoch;
      for (const [command, control] of this.controls) {
        this.controls.set(command, { ...defaultControl(), state: control.state === ControlState.UNKNOWN ? ControlState.UNKNOWN : ControlState.STALE });
      }
      this.pending.clear();
      this.revisionsByEpoch.clear();
      this._log.push({ type: 'SESSION_CHANGED', epoch });
    }
    if (epoch === '0') return null;

    let lastTouched = null;
    for (const [command, entry] of Object.entries(controlReadbacks)) {
      const eEpoch = normalizeEpoch(entry.device_epoch);
      if (eEpoch !== epoch) continue;
      const eRev = entry.readback_revision ?? null;
      const existing = this._control(command);
      if (existing.state === ControlState.AWAITING_SNAPSHOT && existing.expectedRevision != null) {
        if (eEpoch !== existing.expectedEpoch || eRev !== existing.expectedRevision) continue;
      } else {
        if (existing.state === ControlState.PENDING || existing.state === ControlState.TRANSMITTED) continue;
        if (existing.state === ControlState.COMMITTED && existing.epoch === epoch && (eRev == null || eRev <= existing.revision)) continue;
      }
      const confirmed = {
        fields: entry.fields || {}, epoch, revision: eRev ?? 0,
        expectedEpoch: null, expectedRevision: null,
        state: eRev == null ? ControlState.READBACK_CONFIRMED : ControlState.COMMITTED,
      };
      this.controls.set(command, confirmed);
      this._bumpRevision(epoch, eRev);
      this._log.push({ type: eRev == null ? 'READBACK_CONFIRMED' : 'COMMIT_CONFIRMED', command, epoch, revision: eRev });
      lastTouched = confirmed;
    }
    this._log.push({ type: 'SNAPSHOT_HYDRATE', deviceEpoch: epoch });
    return lastTouched;
  }

  // ─── Failure record (UI-local) ─────────────────────────────────────────────

  _recordFailure(command, reason) {
    this.pending.delete(command);
    const existing = this._control(command);
    const failed = { ...existing, state: ControlState.FAILED };
    this.controls.set(command, failed);
    this.failures.push({ command, reason, stage: null, timestamp: Date.now() });
    this._log.push({ type: 'FAILURE_RECORD', command, reason });
    return failed;
  }

  // ─── Queries ───────────────────────────────────────────────────────────────

  getControl(command) {
    const c = this.controls.get(command);
    return c || null;
  }

  isPending(command) {
    return this.pending.has(command);
  }

  hasCommittedValue(command) {
    const c = this.controls.get(command);
    return c != null &&
      (c.state === ControlState.COMMITTED || c.state === ControlState.READBACK_CONFIRMED);
  }

  snapshot() {
    return {
      mode: this.mode,
      deviceEpoch: this.deviceEpoch,
      revisionsByEpoch: Object.fromEntries(this.revisionsByEpoch),
      controls: Object.fromEntries(this.controls),
      pending: [...this.pending.keys()],
      failures: [...this.failures],
    };
  }
}

// ─── Exports ─────────────────────────────────────────────────────────────────
if (typeof module !== 'undefined' && module.exports) {
  module.exports = { ControlStore, RuntimeMode, ControlState, PendingIntent, Receipt, normalizeEpoch };
} else if (typeof window !== 'undefined') {
  window.RuntimeStore = { ControlStore, RuntimeMode, ControlState, PendingIntent, Receipt, normalizeEpoch };
}
