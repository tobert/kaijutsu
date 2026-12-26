//! Comfort gate for agent-driven XR scene changes (adapted from `beyondsky`).
//!
//! Enforces a minimum interval between agent batches and a wearer-controlled
//! `calm` hold. Wearer-initiated inputs bypass this gate; read-only queries
//! always pass so an agent waiting on a hold can still inspect state.

/// Minimum seconds between one agent change batch and the next.
pub const MIN_GAP_SECS: f64 = 2.0;
pub const CALM_SECS_DEFAULT: f64 = 60.0;
pub const CALM_SECS_RANGE: (f64, f64) = (5.0, 600.0);

#[derive(Debug, Default)]
pub struct AgentGate {
    last_change: Option<f64>,
    hold_until: f64,
    batch_open: bool,
}

impl AgentGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn calm(&mut self, now: f64, secs: f64) {
        let clamped = secs.clamp(CALM_SECS_RANGE.0, CALM_SECS_RANGE.1);
        self.hold_until = now + clamped;
    }

    pub fn resume(&mut self) {
        self.hold_until = 0.0;
    }

    pub fn held_for(&self, now: f64) -> f64 {
        (self.hold_until - now).max(0.0)
    }

    pub fn begin_batch(&mut self) {
        self.batch_open = false;
    }

    /// Check whether a non-scene overlay message is allowed right now.
    pub fn check_message(&self, now: f64) -> Result<(), String> {
        let held = self.held_for(now);
        if held > 0.0 {
            return Err(format!(
                "paused by calm for {held:.0} more seconds; wait or resume before sending overlays"
            ));
        }
        Ok(())
    }

    /// Check whether a line in the active agent batch may run.
    pub fn check(&mut self, now: f64, query: bool) -> Result<(), String> {
        if query {
            return Ok(());
        }
        let held = self.held_for(now);
        if held > 0.0 {
            return Err(format!(
                "paused by calm for {held:.0} more seconds; wait until calm ends or the wearer resumes"
            ));
        }
        if self.batch_open {
            return Ok(());
        }
        if let Some(last) = self.last_change {
            let elapsed = now - last;
            let wait = MIN_GAP_SECS - elapsed;
            if wait > 0.0 {
                return Err(format!(
                    "change interval is {MIN_GAP_SECS} s (last change {elapsed:.1} s ago); wait {wait:.1} s or batch related updates together"
                ));
            }
        }
        self.last_change = Some(now);
        self.batch_open = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_gap_batches_and_calm_hold() {
        let mut gate = AgentGate::new();
        gate.begin_batch();
        assert!(gate.check(10.0, false).is_ok());
        assert!(gate.check(10.0, false).is_ok(), "same batch counts once");

        gate.begin_batch();
        assert!(gate.check(10.5, false).is_err());
        assert!(gate.check(10.5, true).is_ok(), "queries bypass gap");
        assert!(gate.check_message(10.5).is_ok(), "messages do not wait on gap");

        gate.begin_batch();
        assert!(gate.check(12.0, false).is_ok(), "refusal did not reset clock");

        gate.calm(12.1, 30.0);
        assert!(gate.check(12.2, false).is_err(), "calm interrupts open batch");
        assert!(gate.check(12.2, true).is_ok(), "queries bypass calm");
        assert!(gate.check_message(12.2).is_err(), "calm pauses overlays");

        gate.resume();
        gate.begin_batch();
        assert!(gate.check(14.5, false).is_ok());
    }
}
