#![no_std]
#![no_main]

use core::{cell::RefCell, hint::black_box};

use embassy_boot_stm32::{AlignedBuffer, BlockingFirmwareUpdater, FirmwareUpdaterConfig};
use embassy_stm32::flash::Flash;
use embassy_stm32::gpio::{Level, Output, Speed};
use embassy_stm32::rcc::HsiSysDiv;
use embassy_sync::blocking_mutex::{Mutex, raw::NoopRawMutex};
use panic_halt as _;

#[embassy_executor::main]
async fn main(spawner: embassy_executor::Spawner) -> ! {
    let _ = spawner;
    let mut config = embassy_stm32::Config::default();
    config.rcc.hsi.as_mut().unwrap().sys_div = HsiSysDiv::DIV2;
    let peripherals = embassy_stm32::init(config);

    // The finalized board uses active-high supply PWM. Start both 3-wire fan
    // channels at the safe full-on state before initializing the wider system.
    let _fan_1 = Output::new(peripherals.PA2, Level::High, Speed::Low);
    let _fan_2 = Output::new(peripherals.PA0, Level::High, Speed::Low);
    // Leave PA1 undriven on Rev A. The fitted LED loads the data pin.

    let regions = Flash::new_blocking(peripherals.FLASH).into_blocking_regions();
    let flash = Mutex::<NoopRawMutex, _>::new(RefCell::new(regions.bank1_region));
    let updater_config = FirmwareUpdaterConfig::from_linkerfile_blocking(&flash, &flash);
    let mut state_buffer = AlignedBuffer([0; 8]);
    let mut firmware_updater = BlockingFirmwareUpdater::new(updater_config, state_buffer.as_mut());
    let boot_state = firmware_updater
        .get_state()
        .expect("Embassy Boot state partition must be readable");
    black_box(boot_state);

    // Do not mark a trial image booted yet. Confirmation belongs after the CAN,
    // watchdog, configuration, and critical peripheral health gates are live.
    core::future::pending().await
}
