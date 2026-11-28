#![no_std]
#![no_main]
#[path = "../../../bench/can_rate.rs"]
mod trial;
use embassy_stm32::{
    can::CanConfigurator,
    gpio::{Level, Output, Speed},
    wdg::IndependentWatchdog,
};
use panic_halt as _;

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    let p = embassy_stm32::init(trial::clocks());
    let _mod1 = Output::new(p.PB3, Level::Low, Speed::Low);
    let dog = IndependentWatchdog::new(p.IWDG, 2_000_000);
    let can = CanConfigurator::new(p.FDCAN1, p.PB0, p.PB1, trial::Irqs);
    trial::run(can, dog, 0x5b2).await
}
