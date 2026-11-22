#![no_std]
#![no_main]

use embassy_stm32::{
    bind_interrupts,
    can::{
        self, CanConfigurator, Frame,
        config::GlobalFilter,
        filter::{Action, FilterType, StandardFilter, StandardFilterSlot},
    },
    gpio::{Level, Output, Speed},
    peripherals,
    rcc::HsiSysDiv,
};
use embassy_time::Instant;
use embedded_can::StandardId;
use panic_halt as _;

bind_interrupts!(struct Irqs {
    FDCAN1_IT0 => can::IT0InterruptHandler<peripherals::FDCAN1>;
    FDCAN1_IT1 => can::IT1InterruptHandler<peripherals::FDCAN1>;
});

const fn source_hash(source: &[u8]) -> u32 {
    let mut hash = 0x811c9dc5u32;
    let mut i = 0;
    while i < source.len() {
        hash = (hash ^ source[i] as u32).wrapping_mul(0x01000193);
        i += 1;
    }
    hash
}

const BUILD: u32 = source_hash(include_bytes!("j7_can_test.rs"));

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    let mut cfg = embassy_stm32::Config::default();
    cfg.rcc.hsi.as_mut().unwrap().sys_div = HsiSysDiv::DIV2;
    let p = embassy_stm32::init(cfg);
    let _fan1 = Output::new(p.PA2, Level::High, Speed::Low);
    let _fan2 = Output::new(p.PA0, Level::High, Speed::Low);
    let mut cfg = CanConfigurator::new(p.FDCAN1, p.PB0, p.PB1, Irqs);
    cfg.set_bitrate(500_000);
    cfg.set_config(cfg.config().set_global_filter(GlobalFilter::reject_all()));
    let req = StandardId::new(0x671).unwrap();
    cfg.properties().set_standard_filter(
        StandardFilterSlot::_0,
        StandardFilter {
            filter: FilterType::DedicatedSingle(req),
            action: Action::StoreInFifo0,
        },
    );
    let mut bus = cfg.into_normal_mode();
    loop {
        let Ok(rx) = bus.read().await else { continue };
        let packet = &rx.frame;
        if packet.id() != &req.into() || packet.header().rtr() || packet.data().len() != 4 {
            continue;
        }
        let token = packet.data();
        let value = match token[0] {
            0 => BUILD,
            1 => Instant::now().as_millis() as u32,
            2 => u32::from_le_bytes([
                bus.properties().tx_error_count(),
                bus.properties().rx_error_count(),
                0,
                0,
            ]),
            _ => continue,
        };
        let mut response = [0; 8];
        response[..4].copy_from_slice(token);
        response[4..].copy_from_slice(&value.to_le_bytes());
        let frame = Frame::new_standard(0x672, &response).unwrap();
        bus.write(&frame).await;
    }
}
