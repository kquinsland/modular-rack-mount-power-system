//! Restore the verified policy through the same SW3538 driver as bring-up.
use embassy_stm32::{
    gpio::{Input, Output},
    i2c::{I2c, Master},
    mode::Async,
};
use embassy_time::{Duration, Instant, Timer};
use pdcan_drivers::{
    ina237::Ina237,
    sw3538::{FixedPdoPlan, LivePortPolicy, Sw3538},
};
use pdcan_protocol::CommandResult;
use pdcan_types::CarrierPolicy;

/// Track the GPIO edge itself. A repeated disable while already low does not
/// extend cooldown. After reset we can only guarantee off time since pin initialization.
pub struct ModuleEnable<'d> {
    pin: Output<'d>,
    off: carrier_firmware::restart::MinimumOff,
}

impl<'d> ModuleEnable<'d> {
    pub fn new(pin: Output<'d>) -> Self {
        Self {
            pin,
            off: carrier_firmware::restart::MinimumOff::new(Instant::now().as_micros()),
        }
    }
    pub fn set_low(&mut self) {
        let was_high = self.pin.is_set_high();
        self.pin.set_low();
        self.off.observe_low(was_high, Instant::now().as_micros());
    }
    pub fn set_high(&mut self) {
        self.pin.set_high();
    }
    pub fn is_set_high(&self) -> bool {
        self.pin.is_set_high()
    }
    pub fn is_set_low(&self) -> bool {
        self.pin.is_set_low()
    }
    pub fn eligible(&self) -> bool {
        self.is_set_high() || self.off.eligible(Instant::now().as_micros())
    }
}

#[derive(Clone, Copy, Default)]
#[repr(u8)]
pub enum Stage {
    #[default]
    Idle,
    InitialPgood,
    InaIdentity,
    InaConfiguration,
    InaMeasurement,
    Mod1BankSync,
    Mod1Identity,
    ApplyPlan,
    VerifyPlan,
    ServiceIrq,
    ReadLivePolicy,
    SendCapabilities,
    FinalPgood,
}

#[derive(Clone, Copy, Default)]
#[repr(u8)]
pub enum Stop {
    #[default]
    None,
    StartupCheck,
    PgoodDuringReadiness,
    StartupDeadline,
    PgoodAfterEnable,
    Supervision,
}

// Volatile observations only. The bench reads the last attempt after capture;
// the normal build has no reader and the optimizer can discard these fields.
#[derive(Default)]
pub struct StartupTrace {
    #[cfg(feature = "diag-startup-trace")]
    origin: u8, // 1 cold restore, 2 explicit enable
    stage: Stage,
    cause: Stop,
    result: u8,
    elapsed_ms: u32,
    start: Option<Instant>,
}

impl StartupTrace {
    pub fn begin(&mut self, _origin: u8) {
        *self = Self {
            #[cfg(feature = "diag-startup-trace")]
            origin: _origin,
            start: cfg!(feature = "diag-startup-trace").then(Instant::now),
            ..Self::default()
        };
    }

    pub fn finish(&mut self, cause: Stop, result: CommandResult) {
        self.cause = cause;
        self.result = result as u8;
        self.elapsed_ms = self.start.map_or(0, |t| {
            u32::try_from(t.elapsed().as_millis()).unwrap_or(u32::MAX)
        });
    }

    #[cfg(feature = "diag-startup-trace")]
    pub fn reply(&self, request: &[u8], enabled: bool, pgood: bool) -> Option<[u8; 32]> {
        // Diagnostic FD opcode 33, schema 1. Echo the nonce like other bench replies.
        if request.len() != 16
            || request[..2] != [pdcan_protocol::diag::VERSION, 33]
            || request[10..] != [0; 6]
        {
            return None;
        }
        let mut data = [0; 32];
        data[..10].copy_from_slice(&request[..10]);
        data[10..18].copy_from_slice(&[
            0,
            enabled as u8,
            1,
            self.origin,
            self.stage as u8,
            self.cause as u8,
            self.result,
            pgood as u8,
        ]);
        data[18..22].copy_from_slice(&self.elapsed_ms.to_le_bytes());
        Some(data)
    }
}

async fn preflight(
    trace: &mut StartupTrace,
    pgood: &Input<'_>,
    ina: &Ina237,
    bus: &mut I2c<'_, Async, Master>,
) -> bool {
    let mut manufacturer = [0; 2];
    trace.stage = Stage::InitialPgood;
    if !pgood.is_high() {
        return false;
    }
    trace.stage = Stage::InaIdentity;
    if bus
        .write_read(
            pdcan_drivers::ina237::DEFAULT_ADDRESS,
            &[0x3e],
            &mut manufacturer,
        )
        .await
        .is_err()
        || manufacturer != 0x5449u16.to_be_bytes()
    {
        return false;
    }
    trace.stage = Stage::InaConfiguration;
    if ina.configure(bus).await.is_err() {
        return false;
    }
    trace.stage = Stage::InaMeasurement;
    ina.read_measurement(bus).await.is_ok()
}

pub async fn enable_policy(
    trace: &mut StartupTrace,
    policy: CarrierPolicy,
    enable: &mut ModuleEnable<'_>,
    pgood: &Input<'_>,
    ina: &Ina237,
    module: &mut Sw3538,
    bus: &mut I2c<'_, Async, Master>,
) -> Result<LivePortPolicy, CommandResult> {
    if !enable.eligible() {
        return Err(CommandResult::NotReady);
    }
    let plan = FixedPdoPlan::from_policy(policy).map_err(|_| CommandResult::InvalidArgument)?;
    if !preflight(trace, pgood, ina, bus).await {
        enable.set_low();
        trace.finish(Stop::StartupCheck, CommandResult::HardwareFault);
        return Err(CommandResult::HardwareFault);
    }
    enable.set_high();
    // MOD1 needs a quiet power-up interval. Bound the entire operation so a
    // stalled write or readback also releases PD_ENABLE before the port negotiates.
    let startup = async {
        Timer::after_millis(120).await;
        loop {
            trace.stage = Stage::Mod1BankSync;
            if module.synchronize_retained_bank(bus).await.is_ok() {
                trace.stage = Stage::Mod1Identity;
                if module.read_identity(bus).await.is_ok() {
                    break;
                }
            }
            if !pgood.is_high() {
                trace.cause = Stop::PgoodDuringReadiness;
                return Err(CommandResult::NotReady);
            }
            Timer::after_millis(1).await;
        }
        trace.stage = Stage::ApplyPlan;
        module
            .apply_fixed_pdo_plan(bus, plan)
            .await
            .map_err(|_| CommandResult::HardwareFault)?;
        trace.stage = Stage::VerifyPlan;
        if !module
            .verify_fixed_pdo_plan(bus, plan)
            .await
            .map_err(|_| CommandResult::HardwareFault)?
        {
            return Err(CommandResult::VerifyFailed);
        }
        trace.stage = Stage::ServiceIrq;
        module
            .service_port_irq(bus)
            .await
            .map_err(|_| CommandResult::HardwareFault)?;
        trace.stage = Stage::ReadLivePolicy;
        let desired = module
            .live_policy(bus)
            .await
            .map_err(|_| CommandResult::HardwareFault)?;
        trace.stage = Stage::SendCapabilities;
        module
            .send_source_capabilities(bus)
            .await
            .map_err(|_| CommandResult::HardwareFault)?;
        trace.stage = Stage::FinalPgood;
        if !pgood.is_high() {
            return Err(CommandResult::HardwareFault);
        }
        Ok(desired)
    };
    let result =
        if let Ok(result) = embassy_time::with_timeout(Duration::from_millis(250), startup).await {
            result
        } else {
            trace.cause = Stop::StartupDeadline;
            Err(CommandResult::NotReady)
        };
    match &result {
        Err(error) => {
            enable.set_low();
            trace.finish(
                match trace.cause {
                    Stop::None => Stop::StartupCheck,
                    cause => cause,
                },
                *error,
            );
        }
        Ok(_) => trace.finish(Stop::None, CommandResult::Ok),
    }
    result
}
