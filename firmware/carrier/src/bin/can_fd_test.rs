#![no_std]
#![no_main]

use carrier_firmware::{CAN_DATA_BITRATE, CAN_NOMINAL_BITRATE};
use embassy_stm32::{
    bind_interrupts,
    can::{
        self, CanConfigurator,
        config::GlobalFilter,
        filter::{Action, FilterType, StandardFilter, StandardFilterSlot},
        frame::{FdFrame, Header},
    },
    gpio::{Level, Output, Speed},
    peripherals,
    rcc::HsiSysDiv,
};
use embedded_can::StandardId;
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
    let _enable = Output::new(p.PB3, Level::Low, Speed::Low);
    let mut cfg = CanConfigurator::new(p.FDCAN1, p.PB0, p.PB1, Irqs);
    cfg.set_bitrate(CAN_NOMINAL_BITRATE);
    cfg.set_fd_data_bitrate(CAN_DATA_BITRATE, false);
    cfg.set_config(cfg.config().set_global_filter(GlobalFilter::reject_all()));
    let req = StandardId::new(0x673).unwrap();
    cfg.properties().set_standard_filter(
        StandardFilterSlot::_0,
        StandardFilter {
            filter: FilterType::DedicatedSingle(req),
            action: Action::StoreInFifo0,
        },
    );
    let mut bus = cfg.into_normal_mode();
    loop {
        let Ok(rx) = bus.read_fd().await else {
            continue;
        };
        let packet = &rx.frame;
        if packet.id() != &req.into() || packet.header().rtr() {
            continue;
        }
        let reply = StandardId::new(0x674).unwrap();
        let header = match (packet.header().fdcan(), packet.data().len()) {
            (false, 8) => Header::new(reply.into(), 8, false),
            (true, 16) => Header::new_fd(
                reply.into(),
                16,
                false,
                packet.header().bit_rate_switching(),
            ),
            _ => continue,
        };
        let response = FdFrame::new(header, packet.data()).unwrap();
        bus.write_fd(&response).await;
    }
}
