//! Time sources. The core never reads the wall clock; it is driven by a [`Clock`].
//!
//! Real-time front-ends implement [`Clock`] over a monotonic OS clock or the audio device
//! clock; tests and simulations use [`VirtualClock`] so that every scenario is replayable.

/// A monotonic microsecond clock.
pub trait Clock {
    /// Current time in microseconds since an arbitrary epoch. Must never go backwards.
    fn now_us(&self) -> u64;
}

/// A manually advanced clock for deterministic tests and simulations.
#[derive(Debug, Clone, Default)]
pub struct VirtualClock {
    now_us: u64,
}

impl VirtualClock {
    /// Creates a clock starting at `start_us`.
    pub const fn new(start_us: u64) -> Self {
        Self { now_us: start_us }
    }

    /// Advances the clock by `delta_us`.
    pub fn advance_us(&mut self, delta_us: u64) {
        self.now_us = self.now_us.saturating_add(delta_us);
    }

    /// Moves the clock to `t_us`; ignored if `t_us` is in the past (monotonicity).
    pub fn advance_to(&mut self, t_us: u64) {
        self.now_us = self.now_us.max(t_us);
    }
}

impl Clock for VirtualClock {
    fn now_us(&self) -> u64 {
        self.now_us
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_clock_is_monotonic() {
        let mut c = VirtualClock::new(100);
        c.advance_us(20_000);
        assert_eq!(c.now_us(), 20_100);
        c.advance_to(50);
        assert_eq!(c.now_us(), 20_100);
        c.advance_to(40_000);
        assert_eq!(c.now_us(), 40_000);
    }
}
