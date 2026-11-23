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
use embassy_stm32::{dma, i2c};
use embassy_time::Duration;
use embedded_can::StandardId;
use panic_halt as _;
use pdcan_drivers::sw3538::{DEFAULT_ADDRESS, Sw3538};
use pdcan_protocol::diag;

bind_interrupts!(struct Irqs {
    I2C1 => i2c::EventInterruptHandler<peripherals::I2C1>, i2c::ErrorInterruptHandler<peripherals::I2C1>;
    DMA1_CHANNEL1 => dma::InterruptHandler<peripherals::DMA1_CH1>;
    DMA1_CHANNEL2_3 => dma::InterruptHandler<peripherals::DMA1_CH2>;
    FDCAN1_IT0 => can::IT0InterruptHandler<peripherals::FDCAN1>;
    FDCAN1_IT1 => can::IT1InterruptHandler<peripherals::FDCAN1>;
});

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    let mut cfg = embassy_stm32::Config::default();
    cfg.rcc.hsi.as_mut().unwrap().sys_div = HsiSysDiv::DIV2;
    let p = embassy_stm32::init(cfg);
    let mut enable = Output::new(p.PB3, Level::Low, Speed::Low);
    let mut config = i2c::Config::default();
    config.timeout = Duration::from_millis(20);
    let mut i2c = i2c::I2c::new(p.I2C1, p.PB6, p.PB7, p.DMA1_CH1, p.DMA1_CH2, Irqs, config);
    let mut module = Sw3538::assuming_base_bank(DEFAULT_ADDRESS);
    let mut original = None;
    let mut last = None;
    let mut cfg = CanConfigurator::new(p.FDCAN1, p.PB0, p.PB1, Irqs);
    cfg.set_bitrate(CAN_NOMINAL_BITRATE);
    cfg.set_fd_data_bitrate(CAN_DATA_BITRATE, false);
    cfg.set_config(cfg.config().set_global_filter(GlobalFilter::reject_all()));
    let req = StandardId::new(diag::REQUEST_ID).unwrap();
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
        let classic = !packet.header().fdcan();
        let request = if classic {
            diag::expand_classic_request(packet.data())
        } else {
            packet.data().try_into().ok()
        };
        let Some(ref request) = request else {
            continue;
        };
        if request[0] != diag::VERSION || request[10..] != [0; 6] {
            continue;
        }
        let response = match last {
            Some((previous, response)) if previous == *request => response,
            _ => {
                let mut response = *request;
                response[10] = match request[1] {
                    diag::STATUS => 0,
                    diag::ON => {
                        enable.set_high();
                        0
                    }
                    diag::OFF => {
                        enable.set_low();
                        0
                    }
                    _ if enable.is_set_low() => 1,
                    diag::IDENTITY => match module.read_identity(&mut i2c).await {
                        Ok(id) => {
                            response[12] = id.chip_version;
                            response[13] = id.system_max_power_w;
                            0
                        }
                        Err(_) => 2,
                    },
                    diag::MODULE_STATUS => match module.read_status(&mut i2c).await {
                        Ok(status) => {
                            response[12] = status.protocol;
                            response[13] = status.pd_revision;
                            response[14] = u8::from(status.port_1_online);
                            response[15] = u8::from(status.buck_enabled);
                            0
                        }
                        Err(_) => 2,
                    },
                    diag::FIVE_VOLTS | diag::RESTORE => {
                        let result = async {
                            if original.is_none() && request[1] == diag::FIVE_VOLTS {
                                original =
                                    Some(module.voltage_options(&mut i2c).await.map_err(|_| 2u8)?);
                            }
                            let saved = original.ok_or(3u8)?;
                            let options = if request[1] == diag::RESTORE {
                                saved
                            } else {
                                saved & !0x0f
                            };
                            module
                                .advertise_voltage_options(&mut i2c, options)
                                .await
                                .map_err(|_| 2u8)?;
                            response[12] =
                                module.voltage_options(&mut i2c).await.map_err(|_| 2u8)?;
                            if response[12] != options {
                                return Err(4u8);
                            }
                            if request[1] == diag::RESTORE {
                                original = None;
                            }
                            Ok(())
                        }
                        .await;
                        result.err().unwrap_or(0)
                    }
                    _ => 5,
                };
                response[11] = u8::from(enable.is_set_high());
                last = Some((*request, response));
                response
            }
        };
        let reply = StandardId::new(diag::RESPONSE_ID).unwrap();
        if classic {
            let frame = FdFrame::new(
                Header::new(reply.into(), 8, false),
                &diag::classic_response(&response),
            )
            .unwrap();
            bus.write_fd(&frame).await;
            continue;
        }
        let header = Header::new_fd(
            reply.into(),
            16,
            false,
            packet.header().bit_rate_switching(),
        );
        bus.write_fd(&FdFrame::new(header, &response).unwrap())
            .await;
    }
}
