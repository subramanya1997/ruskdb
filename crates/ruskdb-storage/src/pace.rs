//! Holding back what would take the network from others.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use tokio::time::Instant;

/// Lets a number of bytes pass per second, or all of them, and counts how
/// long it has made others wait.
#[derive(Debug, Default)]
pub struct Pace {
    per_second: Option<u64>,
    /// When what was let through so far has had its time.
    free_at: std::sync::Mutex<Option<Instant>>,
    waited_ns: AtomicU64,
}

impl Pace {
    /// Without a limit if there is none, or if it is zero.
    pub fn new(per_second: Option<u64>) -> Self {
        Self { per_second: per_second.filter(|limit| *limit > 0), ..Self::default() }
    }

    pub fn waited(&self) -> Duration {
        Duration::from_nanos(self.waited_ns.load(Relaxed))
    }

    /// Returns when it is the turn of these bytes.
    pub async fn take(&self, bytes: u64) {
        let Some(per_second) = self.per_second else { return };
        let wait = {
            let mut free_at = self.free_at.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let turn = free_at.map_or(now, |free_at| free_at.max(now));
            *free_at = Some(turn + Duration::from_secs_f64(bytes as f64 / per_second as f64));
            turn - now
        };
        if !wait.is_zero() {
            self.waited_ns.fetch_add(u64::try_from(wait.as_nanos()).unwrap_or(u64::MAX), Relaxed);
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn bytes_wait_for_their_turn() {
        let started = Instant::now();
        let none = Pace::new(Some(0));
        none.take(u64::MAX).await;
        assert_eq!((started.elapsed(), none.waited()), (Duration::ZERO, Duration::ZERO));
        let pace = Pace::new(Some(1000));
        for _ in 0..5 {
            pace.take(500).await;
        }
        // The first need not wait, whoever comes next waits for them all.
        assert_eq!(started.elapsed().as_millis(), 2000);
        assert_eq!(pace.waited().as_millis(), 2000);
        tokio::time::sleep(Duration::from_secs(60)).await;
        let later = Instant::now();
        pace.take(1).await;
        assert_eq!(later.elapsed(), Duration::ZERO);
    }
}
