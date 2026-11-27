//! Close-purpose cached capture behind shared admission. No device requests.
use crate::{DaemonCore, TransportMode};
use ac_ipc::close_quiescence::{Operation, Reply};
use ac_ipc::session_activity::Observation;
use ac_ipc::{HydrationPhase, ReadRefreshPhase};
use std::time::Instant;

impl DaemonCore {
    pub(crate) fn admit_generation_publication(
        &self,
    ) -> Result<crate::retry_quiescence::AdmissionPermit, String> {
        self.retry_admission
            .try_admit(crate::retry_quiescence::AdmissionKind::OwnerJob)
    }

    /// Called only while the gate excludes new jobs, hosts and generations.
    /// Existing connection lifetimes remain installed and are checked by the
    /// gate before/after this callback. Every required lock is nonblocking.
    fn inspect_close_idle(&self) -> Result<Observation, String> {
        let before = self.session_activity.summary();
        before.validate()?;
        if before.unsettled_mutations != 0 {
            return Err("Close quiescence busy: mutations remain unsettled".into());
        }
        let mut host = self
            .native_host
            .try_lock()
            .ok_or("Close quiescence busy: native host lock unavailable")?;
        if !host.retry_is_idle() {
            return Err("Close quiescence busy: native host or cleanup remains active".into());
        }
        let host_status = host.status();
        drop(host);
        let mode = self
            .transport_mode
            .try_lock()
            .ok_or("Close quiescence busy: transport lock unavailable")?;
        if !matches!(
            *mode,
            TransportMode::EncodeOnly
                | TransportMode::ReadOnlyHydration
                | TransportMode::DeviceControl
        ) {
            return Err("Close quiescence unavailable for legacy or simulated transport".into());
        }
        let active = self
            .read_only_epoch
            .try_lock()
            .ok_or("Close quiescence busy: owner epoch lock unavailable")?;
        let live = self
            .live_device_epoch
            .try_lock()
            .ok_or("Close quiescence busy: legacy epoch lock unavailable")?;
        let worker = self
            .live_worker
            .try_lock()
            .ok_or("Close quiescence busy: legacy owner lock unavailable")?;
        let owner = self
            .control_owner
            .try_lock()
            .ok_or("Close quiescence busy: control owner lock unavailable")?;
        let scheduler = self
            .fake_scheduler
            .try_lock()
            .ok_or("Close quiescence busy: simulated owner lock unavailable")?;
        if *live != 0 || worker.is_some() || scheduler.is_some() {
            return Err(
                "Close quiescence unavailable while a legacy owner remains installed".into(),
            );
        }
        let snapshot = self
            .snapshot
            .try_read()
            .ok_or("Close quiescence busy: cached state lock unavailable")?;
        if (*mode == TransportMode::EncodeOnly
            && (snapshot.connected
                || *active != 0
                || snapshot.device_epoch != 0
                || owner.is_some()))
            || (*mode != TransportMode::EncodeOnly
                && (!snapshot.connected || *active == 0 || snapshot.device_epoch != *active))
            || (*mode == TransportMode::DeviceControl && owner.is_none())
            || (*mode == TransportMode::ReadOnlyHydration && owner.is_some())
        {
            return Err(
                "Close quiescence connection identity or installed owner is inconsistent".into(),
            );
        }
        let refresh = self
            .read_refresh
            .try_lock()
            .ok_or("Close quiescence busy: refresh state lock unavailable")?
            .status(Instant::now());
        if matches!(
            refresh.phase,
            ReadRefreshPhase::Startup | ReadRefreshPhase::Queued | ReadRefreshPhase::Running
        ) || (*mode != TransportMode::EncodeOnly
            && (refresh.device_epoch != *active
                || !matches!(
                    refresh.phase,
                    ReadRefreshPhase::Ready | ReadRefreshPhase::Partial
                )))
            || (*mode == TransportMode::EncodeOnly && refresh.device_epoch != 0)
        {
            return Err(
                "Close quiescence busy: startup or read refresh is queued or running".into(),
            );
        }
        let channels = self
            .afx2daw_channels
            .try_lock()
            .ok_or("Close quiescence busy: channel lock unavailable")?
            .status();
        if !channels.leases.is_empty() || !channels.orphaned_leases.is_empty() {
            return Err("Close quiescence busy: AFX leases or orphaned recovery owners remain; nothing was released".into());
        }
        let cache = self
            .afx_meter_cache
            .try_lock()
            .ok_or("Close quiescence busy: meter cache lock unavailable")?;
        let baselines = self
            .qualified_baselines
            .try_lock()
            .ok_or("Close quiescence busy: baseline lock unavailable")?;
        let mut frozen = snapshot.clone();
        frozen.transport_mode = match *mode {
            TransportMode::EncodeOnly => "encode_only",
            TransportMode::ReadOnlyHydration => "read_only",
            TransportMode::DeviceControl => "device_control",
            _ => unreachable!(),
        }
        .into();
        frozen.device_epoch = *active;
        frozen.writes_enabled = *mode == TransportMode::DeviceControl
            && frozen.connected
            && frozen.read_hydration.progress.phase == HydrationPhase::Ready;
        frozen.control_commands = if frozen.writes_enabled {
            crate::device_control::COMMANDS
                .iter()
                .map(|name| (*name).to_string())
                .collect()
        } else {
            Vec::new()
        };
        frozen.afx_meters = if frozen.connected {
            cache
                .snapshot(&frozen.read_hydration, frozen.device_epoch, Instant::now())
                .map(Box::new)
        } else {
            None
        };
        frozen.write_capabilities = ac_device::WRITE_QUALIFIED_CAPABILITIES
            .iter()
            .copied()
            .map(|cap| {
                let mut value = Self::write_capability_from_qualified(cap);
                value.ready = *mode != TransportMode::ReadOnlyHydration
                    && baselines
                        .get(cap.intent)
                        .is_some_and(|record| record.valid_for(frozen.device_epoch));
                value
            })
            .collect();
        frozen.read_refresh = if *mode == TransportMode::EncodeOnly {
            Default::default()
        } else {
            Box::new(refresh)
        };
        frozen.afx2daw_ownership = Some(Box::new(channels));
        frozen.afx2daw_host = Some(Box::new(host_status));
        let after = self.session_activity.summary();
        if before != after {
            return Err("Close mutation scope changed during cached capture".into());
        }
        let observation = Observation {
            snapshot: frozen,
            activity: after,
        };
        observation.validate()?;
        Ok(observation)
    }

    pub fn close_quiescence(&self, operation: Operation) -> Result<Reply, String> {
        operation.validate()?;
        match operation {
            Operation::Begin {
                request_id,
                expected,
            } => {
                // Only reap a completed host; never stop/cancel/release one.
                if let Some(mut host) = self.native_host.try_lock() {
                    host.retry_is_idle();
                }
                self.retry_admission
                    .close_begin(&request_id, &expected, || self.inspect_close_idle())
            }
            Operation::Status { request_id } => self.retry_admission.close_status(&request_id),
            Operation::Commit { token } => self
                .retry_admission
                .close_commit(&token, || self.inspect_close_idle()),
            Operation::Abort { token } => self.retry_admission.close_abort(&token),
        }
    }
}

#[cfg(test)]
mod tests;
