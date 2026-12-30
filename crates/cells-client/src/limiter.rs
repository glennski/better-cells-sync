use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

/// Token bucket in bytes per second. A rate of 0 means unlimited.
pub struct RateLimiter(Mutex<State>);

struct State {
    rate: u64,
    tokens: f64,
    last: Instant,
}

impl RateLimiter {
    pub fn new(rate: u64) -> Self {
        Self(Mutex::new(State {
            rate,
            tokens: 0.0,
            last: Instant::now(),
        }))
    }

    /// Applies to running transfers as well.
    pub fn set_rate(&self, rate: u64) {
        if let Ok(mut s) = self.0.lock() {
            s.rate = rate;
            s.tokens = 0.0;
            s.last = Instant::now();
        }
    }

    /// Waits until `bytes` may be transferred. The bucket may go negative by one chunk,
    /// so chunks larger than the burst size still pass.
    pub async fn acquire(&self, bytes: usize) {
        loop {
            let wait = {
                let Ok(mut s) = self.0.lock() else { return };
                if s.rate == 0 {
                    return;
                }
                let now = Instant::now();
                let burst = (s.rate as f64 / 4.0).max(64.0 * 1024.0);
                s.tokens = (s.tokens + now.duration_since(s.last).as_secs_f64() * s.rate as f64)
                    .min(burst);
                s.last = now;
                if s.tokens >= 0.0 {
                    s.tokens -= bytes as f64;
                    return;
                }
                Duration::from_secs_f64((-s.tokens / s.rate as f64).min(0.5))
            };
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn limits_throughput() {
        let limiter = RateLimiter::new(1_000_000);
        let start = Instant::now();
        for _ in 0..40 {
            limiter.acquire(100_000).await;
        }
        let elapsed = start.elapsed().as_secs_f64();
        assert!((3.5..4.5).contains(&elapsed), "{elapsed}");
    }
}
