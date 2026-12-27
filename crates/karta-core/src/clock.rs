//! The time, as agents and their memory see it.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use chrono::{DateTime, Local, TimeZone};

/// The system's time, unless it was set: `karta eval` replays months of chats.
#[derive(Debug, Clone, Default)]
pub struct Clock(Option<Arc<AtomicI64>>);

impl Clock {
    /// Stands still at `ts`, in seconds since 1970.
    pub fn fixed(ts: i64) -> Self {
        Self(Some(Arc::new(AtomicI64::new(ts))))
    }

    /// For all clones too. The system's time can't be set.
    pub fn set(&self, ts: i64) {
        if let Some(t) = &self.0 {
            t.store(ts, Ordering::SeqCst);
        }
    }

    pub fn now(&self) -> DateTime<Local> {
        let set = self.0.as_ref().map(|t| t.load(Ordering::SeqCst));
        set.and_then(|ts| Local.timestamp_opt(ts, 0).single()).unwrap_or_else(Local::now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_can_be_set() {
        let c = Clock::fixed(1_000);
        let clone = c.clone();
        assert_eq!(clone.now().timestamp(), 1_000);
        c.set(2_000);
        assert_eq!(clone.now().timestamp(), 2_000, "clones follow");

        let real = chrono::Local::now().timestamp();
        assert!((Clock::default().now().timestamp() - real).abs() <= 2);
    }
}
