//! Connection-count policy driven by explicit monotonic elapsed time.

use std::time::Duration;

use serde::{Deserialize, Serialize};

const PERIOD: Duration = Duration::from_secs(2);
const COOLDOWN: Duration = Duration::from_secs(600);
const fn initial() -> usize {
    4
}
const fn maximum() -> usize {
    32
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdaptiveSettings {
    #[serde(default = "initial")]
    pub initial_connections: usize,
    #[serde(default = "maximum")]
    pub max_connections: usize,
    #[serde(default)]
    pub fixed: bool,
}

impl Default for AdaptiveSettings {
    fn default() -> Self {
        Self {
            initial_connections: initial(),
            max_connections: maximum(),
            fixed: false,
        }
    }
}

#[derive(Debug)]
pub struct ConnectionController {
    target: usize,
    maximum: usize,
    fixed: bool,
    last_sample: Duration,
    smoothed: Option<f64>,
    baseline: Option<f64>,
    low_gains: u8,
    best: Option<usize>,
    cooldown_until: Option<Duration>,
}

impl ConnectionController {
    pub fn new(settings: AdaptiveSettings) -> Self {
        let maximum = settings.max_connections.clamp(1, 32);
        Self {
            target: settings.initial_connections.clamp(1, maximum),
            maximum,
            fixed: settings.fixed,
            last_sample: Duration::ZERO,
            smoothed: None,
            baseline: None,
            low_gains: 0,
            best: None,
            cooldown_until: None,
        }
    }

    pub fn target(&self) -> usize {
        self.target
    }
    pub fn best_connections(&self) -> Option<usize> {
        self.best
    }

    pub fn impose_cap(&mut self, now: Duration, cap: usize, remaining: Duration) {
        if !self.fixed {
            self.target = self.target.min(cap.max(1));
            self.best = None;
            self.cooldown_until = Some(now.saturating_add(remaining));
            self.smoothed = None;
            self.baseline = None;
            self.low_gains = 0;
        }
    }

    /// `now` is elapsed monotonic time; samples within two seconds are ignored.
    pub fn observe(&mut self, now: Duration, bytes_per_second: u64) -> usize {
        if self.fixed || now.saturating_sub(self.last_sample) < PERIOD {
            return self.target;
        }
        self.last_sample = now;
        if let Some(until) = self.cooldown_until {
            if now < until {
                return self.target;
            }
            self.cooldown_until = None;
            self.smoothed = None;
            self.baseline = None;
            self.low_gains = 0;
        }
        if self.best.is_some() || bytes_per_second == 0 {
            return self.target;
        }
        let speed = bytes_per_second as f64;
        let smoothed = self
            .smoothed
            .map_or(speed, |previous| (previous + speed) / 2.0);
        self.smoothed = Some(smoothed);
        let gain = self.baseline.map(|baseline| smoothed / baseline - 1.0);
        if gain.is_none_or(|gain| gain >= 0.10) {
            self.baseline = Some(smoothed);
            self.low_gains = 0;
            if self.target < self.maximum {
                self.target = (self.target + 2).min(self.maximum);
            } else {
                self.best = Some(self.target);
            }
        } else if gain.is_some_and(|gain| gain < 0.05) {
            self.low_gains += 1;
            if self.low_gains >= 2 {
                self.best = Some(self.target);
            }
        } else {
            self.low_gains = 0;
        }
        self.target
    }

    /// Call for 429/503 or a refused/reset connection, not every HTTP error.
    pub fn congestion(&mut self, now: Duration) -> usize {
        if !self.fixed {
            self.target = (self.target / 2).max(1);
            self.best = None;
            self.cooldown_until = Some(now.saturating_add(COOLDOWN));
        }
        self.target
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_on_useful_gain_and_stops_after_two_flat_samples() {
        let mut controller = ConnectionController::new(AdaptiveSettings::default());
        assert_eq!(controller.observe(Duration::from_secs(1), 100), 4);
        assert_eq!(controller.observe(Duration::from_secs(2), 100), 6);
        assert_eq!(controller.observe(Duration::from_secs(4), 200), 8);
        assert_eq!(controller.observe(Duration::from_secs(6), 150), 8);
        assert_eq!(controller.observe(Duration::from_secs(8), 150), 8);
        assert_eq!(controller.best_connections(), Some(8));
        assert_eq!(controller.observe(Duration::from_secs(10), 500), 8);
    }

    #[test]
    fn congestion_halves_the_limit_and_holds_it_for_ten_minutes() {
        let mut controller = ConnectionController::new(AdaptiveSettings::default());
        assert_eq!(controller.congestion(Duration::from_secs(2)), 2);
        assert_eq!(controller.observe(Duration::from_secs(600), 100), 2);
        assert_eq!(controller.observe(Duration::from_secs(602), 100), 4);
        assert_eq!(controller.congestion(Duration::from_secs(604)), 2);
        assert_eq!(controller.congestion(Duration::from_secs(605)), 1);
        assert_eq!(controller.congestion(Duration::from_secs(606)), 1);
    }

    #[test]
    fn fixed_counts_do_not_adapt() {
        let mut controller = ConnectionController::new(AdaptiveSettings {
            initial_connections: 8,
            fixed: true,
            ..Default::default()
        });
        assert_eq!(controller.observe(Duration::from_secs(10), 500), 8);
        assert_eq!(controller.congestion(Duration::from_secs(12)), 8);
    }

    #[test]
    fn clamps_counts_and_ignores_empty_samples() {
        let mut controller = ConnectionController::new(AdaptiveSettings {
            initial_connections: 100,
            max_connections: 100,
            ..Default::default()
        });
        assert_eq!(controller.target(), 32);
        assert_eq!(controller.observe(Duration::from_secs(2), 0), 32);
        assert_eq!(controller.best_connections(), None);
        controller.observe(Duration::from_secs(4), 100);
        assert_eq!(controller.best_connections(), Some(32));
    }

    #[test]
    fn old_configuration_loads_with_defaults() {
        let settings: AdaptiveSettings =
            serde_json::from_str(r#"{"initial_connections":8}"#).unwrap();
        assert_eq!(settings.max_connections, 32);
        assert!(!settings.fixed);
        let download: crate::DownloadOptions = serde_json::from_str("{}").unwrap();
        assert_eq!(download.connections, 4);
        assert_eq!(download.min_split, 1024 * 1024);
        assert_eq!(download.max_retries, 5);
        assert_eq!(download.allocation, od_core::model::Allocation::Sparse);
        assert!(!download.durable_completion);
        assert!(!download.source_refreshed);
        assert!(!download.adaptive);
        assert_eq!(download.max_connections, 32);
    }
}
