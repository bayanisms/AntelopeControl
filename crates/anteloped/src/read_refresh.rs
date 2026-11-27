//! One explicit, epoch-scoped refresh at a time. No caller-selected requests,
//! retry scheduling, HID handle, or hardware-write path exists here.
use ac_ipc::{ReadRefreshPhase as Phase, ReadRefreshStatus};
use std::time::{Duration, Instant};

pub const REFRESH_COOLDOWN: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(crate) struct ReadRefresh {
    status: ReadRefreshStatus,
    next_allowed: Option<Instant>,
}

impl ReadRefresh {
    pub fn begin(&mut self, epoch: u64) {
        self.status = ReadRefreshStatus {
            device_epoch: epoch,
            phase: Phase::Startup,
            ..Default::default()
        };
        self.next_allowed = None;
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn status(&self, now: Instant) -> ReadRefreshStatus {
        let mut result = self.status.clone();
        result.retry_after_ms = self.next_allowed.map_or(0, |next| {
            next.saturating_duration_since(now)
                .as_nanos()
                .div_ceil(1_000_000)
                .min(u128::from(u64::MAX)) as u64
        });
        result
    }

    pub fn request(&mut self, epoch: u64, now: Instant) -> Result<ReadRefreshStatus, String> {
        if epoch == 0 || self.status.device_epoch != epoch {
            return Err("read refresh requires the active read-only device epoch".into());
        }
        if !matches!(self.status.phase, Phase::Ready | Phase::Partial) {
            return Err("read hydration is already queued or running".into());
        }
        if self.next_allowed.is_some_and(|next| now < next) {
            return Err("read refresh is cooling down; wait five seconds after completion".into());
        }
        self.status.request_id = self
            .status
            .request_id
            .checked_add(1)
            .ok_or("read refresh request budget exhausted; reconnect required")?;
        self.status.phase = Phase::Queued;
        Ok(self.status(now))
    }

    pub(crate) fn queued(&self, epoch: u64) -> bool {
        self.status.device_epoch == epoch && self.status.phase == Phase::Queued
    }

    pub fn take(&mut self, epoch: u64) -> bool {
        if self.status.device_epoch == epoch && self.status.phase == Phase::Queued {
            self.status.phase = Phase::Running;
            true
        } else {
            false
        }
    }

    pub fn finish(&mut self, epoch: u64, partial: bool, now: Instant) {
        if self.status.device_epoch != epoch
            || !matches!(self.status.phase, Phase::Startup | Phase::Running)
        {
            return;
        }
        self.status.phase = if partial {
            Phase::Partial
        } else {
            Phase::Ready
        };
        self.next_allowed = (self.status.request_id != 0).then_some(now + REFRESH_COOLDOWN);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_requests_without_polling_retries_or_stale_generations() {
        let now = Instant::now();
        let mut gate = ReadRefresh::default();
        assert!(gate.request(7, now).is_err());
        gate.begin(7);
        assert!(gate.request(7, now).is_err());
        gate.finish(7, false, now);
        assert!(gate.request(6, now).is_err());
        assert_eq!(gate.request(7, now).unwrap().request_id, 1);
        assert!(gate.request(7, now).is_err());
        assert!(!gate.take(6));
        assert!(gate.take(7));
        assert!(!gate.take(7));
        assert!(gate.request(7, now).is_err());
        gate.finish(6, false, now);
        assert_eq!(gate.status(now).phase, Phase::Running);
        gate.finish(7, true, now);
        assert!(gate.request(7, now).is_err());
        assert_eq!(gate.status(now).retry_after_ms, 5000);
        assert_eq!(
            gate.request(7, now + REFRESH_COOLDOWN).unwrap().request_id,
            2
        );
        gate.clear();
        assert!(!gate.take(7));
        gate.begin(3);
        gate.finish(7, false, now);
        assert_eq!(gate.status(now).phase, Phase::Startup);
        assert!(gate.request(7, now).is_err());
        gate.finish(3, false, now);
        assert_eq!(gate.request(3, now).unwrap().request_id, 1);
    }
}
