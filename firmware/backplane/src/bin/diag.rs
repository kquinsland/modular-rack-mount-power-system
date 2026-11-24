#![no_std]
#![no_main]
#[path = "diag/sensor.rs"]
mod sensor;

use backplane_firmware::{
    CAN_DATA_BITRATE, CAN_NOMINAL_BITRATE, DESCRIPTOR, PARTITION_LAYOUT_VERSION,
};
use core::cell::RefCell;
use embassy_boot_stm32::{AlignedBuffer, BlockingFirmwareState, FirmwareUpdaterConfig, State};
use embassy_embedded_hal::adapter::BlockingAsync;
use embassy_stm32::{
    bind_interrupts,
    can::{
        self, CanConfigurator,
        config::GlobalFilter,
        filter::{
            Action, ExtendedFilter, ExtendedFilterSlot, FilterType, StandardFilter,
            StandardFilterSlot,
        },
        frame::{FdFrame, Header},
    },
    flash::Flash,
    gpio::{Level, Output, OutputOpenDrain, Speed},
    i2c::{self, I2c},
    peripherals,
    rcc::HsiSysDiv,
    wdg::IndependentWatchdog,
};
use embassy_sync::blocking_mutex::{Mutex, raw::NoopRawMutex};
use embassy_time::{Duration, Timer, with_timeout};
use panic_halt as _;
use pdcan_protocol::diag;
use pdcan_protocol::{ExtendedId, TemperatureTelemetry, WireFrame, encode_temperature};
use pdcan_types::{FirmwareVersion, ImageTarget, NodeId, UpdateError};

const NODE: u8 = 2;

bind_interrupts!(struct Irqs {
    FDCAN1_IT0 => can::IT0InterruptHandler<peripherals::FDCAN1>;
    FDCAN1_IT1 => can::IT1InterruptHandler<peripherals::FDCAN1>;
});

fn to_fd(frame: WireFrame) -> FdFrame {
    let id = embedded_can::ExtendedId::new(frame.id().get()).unwrap();
    FdFrame::new(
        Header::new_fd(id.into(), frame.payload().len() as u8, false, true),
        frame.payload(),
    )
    .unwrap()
}

#[embassy_executor::main]
async fn main(spawner: embassy_executor::Spawner) -> ! {
    let mut cfg = embassy_stm32::Config::default();
    cfg.rcc.hsi.as_mut().unwrap().sys_div = HsiSysDiv::DIV2;
    let p = embassy_stm32::init(cfg);
    let fan1 = Output::new(p.PA2, Level::High, Speed::Low);
    let fan2 = Output::new(p.PA0, Level::High, Speed::Low);
    let mut watchdog = IndependentWatchdog::new(p.IWDG, 2_000_000);
    watchdog.unleash();
    let mut cfg = CanConfigurator::new(p.FDCAN1, p.PB0, p.PB1, Irqs);
    cfg.set_bitrate(CAN_NOMINAL_BITRATE);
    cfg.set_fd_data_bitrate(CAN_DATA_BITRATE, false);
    cfg.set_config(cfg.config().set_global_filter(GlobalFilter::reject_all()));
    cfg.properties().set_extended_filter(
        ExtendedFilterSlot::_0,
        ExtendedFilter::accept_all_into_fifo0(),
    );
    let request_id = embedded_can::StandardId::new(diag::BACKPLANE_REQUEST_ID).unwrap();
    cfg.properties().set_standard_filter(
        StandardFilterSlot::_0,
        StandardFilter {
            filter: FilterType::DedicatedSingle(request_id),
            action: Action::StoreInFifo0,
        },
    );
    let mut bus = cfg.into_normal_mode();
    let flash = Mutex::<NoopRawMutex, _>::new(RefCell::new(
        Flash::new_blocking(p.FLASH)
            .into_blocking_regions()
            .bank1_region,
    ));
    let parts = FirmwareUpdaterConfig::from_linkerfile_blocking(&flash, &flash);
    let mut aligned = AlignedBuffer([0; 8]);
    let mut boot = BlockingFirmwareState::new(parts.state, aligned.as_mut());
    let state = boot.get_state();
    let mut writable = matches!(state, Ok(State::Boot | State::Revert));
    let mut cfg = i2c::Config::default();
    cfg.timeout = Duration::from_millis(30);
    let mut i2c = I2c::new_blocking(p.I2C2, p.PA7, p.PA6, cfg);
    if matches!(state, Ok(State::Swap)) {
        let mut id = [0; 2];
        let healthy = fan1.is_set_high()
            && fan2.is_set_high()
            && DESCRIPTOR.validate().is_ok()
            && matches!(
                bus.properties().bus_error_mode(),
                can::enums::BusErrorMode::ErrorActive
            )
            && i2c
                .blocking_write_read(pdcan_drivers::ina237::DEFAULT_ADDRESS, &[0x3e], &mut id)
                .is_ok()
            && id == 0x5449u16.to_be_bytes();
        if !healthy || boot.mark_booted().is_err() || !matches!(boot.get_state(), Ok(State::Boot)) {
            cortex_m::peripheral::SCB::sys_reset()
        }
        writable = true;
    }
    let ina = pdcan_drivers::ina237::Ina237::new(
        pdcan_drivers::ina237::DEFAULT_ADDRESS,
        backplane_firmware::INA237_CONFIG,
    );
    let mut ina_bus = BlockingAsync::new(&mut i2c);
    let mut ina_ready = false;
    let target = ImageTarget {
        role: DESCRIPTOR.role,
        carrier_profile: DESCRIPTOR.carrier_profile,
        hardware_revision: DESCRIPTOR.hardware_revision,
        partition_layout: PARTITION_LAYOUT_VERSION,
    };
    let version = FirmwareVersion {
        major: 0,
        minor: 1,
        patch: if cfg!(feature = "diag-loaded-update") {
            3
        } else if cfg!(feature = "diag-trial-image") {
            2
        } else {
            0
        },
    };
    let mut rx = pdcan_update_receiver::Receiver::new(
        parts.dfu,
        writable,
        NodeId::new(NODE).unwrap(),
        target,
        DESCRIPTOR.update_impact,
        version,
    );
    let timer = cortex_m::Peripherals::take().unwrap().SYST;
    let dq = OutputOpenDrain::new(p.PA15, Level::High, Speed::Low);
    spawner.spawn(sensor::sample(sensor::Bus::new(dq, timer)).unwrap());
    loop {
        watchdog.pet();
        if let Some(reading) = sensor::SAMPLE.try_take() {
            let f = encode_temperature(TemperatureTelemetry {
                node: NODE,
                reading,
            })
            .unwrap();
            let _ = with_timeout(Duration::from_millis(20), bus.write_fd(&to_fd(f))).await;
        }
        let Ok(Ok(packet)) = with_timeout(Duration::from_millis(100), bus.read_fd()).await else {
            continue;
        };
        let f = &packet.frame;
        if !f.header().fdcan() || !f.header().bit_rate_switching() || f.header().rtr() {
            continue;
        }
        if *f.id() == embedded_can::Id::Standard(request_id) {
            let data = f.data();
            if data.len() != 16
                || data[..2] != [diag::VERSION, diag::INA_SAMPLE]
                || data[10..] != [0; 6]
            {
                continue;
            }
            let mut reply = [0u8; 48];
            reply[..10].copy_from_slice(&data[..10]);
            let measurement = async {
                if !ina_ready {
                    ina.configure(&mut ina_bus).await?;
                    Timer::after_millis(100).await;
                }
                ina.read_measurement(&mut ina_bus).await
            }
            .await;
            ina_ready = measurement.is_ok();
            if let Ok(m) = measurement {
                let values = [
                    m.bus_voltage_mv as i32,
                    m.shunt_voltage_uv,
                    m.current_ma,
                    m.power_mw as i32,
                    i32::from(m.die_temperature_centi_c),
                    i32::from(m.diagnostic_flags),
                ];
                for (field, value) in reply[12..].chunks_exact_mut(4).zip(values) {
                    field.copy_from_slice(&value.to_le_bytes());
                }
            } else {
                reply[10] = 2;
            }
            let id = embedded_can::StandardId::new(diag::BACKPLANE_RESPONSE_ID).unwrap();
            let frame = FdFrame::new(Header::new_fd(id.into(), 48, false, true), &reply).unwrap();
            let _ = with_timeout(Duration::from_millis(20), bus.write_fd(&frame)).await;
            continue;
        }
        let embedded_can::Id::Extended(raw) = f.id() else {
            continue;
        };
        if let Some(reply) = rx.respond(ExtendedId::new(raw.as_raw()).unwrap(), f.data(), || {
            boot.mark_updated().map_err(|_| UpdateError::Storage)
        }) {
            let _ = with_timeout(Duration::from_millis(50), bus.write_fd(&to_fd(reply))).await;
            if rx.activating() {
                Timer::after_millis(50).await;
                cortex_m::peripheral::SCB::sys_reset()
            }
        }
    }
}
