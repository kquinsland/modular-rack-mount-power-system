//! Autonomous control of one Rev A fan. Times are monotonic milliseconds.
//! One feedback sample represents a distinct, usable one-second tach window.

use pdcan_types::FanCalibration;

const STARTUP_GRACE_MS: u64 = 15_000;
const FEEDBACK_TIMEOUT_MS: u64 = 3_000;
const RECOVERY_WINDOWS: u8 = 3;

pub struct FanControl {
    target: u8,
    policy: Option<FanCalibration>,
    boost_until_ms: u64,
    feedback_due_ms: u64,
    feedback_fault: bool,
    hold_at_max: bool,
    good_windows: u8,
}

impl Default for FanControl {
    fn default() -> Self {
        Self {
            target: 100,
            policy: None,
            boost_until_ms: 0,
            feedback_due_ms: 0,
            feedback_fault: false,
            hold_at_max: false,
            good_windows: 0,
        }
    }
}

impl FanControl {
    /// Resume after boot or release of a manual override, when the fan may be stopped.
    pub fn resume(&mut self, now_ms: u64, target: u8, policy: Option<FanCalibration>) {
        *self = Self::default();
        let Some(policy) = policy else {
            self.target = target.min(100);
            return;
        };
        // An acknowledged emergency or watchdog can leave a full-speed target above the
        // normal ceiling. Only a target inside the saved envelope resumes calibrated operation.
        if !policy.valid() || !(policy.min_percent..=policy.max_percent).contains(&target) {
            return;
        }
        self.target = target;
        self.policy = Some(policy);
        let boost_ms = u64::from(policy.boost_seconds) * 1000;
        self.boost_until_ms = now_ms.saturating_add(boost_ms);
        self.feedback_due_ms =
            now_ms.saturating_add(STARTUP_GRACE_MS.max(boost_ms + FEEDBACK_TIMEOUT_MS));
    }

    /// Ordinary duty changes on a running channel preserve its startup and feedback timers.
    pub fn set(&mut self, now_ms: u64, target: u8, policy: Option<FanCalibration>) {
        if let Some(config) = policy
            && self.policy == policy
            && (config.min_percent..=config.max_percent).contains(&target)
        {
            self.target = target;
            if !self.feedback_fault {
                self.hold_at_max = false;
            }
        } else {
            self.resume(now_ms, target, policy);
        }
    }

    /// Return the PWM duty to apply. Pass `None` between windows and for invalid samples.
    /// An observed edge extends the deadline. Missing samples and edge-free windows do not.
    pub fn tick(&mut self, now_ms: u64, feedback: Option<bool>) -> u8 {
        let Some(policy) = self.policy else {
            return self.target;
        };
        if now_ms >= self.feedback_due_ms {
            self.feedback_fault = true;
            self.hold_at_max = true;
            self.good_windows = 0;
        }
        if let Some(has_edges) = feedback {
            if has_edges {
                self.feedback_due_ms = self
                    .feedback_due_ms
                    .max(now_ms.saturating_add(FEEDBACK_TIMEOUT_MS));
                if self.feedback_fault {
                    self.good_windows += 1;
                    if self.good_windows == RECOVERY_WINDOWS {
                        self.feedback_fault = false;
                    }
                }
            } else {
                self.good_windows = 0;
            }
        }
        // Keep the recovery duty until an explicit set/resume. A marginal fan can otherwise
        // repeatedly regain tach at max, drop to its target, and lose tach again.
        if self.hold_at_max {
            policy.max_percent
        } else if now_ms < self.boost_until_ms {
            self.target.max(policy.start_percent)
        } else {
            self.target
        }
    }

    pub fn feedback_fault(&self) -> bool {
        self.feedback_fault
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> FanCalibration {
        FanCalibration {
            min_percent: 50,
            max_percent: 85,
            running_floor_percent: 45,
            start_percent: 92,
            boost_seconds: 2,
            pulses_per_rev: 2,
            full_speed_decihz: 600,
        }
    }

    #[test]
    fn bounded_boost_and_running_duty_changes() {
        let config = Some(policy());
        let mut fan = FanControl::default();
        fan.resume(500, 60, config);
        assert_eq!(fan.tick(500, None), 92);
        fan.set(1000, 75, config);
        assert_eq!(fan.tick(2499, None), 92);
        assert_eq!(fan.tick(2500, Some(true)), 75);
        fan.set(3000, 80, config);
        assert_eq!(fan.tick(3000, None), 80);
        fan.resume(5000, 60, config);
        assert_eq!(fan.tick(5000, None), 92);
    }

    #[test]
    fn full_speed_override_and_uncalibrated_duties_ignore_tach() {
        let mut fan = FanControl::default();
        for (config, target, expected) in [
            (Some(policy()), 100, 100),
            (Some(policy()), 10, 100),
            (None, 0, 0),
            (None, 65, 65),
        ] {
            fan.resume(0, target, config);
            assert_eq!(fan.tick(30_000, Some(false)), expected);
            assert!(!fan.feedback_fault());
        }
    }

    #[test]
    fn startup_grace_covers_the_boost_and_three_more_seconds() {
        let mut fan = FanControl::default();
        let mut config = policy();
        config.boost_seconds = 20;
        fan.resume(0, 60, Some(config));
        assert_eq!(fan.tick(19_999, Some(false)), 92);
        assert_eq!(fan.tick(20_000, Some(false)), 60);
        assert_eq!(fan.tick(22_999, None), 60);
        assert_eq!(fan.tick(23_000, None), 85);
        assert!(fan.feedback_fault());
    }

    #[test]
    fn missing_or_quiet_tach_raises_only_the_affected_fan_to_its_ceiling() {
        let mut channels = [FanControl::default(), FanControl::default()];
        let mut config = policy();
        config.start_percent = 48;
        config.boost_seconds = 0;
        let config = Some(config);
        for fan in &mut channels {
            fan.resume(0, 55, config);
            assert_eq!(fan.tick(0, None), 55);
        }
        for second in 1..20 {
            assert_eq!(channels[0].tick(second * 1000, Some(true)), 55);
            channels[1].tick(second * 1000, Some(false));
        }
        assert!(!channels[0].feedback_fault());
        assert!(channels[1].feedback_fault());
        assert_eq!(channels[1].tick(20_000, None), 85);

        let fan = &mut channels[0];
        assert_eq!(fan.tick(21_999, None), 55);
        assert_eq!(fan.tick(22_000, None), 85);
        assert!(fan.feedback_fault());
        fan.set(22_100, 70, config);
        assert_eq!(fan.tick(22_100, None), 85);
        for second in 23..=24 {
            assert_eq!(fan.tick(second * 1000, Some(true)), 85);
            assert!(fan.feedback_fault());
        }
        // A quiet window interrupts recovery. Three subsequent reports clear the live
        // fault; ordinary ticking never cycles back to the marginal duty.
        fan.tick(25_000, Some(false));
        for second in 26..=28 {
            assert_eq!(fan.tick(second * 1000, Some(true)), 85);
        }
        assert!(!fan.feedback_fault());
        fan.set(28_100, 70, config);
        assert_eq!(fan.tick(28_100, None), 70);
    }
}
