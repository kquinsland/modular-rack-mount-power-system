//! Bench trial only. Each node announces its timing, then echoes on a distinct ID.
use embassy_stm32::{
    can::{
        self, CanConfigurator,
        config::GlobalFilter,
        filter::{Action, FilterType, StandardFilter, StandardFilterSlot},
        frame::{FdFrame, Header},
    },
    peripherals,
    wdg::IndependentWatchdog,
};
use embassy_time::{Duration, Instant, Timer, with_timeout};

embassy_stm32::bind_interrupts!(pub struct Irqs {
    FDCAN1_IT0 => can::IT0InterruptHandler<peripherals::FDCAN1>;
    FDCAN1_IT1 => can::IT1InterruptHandler<peripherals::FDCAN1>;
});

const NOMINAL: u32 = if cfg!(feature = "rate-control") {
    500_000
} else {
    1_000_000
};

pub const DATA: u32 = if cfg!(feature = "rate-8m") {
    8_000_000
} else if cfg!(feature = "rate-4m") {
    4_000_000
} else {
    2_000_000
};

pub fn clocks() -> embassy_stm32::Config {
    let mut cfg = embassy_stm32::Config::default();
    cfg.rcc.hsi.as_mut().unwrap().sys_div = if DATA == 8_000_000 {
        embassy_stm32::rcc::HsiSysDiv::DIV1
    } else {
        embassy_stm32::rcc::HsiSysDiv::DIV2
    };
    cfg
}

pub async fn run(
    mut cfg: CanConfigurator<'_>,
    mut dog: IndependentWatchdog<'_, peripherals::IWDG>,
    id: u16,
) -> ! {
    dog.unleash();
    // Leave time to activate the other staged node at the baseline bitrate.
    for _ in 0..12 {
        dog.pet();
        Timer::after_secs(1).await;
    }
    cfg.set_bitrate(NOMINAL);
    cfg.set_fd_data_bitrate(DATA, false);
    cfg.set_config(cfg.config().set_global_filter(GlobalFilter::reject_all()));
    let req = embedded_can::StandardId::new(id).unwrap();
    let resp = embedded_can::StandardId::new(id + 1).unwrap();
    cfg.properties().set_standard_filter(
        StandardFilterSlot::_0,
        StandardFilter {
            filter: FilterType::DedicatedSingle(req),
            action: Action::StoreInFifo0,
        },
    );
    let mut bus = cfg.into_normal_mode();
    if DATA >= 4_000_000 {
        // Embassy 0.6 writes the segments but omits DBTP.TDC. Set the
        // secondary sample point offset in kernel-clock periods (RM0490).
        let regs = embassy_stm32::pac::FDCAN1;
        regs.cccr().modify(|w| w.set_init(true));
        while !regs.cccr().read().init() {}
        regs.cccr().modify(|w| w.set_cce(true));
        let timing = regs.dbtp().read();
        let offset = (timing.dbrp() + 1) * (timing.dtseg1() + 2);
        regs.tdcr().write(|w| w.set_tdco(offset));
        regs.dbtp().modify(|w| w.set_tdc(true));
        assert!(regs.dbtp().read().tdc() && regs.tdcr().read().tdco() == offset);
        regs.cccr().modify(|w| w.set_init(false));
        while regs.cccr().read().init() {}
    }
    let until = Instant::now() + Duration::from_secs(180);
    let ready_id = embedded_can::StandardId::new(if id == 0x5b2 { 0x5b6 } else { 0x5b7 }).unwrap();
    let mut timing = [0u8; 8];
    timing[..4].copy_from_slice(&NOMINAL.to_le_bytes());
    timing[4..].copy_from_slice(&DATA.to_le_bytes());
    let ready = FdFrame::new(Header::new_fd(ready_id.into(), 8, false, true), &timing).unwrap();
    let mut announce_at = Some(Instant::now());
    while Instant::now() < until {
        dog.pet();
        if announce_at.is_some_and(|at| Instant::now() >= at) {
            let _ = with_timeout(Duration::from_millis(50), bus.write_fd(&ready)).await;
            announce_at = Some(Instant::now() + Duration::from_millis(500));
        }
        let Ok(Ok(rx)) = with_timeout(Duration::from_millis(200), bus.read_fd()).await else {
            continue;
        };
        let f = &rx.frame;
        if f.id() == &req.into()
            && f.header().fdcan()
            && f.header().bit_rate_switching()
            && !f.header().rtr()
            && f.data().len() == 64
        {
            announce_at = None;
            let reply =
                FdFrame::new(Header::new_fd(resp.into(), 64, false, true), f.data()).unwrap();
            let _ = with_timeout(Duration::from_millis(50), bus.write_fd(&reply)).await;
        }
    }
    // No mark_booted. An OTA-staged trial reverts to its original image.
    cortex_m::peripheral::SCB::sys_reset()
}
