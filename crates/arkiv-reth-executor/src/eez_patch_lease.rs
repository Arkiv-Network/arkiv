use super::StageError;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LEASE_DURATION: Duration = Duration::from_secs(120);

#[derive(Debug)]
struct ActiveLease<T> {
    id: [u8; 32],
    input: T,
    deadline: Instant,
}

#[derive(Debug)]
pub(super) struct PatchLeaseSlot<T> {
    boot: [u8; 24],
    next_id: u64,
    active: Option<ActiveLease<T>>,
}

impl<T> Default for PatchLeaseSlot<T> {
    fn default() -> Self {
        let started_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mut boot = [0; 24];
        boot[..16].copy_from_slice(&started_at.to_be_bytes());
        boot[16..20].copy_from_slice(&std::process::id().to_be_bytes());
        Self {
            boot,
            next_id: 0,
            active: None,
        }
    }
}

impl<T> PatchLeaseSlot<T> {
    pub(super) fn acquire(&mut self, input: T, now: Instant) -> Result<[u8; 32], StageError> {
        if self.current(now).is_some() {
            return Err(StageError::Busy);
        }
        let mut id = [0; 32];
        id[..24].copy_from_slice(&self.boot);
        id[24..].copy_from_slice(&self.next_id.to_be_bytes());
        self.next_id = self.next_id.checked_add(1).ok_or(StageError::Unavailable)?;
        self.active = Some(ActiveLease {
            id,
            input,
            deadline: now + LEASE_DURATION,
        });
        Ok(id)
    }

    pub(super) fn release(&mut self, id: [u8; 32]) -> bool {
        if self.active.as_ref().is_some_and(|active| active.id == id) {
            self.active = None;
            return true;
        }
        false
    }

    pub(super) fn current(&self, now: Instant) -> Option<&T> {
        self.active
            .as_ref()
            .filter(|active| now < active.deadline)
            .map(|active| &active.input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier, Mutex};

    #[test]
    fn only_one_concurrent_request_acquires_the_slot() {
        let slot = Arc::new(Mutex::new(PatchLeaseSlot::default()));
        let start = Barrier::new(2);
        let now = Instant::now();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                start.wait();
                slot.lock().unwrap().acquire(1, now)
            });
            let second = scope.spawn(|| {
                start.wait();
                slot.lock().unwrap().acquire(2, now)
            });
            let accepted = first.join().unwrap().is_ok() as u8;
            let accepted = accepted + second.join().unwrap().is_ok() as u8;
            assert_eq!(accepted, 1);
        });
    }

    #[test]
    fn releasing_a_lease_allows_the_same_input_to_retry() {
        let now = Instant::now();
        let mut slot = PatchLeaseSlot::default();
        let old = slot.acquire(1, now).unwrap();
        assert!(slot.release(old));
        let new = slot.acquire(1, now).unwrap();
        assert_ne!(old, new);
        assert!(!slot.release(old));
        assert_eq!(slot.current(now), Some(&1));
    }

    #[test]
    fn an_interrupted_driver_can_retry_when_its_lease_expires() {
        let now = Instant::now();
        let mut slot = PatchLeaseSlot::default();
        let old = slot.acquire(1, now).unwrap();
        assert_eq!(slot.acquire(2, now), Err(StageError::Busy));
        let expired = now + LEASE_DURATION;
        assert_eq!(slot.current(expired), None);
        let new = slot.acquire(2, expired).unwrap();
        assert_ne!(old, new);
        assert!(!slot.release(old));
        assert_eq!(slot.current(expired), Some(&2));
    }
}
