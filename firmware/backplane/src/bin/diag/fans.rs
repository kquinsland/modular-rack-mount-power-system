//! Restore each fan's own settings when its bench override ends.
use backplane_firmware::fan_control::FanControl;
use embassy_stm32::{peripherals::TIM2, timer::simple_pwm::SimplePwm};
use embassy_time::Instant;
use pdcan_types::{FanCalibration, FanId};

use super::tach;

#[derive(Default)]
pub struct Fans {
    channels: [FanControl; 2],
    pub applied: [u8; 2],
    last_window: Option<u16>,
}

impl Fans {
    pub fn new_at_full_duty() -> Self {
        Self {
            applied: [100; 2],
            ..Self::default()
        }
    }

    pub fn resume(&mut self, target: [u8; 2], policies: [Option<FanCalibration>; 2]) {
        self.last_window = tach::latest().map(|window| window.sequence);
        let now = Instant::now().as_millis();
        for ((channel, target), policy) in self.channels.iter_mut().zip(target).zip(policies) {
            channel.resume(now, target, policy);
        }
    }

    pub fn set(&mut self, fan: FanId, duty: u8, policy: Option<FanCalibration>) {
        self.channels[fan.index()].set(Instant::now().as_millis(), duty, policy);
    }

    pub fn tick(&mut self, pwm: &mut SimplePwm<'_, TIM2>) {
        // Both headers use a single one-second sampler; a window must never count twice.
        let fresh = tach::latest().filter(|w| Some(w.sequence) != self.last_window);
        if let Some(w) = fresh {
            self.last_window = Some(w.sequence);
        }
        let usable =
            fresh.filter(|w| (900_000..=1_100_000).contains(&w.elapsed_us) && w.max_gap_us <= 5000);
        let now = Instant::now().as_millis();
        let next =
            core::array::from_fn(|i| self.channels[i].tick(now, usable.map(|w| w.edges[i] > 0)));
        self.drive(pwm, next);
    }

    pub fn drive(&mut self, pwm: &mut SimplePwm<'_, TIM2>, duty: [u8; 2]) {
        if duty != self.applied {
            pwm.ch3().set_duty_cycle_percent(duty[0]);
            pwm.ch1().set_duty_cycle_percent(duty[1]);
            self.applied = duty;
        }
    }

    pub fn feedback_fault(&self, fan: FanId) -> bool {
        self.channels[fan.index()].feedback_fault()
    }
}
