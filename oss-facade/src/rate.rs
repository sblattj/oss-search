use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;

#[derive(Clone)]
pub struct RateLimiter {
    permits: Arc<Semaphore>,
    /// A used permit comes back after this long.
    back_after: Option<Duration>,
}

impl RateLimiter {
    /// One request at a time, evenly spaced.
    pub fn new(max_per_interval: u32, interval: Duration) -> Self {
        let spacing = interval / max_per_interval.max(1);
        let permits = Arc::new(Semaphore::new(0));
        tokio::spawn({
            let permits = Arc::clone(&permits);
            async move {
                let mut ticker = tokio::time::interval(spacing);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    ticker.tick().await;
                    if permits.available_permits() < 1 {
                        permits.add_permits(1);
                    }
                }
            }
        });
        Self { permits, back_after: None }
    }

    /// At most `max` requests in any `interval`, without spacing them: the
    /// first ones go out at once.
    pub fn burst(max: u32, interval: Duration) -> Self {
        Self { permits: Arc::new(Semaphore::new(max as usize)), back_after: Some(interval) }
    }

    pub fn uncapped() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(i32::MAX as usize)),
            back_after: None,
        }
    }

    pub async fn acquire(&self) {
        if let Ok(permit) = self.permits.acquire().await {
            permit.forget();
            if let Some(interval) = self.back_after {
                let permits = Arc::clone(&self.permits);
                tokio::spawn(async move {
                    tokio::time::sleep(interval).await;
                    permits.add_permits(1);
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn spaces_permits_evenly() {
        let limiter = RateLimiter::new(1, Duration::from_secs(2));
        let start = Instant::now();
        for _ in 0..5 {
            limiter.acquire().await;
        }
        assert_eq!(start.elapsed(), Duration::from_secs(8));
    }

    #[tokio::test(start_paused = true)]
    async fn burst_goes_out_at_once_and_never_exceeds_any_window() {
        let limiter = RateLimiter::burst(10, Duration::from_secs(60));
        let start = Instant::now();
        let mut grants = Vec::new();
        for i in 0..25 {
            limiter.acquire().await;
            grants.push(start.elapsed());
            if i == 4 {
                tokio::time::sleep(Duration::from_secs(20)).await;
            }
        }
        assert_eq!(grants[4], Duration::ZERO);
        assert_eq!(grants[9], Duration::from_secs(20));
        for ten_later in grants.windows(11) {
            assert!(ten_later[10] - ten_later[0] >= Duration::from_secs(60), "{grants:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ten_per_minute_allows_exactly_ten_in_first_window() {
        let limiter = RateLimiter::new(10, Duration::from_secs(60));
        let start = Instant::now();
        let mut grants = Vec::new();
        for _ in 0..15 {
            limiter.acquire().await;
            grants.push(start.elapsed());
        }
        assert_eq!(
            grants.iter().filter(|t| **t < Duration::from_secs(60)).count(),
            10
        );
        assert!(grants[9] < Duration::from_secs(60));
        assert!(grants[10] >= Duration::from_secs(60));
    }
}
