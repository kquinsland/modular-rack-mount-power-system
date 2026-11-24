#![no_std]
#![no_main]

use carrier_firmware::{CAN_DATA_BITRATE, CAN_NOMINAL_BITRATE};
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

const STARTUP_PROFILE: pdcan_drivers::sw3538::FixedPdoPlan = pdcan_drivers::sw3538::FixedPdoPlan {
    pd_enabled: true,
    enabled_voltage_bits: 8,
    current_5v_10ma: 300,
    current_9v_10ma: 0,
    current_12v_10ma: 0,
    current_15v_10ma: 0,
    current_20v_10ma: 500,
};

// The isolated bench has one carrier, provisionally addressed as node 1.
#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    let mut cfg = embassy_stm32::Config::default();
    cfg.rcc.hsi.as_mut().unwrap().sys_div = HsiSysDiv::DIV2;
    let p = embassy_stm32::init(cfg);
    #[cfg(feature = "carrier-warm-update")]
    let initial_level = {
        use embassy_stm32::pac::{
            GPIOB,
            gpio::vals::{Moder, Odr},
        };
        if GPIOB.moder().read().moder(3) == Moder::OUTPUT && GPIOB.odr().read().odr(3) == Odr::HIGH
        {
            Level::High
        } else {
            Level::Low
        }
    };
    #[cfg(not(feature = "carrier-warm-update"))]
    let initial_level = Level::Low;
    let mut enable = Output::new(p.PB3, initial_level, Speed::Low);
    #[cfg(feature = "diag-confirm-trial")]
    let mut watchdog = {
        let mut watchdog = embassy_stm32::wdg::IndependentWatchdog::new(p.IWDG, 2_000_000);
        watchdog.unleash();
        watchdog.pet();
        watchdog
    };
    let regions = embassy_stm32::flash::Flash::new_blocking(p.FLASH).into_blocking_regions();
    let flash = embassy_sync::blocking_mutex::Mutex::<
        embassy_sync::blocking_mutex::raw::NoopRawMutex,
        _,
    >::new(core::cell::RefCell::new(regions.bank1_region));
    let partitions =
        embassy_boot_stm32::FirmwareUpdaterConfig::from_linkerfile_blocking(&flash, &flash);
    let mut aligned = embassy_boot_stm32::AlignedBuffer([0; 8]);
    let mut boot =
        embassy_boot_stm32::BlockingFirmwareState::new(partitions.state, aligned.as_mut());
    let boot_state = boot.get_state();
    let writable = matches!(
        boot_state,
        Ok(embassy_boot_stm32::State::Boot | embassy_boot_stm32::State::Revert)
    );
    let mut config = i2c::Config::default();
    config.timeout = Duration::from_millis(20);
    let mut i2c = i2c::I2c::new(p.I2C1, p.PB6, p.PB7, p.DMA1_CH1, p.DMA1_CH2, Irqs, config);
    let mut module = Sw3538::assuming_base_bank(DEFAULT_ADDRESS);
    let ina = pdcan_drivers::ina237::Ina237::new(
        pdcan_drivers::ina237::DEFAULT_ADDRESS,
        carrier_firmware::INA237_CONFIG,
    );
    let mut vin_adc_ready = false;
    let mut ina_ready = false;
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
    cfg.properties().set_extended_filter(
        ExtendedFilterSlot::_0,
        ExtendedFilter::accept_all_into_fifo0(),
    );
    let mut bus = cfg.into_normal_mode();
    #[cfg(feature = "diag-confirm-trial")]
    let writable = if matches!(boot_state, Ok(embassy_boot_stm32::State::Swap)) {
        // Validate the inherited enable state without disturbing the PD contract.
        let mut manufacturer = [0; 2];
        let uid = embassy_stm32::uid::uid();
        let healthy = enable.is_set_high() == (initial_level == Level::High)
            && uid != [0; 12]
            && uid != [0xff; 12]
            && carrier_firmware::DESCRIPTOR.validate().is_ok()
            && matches!(
                bus.properties().bus_error_mode(),
                can::enums::BusErrorMode::ErrorActive
            )
            && i2c
                .write_read(
                    pdcan_drivers::ina237::DEFAULT_ADDRESS,
                    &[0x3e],
                    &mut manufacturer,
                )
                .await
                .is_ok()
            && manufacturer == 0x5449u16.to_be_bytes()
            && ina.configure(&mut i2c).await.is_ok()
            && ina.read_measurement(&mut i2c).await.is_ok();
        if !healthy
            || boot.mark_booted().is_err()
            || !matches!(boot.get_state(), Ok(embassy_boot_stm32::State::Boot))
        {
            cortex_m::peripheral::SCB::sys_reset();
        }
        true
    } else {
        writable
    };
    let mut updater = carrier_firmware::update::receiver(partitions.dfu, writable);
    loop {
        #[cfg(feature = "diag-confirm-trial")]
        let received = {
            watchdog.pet();
            let Ok(result) =
                embassy_time::with_timeout(Duration::from_millis(250), bus.read_fd()).await
            else {
                continue;
            };
            result
        };
        #[cfg(not(feature = "diag-confirm-trial"))]
        let received = bus.read_fd().await;
        let Ok(rx) = received else {
            continue;
        };
        let packet = &rx.frame;
        if let embedded_can::Id::Extended(id) = packet.id() {
            if packet.header().fdcan()
                && packet.header().bit_rate_switching()
                && !packet.header().rtr()
            {
                if let Ok(id) = pdcan_protocol::ExtendedId::new(id.as_raw())
                    && let Some(frame) = updater.respond(id, packet.data(), || {
                        #[cfg(not(feature = "carrier-warm-update"))]
                        enable.set_low();
                        boot.mark_updated()
                            .map_err(|_| pdcan_types::UpdateError::Storage)
                    })
                    && let Some(id) = embedded_can::ExtendedId::new(frame.id().get())
                    && let Ok(reply) = FdFrame::new(
                        Header::new_fd(id.into(), frame.payload().len() as u8, false, true),
                        frame.payload(),
                    )
                {
                    bus.write_fd(&reply).await;
                    if updater.activating() {
                        // Bound ACK drain even when the host disconnects mid-activation.
                        embassy_time::Timer::after_millis(50).await;
                        #[cfg(feature = "carrier-warm-update")]
                        if enable.is_set_high() {
                            // Clear sticky causes before publishing a one-shot update request.
                            embassy_stm32::pac::RCC.csr2().modify(|r| r.set_rmvf(true));
                            carrier_power_handoff::request();
                        }
                        cortex_m::peripheral::SCB::sys_reset();
                    }
                }
            }
            continue;
        }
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
        if !classic && matches!(request[1], diag::INA_SAMPLE | diag::MODULE_SAMPLE) {
            use pdcan_drivers::sw3538::AdcChannel::*;
            let mut response = [0u8; 48];
            response[..10].copy_from_slice(&request[..10]);
            response[11] = u8::from(enable.is_set_high());
            let mut fields = [0i32; 6];
            let result = async {
                if request[1] == diag::INA_SAMPLE {
                    if !ina_ready {
                        ina.configure(&mut i2c).await.map_err(|_| 2u8)?;
                        embassy_time::Timer::after_millis(100).await;
                        ina_ready = true;
                    }
                    let m = ina.read_measurement(&mut i2c).await.map_err(|_| 2u8)?;
                    fields = [
                        m.bus_voltage_mv as i32,
                        m.shunt_voltage_uv,
                        m.current_ma,
                        m.power_mw as i32,
                        i32::from(m.die_temperature_centi_c),
                        i32::from(m.diagnostic_flags),
                    ];
                } else {
                    if enable.is_set_low() {
                        return Err(1u8);
                    }
                    if !vin_adc_ready {
                        if !module
                            .enable_input_voltage_adc(&mut i2c)
                            .await
                            .map_err(|_| 2u8)?
                        {
                            return Err(4u8);
                        }
                        embassy_time::Timer::after_millis(100).await;
                        vin_adc_ready = true;
                    }
                    for (field, channel) in fields.iter_mut().zip([
                        InputVoltage,
                        OutputVoltage,
                        Port1Current,
                        Port2Current,
                    ]) {
                        *field = module
                            .read_adc(&mut i2c, channel)
                            .await
                            .map_err(|_| 2u8)?
                            .value() as i32;
                    }
                }
                Ok(())
            }
            .await;
            response[10] = result.err().unwrap_or(0);
            for (chunk, value) in response[12..].chunks_exact_mut(4).zip(fields) {
                chunk.copy_from_slice(&value.to_le_bytes());
            }
            let reply = StandardId::new(diag::RESPONSE_ID).unwrap();
            bus.write_fd(
                &FdFrame::new(
                    Header::new_fd(
                        reply.into(),
                        48,
                        false,
                        packet.header().bit_rate_switching(),
                    ),
                    &response,
                )
                .unwrap(),
            )
            .await;
            continue;
        }
        let response = match last {
            Some((previous, response)) if previous == *request => response,
            _ => {
                let mut response = *request;
                response[10] = match request[1] {
                    diag::STATUS => 0,
                    diag::ON => {
                        if enable.is_set_high() {
                            0
                        } else {
                            original = None;
                            vin_adc_ready = false;
                            module = Sw3538::assuming_base_bank(DEFAULT_ADDRESS);
                            enable.set_high();
                            let until = embassy_time::Instant::now() + Duration::from_millis(600);
                            let result = async {
                                // Poll a base-bank identity register while the module starts.
                                loop {
                                    if module.read_identity(&mut i2c).await.is_ok() {
                                        break;
                                    }
                                    if embassy_time::Instant::now() >= until {
                                        return Err(2u8);
                                    }
                                    module = Sw3538::assuming_base_bank(DEFAULT_ADDRESS);
                                    embassy_time::Timer::after_millis(1).await;
                                }
                                module
                                    .apply_fixed_pdo_plan(&mut i2c, STARTUP_PROFILE)
                                    .await
                                    .map_err(|_| 2u8)?;
                                let r = module.pdo_settings(&mut i2c).await.map_err(|_| 2u8)?;
                                if r[0] & 3 != 3
                                    || r[1] & 0xa0 != 0x20
                                    || r[2] != 125
                                    || r[3] >> 6 != 0
                                    || module.voltage_options(&mut i2c).await.map_err(|_| 2u8)? != 8
                                {
                                    return Err(4u8);
                                }
                                module
                                    .send_source_capabilities(&mut i2c)
                                    .await
                                    .map_err(|_| 2u8)
                            }
                            .await;
                            if result.is_err() {
                                enable.set_low();
                            }
                            result.err().unwrap_or(0)
                        }
                    }
                    diag::OFF => {
                        vin_adc_ready = false;
                        enable.set_low();
                        0
                    }
                    _ if enable.is_set_low() => 1,
                    diag::PDO_SETTINGS | diag::PDO_100W | diag::PDO_100W_UNMARKED => {
                        let result = async {
                            let settings = module.pdo_settings(&mut i2c).await.map_err(|_| 2u8)?;
                            if request[1] != diag::PDO_SETTINGS {
                                if settings[0] & 2 == 0 {
                                    return Err(6u8);
                                }
                                module
                                    .apply_fixed_pdo_plan(&mut i2c, STARTUP_PROFILE)
                                    .await
                                    .map_err(|_| 2u8)?;
                                module
                                    .send_source_capabilities(&mut i2c)
                                    .await
                                    .map_err(|_| 2u8)?;
                            }
                            if request[1] == diag::PDO_100W_UNMARKED {
                                let regs = module.pdo_settings(&mut i2c).await.map_err(|_| 2u8)?;
                                if regs[1] & 0xa0 != 0x20
                                    || regs[2] != 125
                                    || regs[3] >> 6 != 0
                                    || module.voltage_options(&mut i2c).await.map_err(|_| 2u8)? != 8
                                {
                                    return Err(4u8);
                                }
                                module
                                    .ignore_marker_for_advertisement(&mut i2c)
                                    .await
                                    .map_err(|_| 2u8)?;
                            }
                            response[12..16].copy_from_slice(
                                &module.pdo_settings(&mut i2c).await.map_err(|_| 2u8)?,
                            );
                            Ok(())
                        }
                        .await;
                        result.err().unwrap_or(0)
                    }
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
