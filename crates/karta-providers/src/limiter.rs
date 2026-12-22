//! Simple async token bucket.

use std::time::Duration;

use tokio::time::Instant;

use tokio::sync::Mutex;

pub struct RateLimiter {
    state: Mutex<State>,
    capacity: f64,
    per_sec: f64,
}

struct State {
    tokens: f64,
    last: Instant,
}

impl RateLimiter {
    pub fn per_minute(n: u32) -> Self {
        let n = n.max(1) as f64;
        Self {
            state: Mutex::new(State {
                tokens: n,
                last: Instant::now(),
            }),
            capacity: n,
            per_sec: n / 60.0,
        }
    }

    /// Wait until a token is available, then take it.
    pub async fn acquire(&self) {
        loop {
            let wait = {
                let mut s = self.state.lock().await;
                let now = Instant::now();
                s.tokens = (s.tokens + now.duration_since(s.last).as_secs_f64() * self.per_sec)
                    .min(self.capacity);
                s.last = now;
                if s.tokens >= 1.0 {
                    s.tokens -= 1.0;
                    return;
                }
                Duration::from_secs_f64((1.0 - s.tokens) / self.per_sec)
            };
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn blocks_when_empty() {
        let l = RateLimiter::per_minute(2);
        l.acquire().await;
        l.acquire().await;
        let start = tokio::time::Instant::now();
        l.acquire().await;
        assert!(start.elapsed() >= Duration::from_secs(29));
    }
}
