#![no_std]
#![no_main]

use embassy_stm32::gpio::{Level, Output, Speed};
use embassy_time::Timer;
use panic_halt as _;

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    let p = embassy_stm32::init(Default::default());
    let mut enable = Output::new(p.PB3, Level::Low, Speed::Low);
    Timer::after_secs(1).await;
    enable.set_high();
    Timer::after_millis(250).await;
    enable.set_low();
    loop {
        cortex_m::asm::wfi();
    }
}
