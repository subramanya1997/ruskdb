//! Not doing more than so many documents a second.

use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::watch;
use tokio::time::Instant;

/// The longest wait between two pages, whatever that makes of the speed.
const LONGEST: Duration = Duration::from_secs(3600);

pub(super) struct Throttle {
    /// Documents per second; infinite if there is no limit.
    speed: watch::Sender<f32>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    waited: Duration,
    until: Option<Instant>,
}

impl Throttle {
    pub fn new(per_second: f32) -> Self {
        Self { speed: watch::Sender::new(per_second), state: Mutex::default() }
    }

    pub fn speed(&self) -> f32 {
        *self.speed.borrow()
    }

    pub fn set(&self, per_second: f32) {
        self.speed.send_replace(per_second);
    }

    pub fn is_on(&self) -> bool {
        self.speed().is_finite()
    }

    /// How long it has waited, and how much longer it is going to.
    pub fn waits(&self) -> (Duration, Duration) {
        let state = self.state.lock();
        let left = state.until.map(|until| until.saturating_duration_since(Instant::now()));
        (state.waited, left.unwrap_or_default())
    }

    /// Waits until as much time has passed since `begun` as this many
    /// documents are to take. Going faster shortens that at once; going
    /// slower counts from the next time.
    pub async fn wait(&self, docs: usize, begun: Instant) {
        let mut speed = self.speed.subscribe();
        let end = |per_second: f32| {
            let seconds = docs as f64 / f64::from(per_second);
            begun + Duration::try_from_secs_f64(seconds).unwrap_or(LONGEST).min(LONGEST)
        };
        let since = Instant::now();
        let mut until = end(*speed.borrow_and_update());
        while until > Instant::now() {
            self.state.lock().until = Some(until);
            tokio::select! {
                () = tokio::time::sleep_until(until) => {}
                _ = speed.changed() => until = until.min(end(*speed.borrow_and_update())),
            }
        }
        let mut state = self.state.lock();
        state.until = None;
        state.waited += since.elapsed();
    }

    /// What is to be done if the wait is given up.
    pub fn stop(&self) {
        self.state.lock().until = None;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn waits_as_long_as_documents_are_to_take() {
        let throttle = Throttle::new(10.0);
        let begun = Instant::now();
        tokio::time::advance(Duration::from_secs(1)).await;
        throttle.wait(30, begun).await;
        assert!((begun.elapsed().as_secs_f64() - 3.0).abs() < 0.1);
        assert!((throttle.waits().0.as_secs_f64() - 2.0).abs() < 0.1);
        // It has taken longer than it had to.
        throttle.wait(5, begun).await;
        assert!((begun.elapsed().as_secs_f64() - 3.0).abs() < 0.1);
        throttle.set(f32::INFINITY);
        throttle.wait(1_000_000, Instant::now()).await;
        assert!(!throttle.is_on() && begun.elapsed().as_secs() == 3);
    }

    #[tokio::test(start_paused = true)]
    async fn going_faster_counts_at_once_and_slower_later() {
        let throttle = Arc::new(Throttle::new(0.000_01));
        let begun = Instant::now();
        let waiting = tokio::spawn({
            let throttle = throttle.clone();
            async move { throttle.wait(10, begun).await }
        });
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(throttle.waits().1.as_secs(), 3595);
        throttle.set(1.0);
        tokio::time::sleep(Duration::from_secs(1)).await;
        throttle.set(0.1);
        waiting.await.unwrap();
        assert_eq!(begun.elapsed().as_secs(), 10);
    }
}
