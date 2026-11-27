//! Coalesce close gestures deferred behind a busy native activity lock.
use std::sync::atomic::{AtomicU64, Ordering};

pub struct Events {
    generation: AtomicU64,
    queued: AtomicU64,
}
impl Default for Events {
    fn default() -> Self {
        Self {
            generation: AtomicU64::new(1),
            queued: AtomicU64::new(0),
        }
    }
}
impl Events {
    pub fn queue(&self) -> Option<u64> {
        let generation = self.generation.load(Ordering::Acquire);
        self.queue_generation(generation)
    }
    fn queue_generation(&self, generation: u64) -> Option<u64> {
        let mut previous = self.queued.load(Ordering::Acquire);
        loop {
            if previous >= generation {
                return None;
            }
            match self.queued.compare_exchange(
                previous,
                generation,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(generation),
                Err(changed) => previous = changed,
            }
        }
    }
    pub fn current(&self, generation: u64) -> bool {
        self.generation.load(Ordering::Acquire) == generation
    }
    pub fn finish(&self, generation: u64) {
        let _ = self
            .queued
            .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire);
    }
    pub fn retire(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_busy_close_gestures_have_one_deferred_worker() {
        let e = Events::default();
        let generation = e.queue().unwrap();
        assert!(e.queue().is_none());
        assert!(e.current(generation));
        e.finish(generation);
        assert!(e.queue().is_some());
    }
    #[test]
    fn successful_cancellation_invalidates_an_old_deferred_close() {
        let e = Events::default();
        let old = e.queue().unwrap();
        e.retire();
        assert!(!e.current(old));
        assert!(e.queue().is_some());
    }
    #[test]
    fn old_worker_cannot_clear_a_new_close_gesture_after_cancel() {
        let e = Events::default();
        let old = e.queue().unwrap();
        e.retire();
        let new = e.queue().unwrap();
        e.finish(old);
        assert!(e.queue().is_none());
        e.finish(new);
        assert!(e.queue().is_some());
    }
    #[test]
    fn an_old_event_cannot_displace_a_new_generations_queued_worker() {
        let e = Events::default();
        let old = e.generation.load(Ordering::Acquire);
        e.retire();
        let current = e.queue().unwrap();
        assert!(e.queue_generation(old).is_none());
        e.finish(old);
        assert!(e.queue().is_none());
        assert!(e.current(current));
    }
}
