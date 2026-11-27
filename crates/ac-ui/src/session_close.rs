//! Close coordination only. No device access, file I/O or window operations.
use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
#[cfg(test)]
mod activity_tests;
#[cfg(test)]
mod close_flow_tests;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Activity {
    pub serial: String,
    pub device_epoch: String,
    pub revision: String,
    pub write_revision: String,
    pub dirty: bool,
    pub comparable: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Request {
    pub request_id: String,
    pub activity: Option<Activity>,
}

/// Holds native write exclusion until the connection worker actually exits.
/// It owns no guard borrow, so cancelling the caller cannot release a running
/// blocking worker's reservation early.
#[derive(Debug)]
#[must_use = "the reservation must live through the connection retry"]
pub struct RetryReservation {
    active: Arc<AtomicBool>,
}

impl Drop for RetryReservation {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
    }
}

#[derive(Default)]
pub struct Guard {
    activity: Option<Activity>,
    pending: Option<Request>,
    checkpoint: Option<Activity>,
    checkpoint_scope: Option<ac_ipc::close_quiescence::Scope>,
    checkpoint_capture_id: Option<String>,
    close_capture_id: Option<String>,
    last_cancelled: Option<String>,
    prepared_scope: Option<ac_ipc::close_quiescence::Scope>,
    close_prepared: bool,
    sequence: u64,
    exiting: bool,
    writes: u64,
    in_flight: u64,
    view_in_flight: u64,
    retry_reserved: Arc<AtomicBool>,
    unconfirmed: bool,
    daemon_observation: Option<ac_ipc::session_activity::Summary>,
    daemon_scope: Option<ac_ipc::close_quiescence::Scope>,
    daemon_observation_stale: bool,
    daemon_uncertain: bool,
    receipts: crate::session_receipts::Ledger,
}

fn exact_number(value: &str) -> bool {
    value
        .parse::<u64>()
        .ok()
        .is_some_and(|n| n.to_string() == value)
}

/// These exact executor exits occur before its first write. Other errors may
/// follow a partial SET and cannot establish a current hardware observation.
pub fn definitely_unwritten(error: &str) -> bool {
    let error = error
        .strip_prefix("anteloped rejected request: ")
        .unwrap_or(error);
    // The device owner attaches this prefix only while preparing cabinet DSP,
    // before its first SET. Missing optional model data cannot dirty the session.
    if error.starts_with("cabinet preparation failed before SET: ") {
        return true;
    }
    matches!(
        error,
        "control already has this value; no SET transmitted"
            | "AFX link already has this value; no SET transmitted"
            | "cancelled before SET"
            | "cancelled before hardware upload; no SET transmitted"
    )
}

impl Guard {
    /// Remember the exact service activity paired with a cached device read.
    /// This is observation accounting, not a reservation authorizing exit.
    pub fn record_daemon_observation(
        &mut self,
        summary: &ac_ipc::session_activity::Summary,
    ) -> Result<(), String> {
        summary.validate()?;
        if let Some(previous) = &self.daemon_observation {
            if previous.daemon_instance_id == summary.daemon_instance_id
                && (summary.mutation_revision < previous.mutation_revision
                    || previous.uncertain_since_revision.is_some_and(|earliest| {
                        summary
                            .uncertain_since_revision
                            .is_none_or(|current| current > earliest)
                    }))
            {
                self.daemon_observation_stale = true;
                self.checkpoint = None;
                self.checkpoint_scope = None;
                self.checkpoint_capture_id = None;
                return Err(
                    "Daemon session activity regressed; observation remains unconfirmed".into(),
                );
            }
        }
        if self.daemon_observation.as_ref() != Some(summary) {
            self.checkpoint = None;
            self.checkpoint_scope = None;
            self.checkpoint_capture_id = None;
        }
        self.daemon_uncertain |= summary.uncertain_since_revision.is_some();
        self.daemon_observation = Some(summary.clone());
        self.daemon_observation_stale = false;
        if self.daemon_activity_blocks_checkpoint() {
            if let Some(activity) = &mut self.activity {
                activity.dirty = true;
                activity.comparable = false;
            }
        }
        Ok(())
    }

    /// Record identity only from an actual paired native observation, never
    /// from a frontend activity publication or an unchanged Summary alone.
    pub fn record_daemon_scope(
        &mut self,
        scope: &ac_ipc::close_quiescence::Scope,
    ) -> Result<(), String> {
        scope.validate()?;
        self.record_daemon_observation(&scope.activity)?;
        if self.daemon_scope.as_ref() != Some(scope) {
            self.checkpoint = None;
            self.checkpoint_scope = None;
            self.checkpoint_capture_id = None;
        }
        self.daemon_scope = Some(scope.clone());
        Ok(())
    }

    pub fn publish_with_daemon_scope(
        &mut self,
        activity: Activity,
        fresh: &ac_ipc::close_quiescence::Scope,
    ) -> Result<(), String> {
        fresh.validate()?;
        if self.daemon_scope.as_ref() != Some(fresh)
            || !Self::scope_matches_activity(fresh, &activity)
        {
            self.daemon_observation_stale = true;
            self.checkpoint = None;
            self.checkpoint_scope = None;
            self.checkpoint_capture_id = None;
            let recorded_identity_matches = self.daemon_scope.as_ref().is_some_and(|recorded| {
                recorded.connected == fresh.connected
                    && recorded.device_epoch == fresh.device_epoch
                    && recorded.device_serial == fresh.device_serial
            });
            if fresh.connected
                && (!recorded_identity_matches || !Self::scope_matches_activity(fresh, &activity))
            {
                if let Some(previous) = &mut self.activity {
                    previous.dirty = true;
                    previous.comparable = false;
                }
                return Err("Session observation identity changed; read current session state before publishing activity".into());
            }
            let retained_local_uncertainty = self.unconfirmed;
            let mut activity = activity;
            activity.dirty = true;
            activity.comparable = false;
            self.publish(activity)?;
            // An unpaired frontend epoch must not erase an earlier local
            // failure. A real paired observation may later establish a new epoch.
            self.unconfirmed |= retained_local_uncertainty;
            return Ok(());
        }
        self.publish_with_daemon_activity(activity, &fresh.activity)
    }

    fn daemon_activity_blocks_checkpoint(&self) -> bool {
        self.daemon_uncertain
            || self.daemon_observation_stale
            || self
                .daemon_observation
                .as_ref()
                .is_some_and(|summary| summary.unsettled_mutations > 0)
    }

    /// A caller cannot publish a stale clean baseline after autonomous work.
    /// A new cached read is required before that observation becomes comparable.
    pub fn publish_with_daemon_activity(
        &mut self,
        mut activity: Activity,
        fresh: &ac_ipc::session_activity::Summary,
    ) -> Result<(), String> {
        fresh.validate()?;
        if self.daemon_observation.as_ref() != Some(fresh) {
            self.daemon_observation_stale = true;
            self.checkpoint = None;
            self.checkpoint_scope = None;
            self.checkpoint_capture_id = None;
        }
        self.daemon_uncertain |= fresh.uncertain_since_revision.is_some();
        if self.daemon_activity_blocks_checkpoint() || fresh.unsettled_mutations > 0 {
            activity.dirty = true;
            activity.comparable = false;
        }
        self.publish(activity)
    }

    #[cfg(test)]
    pub fn require_fresh_daemon_activity(
        &mut self,
        fresh: &ac_ipc::session_activity::Summary,
    ) -> Result<(), String> {
        fresh.validate()?;
        self.daemon_uncertain |= fresh.uncertain_since_revision.is_some();
        if self.daemon_observation.as_ref() != Some(fresh) || fresh.unsettled_mutations > 0 {
            self.daemon_observation_stale = true;
            self.checkpoint = None;
            self.checkpoint_scope = None;
            self.checkpoint_capture_id = None;
            return Err(
                "Plugin or device activity changed; refresh session state before continuing".into(),
            );
        }
        Ok(())
    }

    pub fn is_closing(&self) -> bool {
        self.exiting || self.pending.is_some()
    }

    pub fn can_retry_connection(&self) -> Result<(), String> {
        if self.is_closing() {
            return Err("Cancel closing before retrying the connection".into());
        }
        if self.in_flight > 0 || self.view_in_flight > 0 {
            return Err(
                "Wait for the current device control before retrying the connection".into(),
            );
        }
        if self.retry_reserved.load(Ordering::Acquire) {
            return Err("Connection recovery is already in progress".into());
        }
        Ok(())
    }

    pub fn reserve_retry_connection(&mut self) -> Result<RetryReservation, String> {
        self.can_retry_connection()?;
        self.retry_reserved.store(true, Ordering::Release);
        Ok(RetryReservation {
            active: Arc::clone(&self.retry_reserved),
        })
    }

    pub fn local_change(&mut self, serial: &str) -> Result<(), String> {
        if self.is_closing() {
            return Err("Application is closing".into());
        }
        let activity = self
            .activity
            .as_mut()
            .filter(|value| value.serial == serial)
            .ok_or("Current session observation is not ready")?;
        self.writes = self.writes.saturating_add(1);
        activity.dirty = true;
        self.checkpoint = None;
        self.checkpoint_scope = None;
        self.checkpoint_capture_id = None;
        Ok(())
    }

    pub fn publish(&mut self, activity: Activity) -> Result<(), String> {
        if activity.serial.is_empty()
            || activity.serial.len() > 80
            || activity.serial == "unknown"
            || !activity
                .serial
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            || !exact_number(&activity.device_epoch)
            || activity.device_epoch == "0"
            || !exact_number(&activity.revision)
            || !exact_number(&activity.write_revision)
        {
            return Err("Invalid session activity identity".into());
        }
        if self.exiting {
            return Ok(());
        }
        if self.activity.as_ref().is_some_and(|previous| {
            previous.serial != activity.serial || previous.device_epoch != activity.device_epoch
        }) {
            self.unconfirmed = false;
            self.receipts.reset();
        }
        let was_dirty = self.activity.as_ref().is_some_and(|value| value.dirty);
        if self.activity.as_ref() != Some(&activity) {
            self.checkpoint = None;
            self.checkpoint_scope = None;
            self.checkpoint_capture_id = None;
        }
        let mut activity = activity;
        if self.unconfirmed_control() || self.daemon_activity_blocks_checkpoint() {
            activity.comparable = false;
        }
        if self.unconfirmed_control()
            || self.daemon_activity_blocks_checkpoint()
            || activity.write_revision != self.writes.to_string()
            || self.in_flight > 0
            || (!activity.comparable && was_dirty)
        {
            activity.dirty = true;
        }
        self.activity = Some(activity);
        Ok(())
    }

    pub fn write_revision(&self) -> String {
        self.writes.to_string()
    }

    pub fn activity(&self) -> Option<Activity> {
        self.activity.clone()
    }

    fn require_write_scope(&self, epoch: &str) -> Result<(), String> {
        if self.is_closing() {
            return Err("Application is closing".into());
        }
        if self.retry_reserved.load(Ordering::Acquire) {
            return Err(
                "Connection recovery is in progress; wait before editing the interface".into(),
            );
        }
        if self
            .activity
            .as_ref()
            .is_none_or(|value| value.device_epoch != epoch)
        {
            return Err("Current session observation is not ready".into());
        }
        Ok(())
    }

    pub fn begin_write(&mut self, epoch: &str) -> Result<(), String> {
        self.require_write_scope(epoch)?;
        self.in_flight = self.in_flight.saturating_add(1);
        if let Some(activity) = &mut self.activity {
            activity.dirty = true;
        }
        self.checkpoint = None;
        self.checkpoint_scope = None;
        self.checkpoint_capture_id = None;
        Ok(())
    }

    /// Legacy `set_*` commands carry no epoch. They are refused while the app
    /// closes or recovers, and while a session observation is active they are
    /// pinned to its epoch and counted like `apply_control` writes.
    pub fn begin_legacy_write(&mut self) -> Result<Option<String>, String> {
        if self.is_closing() {
            return Err("Application is closing".into());
        }
        if self.retry_reserved.load(Ordering::Acquire) {
            return Err(
                "Connection recovery is in progress; wait before editing the interface".into(),
            );
        }
        let Some(epoch) = self
            .activity
            .as_ref()
            .map(|value| value.device_epoch.clone())
        else {
            return Ok(None);
        };
        self.begin_write(&epoch)?;
        Ok(Some(epoch))
    }

    pub fn finish_write(&mut self, epoch: &str, confirmed: bool) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.writes = self.writes.saturating_add(1);
        if let Some(activity) = &mut self.activity {
            activity.dirty = true;
            if activity.device_epoch == epoch && !confirmed {
                self.unconfirmed = true;
                activity.comparable = false;
            }
        }
        self.checkpoint = None;
        self.checkpoint_scope = None;
        self.checkpoint_capture_id = None;
    }

    /// The meter bank source is a view setting the console rotates on its own,
    /// so its SET is not a session edit and leaves dirty state, the change
    /// revision and checkpoints alone. Closing and connection recovery still
    /// wait for it because it is on its way to the device.
    pub fn begin_view_write(&mut self, epoch: &str) -> Result<(), String> {
        self.require_write_scope(epoch)?;
        self.view_in_flight = self.view_in_flight.saturating_add(1);
        Ok(())
    }

    pub fn finish_view_write(&mut self) {
        self.view_in_flight = self.view_in_flight.saturating_sub(1);
    }

    pub fn record_receipt(&mut self, receipt: &ac_ipc::ControlReceipt) -> Result<(), String> {
        let Some(activity) = self
            .activity
            .as_ref()
            .filter(|value| value.device_epoch == receipt.device_epoch.to_string())
        else {
            return Ok(());
        };
        self.receipts.record(&activity.serial, receipt)
    }

    pub fn observation(&mut self, snapshot: &mut ac_ipc::DaemonSnapshot) -> Result<(), String> {
        if let Some(activity) = &self.activity {
            if snapshot.device_epoch.to_string() == activity.device_epoch {
                self.receipts.merge(&activity.serial, snapshot)?;
            }
        }
        Ok(())
    }

    pub fn unconfirmed_control(&self) -> bool {
        self.unconfirmed || self.daemon_uncertain
    }

    /// Every exit needs a fresh native preflight, including clean/bootstrap UI.
    pub fn request(&mut self) -> Option<Request> {
        if self.exiting {
            return None;
        }
        if let Some(request) = self.pending_request() {
            return Some(request);
        }
        self.sequence = self.sequence.checked_add(1)?;
        let request = Request {
            request_id: format!("{}:{}", std::process::id(), self.sequence),
            activity: self.activity.clone(),
        };
        self.pending = Some(request.clone());
        self.checkpoint = None;
        self.checkpoint_scope = None;
        self.checkpoint_capture_id = None;
        self.prepared_scope = None;
        self.close_capture_id = None;
        self.close_prepared = false;
        Some(request)
    }

    pub fn pending_request(&self) -> Option<Request> {
        (!self.exiting)
            .then(|| {
                self.pending.as_ref().map(|request| Request {
                    request_id: request.request_id.clone(),
                    activity: self.activity.clone(),
                })
            })
            .flatten()
    }

    pub fn exit_authorized(&self) -> bool {
        self.exiting
    }

    pub fn can_prepare(&self, id: &str) -> Result<(), String> {
        self.require_request(id)?;
        if self.in_flight > 0 || self.view_in_flight > 0 {
            return Err("Wait for the current device control to finish".into());
        }
        if self.retry_reserved.load(Ordering::Acquire) {
            return Err("Connection recovery is still in progress; wait before closing".into());
        }
        Ok(())
    }

    pub fn prepared_close(
        &mut self,
        id: &str,
        scope: Option<&ac_ipc::close_quiescence::Scope>,
    ) -> Result<(), String> {
        self.can_prepare(id)?;
        if let Some(scope) = scope {
            scope.validate()?;
            if scope.activity.unsettled_mutations != 0 {
                return Err("Plugin or device work has not settled".into());
            }
            if scope.connected
                && self.activity.as_ref().is_some_and(|activity| {
                    scope.device_serial.as_deref() != Some(activity.serial.as_str())
                        || scope.device_epoch.to_string() != activity.device_epoch
                })
            {
                return Err("Close observation belongs to another device or connection; cancel closing and refresh".into());
            }
            self.record_daemon_scope(scope)?;
        }
        if self.prepared_scope.as_ref() != scope {
            self.close_capture_id = None;
            self.checkpoint = None;
            self.checkpoint_scope = None;
            self.checkpoint_capture_id = None;
        }
        self.prepared_scope = scope.cloned();
        self.close_prepared = true;
        if scope.is_none_or(|scope| !scope.connected) {
            if let Some(activity) = &mut self.activity {
                activity.comparable = false;
            }
        }
        Ok(())
    }

    pub fn bind_close_capture(&mut self, id: &str, capture_id: Option<&str>) -> Result<(), String> {
        self.can_prepare(id)?;
        if capture_id.is_some_and(|value| {
            value.len() != 32
                || !value
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        }) {
            return Err("Invalid native close capture identity".into());
        }
        if self.close_capture_id.as_deref() != capture_id {
            self.checkpoint = None;
            self.checkpoint_scope = None;
            self.checkpoint_capture_id = None;
        }
        self.close_capture_id = capture_id.map(str::to_owned);
        Ok(())
    }

    fn scope_matches_activity(
        scope: &ac_ipc::close_quiescence::Scope,
        activity: &Activity,
    ) -> bool {
        if scope.connected {
            scope.device_serial.as_deref() == Some(activity.serial.as_str())
                && scope.device_epoch.to_string() == activity.device_epoch
        } else {
            !activity.comparable
        }
    }

    fn require_request(&self, id: &str) -> Result<(), String> {
        if self.exiting || self.pending.as_ref().is_none_or(|v| v.request_id != id) {
            return Err("This close request is no longer active".into());
        }
        Ok(())
    }

    pub fn is_active(&self, id: &str) -> bool {
        self.require_request(id).is_ok()
    }

    pub fn can_checkpoint(&self, id: &str, activity: &Activity) -> Result<(), String> {
        self.can_prepare(id)?;
        if self.daemon_activity_blocks_checkpoint() {
            return Err("Plugin or device changes are pending or unconfirmed; wait for a fresh session observation".into());
        }
        if self.unconfirmed_control() {
            return Err("A failed control left hardware state unconfirmed; reconnect before saving recovery".into());
        }
        let scope = self
            .prepared_scope
            .as_ref()
            .filter(|_| self.close_prepared)
            .ok_or("A prepared native close observation is required before saving recovery")?;
        if self.activity.as_ref() != Some(activity)
            || activity.write_revision != self.writes.to_string()
            || !Self::scope_matches_activity(scope, activity)
            || self.daemon_observation.as_ref() != Some(&scope.activity)
        {
            return Err("Session changed while recovery was saving; try again".into());
        }
        Ok(())
    }

    pub fn checkpointed(&mut self, id: &str, activity: &Activity) -> Result<(), String> {
        self.can_checkpoint(id, activity)?;
        self.checkpoint = Some(activity.clone());
        self.checkpoint_scope = self.prepared_scope.clone();
        self.checkpoint_capture_id = self.close_capture_id.clone();
        Ok(())
    }

    pub fn can_checkpoint_capture(
        &self,
        id: &str,
        activity: &Activity,
        capture_id: &str,
    ) -> Result<(), String> {
        self.can_checkpoint(id, activity)?;
        if self.close_capture_id.as_deref() != Some(capture_id) {
            return Err(
                "Close observation changed while recovery was saving; prepare it again".into(),
            );
        }
        Ok(())
    }

    pub fn checkpointed_capture(
        &mut self,
        id: &str,
        activity: &Activity,
        capture_id: &str,
    ) -> Result<(), String> {
        self.can_checkpoint_capture(id, activity, capture_id)?;
        self.checkpointed(id, activity)
    }

    pub fn can_cancel(&self, id: &str) -> Result<(), String> {
        if !self.exiting && self.pending.is_none() && self.last_cancelled.as_deref() == Some(id) {
            return Ok(());
        }
        self.require_request(id)
    }

    pub fn cancel(&mut self, id: &str) -> Result<(), String> {
        self.can_cancel(id)?;
        self.last_cancelled = Some(id.into());
        self.pending = None;
        self.checkpoint = None;
        self.checkpoint_scope = None;
        self.checkpoint_capture_id = None;
        self.prepared_scope = None;
        self.close_capture_id = None;
        self.close_prepared = false;
        Ok(())
    }

    pub fn expected_close_scope(
        &self,
        id: &str,
        discard: bool,
    ) -> Result<Option<ac_ipc::close_quiescence::Scope>, String> {
        self.can_prepare(id)?;
        if discard {
            // Discard waives recovery persistence only. The lifecycle still
            // obtains a new idle proof and preserves live clients/work.
            return Ok(self
                .prepared_scope
                .as_ref()
                .filter(|scope| {
                    !self.daemon_observation_stale
                        && self.daemon_observation.as_ref() == Some(&scope.activity)
                })
                .cloned());
        }
        if !self.close_prepared {
            return Err("Prepare a fresh native close observation before quitting".into());
        }
        if self.daemon_activity_blocks_checkpoint() || self.unconfirmed_control() {
            return Err(
                "Save the current recovery before quitting; device changes remain unconfirmed"
                    .into(),
            );
        }
        if let Some(activity) = &self.activity {
            if activity.dirty {
                if self.checkpoint.as_ref() != Some(activity)
                    || self.checkpoint_scope.is_none()
                    || self.checkpoint_capture_id != self.close_capture_id
                {
                    return Err("Save the current recovery before quitting".into());
                }
                return Ok(self.checkpoint_scope.clone());
            }
            if self
                .prepared_scope
                .as_ref()
                .is_some_and(|scope| !Self::scope_matches_activity(scope, activity))
            {
                return Err("Close observation changed; prepare session recovery again".into());
            }
        }
        if self
            .prepared_scope
            .as_ref()
            .is_some_and(|scope| self.daemon_observation.as_ref() != Some(&scope.activity))
        {
            return Err("Device changes moved after the close observation".into());
        }
        Ok(self.prepared_scope.clone())
    }

    pub fn can_complete(&self, id: &str, discard: bool) -> Result<(), String> {
        self.expected_close_scope(id, discard).map(|_| ())
    }

    /// Called only after lifecycle completion has stopped an owned daemon or
    /// proved that an attached/absent peer is preserved.
    pub fn complete(&mut self, id: &str, discard: bool) -> Result<(), String> {
        self.can_complete(id, discard)?;
        self.pending = None;
        self.checkpoint = None;
        self.checkpoint_scope = None;
        self.checkpoint_capture_id = None;
        self.prepared_scope = None;
        self.close_capture_id = None;
        self.close_prepared = false;
        self.exiting = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn prepare(guard: &mut Guard, id: &str) {
        let activity = guard.activity();
        let scope = ac_ipc::close_quiescence::Scope {
            activity: guard.daemon_observation.clone().unwrap_or(
                ac_ipc::session_activity::Summary {
                    daemon_instance_id: "a".repeat(32),
                    mutation_revision: 0,
                    unsettled_mutations: 0,
                    uncertain_since_revision: None,
                },
            ),
            device_epoch: activity
                .as_ref()
                .map_or(0, |a| a.device_epoch.parse().unwrap()),
            device_serial: activity.as_ref().map(|a| a.serial.clone()),
            connected: activity.is_some(),
        };
        guard.prepared_close(id, Some(&scope)).unwrap();
    }

    fn activity() -> Activity {
        Activity {
            serial: "0000000000000".into(),
            device_epoch: "18446744073709551615".into(),
            revision: "1".into(),
            write_revision: "0".into(),
            dirty: true,
            comparable: true,
        }
    }
    #[test]
    fn clean_unregistered_and_completed_close_need_native_preflight() {
        let mut g = Guard::default();
        let early = g.request().unwrap();
        assert!(early.activity.is_none());
        assert!(g.can_complete(&early.request_id, false).is_err());
        g.prepared_close(&early.request_id, None).unwrap();
        g.complete(&early.request_id, false).unwrap();
        assert!(g.exit_authorized());
        assert!(g.request().is_none());
        let mut g = Guard::default();
        let mut a = activity();
        a.dirty = false;
        g.publish(a).unwrap();
        let clean = g.request().unwrap();
        assert!(!clean.activity.as_ref().unwrap().dirty);
        prepare(&mut g, &clean.request_id);
        g.complete(&clean.request_id, false).unwrap();
        assert!(g.request().is_none());
    }
    #[test]
    fn dirty_close_requires_confirmed_current_checkpoint_and_deduplicates() {
        let mut g = Guard::default();
        g.publish(activity()).unwrap();
        let r = g.request().unwrap();
        assert_eq!(g.request(), Some(r.clone()));
        assert!(g.complete(&r.request_id, false).is_err());
        prepare(&mut g, &r.request_id);
        g.checkpointed(&r.request_id, &activity()).unwrap();
        prepare(&mut g, &r.request_id);
        g.complete(&r.request_id, false).unwrap();
        assert!(g.complete(&r.request_id, false).is_err());
    }
    #[test]
    fn changed_state_or_connection_revokes_old_checkpoint_and_cancel_revokes_token() {
        for change in ["revision", "epoch", "serial"] {
            let mut g = Guard::default();
            g.publish(activity()).unwrap();
            let r = g.request().unwrap();
            prepare(&mut g, &r.request_id);
            g.checkpointed(&r.request_id, &activity()).unwrap();
            let mut a = activity();
            match change {
                "revision" => a.revision = "2".into(),
                "epoch" => a.device_epoch = "1".into(),
                _ => a.serial = "other".into(),
            };
            g.publish(a.clone()).unwrap();
            assert!(g.complete(&r.request_id, false).is_err());
            assert!(g.checkpointed(&r.request_id, &activity()).is_err());
            g.cancel(&r.request_id).unwrap();
            assert!(g.checkpointed(&r.request_id, &a).is_err());
            let next = g.request().unwrap();
            assert_ne!(next.request_id, r.request_id);
        }
    }
    #[test]
    fn explicit_discard_does_not_require_a_storage_success() {
        let mut g = Guard::default();
        g.publish(activity()).unwrap();
        let r = g.request().unwrap();
        g.complete(&r.request_id, true).unwrap();
        assert!(g.request().is_none());
    }

    #[test]
    fn a_late_clean_snapshot_cannot_clear_an_unobserved_confirmed_write() {
        let mut g = Guard::default();
        let mut old = activity();
        old.dirty = false;
        g.publish(old.clone()).unwrap();
        g.begin_write(&old.device_epoch).unwrap();
        g.finish_write(&old.device_epoch, true);
        g.publish(old.clone()).unwrap();
        let r = g.request().unwrap();
        assert!(r.activity.as_ref().unwrap().dirty);
        assert!(g.can_checkpoint(&r.request_id, &old).is_err());
        let mut observed = old;
        observed.write_revision = g.write_revision();
        observed.revision = "2".into();
        g.publish(observed).unwrap();
        assert!(!g.pending_request().unwrap().activity.unwrap().dirty);
    }

    #[test]
    fn first_in_flight_control_blocks_clean_close_and_uncertain_updates_cannot_clear_it() {
        let mut g = Guard::default();
        let mut a = activity();
        a.dirty = false;
        assert!(g.begin_write(&a.device_epoch).is_err());
        g.publish(a.clone()).unwrap();
        assert!(g.begin_write("1").is_err());
        g.begin_write(&a.device_epoch).unwrap();
        let r = g.request().unwrap();
        assert!(r.activity.as_ref().unwrap().dirty);
        assert!(g.complete(&r.request_id, true).is_err());
        assert!(g
            .can_checkpoint(&r.request_id, r.activity.as_ref().unwrap())
            .is_err());
        g.finish_write(&a.device_epoch, true);
        a.write_revision = g.write_revision();
        a.comparable = false;
        g.publish(a.clone()).unwrap();
        assert!(g.activity().unwrap().dirty);
        a.comparable = true;
        g.publish(a).unwrap();
        prepare(&mut g, &r.request_id);
        g.complete(&r.request_id, false).unwrap();
        assert!(g.begin_write("18446744073709551615").is_err());
    }
    #[test]
    fn failed_control_cannot_be_cleared_by_complete_but_uncorrelated_cached_state() {
        let mut g = Guard::default();
        let mut a = activity();
        a.dirty = false;
        g.publish(a.clone()).unwrap();
        g.begin_write(&a.device_epoch).unwrap();
        g.finish_write(&a.device_epoch, false);
        a.write_revision = g.write_revision();
        g.publish(a.clone()).unwrap();
        let effective = g.activity().unwrap();
        assert!(effective.dirty && !effective.comparable && g.unconfirmed_control());
        let request = g.request().unwrap();
        assert!(g.checkpointed(&request.request_id, &effective).is_err());
        assert!(g.complete(&request.request_id, false).is_err());
        g.publish(a.clone()).unwrap();
        assert!(g.unconfirmed_control());
        a.device_epoch = "1".into();
        g.publish(a).unwrap();
        assert!(!g.unconfirmed_control());
        assert!(!g.activity().unwrap().dirty);
    }

    #[test]
    fn late_failed_attempt_does_not_make_new_connection_uncertain() {
        let mut g = Guard::default();
        let mut a = activity();
        g.publish(a.clone()).unwrap();
        g.begin_write(&a.device_epoch).unwrap();
        let old_epoch = a.device_epoch.clone();
        a.device_epoch = "2".into();
        g.publish(a).unwrap();
        g.finish_write(&old_epoch, false);
        assert!(!g.unconfirmed_control());
    }

    #[test]
    fn only_exact_known_prewrite_exits_can_avoid_uncertainty() {
        assert!(definitely_unwritten(
            "control already has this value; no SET transmitted"
        ));
        assert!(definitely_unwritten("cancelled before SET"));
        assert!(definitely_unwritten(
            "anteloped rejected request: cabinet preparation failed before SET: model data missing"
        ));
        assert!(!definitely_unwritten(
            "after SET read failed: cabinet preparation failed before SET: model data missing"
        ));
        assert!(!definitely_unwritten("short linked partner SET write"));
        assert!(!definitely_unwritten(
            "after SET read failed: control already has this value; no SET transmitted"
        ));
    }
    #[test]
    fn local_names_invalidate_close_authorization_without_claiming_a_hardware_write() {
        let mut guard = Guard::default();
        assert!(guard.local_change("0000000000000").is_err());
        let mut value = activity();
        value.dirty = false;
        guard.publish(value.clone()).unwrap();
        assert!(guard.local_change("different").is_err());
        guard.local_change(&value.serial).unwrap();
        assert_eq!(guard.write_revision(), "1");
        assert!(!guard.unconfirmed_control());
        guard.publish(value.clone()).unwrap();
        let request = guard.request().unwrap();
        assert!(request.activity.as_ref().unwrap().dirty);
        value.write_revision = guard.write_revision();
        value.dirty = true;
        value.revision = "2".into();
        guard.publish(value.clone()).unwrap();
        prepare(&mut guard, &request.request_id);
        guard.checkpointed(&request.request_id, &value).unwrap();
        assert!(guard.local_change(&value.serial).is_err());
        assert!(guard.can_complete(&request.request_id, false).is_ok());
        guard.complete(&request.request_id, true).unwrap();
        assert!(guard.local_change(&value.serial).is_err());
    }

    #[test]
    fn retry_refuses_active_controls_and_pending_close_requests() {
        let mut guard = Guard::default();
        assert!(guard.can_retry_connection().is_ok());
        let mut value = activity();
        value.dirty = false;
        guard.publish(value.clone()).unwrap();
        guard.begin_write(&value.device_epoch).unwrap();
        assert!(guard.can_retry_connection().is_err());
        assert!(guard.reserve_retry_connection().is_err());
        guard.finish_write(&value.device_epoch, true);
        let request = guard.request().unwrap();
        assert!(guard.can_retry_connection().is_err());
        assert!(guard.reserve_retry_connection().is_err());
        guard.cancel(&request.request_id).unwrap();
        assert!(guard.can_retry_connection().is_ok());
    }

    #[test]
    fn retry_reservation_blocks_new_writes_and_duplicate_retries_until_drop() {
        let mut guard = Guard::default();
        let mut value = activity();
        value.dirty = false;
        guard.publish(value.clone()).unwrap();
        let reservation = guard.reserve_retry_connection().unwrap();
        assert!(guard.can_retry_connection().is_err());
        assert!(guard.reserve_retry_connection().is_err());
        assert!(guard.begin_write(&value.device_epoch).is_err());
        assert_eq!(guard.write_revision(), "0");
        assert_eq!(guard.activity(), Some(value.clone()));
        let close = guard.request().unwrap();
        assert!(guard.can_prepare(&close.request_id).is_err());
        drop(reservation);
        guard.cancel(&close.request_id).unwrap();
        assert!(guard.can_retry_connection().is_ok());
        guard.begin_write(&value.device_epoch).unwrap();
        guard.finish_write(&value.device_epoch, true);
        assert_eq!(guard.write_revision(), "1");
    }

    #[test]
    fn view_write_leaves_session_state_alone() {
        let mut guard = Guard::default();
        let mut clean = activity();
        clean.dirty = false;
        guard.publish(clean.clone()).unwrap();
        guard.begin_view_write(&clean.device_epoch).unwrap();
        assert_eq!(guard.activity(), Some(clean.clone()));
        guard.finish_view_write();
        assert_eq!(guard.activity(), Some(clean.clone()));
        assert_eq!(guard.write_revision(), "0");
        assert!(!guard.unconfirmed_control());
        guard.publish(clean.clone()).unwrap();
        assert_eq!(guard.activity(), Some(clean));

        // A session that cannot be compared yet stays clean across rotations,
        // and a real edit still latches.
        let mut waiting = activity();
        waiting.dirty = false;
        waiting.comparable = false;
        let mut guard = Guard::default();
        guard.publish(waiting.clone()).unwrap();
        for _ in 0..3 {
            guard.begin_view_write(&waiting.device_epoch).unwrap();
            guard.finish_view_write();
            guard.publish(waiting.clone()).unwrap();
            assert_eq!(guard.activity(), Some(waiting.clone()));
        }
        guard.begin_write(&waiting.device_epoch).unwrap();
        guard.finish_write(&waiting.device_epoch, true);
        waiting.write_revision = guard.write_revision();
        guard.publish(waiting.clone()).unwrap();
        assert!(guard.activity().unwrap().dirty);
    }

    #[test]
    fn view_write_in_flight_holds_close_and_connection_retry() {
        let mut guard = Guard::default();
        let mut value = activity();
        value.dirty = false;
        guard.publish(value.clone()).unwrap();
        guard.begin_view_write(&value.device_epoch).unwrap();
        assert!(guard.can_retry_connection().is_err());
        assert!(guard.reserve_retry_connection().is_err());
        let close = guard.request().unwrap();
        assert!(guard.can_prepare(&close.request_id).is_err());
        assert!(guard.complete(&close.request_id, false).is_err());
        guard.finish_view_write();
        prepare(&mut guard, &close.request_id);
        guard.complete(&close.request_id, false).unwrap();
        assert!(guard.exit_authorized());
    }

    #[test]
    fn view_write_is_refused_while_closing_recovering_or_out_of_epoch() {
        let mut guard = Guard::default();
        let mut value = activity();
        value.dirty = false;
        assert!(guard.begin_view_write(&value.device_epoch).is_err());
        guard.publish(value.clone()).unwrap();
        assert!(guard.begin_view_write("1").is_err());
        let reservation = guard.reserve_retry_connection().unwrap();
        assert!(guard.begin_view_write(&value.device_epoch).is_err());
        drop(reservation);
        let close = guard.request().unwrap();
        assert!(guard.begin_view_write(&value.device_epoch).is_err());
        guard.cancel(&close.request_id).unwrap();
        guard.begin_view_write(&value.device_epoch).unwrap();
        guard.finish_view_write();
    }

    #[test]
    fn unwinding_a_retry_worker_releases_its_reservation() {
        let mut guard = Guard::default();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _reservation = guard.reserve_retry_connection().unwrap();
            panic!("fixture retry failure");
        }));
        assert!(outcome.is_err());
        assert!(guard.reserve_retry_connection().is_ok());
    }

    #[test]
    fn moved_worker_reservation_lives_independently_of_the_callers_scope() {
        let mut guard = Guard::default();
        let value = activity();
        guard.publish(value.clone()).unwrap();
        let (ready, started) = std::sync::mpsc::channel();
        let (release, finish) = std::sync::mpsc::channel();
        let worker = {
            let reservation = guard.reserve_retry_connection().unwrap();
            std::thread::spawn(move || {
                let _reservation = reservation;
                ready.send(()).unwrap();
                finish.recv().unwrap();
            })
        };
        started.recv().unwrap();
        assert!(guard.reserve_retry_connection().is_err());
        assert!(guard.begin_write(&value.device_epoch).is_err());
        release.send(()).unwrap();
        worker.join().unwrap();
        assert!(guard.reserve_retry_connection().is_ok());
    }

    #[test]
    fn an_unused_reservation_releases_without_changing_close_authorization() {
        let mut guard = Guard::default();
        guard.publish(activity()).unwrap();
        let reservation = guard.reserve_retry_connection().unwrap();
        let request = guard.request().unwrap();
        assert!(guard.reserve_retry_connection().is_err());
        drop(reservation);
        assert!(guard.reserve_retry_connection().is_err());
        prepare(&mut guard, &request.request_id);
        guard
            .checkpointed(&request.request_id, &activity())
            .unwrap();
        guard.complete(&request.request_id, false).unwrap();
        assert!(guard.reserve_retry_connection().is_err());
    }
    #[test]
    fn rounded_epochs_bad_serials_and_old_close_tokens_are_rejected() {
        for field in ["epoch", "revision", "serial"] {
            let mut a = activity();
            match field {
                "epoch" => a.device_epoch = "18446744073709551616".into(),
                "revision" => a.revision = "01".into(),
                _ => a.serial = "../bad".into(),
            };
            assert!(Guard::default().publish(a).is_err());
        }
        let mut g = Guard::default();
        assert!(g.complete("old", true).is_err());
        assert!(g.cancel("old").is_err());
    }
}
