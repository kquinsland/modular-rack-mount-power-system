//! Physical Rev 1.1 survey outputs. The hardware variant supplies the six
//! GPIOs configured open-drain and released high, in physical slot order.
use embassy_stm32::gpio::OutputOpenDrain;
use pdcan_protocol::slots::{BackplaneSurvey, SLOT_COUNT};

pub struct SlotSelectors<'d> {
    pins: [OutputOpenDrain<'d>; SLOT_COUNT as usize],
    selected: Option<u8>,
}

impl<'d> SlotSelectors<'d> {
    pub fn new(mut pins: [OutputOpenDrain<'d>; SLOT_COUNT as usize]) -> Self {
        for pin in &mut pins {
            pin.set_high();
        }
        Self {
            pins,
            selected: None,
        }
    }

    /// Apply after both receive and poll, before transmitting any resulting frame.
    pub fn apply(&mut self, survey: &BackplaneSurvey) {
        let next = survey.selected_slot();
        if self.selected == next {
            return;
        }
        if let Some(previous) = self.selected {
            self.pins[usize::from(previous - 1)].set_high();
        }
        if let Some(slot) = next {
            self.pins[usize::from(slot - 1)].set_low();
        }
        self.selected = next;
    }
}
