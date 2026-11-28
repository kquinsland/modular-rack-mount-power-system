//! PB8 and PA8 share EXTI line 8. Sample both logic levels on the same clock.
use core::cell::Cell;
use embassy_stm32::gpio::Input;
use embassy_sync::blocking_mutex::{Mutex, raw::ThreadModeRawMutex};
use embassy_time::{Instant, Timer};

#[derive(Clone, Copy)]
pub struct Window {
    pub sequence: u16,
    pub elapsed_us: u32,
    pub edges: [u32; 2],
    pub max_gap_us: u32,
}

static LAST: Mutex<ThreadModeRawMutex, Cell<Option<Window>>> = Mutex::new(Cell::new(None));

pub fn latest() -> Option<Window> {
    LAST.lock(Cell::get)
}

#[embassy_executor::task]
pub async fn sample(j9: Input<'static>, j11: Input<'static>) {
    let mut high = [j9.is_high(), j11.is_high()];
    let mut start = Instant::now();
    let mut last = start;
    let mut edges = [0; 2];
    let mut gap = 0;
    let mut sequence = 0u16;
    loop {
        Timer::after_micros(500).await;
        let values = [j9.is_high(), j11.is_high()];
        let now = Instant::now();
        gap = gap.max((now - last).as_micros());
        last = now;
        for i in 0..2 {
            edges[i] += u32::from(values[i] && !high[i]);
        }
        high = values;
        let elapsed = (now - start).as_micros();
        if elapsed >= 1_000_000 {
            LAST.lock(|cell| {
                cell.set(Some(Window {
                    sequence,
                    elapsed_us: u32::try_from(elapsed).unwrap_or(u32::MAX),
                    edges,
                    max_gap_us: u32::try_from(gap).unwrap_or(u32::MAX),
                }));
            });
            start = now;
            edges = [0; 2];
            gap = 0;
            sequence = sequence.wrapping_add(1);
        }
    }
}
