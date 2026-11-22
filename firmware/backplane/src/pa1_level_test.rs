#![no_std]
#![no_main]

use embassy_stm32::gpio::{Level, Output, Speed};
use embassy_stm32::rcc::HsiSysDiv;
use embassy_time::Timer;
use panic_halt as _;

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    let mut config = embassy_stm32::Config::default();
    config.rcc.hsi.as_mut().unwrap().sys_div = HsiSysDiv::DIV2;
    let p = embassy_stm32::init(config);
    let _fan_1 = Output::new(p.PA2, Level::High, Speed::Low);
    let _fan_2 = Output::new(p.PA0, Level::High, Speed::Low);
    let mut din = Output::new(p.PA1, Level::Low, Speed::Low);
    loop {
        Timer::after_millis(500).await;
        din.toggle();
    }
}
