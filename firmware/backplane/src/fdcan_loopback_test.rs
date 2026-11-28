#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU32, Ordering::SeqCst};
use embassy_stm32::can::{
    self, CanConfigurator,
    config::GlobalFilter,
    filter::{Action, ExtendedFilter, ExtendedFilterSlot, FilterType},
    frame::{FdFrame, Header},
};
use embassy_stm32::gpio::{Level, Output, Speed};
use embassy_stm32::{bind_interrupts, peripherals, rcc::HsiSysDiv};
use embassy_time::{Duration, with_timeout};
use embedded_can::ExtendedId;
use panic_halt as _;

bind_interrupts!(struct Irqs {
    FDCAN1_IT0 => can::IT0InterruptHandler<peripherals::FDCAN1>;
    FDCAN1_IT1 => can::IT1InterruptHandler<peripherals::FDCAN1>;
});

// State, matched frame count, TX error count, RX error count. Final state is written last.
static LOOPBACK_STATUS: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    let status = core::hint::black_box(&LOOPBACK_STATUS);
    status[0].store(1, SeqCst);
    let mut config = embassy_stm32::Config::default();
    config.rcc.hsi.as_mut().unwrap().sys_div = HsiSysDiv::DIV2;
    let p = embassy_stm32::init(config);
    let _fan1 = Output::new(p.PA2, Level::High, Speed::Low);
    let _fan2 = Output::new(p.PA0, Level::High, Speed::Low);
    let mut config = CanConfigurator::new(p.FDCAN1, p.PB0, p.PB1, Irqs);
    config.set_bitrate(500_000);
    config.set_fd_data_bitrate(2_000_000, false);
    config.set_config(
        config
            .config()
            .set_global_filter(GlobalFilter::reject_all()),
    );
    let id = ExtendedId::new(0x1234567).unwrap();
    config.properties().set_extended_filter(
        ExtendedFilterSlot::_0,
        ExtendedFilter {
            filter: FilterType::DedicatedSingle(id),
            action: Action::StoreInFifo0,
        },
    );
    let mut can = config.into_internal_loopback_mode();
    status[0].store(2, SeqCst);
    let timeout = Duration::from_millis(100);
    let mut result = 3;
    for sequence in 0..64u8 {
        let data: [u8; 32] = core::array::from_fn(|i| sequence.wrapping_add(i as u8 * 7));
        let frame = FdFrame::new(Header::new_fd(id.into(), 32, false, true), &data).unwrap();
        match with_timeout(timeout, can.write_fd(&frame)).await {
            Err(_) => {
                result = 4;
                break;
            }
            Ok(Some(_)) => {
                result = 5;
                break;
            }
            Ok(None) => {}
        }
        match with_timeout(timeout, can.read_fd()).await {
            Err(_) => {
                result = 6;
                break;
            }
            Ok(Err(_)) => {
                result = 7;
                break;
            }
            Ok(Ok(rx)) => {
                let h = rx.frame.header();
                if h.id() != frame.id()
                    || h.len() != 32
                    || h.rtr()
                    || !h.fdcan()
                    || !h.bit_rate_switching()
                    || rx.frame.data() != data
                {
                    result = 8;
                    break;
                }
            }
        }
        status[1].store(u32::from(sequence) + 1, SeqCst);
    }
    status[2].store(can.properties().tx_error_count().into(), SeqCst);
    status[3].store(can.properties().rx_error_count().into(), SeqCst);
    status[0].store(result, SeqCst);
    loop {
        cortex_m::asm::wfi();
    }
}
