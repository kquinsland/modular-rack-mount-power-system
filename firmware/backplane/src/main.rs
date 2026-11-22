#![no_std]
#![no_main]

use core::{cell::RefCell, hint::black_box};

use embassy_boot_stm32::{AlignedBuffer, BlockingFirmwareUpdater, FirmwareUpdaterConfig};
use embassy_stm32::flash::Flash;
use embassy_stm32::gpio::{Level, Output, OutputType, Speed};
use embassy_stm32::rcc::HsiSysDiv;
use embassy_stm32::time::Hertz;
use embassy_stm32::timer::{
    Channel,
    low_level::CountingMode,
    simple_pwm::{PwmPin, SimplePwm},
};
use embassy_stm32::{bind_interrupts, dma, peripherals::DMA1_CH1};
use embassy_sync::blocking_mutex::{Mutex, raw::NoopRawMutex};
use embassy_time::Timer;
use panic_halt as _;

bind_interrupts!(struct LedIrqs {
    DMA1_CHANNEL1 => dma::InterruptHandler<DMA1_CH1>;
});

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
    let led_pin = PwmPin::new(peripherals.PA1, OutputType::PushPull);
    let mut led = SimplePwm::new(
        peripherals.TIM2,
        None,
        Some(led_pin),
        None,
        None,
        Hertz(750_000),
        CountingMode::EdgeAlignedUp,
    );
    let mut led_dma = peripherals.DMA1_CH1;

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
    // LED1 consumes the first GRB word and forwards the second (0xAAAAAA)
    // on DOUT for the scope. At 24 MHz, 8/16 ticks give 333/667 ns highs.
    let mut frame = [8u32; 49];
    frame[24..48]
        .iter_mut()
        .step_by(2)
        .for_each(|bit| *bit = 16);
    frame[48] = 0; // Keep DIN low between frames.
    let mut lit = true;
    loop {
        frame[2] = if lit { 16 } else { 8 }; // Green byte 0x20 or 0x00.
        led.waveform_up(led_dma.reborrow(), LedIrqs, Channel::Ch2, &frame)
            .await;
        lit = !lit;
        Timer::after_millis(500).await;
    }
}
