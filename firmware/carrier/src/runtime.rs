#[cfg(not(feature = "deploy"))]
use carrier_firmware::NODE;
use carrier_firmware::{CAN_DATA_BITRATE, CAN_NOMINAL_BITRATE};
#[cfg(not(feature = "deploy"))]
use embassy_stm32::can::filter::{Action, FilterType, StandardFilter, StandardFilterSlot};
use embassy_stm32::{
    bind_interrupts,
    can::{
        self, CanConfigurator,
        config::GlobalFilter,
        filter::{ExtendedFilter, ExtendedFilterSlot},
        frame::{FdFrame, Header},
    },
    gpio::{Level, Output, Speed},
    peripherals,
    rcc::HsiSysDiv,
};
use embassy_stm32::{dma, i2c};
use embassy_time::Duration;
#[cfg(not(feature = "deploy"))]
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

#[cfg(feature = "diag-irq-test")]
#[path = "irq_observer.rs"]
mod irq_observer;

#[cfg(feature = "persistent-settings")]
#[path = "bin/diag/persistent.rs"]
mod persistent;
#[cfg(feature = "persistent-settings")]
use pdcan_drivers::settings::{self, Settings, Store};
const STARTUP_PROFILE: pdcan_drivers::sw3538::FixedPdoPlan = pdcan_drivers::sw3538::FixedPdoPlan {
    pd_enabled: true,
    enabled_voltage_bits: 8,
    current_5v_10ma: 300,
    current_9v_10ma: 0,
    current_12v_10ma: 0,
    current_15v_10ma: 0,
    current_20v_10ma: 500,
};

#[cfg(feature = "persistent-settings")]
fn to_fd(frame: pdcan_protocol::WireFrame) -> FdFrame {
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

#[cfg_attr(not(feature = "diag-policy-9v"), allow(clippy::unnecessary_wraps))]
fn startup_plan() -> Result<pdcan_drivers::sw3538::FixedPdoPlan, u8> {
    #[cfg(feature = "diag-policy-9v")]
    {
        use pdcan_types::{CarrierPolicy, PdLimits};
        let policy = CarrierPolicy {
            enabled: true,
            pd_limits: Some(PdLimits {
                max_voltage_mv: 9_000,
                max_current_ma: 2_500,
                max_power_mw: 18_000,
            }),
        };
        policy
            .validate_for(
                carrier_firmware::DESCRIPTOR,
                Some(carrier_firmware::PD_LIMITS),
            )
            .map_err(|_| 4u8)?;
        pdcan_drivers::sw3538::FixedPdoPlan::from_policy(policy).map_err(|_| 4)
    }
    #[cfg(not(feature = "diag-policy-9v"))]
    {
        Ok(STARTUP_PROFILE)
    }
}

#[cfg(feature = "stable-bench")]
static BUTTON_PRESS: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    (),
> = embassy_sync::signal::Signal::new();

#[cfg(feature = "stable-bench")]
#[embassy_executor::task]
async fn watch_button(button: embassy_stm32::gpio::Input<'static>) {
    // Require a stable release after reset. A held contact must never identify at startup.
    let mut armed = false;
    let mut previous = button.is_high();
    let mut changed = embassy_time::Instant::now();
    loop {
        embassy_time::Timer::after_millis(10).await;
        let high = button.is_high();
        if high != previous {
            previous = high;
            changed = embassy_time::Instant::now();
        } else if changed.elapsed() >= Duration::from_millis(40) {
            if high {
                armed = true;
            } else if armed {
                armed = false;
                BUTTON_PRESS.signal(());
            }
        }
    }
}

// The deploy build boots with no operational CAN address.
#[embassy_executor::main]
async fn main(spawner: embassy_executor::Spawner) -> ! {
    #[cfg(not(any(feature = "diag-irq-test", feature = "stable-bench")))]
    let _ = spawner;
    let mut cfg = embassy_stm32::Config::default();
    cfg.rcc.hsi.as_mut().unwrap().sys_div = HsiSysDiv::DIV2;
    let p = embassy_stm32::init(cfg);
    #[cfg(feature = "carrier-warm-update")]
    let initial_level = {
        use embassy_stm32::pac::{
            GPIOB,
            gpio::vals::{Moder, Odr},
        };
        if !cfg!(feature = "persistent-settings")
            && !cfg!(feature = "diag-policy-9v")
            && GPIOB.moder().read().moder(3) == Moder::OUTPUT
            && GPIOB.odr().read().odr(3) == Odr::HIGH
        {
            Level::High
        } else {
            Level::Low
        }
    };
    #[cfg(not(feature = "carrier-warm-update"))]
    let initial_level = Level::Low;
    #[cfg(feature = "stable-bench")]
    spawner.spawn(
        watch_button(embassy_stm32::gpio::Input::new(
            p.PC15,
            embassy_stm32::gpio::Pull::None,
        ))
        .unwrap(),
    );
    #[cfg(feature = "diag-irq-test")]
    irq_observer::start(spawner, p.PC6, p.EXTI6);
    let enable = Output::new(p.PB3, initial_level, Speed::Low);
    #[cfg(feature = "persistent-settings")]
    let mut enable = persistent::ModuleEnable::new(enable);
    #[cfg(not(feature = "persistent-settings"))]
    let mut enable = enable;
    #[cfg(feature = "diag-confirm-trial")]
    let mut watchdog = {
        let mut watchdog = embassy_stm32::wdg::IndependentWatchdog::new(p.IWDG, 2_000_000);
        watchdog.unleash();
        watchdog.pet();
        watchdog
    };
    let flash = embassy_stm32::flash::Flash::new_blocking(p.FLASH);
    #[cfg(feature = "stable-bench")]
    let ((bootloader, bootloader_build), flash) = {
        let mut flash = flash;
        (pdcan_drivers::bootloader_version(&mut flash), flash)
    };
    let regions = flash.into_blocking_regions();
    let flash = embassy_sync::blocking_mutex::Mutex::<
        embassy_sync::blocking_mutex::raw::NoopRawMutex,
        _,
    >::new(core::cell::RefCell::new(regions.bank1_region));
    #[cfg(feature = "persistent-settings")]
    let mut settings = Store::open(
        embassy_embedded_hal::flash::partition::BlockingPartition::new(
            &flash,
            settings::OFFSET,
            settings::SIZE,
        ),
        Settings::CARRIER,
    );
    #[cfg(feature = "persistent-settings")]
    let pgood = embassy_stm32::gpio::Input::new(p.PA8, embassy_stm32::gpio::Pull::None);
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
    if initial_level == Level::High {
        // MOD1 survived the MCU reset and can still be in either bank.
        let synced = module.synchronize_retained_bank(&mut i2c).await.is_ok();
        #[cfg(feature = "diag-recovery-test")]
        if synced {
            let _ = module.record_boot_bank_witnesses(&mut i2c).await;
        }
        #[cfg(not(feature = "diag-recovery-test"))]
        let _ = synced;
    }
    let ina = pdcan_drivers::ina237::Ina237::new(
        pdcan_drivers::ina237::DEFAULT_ADDRESS,
        carrier_firmware::INA237_CONFIG,
    );
    let mut vin_adc_ready = false;
    let mut ina_ready = false;
    let mut saved_controls = None;
    let mut original = None;
    let mut last = None;
    let mut bus_cache = pdcan_protocol::diag_bus::Replay::default();
    let mut cfg = CanConfigurator::new(p.FDCAN1, p.PB0, p.PB1, Irqs);
    cfg.set_bitrate(CAN_NOMINAL_BITRATE);
    cfg.set_fd_data_bitrate(CAN_DATA_BITRATE, false);
    cfg.set_config(cfg.config().set_global_filter(GlobalFilter::reject_all()));
    #[cfg(not(feature = "deploy"))]
    let req = StandardId::new(diag::REQUEST_ID).unwrap();
    #[cfg(not(feature = "deploy"))]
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
    let is_trial = matches!(boot_state, Ok(embassy_boot_stm32::State::Swap));
    #[cfg(feature = "diag-watchdog-trial")]
    let stop_feeding_at = embassy_time::Instant::now() + Duration::from_secs(2);
    #[cfg(feature = "diag-confirm-trial")]
    let writable = if is_trial && !cfg!(feature = "diag-watchdog-trial") {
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
        #[cfg(feature = "persistent-settings")]
        let healthy = healthy && settings.healthy() && pgood.is_high();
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
    #[cfg(feature = "diag-policy-recovery")]
    let mut supervision = None;
    #[cfg(feature = "diag-policy-recovery")]
    let (mut poll_at, mut last_edge, mut first_error) = (embassy_time::Instant::now(), 0, None);
    #[cfg(feature = "stable-bench")]
    let mut status_sequence = 0;
    #[cfg(feature = "stable-bench")]
    let node_info = pdcan_protocol::NodeInfo {
        node: pdcan_protocol::BROADCAST_NODE,
        descriptor: carrier_firmware::DESCRIPTOR,
        firmware: carrier_firmware::update::VERSION,
        bootloader,
        firmware_build: pdcan_types::SOURCE_BUILD,
        bootloader_build,
        hardware_design: pdcan_types::HARDWARE_DESIGN,
        partition_layout: carrier_firmware::PARTITION_LAYOUT_VERSION,
    };
    #[cfg(feature = "persistent-settings")]
    let mut recent = settings::RecentCommands::default();
    #[cfg(feature = "persistent-settings")]
    let mut deferred = carrier_firmware::restart::DeferredEnable::default();
    #[cfg(feature = "persistent-settings")]
    let mut startup_trace = persistent::StartupTrace::default();
    #[cfg(feature = "persistent-settings")]
    let mut restore_at = {
        let cause = embassy_stm32::pac::RCC.csr2().read();
        let genuine_cold =
            cause.pwrrstf() && !cause.iwdgrstf() && !cause.wwdgrstf() && !cause.sftrstf();
        let uid = pdcan_types::NodeUid::from_bytes(embassy_stm32::uid::uid());
        let delay = u64::from(pdcan_core::carrier_startup_delay_ms(uid));
        (genuine_cold
            && writable
            && !is_trial
            && !settings.inhibited()
            && matches!(settings.settings(),Settings::Carrier(p) if p.enabled))
        .then(|| embassy_time::Instant::now() + Duration::from_millis(delay))
    };
    let mut updater = carrier_firmware::update::receiver(partitions.dfu, writable);
    #[cfg(feature = "diag-watchdog-running")]
    let mut fault_deadline = None;
    #[cfg(feature = "deploy")]
    let mut lease = carrier_firmware::commissioning::Lease::new(pdcan_types::NodeUid::from_bytes(
        embassy_stm32::uid::uid(),
    ));
    #[cfg(feature = "deploy")]
    let mut previous_route = None;
    #[cfg(feature = "deploy")]
    updater.set_node(None);
    #[cfg_attr(not(feature = "diag-confirm-trial"), allow(unused_labels))]
    'service: loop {
        #[cfg(feature = "deploy")]
        let route = {
            let now = embassy_time::Instant::now().as_millis();
            if let Some(claim) = lease.poll_claim(now) {
                let frame = to_fd(pdcan_protocol::allocation::encode_claim(claim).unwrap());
                let delivered = pdcan_drivers::fdcan::transmit_confirmed(&mut bus, &frame).await;
                lease.complete_send(claim, delivered, embassy_time::Instant::now().as_millis());
            }
            if let Some(reply) = lease.take_result() {
                let _ = embassy_time::with_timeout(
                    Duration::from_millis(20),
                    bus.write_fd(&to_fd(reply)),
                )
                .await;
            }
            let route = lease.node();
            if route != previous_route {
                updater.set_node(route);
                // Discard pending address-scoped requests; local supply supervision
                // and the durable emergency latch continue regardless of routing.
                deferred = carrier_firmware::restart::DeferredEnable::default();
                recent = settings::RecentCommands::default();
                bus_cache = pdcan_protocol::diag_bus::Replay::default();
                last = None;
                previous_route = route;
            }
            route
        };
        #[cfg(not(feature = "deploy"))]
        let route = pdcan_types::NodeId::new(NODE).ok();
        let node = route.map_or(pdcan_protocol::BROADCAST_NODE, pdcan_types::NodeId::get);
        #[cfg(feature = "stable-bench")]
        let node_info = pdcan_protocol::NodeInfo { node, ..node_info };
        #[cfg(feature = "diag-confirm-trial")]
        let received = 'receive: {
            // Allow the host to witness the trial version, then expire the real
            // IWDG. A normal application never enters this bench-only path.
            #[cfg(feature = "diag-watchdog-trial")]
            if is_trial && embassy_time::Instant::now() >= stop_feeding_at {
                core::future::pending::<()>().await;
            }
            #[cfg(feature = "diag-watchdog-running")]
            if !is_trial && !embassy_stm32::pac::RCC.csr2().read().iwdgrstf() {
                if enable.is_set_high() {
                    let now = embassy_time::Instant::now();
                    let deadline =
                        fault_deadline.get_or_insert_with(|| now + Duration::from_secs(30));
                    if now >= *deadline {
                        #[cfg(feature = "diag-watchdog-stale-marker")]
                        {
                            // Model a hang after publishing the real handoff but before SYSRESETREQ.
                            embassy_stm32::pac::RCC.csr2().modify(|r| r.set_rmvf(true));
                            carrier_power_handoff::request();
                        }
                        core::future::pending::<()>().await;
                    }
                } else {
                    fault_deadline = None;
                }
            }
            watchdog.pet();
            #[cfg(feature = "stable-bench")]
            if BUTTON_PRESS.try_take().is_some() {
                let event = pdcan_protocol::encode_button_press(
                    node,
                    pdcan_types::NodeUid::from_bytes(embassy_stm32::uid::uid()),
                )
                .unwrap();
                let id = embedded_can::ExtendedId::new(event.id().get()).unwrap();
                let frame =
                    FdFrame::new(Header::new_fd(id.into(), 12, false, true), event.payload())
                        .unwrap();
                let _ = embassy_time::with_timeout(Duration::from_millis(20), bus.write_fd(&frame))
                    .await;
            }

            #[cfg(feature = "persistent-settings")]
            {
                if !pgood.is_high() {
                    deferred.cancel(pdcan_protocol::CommandResult::HardwareFault, &mut recent);
                }
                if let Some((req, reason)) = deferred.take_cancellation() {
                    let response = settings::reply(node, req, Err(reason));
                    let _ = embassy_time::with_timeout(
                        Duration::from_millis(20),
                        bus.write_fd(&to_fd(response)),
                    )
                    .await;
                }
                if !pgood.is_high() && enable.is_set_high() {
                    startup_trace.finish(
                        persistent::Stop::PgoodAfterEnable,
                        pdcan_protocol::CommandResult::HardwareFault,
                    );
                    enable.set_low();
                    supervision = None;
                }
                if enable.eligible()
                    && restore_at.is_some_and(|when| embassy_time::Instant::now() >= when)
                {
                    restore_at = None;
                    let Settings::Carrier(policy) = settings.settings() else {
                        unreachable!()
                    };
                    startup_trace.begin(1);
                    supervision = persistent::enable_policy(
                        &mut startup_trace,
                        policy,
                        &mut enable,
                        &pgood,
                        &ina,
                        &mut module,
                        &mut i2c,
                    )
                    .await
                    .ok();
                }
            }

            #[cfg(not(feature = "diag-policy-recovery"))]
            let timeout = Duration::from_millis(250);
            #[cfg(feature = "diag-policy-recovery")]
            let mut timeout = Duration::from_millis(250);
            #[cfg(feature = "diag-policy-recovery")]
            if let Some(desired) = supervision {
                let now = embassy_time::Instant::now();
                let edge = irq_observer::edge_count();
                if now >= poll_at || edge != last_edge {
                    last_edge = edge;
                    let verified = async {
                        if first_error.is_some() {
                            module.synchronize_retained_bank(&mut i2c).await.ok()?;
                        }
                        if module.live_policy(&mut i2c).await.ok()? != desired {
                            irq_observer::policy_mismatch_detected();
                            module.restore_live_policy(&mut i2c, desired).await.ok()?;
                            if module.live_policy(&mut i2c).await.ok()? != desired {
                                return None;
                            }
                            if desired.permits_advertisement() {
                                module.send_source_capabilities(&mut i2c).await.ok()?;
                            }
                        }
                        module.service_port_irq(&mut i2c).await.ok()
                    }
                    .await;
                    if verified.is_some() {
                        first_error = None;
                    } else if now - *first_error.get_or_insert(now) > Duration::from_millis(350) {
                        #[cfg(feature = "persistent-settings")]
                        startup_trace.finish(
                            persistent::Stop::Supervision,
                            pdcan_protocol::CommandResult::VerifyFailed,
                        );
                        enable.set_low();
                        supervision = None;
                        last = None;
                        first_error = None;
                    }
                    poll_at = now + Duration::from_millis(100);
                }
                timeout = Duration::from_millis(20);
            }
            #[cfg(feature = "persistent-settings")]
            {
                if let Some(req) = deferred.due(enable.eligible()) {
                    // Re-enter the normal addressed command path for validation, persistence,
                    // verified startup, deduplication and the original correlated result.
                    let frame = pdcan_protocol::encode_control_request(req).unwrap();
                    break 'receive Ok(to_fd(frame));
                }
                if deferred.waiting() || restore_at.is_some() {
                    timeout = timeout.min(Duration::from_millis(10));
                }
            }
            #[cfg(feature = "deploy")]
            let timeout = timeout.min(Duration::from_millis(20));
            let Ok(result) = embassy_time::with_timeout(timeout, bus.read_fd()).await else {
                continue 'service;
            };
            break 'receive result.map(|rx| rx.frame);
        };
        #[cfg(not(feature = "diag-confirm-trial"))]
        let received = bus.read_fd().await.map(|rx| rx.frame);
        let Ok(packet) = received else {
            continue;
        };
        #[cfg(feature = "deploy")]
        let addressed_diag = match packet.id() {
            embedded_can::Id::Extended(id)
                if packet.header().fdcan()
                    && packet.header().bit_rate_switching()
                    && !packet.header().rtr() =>
            {
                let id = pdcan_protocol::ExtendedId::new(id.as_raw()).unwrap();
                route.and_then(|n| {
                    diag::addressed_request(id, n)
                        .map(|requester| diag::addressed_id(n, requester, true))
                })
            }
            _ => None,
        };
        #[cfg(not(feature = "deploy"))]
        let addressed_diag: Option<pdcan_protocol::ExtendedId> = None;
        if let embedded_can::Id::Extended(id) = packet.id()
            && addressed_diag.is_none()
        {
            if packet.header().fdcan()
                && packet.header().bit_rate_switching()
                && !packet.header().rtr()
            {
                #[cfg(feature = "deploy")]
                {
                    let id = pdcan_protocol::ExtendedId::new(id.as_raw()).unwrap();
                    // Rev A has no slot-select contact. Its only route is a UID-targeted
                    // standalone assignment; a future pin adapter supplies selected=true.
                    let reply = pdcan_protocol::answer_discovery_at(
                        id,
                        packet.data(),
                        embassy_stm32::uid::uid(),
                        node_info,
                        route,
                        lease.state(),
                    )
                    .or_else(|| {
                        lease.receive(
                            id,
                            packet.data(),
                            false,
                            embassy_time::Instant::now().as_millis(),
                        )
                    });
                    if let Some(reply) = reply {
                        let _ = embassy_time::with_timeout(
                            Duration::from_millis(20),
                            bus.write_fd(&to_fd(reply)),
                        )
                        .await;
                        if let Some(placement) = lease.placement_reply(id, packet.data()) {
                            let _ = embassy_time::with_timeout(
                                Duration::from_millis(20),
                                bus.write_fd(&to_fd(placement)),
                            )
                            .await;
                        }
                        if let Some(fault) = lease.fault_reply(id, packet.data()) {
                            let _ = embassy_time::with_timeout(
                                Duration::from_millis(20),
                                bus.write_fd(&to_fd(fault)),
                            )
                            .await;
                        }
                        continue;
                    }
                    if lease.node() != route {
                        continue; // Flush queued commands under the previous lease before handling another frame.
                    }
                }
                #[cfg(all(feature = "stable-bench", not(feature = "deploy")))]
                if let Some(reply) = pdcan_protocol::answer_discovery(
                    pdcan_protocol::ExtendedId::new(id.as_raw()).unwrap(),
                    packet.data(),
                    embassy_stm32::uid::uid(),
                    node_info,
                ) {
                    let frame = to_fd(reply);
                    let _ =
                        embassy_time::with_timeout(Duration::from_millis(50), bus.write_fd(&frame))
                            .await;
                    continue;
                }
                #[cfg(feature = "persistent-settings")]
                if let Ok(req) = pdcan_protocol::decode_control_request(
                    pdcan_protocol::ExtendedId::new(id.as_raw()).unwrap(),
                    packet.data(),
                ) {
                    use carrier_firmware::restart::Dispatch;
                    use pdcan_protocol::{CommandResult, ControlCommand as C};
                    if req.node != node && req.node != pdcan_protocol::BROADCAST_NODE {
                        continue;
                    }
                    #[cfg(feature = "stable-bench")]
                    if req.command == C::RequestStatus {
                        let live = settings::LiveStatus {
                            uptime_seconds: u32::try_from(embassy_time::Instant::now().as_secs())
                                .unwrap_or(u32::MAX),
                            output_enabled: enable.is_set_high(),
                            power_good: pgood.is_high(),
                            restore_pending: restore_at.is_some() || deferred.waiting(),
                        };
                        if let Some(frames) =
                            settings.status(req, node_info, &mut status_sequence, live)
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
                    let need_wait =
                        !enable.eligible() && writable && pgood.is_high() && !settings.inhibited();
                    let result = match deferred.dispatch(req, need_wait, &mut recent) {
                        Dispatch::Wait => {
                            restore_at = None;
                            continue;
                        }
                        Dispatch::Reply(result) => result,
                        Dispatch::Execute => {
                            let old = settings.settings();
                            if req.command == C::EmergencyDisable {
                                enable.set_low();
                                supervision = None;
                                restore_at = None;
                            }
                            let mut result = if !pgood.is_high()
                                && (req.command == C::AcknowledgeEmergency
                                    || matches!(req.command,C::SetCarrierPolicy(p) if p.enabled))
                            {
                                Err(CommandResult::HardwareFault)
                            } else if writable || req.command == C::EmergencyDisable {
                                settings.command(req.command)
                            } else {
                                Err(CommandResult::NotReady)
                            };
                            if settings.inhibited() {
                                enable.set_low();
                                supervision = None;
                                restore_at = None;
                            } else if result.is_ok()
                                && matches!(req.command, C::SetCarrierPolicy(_))
                            {
                                restore_at = None;
                                let Settings::Carrier(policy) = settings.settings() else {
                                    unreachable!()
                                };
                                if !policy.enabled {
                                    enable.set_low();
                                    supervision = None;
                                } else if !enable.is_set_high() || old != settings.settings() {
                                    startup_trace.begin(2);
                                    let applied = persistent::enable_policy(
                                        &mut startup_trace,
                                        policy,
                                        &mut enable,
                                        &pgood,
                                        &ina,
                                        &mut module,
                                        &mut i2c,
                                    )
                                    .await;
                                    result = applied.as_ref().map(|_| ()).map_err(|e| *e);
                                    if applied.is_err() {
                                        // A rejected explicit enable must not become a future cold-start enable.
                                        let disabled = pdcan_types::CarrierPolicy {
                                            enabled: false,
                                            ..policy
                                        };
                                        if let Err(storage) =
                                            settings.command(C::SetCarrierPolicy(disabled))
                                        {
                                            result = Err(storage);
                                        }
                                    }
                                    supervision = applied.ok();
                                    first_error = None;
                                }
                            }
                            recent.remember(req, result);
                            result
                        }
                    };
                    if route.is_none() {
                        // Unassigned carriers obey broadcast emergency disable silently.
                        continue;
                    }
                    let response = settings::reply(node, req, result);
                    let frame = FdFrame::new(
                        Header::new_fd(
                            embedded_can::ExtendedId::new(response.id().get())
                                .unwrap()
                                .into(),
                            u8::try_from(response.payload().len())
                                .expect("CAN FD payload is at most 64 bytes"),
                            false,
                            true,
                        ),
                        response.payload(),
                    )
                    .unwrap();
                    let _ =
                        embassy_time::with_timeout(Duration::from_millis(50), bus.write_fd(&frame))
                            .await;
                    continue;
                }
                if let Ok(id) = pdcan_protocol::ExtendedId::new(id.as_raw())
                    && let Some(frame) = updater.respond(id, packet.data(), || {
                        #[cfg(any(
                            not(feature = "carrier-warm-update"),
                            feature = "persistent-settings"
                        ))]
                        enable.set_low();
                        boot.mark_updated()
                            .map_err(|_| pdcan_types::UpdateError::Storage)
                    })
                    && let Some(id) = embedded_can::ExtendedId::new(frame.id().get())
                    && let Ok(reply) = FdFrame::new(
                        Header::new_fd(
                            id.into(),
                            u8::try_from(frame.payload().len())
                                .expect("CAN FD payload is at most 64 bytes"),
                            false,
                            true,
                        ),
                        frame.payload(),
                    )
                {
                    #[cfg(feature = "persistent-settings")]
                    if deferred.waiting()
                        && let Ok(ack) =
                            pdcan_protocol::decode_firmware_ack(frame.id(), frame.payload())
                        && ack.error == pdcan_types::UpdateError::None
                        && matches!(
                            ack.state,
                            pdcan_types::UpdateState::Receiving
                                | pdcan_types::UpdateState::Activating
                        )
                    {
                        deferred.cancel(pdcan_protocol::CommandResult::NotReady, &mut recent);
                        if let Some((req, reason)) = deferred.take_cancellation() {
                            let _ = embassy_time::with_timeout(
                                Duration::from_millis(20),
                                bus.write_fd(&to_fd(settings::reply(node, req, Err(reason)))),
                            )
                            .await;
                        }
                    }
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
        #[cfg(feature = "deploy")]
        let Some(reply_id) = addressed_diag
            .map(|id| embedded_can::Id::Extended(embedded_can::ExtendedId::new(id.get()).unwrap()))
        else {
            continue;
        };
        #[cfg(not(feature = "deploy"))]
        let reply_id: embedded_can::Id = {
            if packet.id() != &req.into() || packet.header().rtr() {
                continue;
            }
            StandardId::new(diag::RESPONSE_ID).unwrap().into()
        };
        #[cfg(feature = "diag-startup-trace")]
        if packet.header().fdcan()
            && packet.header().bit_rate_switching()
            && let Some(data) =
                startup_trace.reply(packet.data(), enable.is_set_high(), pgood.is_high())
        {
            let frame = FdFrame::new(Header::new_fd(reply_id, 32, false, true), &data).unwrap();
            let _ =
                embassy_time::with_timeout(Duration::from_millis(50), bus.write_fd(&frame)).await;
            continue;
        }
        #[cfg(feature = "persistent-settings")]
        if packet.header().fdcan()
            && packet.header().bit_rate_switching()
            && let Some(data) = settings.readback(packet.data())
        {
            let frame = FdFrame::new(Header::new_fd(reply_id, 48, false, true), &data).unwrap();
            let _ =
                embassy_time::with_timeout(Duration::from_millis(50), bus.write_fd(&frame)).await;
            continue;
        }
        #[cfg(feature = "persistent-settings")]
        if packet.data().get(1).is_none_or(|op| {
            !matches!(
                *op,
                diag::STATUS
                    | diag::INA_SAMPLE
                    | diag::MODULE_SAMPLE
                    | diag::PDO_SETTINGS
                    | diag::MODULE_STATUS
                    | diag::IDENTITY
            )
        }) {
            continue;
        }
        if packet.header().fdcan()
            && packet.header().bit_rate_switching()
            && let Ok(request) = <&pdcan_protocol::diag_bus::Frame>::try_from(packet.data())
            && request[0] == diag::VERSION
            && request[10] == node
            && (pdcan_protocol::diag_bus::PROBE..=pdcan_protocol::diag_bus::UPDATE)
                .contains(&request[1])
        {
            let known = (request[12] == DEFAULT_ADDRESS).then_some(&mut module);
            let response = pdcan_drivers::diag_bus::handle(
                &mut i2c,
                known,
                enable.is_set_high(),
                &mut bus_cache,
                request,
            )
            .await;
            #[cfg(feature = "diag-policy-recovery")]
            if request[12] == DEFAULT_ADDRESS
                && response[18] == 0
                && (matches!(
                    request[1],
                    pdcan_protocol::diag_bus::WRITE | pdcan_protocol::diag_bus::UPDATE
                ) || (request[1] == pdcan_protocol::diag_bus::TRANSFER && request[16] > 1))
            {
                // Manual raw register writes take ownership until the next managed command.
                supervision = None;
                first_error = None;
            }

            bus.write_fd(
                &FdFrame::new(Header::new_fd(reply_id, 64, false, true), &response).unwrap(),
            )
            .await;
            continue;
        }
        #[cfg(feature = "diag-irq-test")]
        if packet.header().fdcan()
            && packet.header().bit_rate_switching()
            && let Some(response) = irq_observer::snapshot(packet.data())
        {
            bus.write_fd(
                &FdFrame::new(Header::new_fd(reply_id, 48, false, true), &response).unwrap(),
            )
            .await;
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
            use pdcan_drivers::sw3538::AdcChannel::{
                InputVoltage, OutputVoltage, Port1Current, Port2Current,
            };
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
                        i32::try_from(m.bus_voltage_mv).map_err(|_| 2u8)?,
                        m.shunt_voltage_uv,
                        m.current_ma,
                        i32::try_from(m.power_mw).map_err(|_| 2u8)?,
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
                        *field = i32::try_from(
                            module
                                .read_adc(&mut i2c, channel)
                                .await
                                .map_err(|_| 2u8)?
                                .value(),
                        )
                        .map_err(|_| 2u8)?;
                    }
                }
                Ok(())
            }
            .await;
            response[10] = result.err().unwrap_or(0);
            for (chunk, value) in response[12..].as_chunks_mut::<4>().0.iter_mut().zip(fields) {
                chunk.copy_from_slice(&value.to_le_bytes());
            }

            bus.write_fd(
                &FdFrame::new(
                    Header::new_fd(reply_id, 48, false, packet.header().bit_rate_switching()),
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
                    #[cfg(feature = "diag-irq-test")]
                    128 if !classic && enable.is_set_high() => {
                        // Deliberately omit ON's policy writes to expose MOD1 reset defaults.
                        #[cfg(feature = "diag-recovery-test")]
                        irq_observer::start_fault_window();
                        enable.set_low();
                        embassy_time::Timer::after_millis(800).await;
                        enable.set_high();
                        0
                    }
                    #[cfg(feature = "diag-recovery-test")]
                    129 if !classic && enable.is_set_high() => {
                        // Select the extended bank behind the driver's back. Require the
                        // 20 V test signature before acknowledging and resetting.
                        let selected = async {
                            for byte in [0x20, 0x40, 0x80, 0x81] {
                                i2c.write(DEFAULT_ADDRESS, &[0x10, byte]).await?;
                            }
                            let mut value = [0];
                            i2c.write_read(DEFAULT_ADDRESS, &[0x24], &mut value).await?;
                            Ok::<_, i2c::Error>(value[0] == 8)
                        }
                        .await;
                        if selected == Ok(true) {
                            response[11] = 1;
                            response[12] = 8;

                            bus.write_fd(
                                &FdFrame::new(Header::new_fd(reply_id, 16, false, true), &response)
                                    .unwrap(),
                            )
                            .await;
                            embassy_time::Timer::after_millis(10).await;
                            embassy_stm32::pac::RCC.csr2().modify(|r| r.set_rmvf(true));
                            carrier_power_handoff::request();
                            cortex_m::peripheral::SCB::sys_reset();
                        }
                        enable.set_low();
                        2
                    }
                    diag::STATUS => 0,
                    diag::ON => {
                        if enable.is_set_high() {
                            0
                        } else {
                            saved_controls = None;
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
                                let plan = startup_plan()?;
                                module
                                    .apply_fixed_pdo_plan(&mut i2c, plan)
                                    .await
                                    .map_err(|_| 2u8)?;
                                if !module
                                    .verify_fixed_pdo_plan(&mut i2c, plan)
                                    .await
                                    .map_err(|_| 2u8)?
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
                            if cfg!(feature = "diag-policy-9v") && request[1] != diag::PDO_SETTINGS
                            {
                                return Err(6u8);
                            }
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
                    diag::USB_C_PATH | diag::USB_C_IGNORE_NO_LOAD => {
                        let result = async {
                            let change = request[1] == diag::USB_C_IGNORE_NO_LOAD;
                            if change
                                && module.port_controls(&mut i2c).await.map_err(|_| 2u8)?[..3]
                                    != [0, 0, 0]
                            {
                                return Err(6u8);
                            }
                            let regs =
                                module.usb_c_path(&mut i2c, change).await.map_err(|_| 2u8)?;
                            if change && regs[2] & 32 != 0 {
                                return Err(4u8);
                            }
                            response[12..15].copy_from_slice(&regs);
                            Ok(())
                        }
                        .await;
                        result.err().unwrap_or(0)
                    }
                    diag::TYPEC_LIMIT | diag::TYPEC_1500 | diag::TYPEC_3000 => {
                        let result = async {
                            if request[1] != diag::TYPEC_LIMIT {
                                let controls =
                                    module.port_controls(&mut i2c).await.map_err(|_| 2u8)?;
                                if controls[..3] != [0, 0, 0] {
                                    return Err(6u8);
                                }
                                module
                                    .set_typec_3a(&mut i2c, request[1] == diag::TYPEC_3000)
                                    .await
                                    .map_err(|_| 2u8)?;
                            }
                            let regs = module
                                .typec_current_registers(&mut i2c)
                                .await
                                .map_err(|_| 2u8)?;
                            if request[1] != diag::TYPEC_LIMIT
                                && ((regs[0] & 8 != 0) != (request[1] == diag::TYPEC_3000))
                            {
                                return Err(4u8);
                            }
                            response[12..14].copy_from_slice(&regs);
                            Ok(())
                        }
                        .await;
                        result.err().unwrap_or(0)
                    }
                    diag::PORT_CONTROLS
                    | diag::CC_UNDRIVE
                    | diag::FIXED_5V
                    | diag::TYPEC_ONLY
                    | diag::PORT_RESTORE => {
                        let result = async {
                            let state = module.port_controls(&mut i2c).await.map_err(|_| 2u8)?;
                            if request[1] == diag::PORT_CONTROLS {
                                response[12..].copy_from_slice(&state);
                                return Ok(());
                            }
                            let mut desired = state;
                            match request[1] {
                                diag::CC_UNDRIVE => desired[0] = 2,
                                diag::TYPEC_ONLY => {
                                    desired[1] = 0;
                                    desired[2] = 0;
                                }
                                diag::FIXED_5V => {
                                    // Require manual PPS configuration (0x125 bit 6 clear).
                                    if module.pdo_settings(&mut i2c).await.map_err(|_| 2u8)?[1]
                                        & 0x40
                                        != 0
                                    {
                                        return Err(6u8);
                                    }
                                    desired[3] = 0;
                                }
                                _ => desired = saved_controls.ok_or(3u8)?,
                            }
                            saved_controls.get_or_insert(state);
                            module
                                .apply_port_controls(&mut i2c, desired)
                                .await
                                .map_err(|_| 2u8)?;
                            let actual = module.port_controls(&mut i2c).await.map_err(|_| 2u8)?;
                            if actual != desired {
                                return Err(4u8);
                            }
                            response[12..].copy_from_slice(&actual);
                            if request[1] == diag::PORT_RESTORE {
                                saved_controls = None;
                            }
                            Ok(())
                        }
                        .await;
                        result.err().unwrap_or(0)
                    }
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
                #[cfg(feature = "diag-policy-recovery")]
                if response[10] == 0 {
                    if !enable.is_set_high() {
                        supervision = None;
                        first_error = None;
                    } else if matches!(request[1], diag::FIXED_5V)
                        || (supervision.is_some()
                            && matches!(
                                request[1],
                                diag::FIVE_VOLTS
                                    | diag::RESTORE
                                    | diag::PDO_100W
                                    | diag::PDO_100W_UNMARKED
                                    | diag::CC_UNDRIVE
                                    | diag::PORT_RESTORE
                                    | diag::TYPEC_ONLY
                                    | diag::TYPEC_1500
                                    | diag::TYPEC_3000
                                    | diag::USB_C_IGNORE_NO_LOAD
                            ))
                    {
                        if let Ok(policy) = module.live_policy(&mut i2c).await {
                            supervision = Some(policy);
                            first_error = None;
                        } else {
                            enable.set_low();
                            supervision = None;
                            first_error = None;
                            response[10] = 2;
                        }
                    }
                }
                response[11] = u8::from(enable.is_set_high());
                last = Some((*request, response));
                response
            }
        };

        if classic {
            let frame = FdFrame::new(
                Header::new(reply_id, 8, false),
                &diag::classic_response(&response),
            )
            .unwrap();
            bus.write_fd(&frame).await;
            continue;
        }
        let header = Header::new_fd(reply_id, 16, false, packet.header().bit_rate_switching());
        bus.write_fd(&FdFrame::new(header, &response).unwrap())
            .await;
    }
}
