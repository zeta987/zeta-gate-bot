//! Injectable wall clock for persisted timestamps and authentication expiry.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> SystemTime;

    fn unix_seconds(&self) -> i64 {
        let nanos = match self.now().duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_nanos() as i128,
            Err(error) => -(error.duration().as_nanos() as i128),
        };
        let seconds = nanos.div_euclid(1_000_000_000);
        seconds.clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

#[derive(Debug, Clone)]
pub struct TestClock {
    now: Arc<Mutex<SystemTime>>,
}

impl TestClock {
    pub fn new(now: SystemTime) -> Self {
        Self {
            now: Arc::new(Mutex::new(now)),
        }
    }

    pub fn set(&self, time: SystemTime) {
        *self.now.lock().expect("test clock poisoned") = time;
    }

    pub fn advance(&self, elapsed: Duration) {
        *self.now.lock().expect("test clock poisoned") += elapsed;
    }
}

impl Clock for TestClock {
    fn now(&self) -> SystemTime {
        *self.now.lock().expect("test clock poisoned")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clock_shares_updates_and_floors_fractional_seconds() {
        let clock = TestClock::new(UNIX_EPOCH - Duration::from_millis(1));
        let cloned = clock.clone();
        assert_eq!(clock.unix_seconds(), -1);
        cloned.advance(Duration::from_millis(1));
        assert_eq!(clock.now(), UNIX_EPOCH);
        clock.set(UNIX_EPOCH + Duration::from_millis(12_500));
        assert_eq!(cloned.unix_seconds(), 12);
    }
}
