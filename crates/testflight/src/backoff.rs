//! Bounded exponential backoff with jitter for Apple polling (spec §deployment).

use std::time::Duration;

#[derive(Clone, Debug)]
pub struct BackoffPolicy {
    pub initial: Duration,
    pub max: Duration,
    pub factor: u32,
    /// Fraction (0.0-1.0) of each delay that is randomized away.
    pub jitter: f64,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(15),
            max: Duration::from_secs(120),
            factor: 2,
            jitter: 0.25,
        }
    }
}

#[derive(Debug)]
pub struct Backoff {
    policy: BackoffPolicy,
    attempt: u32,
}

impl Backoff {
    pub fn new(policy: BackoffPolicy) -> Self {
        Self { policy, attempt: 0 }
    }

    /// Next delay: `initial * factor^n`, capped at `max`, minus up to `jitter`.
    pub fn next_delay(&mut self) -> Duration {
        self.next_delay_with(random_unit())
    }

    /// Deterministic variant; `r` in `[0, 1)` selects the jitter amount.
    pub fn next_delay_with(&mut self, r: f64) -> Duration {
        let mult = u128::from(self.policy.factor.max(1)).saturating_pow(self.attempt.min(30));
        let raw = self.policy.initial.as_millis().saturating_mul(mult);
        let capped = raw.min(self.policy.max.as_millis());
        self.attempt = self.attempt.saturating_add(1);
        let jitter = self.policy.jitter.clamp(0.0, 1.0) * r.clamp(0.0, 1.0);
        let ms = (capped as f64 * (1.0 - jitter)) as u64;
        Duration::from_millis(ms)
    }

    /// Restart from the initial delay (progress was observed).
    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

fn random_unit() -> f64 {
    let mut b = [0u8; 4];
    if getrandom::fill(&mut b).is_err() {
        return 0.5;
    }
    f64::from(u32::from_le_bytes(b)) / f64::from(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> BackoffPolicy {
        BackoffPolicy {
            initial: Duration::from_secs(10),
            max: Duration::from_secs(60),
            factor: 2,
            jitter: 0.5,
        }
    }

    #[test]
    fn grows_exponentially_then_caps() {
        let mut b = Backoff::new(policy());
        let d: Vec<u64> = (0..6).map(|_| b.next_delay_with(0.0).as_secs()).collect();
        assert_eq!(d, [10, 20, 40, 60, 60, 60]);
    }

    #[test]
    fn jitter_only_shortens_within_bounds() {
        let mut b = Backoff::new(policy());
        assert_eq!(b.next_delay_with(1.0), Duration::from_secs(5));
        for _ in 0..50 {
            let d = Backoff::new(policy()).next_delay();
            assert!(d >= Duration::from_secs(5) && d <= Duration::from_secs(10));
        }
    }

    #[test]
    fn reset_restarts_the_sequence() {
        let mut b = Backoff::new(policy());
        b.next_delay_with(0.0);
        b.next_delay_with(0.0);
        b.reset();
        assert_eq!(b.next_delay_with(0.0), Duration::from_secs(10));
    }
}
