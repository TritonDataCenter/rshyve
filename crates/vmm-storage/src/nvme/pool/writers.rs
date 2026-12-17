// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Find the smallest useful number of concurrent writes for this store.
//! A slow syscall alone cannot distinguish disk waits from CPU contention.

use std::time::{Duration, Instant};

use super::ALL_WORKERS;

const LEVELS: [usize; 6] = [4, 8, 12, 16, 24, ALL_WORKERS];
pub(super) const MIN: usize = LEVELS[0];
pub(super) const SAMPLE: usize = 32;
const WINDOW: Duration = Duration::from_millis(100);
const IDLE: Duration = Duration::from_secs(1);
const HOLD: usize = 8;

#[derive(Clone, Copy)]
struct Reading {
    rate: u64,
    latency: u64,
}

struct Trial {
    previous: usize,
    baseline: Reading,
}

#[derive(Default)]
pub(super) struct Writers {
    level: usize,
    trial: Option<Trial>,
    hold: usize,
    probe_down: bool,
    start: Option<Instant>,
    last: Option<Instant>,
    samples: u64,
    busy: u64,
    latency: Duration,
}

impl Writers {
    /// One observation per SAMPLE successful writes. Called under the
    /// queue lock, with a timestamp taken after acquiring it.
    pub(super) fn sample(
        &mut self,
        now: Instant,
        latency: Duration,
        backlog: bool,
    ) -> usize {
        if self.last.is_some_and(|t| now.duration_since(t) >= IDLE) {
            *self = Self::default();
        }
        self.last = Some(now);
        let Some(start) = self.start else {
            self.start = Some(now);
            return MIN;
        };
        let elapsed = now.duration_since(start);
        self.samples += 1;
        self.busy += u64::from(backlog);
        self.latency = self.latency.saturating_add(latency);
        if elapsed >= WINDOW && self.samples >= 4 {
            let reading = Reading {
                rate: self.samples * SAMPLE as u64 * 1_000_000
                    / elapsed.as_micros() as u64,
                latency: (self.latency.as_nanos() / u128::from(self.samples))
                    as u64,
            };
            self.adjust(reading, self.busy * 2 >= self.samples);
            self.start = Some(now);
            self.samples = 0;
            self.busy = 0;
            self.latency = Duration::ZERO;
        }
        LEVELS[self.level]
    }

    fn adjust(&mut self, current: Reading, busy: bool) {
        if let Some(trial) = self.trial.take() {
            let before = trial.baseline;
            let up = self.level > trial.previous;
            // Require a material throughput gain to spend more workers.
            // A smaller pool may give up at most 5% of throughput.
            let useful = if up {
                current.rate * 100 >= before.rate * 110
            } else {
                current.rate * 100 >= before.rate * 95
            };
            if !useful || current.latency > before.latency.saturating_mul(2) {
                self.level = trial.previous;
                self.probe_down = up;
                self.hold = HOLD;
                return;
            }
            // Keep climbing while the store scales, or descending
            // while fewer writers do the same work.
            self.probe_down = !up;
            if self.level == 0 || self.level == LEVELS.len() - 1 {
                self.hold = HOLD;
                return;
            }
        }
        if self.hold > 0 {
            self.hold -= 1;
            return;
        }
        let top = LEVELS.len() - 1;
        let down = self.probe_down || !busy || self.level == top;
        if down && self.level == 0 {
            self.probe_down = false;
            return;
        }
        self.trial = Some(Trial {
            previous: self.level,
            baseline: current,
        });
        if down {
            self.level -= 1;
        } else {
            self.level += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(w: &mut Writers, rate: u64, latency: u64) -> usize {
        w.adjust(Reading { rate, latency }, true);
        LEVELS[w.level]
    }

    #[test]
    fn a_scaling_device_reaches_the_ceiling_then_checks_for_savings() {
        let mut w = Writers::default();
        for (i, &level) in LEVELS.iter().enumerate() {
            assert_eq!(LEVELS[w.level], level);
            window(&mut w, level as u64 * 5000, 200);
            assert_eq!(w.level, (i + 1).min(LEVELS.len() - 1));
        }
        for _ in 0..HOLD {
            assert_eq!(window(&mut w, 160000, 200), ALL_WORKERS);
        }
        assert_eq!(window(&mut w, 160000, 200), 24);
        assert_eq!(window(&mut w, 120000, 200), ALL_WORKERS);
    }

    #[test]
    fn reject_contention_and_probe_for_a_smaller_pool_after_holding() {
        let mut w = Writers::default();
        assert_eq!(window(&mut w, 100, 100), 8);
        assert_eq!(window(&mut w, 150, 120), 12);
        assert_eq!(window(&mut w, 155, 160), 8);
        for _ in 0..HOLD {
            assert_eq!(window(&mut w, 100, 100), 8);
        }
        assert_eq!(window(&mut w, 100, 100), 4);
        assert_eq!(window(&mut w, 95, 60), 4);
        assert!(w.trial.is_none());
    }

    #[test]
    fn a_large_latency_penalty_rejects_even_a_faster_trial() {
        let mut w = Writers::default();
        assert_eq!(window(&mut w, 100, 100), 8);
        assert_eq!(window(&mut w, 120, 210), 4);
    }

    #[test]
    fn require_backlog_and_enough_samples_and_forget_stale_history() {
        let mut w = Writers::default();
        let mut now = Instant::now();
        let slow = Duration::from_millis(3);
        assert_eq!(w.sample(now, slow, true), MIN);
        for _ in 0..8 {
            now += WINDOW / 4;
            assert_eq!(w.sample(now, slow, false), MIN);
        }
        for _ in 0..3 {
            now += WINDOW;
            assert_eq!(w.sample(now, slow, true), MIN);
        }
        now += WINDOW;
        assert_eq!(w.sample(now, slow, true), 8);
        assert_eq!(w.sample(now + IDLE, slow, true), MIN);
        assert!(w.trial.is_none());
    }
}
