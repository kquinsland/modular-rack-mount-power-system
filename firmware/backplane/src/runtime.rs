#[cfg(feature = "deploy")]
#[path = "runtime/block_handoff.rs"]
mod block_handoff;
#[cfg(feature = "persistent-settings")]
#[path = "bin/diag/fans.rs"]
mod fans;
#[cfg(feature = "deploy")]
#[path = "runtime/routing.rs"]
mod routing;
#[path = "bin/diag/sensor.rs"]
mod sensor;
#[path = "bin/diag/tach.rs"]
mod tach;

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
    gpio::{Input, Level, OutputOpenDrain, OutputType, Pull, Speed},
    i2c::{self, I2c},
    peripherals,
    rcc::HsiSysDiv,
    time::Hertz,
    timer::{
        low_level::CountingMode,
        simple_pwm::{PwmPin, SimplePwm},
    },
    wdg::IndependentWatchdog,
};
use embassy_sync::blocking_mutex::{Mutex, raw::NoopRawMutex};
use embassy_time::{Duration, Timer, with_timeout};
use panic_halt as _;
use pdcan_protocol::diag;
use pdcan_protocol::{ExtendedId, TemperatureTelemetry, WireFrame, encode_temperature};
use pdcan_types::{FirmwareVersion, ImageTarget, NodeId, UpdateError};

use backplane_firmware::NODE;
#[cfg(feature = "persistent-settings")]
use pdcan_drivers::settings::{self, FanStore, Settings};
#[cfg(feature = "persistent-settings")]
use pdcan_types::FanId;

bind_interrupts!(struct Irqs {
    FDCAN1_IT0 => can::IT0InterruptHandler<peripherals::FDCAN1>;
    FDCAN1_IT1 => can::IT1InterruptHandler<peripherals::FDCAN1>;
});

fn to_fd(frame: WireFrame) -> FdFrame {
    let id = embedded_can::ExtendedId::new(frame.id().get()).unwrap();
    FdFrame::new(
        Header::new_fd(
            id.into(),
            u8::try_from(frame.payload().len()).expect("CAN FD payload is at most 64 bytes"),
            false,
            true,
        ),
        frame.payload(),
    )
    .unwrap()
}

#[embassy_executor::main]
async fn main(spawner: embassy_executor::Spawner) -> ! {
    let mut cfg = embassy_stm32::Config::default();
    cfg.rcc.hsi.as_mut().unwrap().sys_div = HsiSysDiv::DIV2;
    let p = embassy_stm32::init(cfg);
    #[cfg(feature = "deploy")]
    let preferred_block = block_handoff::take();
    let mut fans = SimplePwm::new(
        p.TIM2,
        Some(PwmPin::new(p.PA0, OutputType::PushPull)),
        None,
        Some(PwmPin::new(p.PA2, OutputType::PushPull)),
        None,
        Hertz(50),
        CountingMode::EdgeAlignedUp,
    );
    fans.ch3().set_duty_cycle_fully_on();
    fans.ch1().set_duty_cycle_fully_on();
    fans.ch3().enable();
    fans.ch1().enable();
    let mut duty_until = None;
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
    let flash = Flash::new_blocking(p.FLASH);
    #[cfg(feature = "stable-bench")]
    let ((bootloader, bootloader_build), flash) = {
        let mut flash = flash;
        (pdcan_drivers::bootloader_version(&mut flash), flash)
    };
    let flash =
        Mutex::<NoopRawMutex, _>::new(RefCell::new(flash.into_blocking_regions().bank1_region));
    #[cfg(feature = "persistent-settings")]
    let mut settings = FanStore::open(
        embassy_embedded_hal::flash::partition::BlockingPartition::new(
            &flash,
            settings::OFFSET,
            settings::SIZE,
        ),
        Settings::FANS,
    );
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
        let healthy = fans.ch3().is_enabled()
            && fans.ch1().is_enabled()
            && DESCRIPTOR.validate().is_ok()
            && matches!(
                bus.properties().bus_error_mode(),
                can::enums::BusErrorMode::ErrorActive
            )
            && i2c
                .blocking_write_read(pdcan_drivers::ina237::DEFAULT_ADDRESS, &[0x3e], &mut id)
                .is_ok()
            && id == 0x5449u16.to_be_bytes();
        #[cfg(feature = "persistent-settings")]
        let healthy = healthy && settings.healthy();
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
    let mut bus_cache = pdcan_protocol::diag_bus::Replay::default();
    let target = ImageTarget {
        role: DESCRIPTOR.role,
        carrier_profile: DESCRIPTOR.carrier_profile,
        hardware_revision: DESCRIPTOR.hardware_revision,
        partition_layout: PARTITION_LAYOUT_VERSION,
    };
    let version = FirmwareVersion {
        major: 0,
        minor: 1,
        patch: if cfg!(feature = "stable-bench") {
            11
        } else if cfg!(feature = "persistent-settings") {
            7
        } else if cfg!(feature = "diag-watchdog-fans") {
            65004
        } else if cfg!(feature = "diag-loaded-update") {
            6
        } else if cfg!(feature = "diag-trial-image") {
            2
        } else {
            0
        },
    };
    #[cfg(feature = "deploy")]
    let version = pdcan_types::DISTRIBUTION_VERSION.unwrap_or(version);
    #[cfg(feature = "stable-bench")]
    let rail_pgood = Input::new(p.PA3, Pull::None);
    #[cfg(feature = "stable-bench")]
    let mut status_sequence = 0;
    #[cfg(feature = "stable-bench")]
    let node_info = pdcan_protocol::NodeInfo {
        node: NODE,
        descriptor: DESCRIPTOR,
        firmware: version,
        bootloader,
        firmware_build: pdcan_types::SOURCE_BUILD,
        bootloader_build,
        hardware_design: pdcan_types::HARDWARE_DESIGN,
        partition_layout: PARTITION_LAYOUT_VERSION,
    };
    #[cfg(feature = "persistent-settings")]
    let mut recent = settings::RecentCommands::default();
    #[cfg(feature = "persistent-settings")]
    let mut saved_duty = {
        let cause = embassy_stm32::pac::RCC.csr2().read();
        let Settings::Fans(saved) = settings.settings() else {
            unreachable!()
        };
        if writable && !settings.inhibited() && !cause.iwdgrstf() && !cause.wwdgrstf() {
            saved
        } else {
            [100; 2]
        }
    };
    #[cfg(feature = "persistent-settings")]
    let fan_ids = [FanId::new(0).unwrap(), FanId::new(1).unwrap()];
    #[cfg(feature = "persistent-settings")]
    let mut profiles = fan_ids.map(|fan| settings.calibration(fan));
    #[cfg(feature = "persistent-settings")]
    let mut fan_outputs = {
        let mut outputs = fans::Fans::new_at_full_duty();
        outputs.resume(saved_duty, profiles);
        outputs.tick(&mut fans);
        outputs
    };
    #[cfg(feature = "persistent-settings")]
    let mut recent_profiles = pdcan_protocol::fan_policy::RecentWrites::default();
    let mut rx = pdcan_update_receiver::Receiver::new(
        parts.dfu,
        writable,
        NodeId::new(NODE).unwrap(),
        target,
        DESCRIPTOR.update_impact,
        version,
    );
    #[cfg(feature = "deploy")]
    let mut routing = routing::Routing::new(
        pdcan_types::NodeUid::from_bytes(embassy_stm32::uid::uid()),
        preferred_block,
        None, // Rev A has no slot selector contacts.
    );
    let timer = cortex_m::Peripherals::take().unwrap().SYST;
    let dq = OutputOpenDrain::new(p.PA15, Level::High, Speed::Low);
    spawner.spawn(sensor::sample(sensor::Bus::new(dq, timer)).unwrap());
    spawner
        .spawn(tach::sample(Input::new(p.PB8, Pull::None), Input::new(p.PA8, Pull::None)).unwrap());
    #[cfg(feature = "diag-watchdog-fans")]
    let mut hang_at = None;
    loop {
        #[cfg(feature = "diag-watchdog-fans")]
        {
            use embassy_stm32::pac::{RCC, TIM2};
            if !matches!(state, Ok(State::Swap))
                && !RCC.csr2().read().iwdgrstf()
                && TIM2.ccr(2).read() == 0
                && TIM2.ccr(0).read() == 0
            {
                let now = embassy_time::Instant::now();
                if now >= *hang_at.get_or_insert_with(|| now + Duration::from_secs(18)) {
                    // Bench-only: leave both timer outputs and the real IWDG alone.
                    core::future::pending::<()>().await;
                }
            } else {
                hang_at = None;
            }
        }
        watchdog.pet();
        #[cfg(feature = "deploy")]
        let route = {
            routing.poll(&mut bus).await;
            routing.node()
        };
        #[cfg(not(feature = "deploy"))]
        let route = Some(NodeId::new(NODE).unwrap());
        #[cfg(feature = "deploy")]
        rx.set_node(route);
        let node = route.map_or(pdcan_protocol::BROADCAST_NODE, NodeId::get);
        #[cfg(feature = "stable-bench")]
        let node_info = pdcan_protocol::NodeInfo { node, ..node_info };
        if duty_until.is_some_and(|end| embassy_time::Instant::now() >= end) {
            #[cfg(not(feature = "persistent-settings"))]
            {
                fans.ch3().set_duty_cycle_fully_on();
                fans.ch1().set_duty_cycle_fully_on();
            }
            #[cfg(feature = "persistent-settings")]
            fan_outputs.resume(saved_duty, profiles);
            duty_until = None;
        }
        #[cfg(feature = "persistent-settings")]
        if duty_until.is_none() {
            fan_outputs.tick(&mut fans);
        }
        if let Some(route) = route
            && let Ok(reading) = sensor::SAMPLES.try_receive()
        {
            let f = encode_temperature(TemperatureTelemetry {
                node: route.get(),
                reading,
            })
            .unwrap();
            let _ = with_timeout(Duration::from_millis(20), bus.write_fd(&to_fd(f))).await;
        }
        let Ok(Ok(packet)) = with_timeout(Duration::from_millis(20), bus.read_fd()).await else {
            continue;
        };
        let f = &packet.frame;
        if !f.header().fdcan() || !f.header().bit_rate_switching() || f.header().rtr() {
            continue;
        }
        #[cfg(feature = "deploy")]
        let diagnostic_reply_id = match (*f.id(), route) {
            (embedded_can::Id::Extended(id), Some(route)) => {
                let id = ExtendedId::new(id.as_raw()).unwrap();
                pdcan_protocol::diag::addressed_request(id, route).map(|requester| {
                    embedded_can::Id::Extended(
                        embedded_can::ExtendedId::new(
                            pdcan_protocol::diag::addressed_id(route, requester, true).get(),
                        )
                        .unwrap(),
                    )
                })
            }
            _ => None,
        };
        #[cfg(not(feature = "deploy"))]
        let diagnostic_reply_id = (*f.id() == embedded_can::Id::Standard(request_id)).then(|| {
            embedded_can::Id::Standard(
                embedded_can::StandardId::new(diag::BACKPLANE_RESPONSE_ID).unwrap(),
            )
        });
        if let Some(reply_id) = diagnostic_reply_id {
            let data = f.data();
            #[cfg(feature = "persistent-settings")]
            if let Some(data) = settings.readback(data) {
                let frame = FdFrame::new(Header::new_fd(reply_id, 48, false, true), &data).unwrap();
                let _ = embassy_time::with_timeout(Duration::from_millis(50), bus.write_fd(&frame))
                    .await;
                continue;
            }
            #[cfg(feature = "persistent-settings")]
            if data.len() == 24 && data[..2] == [diag::VERSION, diag::FAN_POLICY] {
                use pdcan_protocol::{
                    CommandResult,
                    fan_policy::{self, Action},
                };
                let request = <&fan_policy::Frame>::try_from(data).unwrap();
                let mut reply = [0u8; 24];
                reply[..10].copy_from_slice(&request[..10]);
                reply[11] = request[11];
                let result = fan_policy::decode(request).and_then(|(fan, action)| {
                    let i = fan.index();
                    let result = if action == Action::Read {
                        if settings.healthy() {
                            CommandResult::Ok
                        } else {
                            CommandResult::Storage
                        }
                    } else if let Some(result) = recent_profiles.lookup(request) {
                        result
                    } else {
                        let new_profile = match action {
                            Action::Save(p) => Some(p),
                            Action::Clear => None,
                            Action::Read => unreachable!(),
                        };
                        let result = if writable {
                            settings.set_calibration(fan, new_profile)
                        } else {
                            Err(CommandResult::NotReady)
                        };
                        if result.is_ok() {
                            let Settings::Fans(stored) = settings.settings() else {
                                unreachable!()
                            };
                            let changed = saved_duty[i] != stored[i] || profiles[i] != new_profile;
                            saved_duty[i] = stored[i];
                            profiles[i] = new_profile;
                            if changed && duty_until.is_none() {
                                fan_outputs.set(fan, saved_duty[i], profiles[i]);
                                fan_outputs.tick(&mut fans);
                            }
                        } else if settings.inhibited() {
                            saved_duty = [100; 2];
                            duty_until = None;
                            fan_outputs.resume(saved_duty, [None; 2]);
                            fan_outputs.tick(&mut fans);
                        }
                        let code = result.err().unwrap_or(CommandResult::Ok);
                        recent_profiles.remember(*request, code);
                        code
                    };
                    let Settings::Fans(stored) = settings.settings() else {
                        unreachable!()
                    };
                    if let Some(policy) = settings.calibration(fan) {
                        reply[12] = 1;
                        reply[14..22].copy_from_slice(&policy.encode());
                    }
                    reply[13] = stored[i];
                    reply[22] = fan_outputs.applied[i];
                    reply[23] = u8::from(duty_until.is_none() && fan_outputs.feedback_fault(fan));
                    if result == CommandResult::Ok {
                        Ok(())
                    } else {
                        Err(result)
                    }
                });
                reply[10] = result.err().unwrap_or(CommandResult::Ok) as u8;

                let frame =
                    FdFrame::new(Header::new_fd(reply_id, 24, false, true), &reply).unwrap();
                let _ = with_timeout(Duration::from_millis(50), bus.write_fd(&frame)).await;
                continue;
            }
            #[cfg(feature = "persistent-settings")]
            if data.len() == 16 && data[..2] == [diag::VERSION, diag::FAN_RELEASE] {
                let mut reply = [0u8; 16];
                reply[..10].copy_from_slice(&data[..10]);
                if data[10..] != [0; 6] {
                    reply[10] = pdcan_protocol::CommandResult::InvalidArgument as u8;
                } else if duty_until.take().is_some() {
                    fan_outputs.resume(saved_duty, profiles);
                    fan_outputs.tick(&mut fans);
                }
                reply[12..14].copy_from_slice(&fan_outputs.applied);

                let frame =
                    FdFrame::new(Header::new_fd(reply_id, 16, false, true), &reply).unwrap();
                let _ = with_timeout(Duration::from_millis(50), bus.write_fd(&frame)).await;
                continue;
            }
            #[cfg(feature = "persistent-settings")]
            if data.len() != 16
                || data.get(1).is_none_or(|op| {
                    !matches!(
                        *op,
                        diag::INA_SAMPLE | diag::FAN_TACH_SAMPLE | diag::FAN_DUTY
                    )
                })
            {
                continue;
            }

            #[cfg(feature = "diag-watchdog-fans")]
            if data.len() == 16 && data[..2] == [diag::VERSION, 240] && data[10..] == [0; 6] {
                use embassy_stm32::pac::{RCC, TIM2};
                let mut reply = [0; 32];
                reply[..10].copy_from_slice(&data[..10]);
                reply[10] = u8::from(RCC.csr2().read().iwdgrstf());
                reply[12..20]
                    .copy_from_slice(&embassy_time::Instant::now().as_micros().to_le_bytes());
                for (bytes, count) in reply[20..].chunks_exact_mut(4).zip([
                    TIM2.ccr(2).read(),
                    TIM2.ccr(0).read(),
                    fans.ch1().max_duty_cycle(),
                ]) {
                    bytes.copy_from_slice(&count.to_le_bytes());
                }

                let frame =
                    FdFrame::new(Header::new_fd(reply_id, 32, false, true), &reply).unwrap();
                let _ = with_timeout(Duration::from_millis(20), bus.write_fd(&frame)).await;
                continue;
            }
            if let Ok(request) = <&pdcan_protocol::diag_bus::Frame>::try_from(data)
                && request[0] == diag::VERSION
                && request[10] == node
                && (pdcan_protocol::diag_bus::PROBE..=pdcan_protocol::diag_bus::UPDATE)
                    .contains(&request[1])
            {
                let response = pdcan_drivers::diag_bus::handle(
                    &mut ina_bus,
                    None,
                    true,
                    &mut bus_cache,
                    request,
                )
                .await;

                let frame =
                    FdFrame::new(Header::new_fd(reply_id, 64, false, true), &response).unwrap();
                let _ = with_timeout(Duration::from_millis(20), bus.write_fd(&frame)).await;
                continue;
            }
            if data.len() == 16 && data[..2] == [diag::VERSION, diag::FAN_DUTY] {
                let mut reply = [0; 16];
                reply[..10].copy_from_slice(&data[..10]);
                #[cfg(feature = "persistent-settings")]
                let permitted = !settings.inhibited() && writable;
                #[cfg(not(feature = "persistent-settings"))]
                let permitted = true;
                if permitted && data[10] <= 100 && data[11] <= 100 && data[12..] == [0; 4] {
                    #[cfg(not(feature = "persistent-settings"))]
                    {
                        fans.ch3().set_duty_cycle_percent(data[10]);
                        fans.ch1().set_duty_cycle_percent(data[11]);
                    }
                    #[cfg(feature = "persistent-settings")]
                    fan_outputs.drive(&mut fans, [data[10], data[11]]);
                    duty_until = Some(embassy_time::Instant::now() + Duration::from_secs(30));
                    reply[12..14].copy_from_slice(&data[10..12]);
                } else {
                    reply[10] = 1;
                }

                let frame =
                    FdFrame::new(Header::new_fd(reply_id, 16, false, true), &reply).unwrap();
                let _ = with_timeout(Duration::from_millis(20), bus.write_fd(&frame)).await;
                continue;
            }
            if data.len() != 16
                || data[0] != diag::VERSION
                || !matches!(data[1], diag::INA_SAMPLE | diag::FAN_TACH_SAMPLE)
                || data[10..] != [0; 6]
            {
                continue;
            }
            let mut reply = [0u8; 48];
            reply[..10].copy_from_slice(&data[..10]);
            if data[1] == diag::FAN_TACH_SAMPLE {
                if let Some(window) = tach::latest() {
                    let fields = [
                        u32::from(window.sequence),
                        window.elapsed_us,
                        window.edges[0],
                        window.edges[1],
                        window.max_gap_us,
                    ];
                    for (dst, value) in reply[12..].as_chunks_mut::<4>().0.iter_mut().zip(fields) {
                        dst.copy_from_slice(&value.to_le_bytes());
                    }
                } else {
                    reply[10] = 1; // First counting window has not finished.
                }
            } else {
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
                        i32::try_from(m.bus_voltage_mv).expect("INA237 measurement fits i32"),
                        m.shunt_voltage_uv,
                        m.current_ma,
                        i32::try_from(m.power_mw).expect("INA237 measurement fits i32"),
                        i32::from(m.die_temperature_centi_c),
                        i32::from(m.diagnostic_flags),
                    ];
                    for (field, value) in reply[12..].as_chunks_mut::<4>().0.iter_mut().zip(values)
                    {
                        field.copy_from_slice(&value.to_le_bytes());
                    }
                } else {
                    reply[10] = 2;
                }
            }

            let frame = FdFrame::new(Header::new_fd(reply_id, 48, false, true), &reply).unwrap();
            let _ = with_timeout(Duration::from_millis(20), bus.write_fd(&frame)).await;
            continue;
        }
        let embedded_can::Id::Extended(raw) = f.id() else {
            continue;
        };
        #[cfg(feature = "deploy")]
        if routing
            .receive(
                &mut bus,
                ExtendedId::new(raw.as_raw()).unwrap(),
                f.data(),
                node_info,
            )
            .await
        {
            continue;
        }
        #[cfg(all(feature = "stable-bench", not(feature = "deploy")))]
        if let Some(reply) = pdcan_protocol::answer_discovery(
            ExtendedId::new(raw.as_raw()).unwrap(),
            f.data(),
            embassy_stm32::uid::uid(),
            node_info,
        ) {
            let _ = with_timeout(Duration::from_millis(50), bus.write_fd(&to_fd(reply))).await;
            continue;
        }
        #[cfg(feature = "persistent-settings")]
        if let Ok(req) =
            pdcan_protocol::decode_control_request(ExtendedId::new(raw.as_raw()).unwrap(), f.data())
        {
            use pdcan_protocol::ControlCommand as C;
            if req.node != node && req.node != pdcan_protocol::BROADCAST_NODE {
                continue;
            }
            #[cfg(feature = "stable-bench")]
            if req.command == C::RequestStatus {
                let live = settings::LiveStatus {
                    uptime_seconds: u32::try_from(embassy_time::Instant::now().as_secs())
                        .unwrap_or(u32::MAX),
                    output_enabled: false,
                    power_good: rail_pgood.is_high(),
                    restore_pending: false,
                };
                // FAN_STALLED denotes loss of usable tach while a calibrated fan is driven.
                let faults = if duty_until.is_none()
                    && fan_ids.iter().any(|fan| fan_outputs.feedback_fault(*fan))
                {
                    pdcan_types::FaultFlags::FAN_STALLED
                } else {
                    pdcan_types::FaultFlags::NONE
                };
                if let Some(frames) =
                    settings.status_with_faults(req, node_info, &mut status_sequence, live, faults)
                {
                    for frame in frames {
                        let _ = embassy_time::with_timeout(
                            Duration::from_millis(50),
                            bus.write_fd(&to_fd(frame)),
                        )
                        .await;
                    }
                }
                continue;
            }
            let result = if let Some(result) = recent.lookup(req) {
                result
            } else {
                let was_inhibited = settings.inhibited();
                if req.command == C::EmergencyDisable {
                    fan_outputs.drive(&mut fans, [100; 2]);
                    saved_duty = [100; 2];
                    duty_until = None;
                }
                let result = if writable || req.command == C::EmergencyDisable {
                    settings.command(req.command)
                } else {
                    Err(pdcan_protocol::CommandResult::NotReady)
                };
                if settings.inhibited()
                    || (result.is_ok()
                        && (matches!(req.command, C::SetFan { .. })
                            || (was_inhibited && req.command == C::AcknowledgeEmergency)))
                {
                    if settings.inhibited() || req.command == C::AcknowledgeEmergency {
                        saved_duty = [100; 2];
                        fan_outputs.resume(saved_duty, [None; 2]);
                    } else if let C::SetFan { fan, config } = req.command {
                        saved_duty[fan.index()] = config.duty_percent;
                        if duty_until.is_some() {
                            fan_outputs.resume(saved_duty, profiles);
                        } else {
                            fan_outputs.set(fan, config.duty_percent, profiles[fan.index()]);
                        }
                    }
                    duty_until = None;
                    fan_outputs.tick(&mut fans);
                }
                recent.remember(req, result);
                result
            };
            if route.is_none() {
                continue;
            }
            let _ = with_timeout(
                Duration::from_millis(50),
                bus.write_fd(&to_fd(settings::reply(node, req, result))),
            )
            .await;
            continue;
        }
        if let Some(reply) = rx.respond(ExtendedId::new(raw.as_raw()).unwrap(), f.data(), || {
            boot.mark_updated().map_err(|_| UpdateError::Storage)
        }) {
            let _ = with_timeout(Duration::from_millis(50), bus.write_fd(&to_fd(reply))).await;
            if rx.activating() {
                Timer::after_millis(50).await;
                #[cfg(feature = "deploy")]
                if let Some(base) = route {
                    block_handoff::publish(base.get());
                }
                cortex_m::peripheral::SCB::sys_reset()
            }
        }
    }
}
