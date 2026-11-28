//! Temporary Rev A bench image. A reset returns to the confirmed carrier image.
#![no_std]
#![no_main]

use carrier_firmware::{CAN_DATA_BITRATE, CAN_NOMINAL_BITRATE};
use embassy_stm32::{
    bind_interrupts,
    can::{
        self, CanConfigurator,
        config::GlobalFilter,
        frame::{FdFrame, Header},
    },
    gpio::{Input, Level, Output, Pull, Speed},
    peripherals,
    rcc::HsiSysDiv,
    wdg::IndependentWatchdog,
};
use embassy_time::{Duration, Instant, Timer, with_timeout};
use panic_halt as _;

bind_interrupts!(struct Irqs {
    FDCAN1_IT0 => can::IT0InterruptHandler<peripherals::FDCAN1>;
    FDCAN1_IT1 => can::IT1InterruptHandler<peripherals::FDCAN1>;
});

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    let mut cfg = embassy_stm32::Config::default();
    cfg.rcc.hsi.as_mut().unwrap().sys_div = HsiSysDiv::DIV2;
    let p = embassy_stm32::init(cfg);
    let enable = Output::new(p.PB3, Level::Low, Speed::Low);
    let button = Input::new(p.PC15, Pull::None);
    let mut dog = IndependentWatchdog::new(p.IWDG, 2_000_000);
    dog.unleash();
    let mut can = CanConfigurator::new(p.FDCAN1, p.PB0, p.PB1, Irqs);
    can.set_bitrate(CAN_NOMINAL_BITRATE);
    can.set_fd_data_bitrate(CAN_DATA_BITRATE, false);
    can.set_config(can.config().set_global_filter(GlobalFilter::reject_all()));
    let mut can = can.into_normal_mode();
    let id = embedded_can::StandardId::new(0x5b8).unwrap();
    let mut data = [0; 20];
    data[..2].copy_from_slice(b"B1");
    data[8..].copy_from_slice(&embassy_stm32::uid::uid());
    let deadline = Instant::now() + Duration::from_secs(300);
    let mut sequence = 0u32;
    while Instant::now() < deadline {
        dog.pet();
        data[2] = u8::from(button.is_low());
        data[3] = u8::from(enable.is_set_high());
        data[4..8].copy_from_slice(&sequence.to_le_bytes());
        let frame = FdFrame::new(Header::new_fd(id.into(), 20, false, true), &data).unwrap();
        let _ = with_timeout(Duration::from_millis(25), can.write_fd(&frame)).await;
        sequence += 1;
        Timer::after_millis(100).await;
    }
    cortex_m::peripheral::SCB::sys_reset()
}
