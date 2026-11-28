use embedded_hal_async::i2c::I2c;
use pdcan_types::{CarrierPolicy, InvalidPdLimits, PdLimits};

/// Register addresses confirmed by SW3538 register-list revision `RG108_3_v1.2`.
pub mod register {
    pub const CHIP_VERSION: u16 = 0x0000;
    pub const SYSTEM_MAX_POWER: u16 = 0x0002;
    pub const FAST_CHARGE_STATUS: u16 = 0x0009;
    pub const SYSTEM_STATUS: u16 = 0x000A;
    pub const ONLINE_STATUS: u16 = 0x000D;
    pub const I2C_ENABLE_AND_BANK: u16 = 0x0010;
    pub const PORT_CONTROL: u16 = 0x0011;
    pub const FORCE_ENABLE: u16 = 0x0015;
    pub const FORCE_CONTROL: u16 = 0x0016;
    pub const APPLY_FORCED_CURRENT: u16 = 0x0017;
    pub const FORCED_CURRENT_LOW: u16 = 0x0038;
    pub const FORCED_CURRENT_HIGH: u16 = 0x0039;
    pub const FORCE_ADC_ON: u16 = 0x0018;
    pub const ADC_SELECT: u16 = 0x0040;
    pub const ADC_DATA_LOW: u16 = 0x0041;
    pub const ADC_DATA_HIGH: u16 = 0x0042;
    pub const ADC_NTC_CONFIG: u16 = 0x0044;
    pub const PD_COMMAND: u16 = 0x00A7;
    pub const RETURN_TO_BASE_BANK: u16 = 0x0180;
    pub const PD_CONTROL: u16 = 0x0122;
    pub const PD_VOLTAGE_ENABLE: u16 = 0x0124;
    pub const PD_FIXED_CURRENT_CONTROL: u16 = 0x0125;
    pub const PD_5V_CURRENT_HIGH: u16 = 0x0126;
    pub const PD_9V_CURRENT_HIGH: u16 = 0x0127;
    pub const PD_12V_CURRENT_HIGH: u16 = 0x0128;
    pub const PD_15V_CURRENT_HIGH: u16 = 0x0129;
    pub const PD_20V_CURRENT_HIGH: u16 = 0x012A;
    pub const PD_FIXED_CURRENT_LOW: u16 = 0x012B;
}

pub const WRITE_ENABLE_SEQUENCE: [u8; 3] = [0x20, 0x40, 0x80];
pub const DEFAULT_ADDRESS: u8 = 0x3C;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegisterWrite {
    pub register: u16,
    pub value: u8,
}

pub const WRITE_ENABLE_WRITES: [RegisterWrite; 3] = [
    RegisterWrite {
        register: register::I2C_ENABLE_AND_BANK,
        value: WRITE_ENABLE_SEQUENCE[0],
    },
    RegisterWrite {
        register: register::I2C_ENABLE_AND_BANK,
        value: WRITE_ENABLE_SEQUENCE[1],
    },
    RegisterWrite {
        register: register::I2C_ENABLE_AND_BANK,
        value: WRITE_ENABLE_SEQUENCE[2],
    },
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Bank {
    Base,
    Extended,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error<E> {
    Bus(E),
    BankStateUnknown,
    UnsupportedRegister(u16),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Identity {
    pub chip_version: u8,
    pub system_max_power_w: u8,
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Status {
    pub buck_enabled: bool,
    pub port_1_enabled: bool,
    pub port_2_enabled: bool,
    pub port_1_online: bool,
    pub port_2_online: bool,
    pub pd_revision: u8,
    pub protocol: u8,
    pub fast_charge: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum AdcChannel {
    Port1Current = 1,
    Port2Current = 2,
    OutputVoltage = 5,
    InputVoltage = 6,
    NtcVoltage = 7,
    ConvertedOutputVoltage = 11,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdcUnit {
    Microamps,
    Microvolts,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdcSample {
    pub raw: u16,
    pub units_per_bit: u16,
    pub unit: AdcUnit,
}

impl AdcSample {
    pub const fn value(self) -> u32 {
        self.raw as u32 * self.units_per_bit as u32
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForcedCurrentEncodingError {
    BelowHardwareMinimum,
    AboveV1Maximum,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ForcedCurrentLimit {
    pub register_value: u8,
    pub effective_ma: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FixedPdoPlan {
    pub pd_enabled: bool,
    pub enabled_voltage_bits: u8,
    pub current_5v_10ma: u16,
    pub current_9v_10ma: u16,
    pub current_12v_10ma: u16,
    pub current_15v_10ma: u16,
    pub current_20v_10ma: u16,
}

impl FixedPdoPlan {
    pub fn from_policy(policy: CarrierPolicy) -> Result<Self, PolicyError> {
        let limits = policy.pd_limits.ok_or(PolicyError::PdLimitsRequired)?;
        limits
            .validate_sw3538(PdLimits::SW3538_SAFE_MAX, policy.enabled)
            .map_err(PolicyError::Limits)?;
        if !policy.enabled {
            return Ok(Self {
                pd_enabled: false,
                enabled_voltage_bits: 0,
                current_5v_10ma: 0,
                current_9v_10ma: 0,
                current_12v_10ma: 0,
                current_15v_10ma: 0,
                current_20v_10ma: 0,
            });
        }

        let current_for = |voltage_mv: u32| {
            if voltage_mv > limits.max_voltage_mv {
                return 0;
            }
            let power_limited_ma = limits.max_power_mw.saturating_mul(1_000) / voltage_mv;
            let current_ma = limits.max_current_ma.min(power_limited_ma);
            u16::try_from(current_ma / 10)
                .unwrap_or(u16::MAX)
                .min(0x03FF)
        };
        let [v9, v12, v15, v20] = [9_000, 12_000, 15_000, 20_000].map(current_for);
        Ok(Self {
            pd_enabled: true,
            enabled_voltage_bits: u8::from(v9 != 0)
                | (u8::from(v12 != 0) << 1)
                | (u8::from(v15 != 0) << 2)
                | (u8::from(v20 != 0) << 3),
            current_5v_10ma: current_for(5_000),
            current_9v_10ma: v9,
            current_12v_10ma: v12,
            current_15v_10ma: v15,
            current_20v_10ma: v20,
        })
    }

    fn current_registers(self) -> [(u16, u8); 6] {
        [
            (
                register::PD_5V_CURRENT_HIGH,
                (self.current_5v_10ma >> 2).to_le_bytes()[0],
            ),
            (
                register::PD_9V_CURRENT_HIGH,
                (self.current_9v_10ma >> 2).to_le_bytes()[0],
            ),
            (
                register::PD_12V_CURRENT_HIGH,
                (self.current_12v_10ma >> 2).to_le_bytes()[0],
            ),
            (
                register::PD_15V_CURRENT_HIGH,
                (self.current_15v_10ma >> 2).to_le_bytes()[0],
            ),
            (
                register::PD_20V_CURRENT_HIGH,
                (self.current_20v_10ma >> 2).to_le_bytes()[0],
            ),
            (register::PD_FIXED_CURRENT_LOW, self.fixed_current_low()),
        ]
    }

    pub const fn fixed_current_low(self) -> u8 {
        ((self.current_20v_10ma.to_le_bytes()[0] & 0x03) << 6)
            | ((self.current_15v_10ma.to_le_bytes()[0] & 0x03) << 4)
            | ((self.current_12v_10ma.to_le_bytes()[0] & 0x03) << 2)
            | (self.current_9v_10ma.to_le_bytes()[0] & 0x03)
    }
}

pub const fn encode_forced_current_limit(
    requested_ma: u16,
) -> Result<ForcedCurrentLimit, ForcedCurrentEncodingError> {
    if requested_ma < 1_000 {
        return Err(ForcedCurrentEncodingError::BelowHardwareMinimum);
    }
    if requested_ma > 5_000 {
        return Err(ForcedCurrentEncodingError::AboveV1Maximum);
    }

    let steps = (requested_ma - 1_000) / 50;
    Ok(ForcedCurrentLimit {
        register_value: steps.to_le_bytes()[0],
        effective_ma: 1_000 + steps * 50,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PolicyError {
    PdLimitsRequired,
    Limits(InvalidPdLimits),
}

pub fn validate_v1_policy(policy: CarrierPolicy) -> Result<CarrierPolicy, PolicyError> {
    let limits = policy.pd_limits.ok_or(PolicyError::PdLimitsRequired)?;
    limits
        .validate_sw3538(PdLimits::SW3538_SAFE_MAX, policy.enabled)
        .map(|_| policy)
        .map_err(PolicyError::Limits)
}

/// Async local-I2C register driver. Construct it only when external reasoning
/// says bank 0 is active. Any I2C failure makes the tracked bank unknown; the
/// bus owner may call [`Self::assume_base_bank`] only after separately
/// establishing that the assumption is safe.
pub struct Sw3538 {
    address: u8,
    bank: Bank,
}

/// Writable fields used by the diagnostic port commands. Restore PD enable
/// last and exclude volatile status/ADC registers. Preserve reserved bits.
const POLICY_FIELDS: [(u16, u8); 14] = [
    (0x11, 0x02),
    (0x116, 0x80),
    (0x10f, 0x20),
    (0x115, 0x08),
    (0x122, 0x02),
    (0x124, 0xff),
    (0x125, 0xf3),
    (0x126, 0xff),
    (0x127, 0xff),
    (0x128, 0xff),
    (0x129, 0xff),
    (0x12a, 0xff),
    (0x12b, 0xff),
    (0x122, 0x01),
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct LivePortPolicy([u8; POLICY_FIELDS.len()]);

impl LivePortPolicy {
    pub fn permits_advertisement(&self) -> bool {
        self.0[0] == 0 && self.0[POLICY_FIELDS.len() - 1] != 0
    }
}

impl Sw3538 {
    pub async fn live_policy<B: I2c>(
        &mut self,
        bus: &mut B,
    ) -> Result<LivePortPolicy, Error<B::Error>> {
        let mut policy = LivePortPolicy([0; POLICY_FIELDS.len()]);
        for (value, (reg, mask)) in policy.0.iter_mut().zip(POLICY_FIELDS) {
            *value = self.read_register(bus, reg).await? & mask;
        }
        self.return_to_base_bank(bus).await?;
        Ok(policy)
    }

    pub async fn restore_live_policy<B: I2c>(
        &mut self,
        bus: &mut B,
        policy: LivePortPolicy,
    ) -> Result<(), Error<B::Error>> {
        self.modify_protected(bus, register::PD_CONTROL, 1, 0)
            .await?;
        for ((reg, mask), value) in POLICY_FIELDS.into_iter().zip(policy.0) {
            self.modify_protected(bus, reg, mask, value).await?;
        }
        Ok(())
    }

    pub async fn service_port_irq<B: I2c>(&mut self, bus: &mut B) -> Result<(), Error<B::Error>> {
        if self.read_register(bus, register::PORT_CONTROL).await? & 0x80 == 0 {
            self.modify_protected(bus, register::PORT_CONTROL, 0x80, 0x80)
                .await?;
        }
        if self.read_register(bus, 0x28).await? & 7 != 7 {
            self.modify_protected(bus, 0x28, 7, 7).await?;
        }
        let pending = self.read_register(bus, 0x20).await? & 7;
        if pending != 0 {
            self.write_protected(bus, 0x20, pending).await?;
        }
        Ok(())
    }

    pub const fn assuming_base_bank(address: u8) -> Self {
        Self {
            address,
            bank: Bank::Base,
        }
    }

    pub const fn address(&self) -> u8 {
        self.address
    }

    pub fn assume_base_bank(&mut self) {
        self.bank = Bank::Base;
    }

    /// Recover an inherited MOD1 without writing to an ambiguous bank. `RG108_3`
    /// v1.2 reserves 0x16[7:1] and 0x18[3:2,0] as zero in the base bank.
    /// Their extended aliases have distinct reserved-bit values independent of
    /// the configured PDOs. Reject unexpected signatures before any write.
    pub async fn synchronize_retained_bank<B: I2c>(
        &mut self,
        bus: &mut B,
    ) -> Result<(), Error<B::Error>> {
        self.bank = Bank::Unknown;
        for attempt in 0..2 {
            let mut control = [0];
            let mut adc = [0];
            bus.write_read(self.address, &[0x16], &mut control)
                .await
                .map_err(Error::Bus)?;
            bus.write_read(self.address, &[0x18], &mut adc)
                .await
                .map_err(Error::Bus)?;
            if control[0] & 0xfe == 0 && adc[0] & 0x0d == 0 {
                self.bank = Bank::Base;
                return Ok(());
            }
            if attempt != 0 || control[0] & 0x60 != 0x60 || adc[0] & 0x3f != 0x3f {
                break;
            }
            self.write_wire(bus, register::RETURN_TO_BASE_BANK.to_le_bytes()[0], 0)
                .await?;
        }
        Err(Error::BankStateUnknown)
    }

    #[cfg(feature = "recovery-observer")]
    pub async fn record_boot_bank_witnesses<B: I2c>(
        &mut self,
        bus: &mut B,
    ) -> Result<(), Error<B::Error>> {
        self.read_register(bus, 0x24).await?;
        self.voltage_options(bus).await?;
        Ok(())
    }

    pub async fn read_identity<B: I2c>(
        &mut self,
        bus: &mut B,
    ) -> Result<Identity, Error<B::Error>> {
        let chip_version = self.read_register(bus, register::CHIP_VERSION).await? & 0x03;
        let system_max_power_w = self.read_register(bus, register::SYSTEM_MAX_POWER).await? & 0x7F;
        Ok(Identity {
            chip_version,
            system_max_power_w,
        })
    }

    pub async fn read_status<B: I2c>(&mut self, bus: &mut B) -> Result<Status, Error<B::Error>> {
        let system = self.read_register(bus, register::SYSTEM_STATUS).await?;
        let online = self.read_register(bus, register::ONLINE_STATUS).await?;
        let fast_charge = self
            .read_register(bus, register::FAST_CHARGE_STATUS)
            .await?;
        Ok(Status {
            buck_enabled: system & (1 << 2) != 0,
            port_1_enabled: system & 1 != 0,
            port_2_enabled: system & (1 << 1) != 0,
            port_1_online: online & (1 << 1) != 0,
            port_2_online: online & 1 != 0,
            pd_revision: (fast_charge >> 4) & 0x03,
            protocol: fast_charge & 0x0F,
            fast_charge: fast_charge & 0xC0 != 0,
        })
    }

    /// `RG108_3_v1.2` sections 2.14, 2.17 and 2.23: VIN sampling defaults off.
    pub async fn enable_input_voltage_adc<B: I2c>(
        &mut self,
        bus: &mut B,
    ) -> Result<bool, Error<B::Error>> {
        let previous = self.read_register(bus, register::FORCE_ADC_ON).await?;
        let enable = 1 << 6;
        if previous & enable == 0 {
            for value in WRITE_ENABLE_SEQUENCE {
                self.write_protected(bus, register::FORCE_ENABLE, value)
                    .await?;
            }
            self.write_protected(bus, register::FORCE_ADC_ON, previous | enable)
                .await?;
        }
        Ok(self.read_register(bus, register::FORCE_ADC_ON).await? & enable != 0)
    }

    pub async fn read_adc<B: I2c>(
        &mut self,
        bus: &mut B,
        channel: AdcChannel,
    ) -> Result<AdcSample, Error<B::Error>> {
        self.write_protected(bus, register::ADC_SELECT, channel as u8)
            .await?;
        let low = self.read_register(bus, register::ADC_DATA_LOW).await?;
        let high = self.read_register(bus, register::ADC_DATA_HIGH).await?;
        let high_mask = if channel == AdcChannel::ConvertedOutputVoltage {
            0x7F
        } else {
            0x0F
        };
        let raw = u16::from(low) | (u16::from(high & high_mask) << 8);
        let (units_per_bit, unit) = match channel {
            AdcChannel::Port1Current | AdcChannel::Port2Current => (2_500, AdcUnit::Microamps),
            AdcChannel::OutputVoltage => (6_000, AdcUnit::Microvolts),
            AdcChannel::InputVoltage => (10_000, AdcUnit::Microvolts),
            AdcChannel::NtcVoltage => (1_200, AdcUnit::Microvolts),
            AdcChannel::ConvertedOutputVoltage => (1_000, AdcUnit::Microvolts),
        };
        Ok(AdcSample {
            raw,
            units_per_bit,
            unit,
        })
    }

    /// Programs the registry-defined fixed-PDO fields conservatively. This sequence is
    /// compile/fake tested but remains provisional until the one-port hardware spike.
    pub async fn apply_fixed_pdo_plan<B: I2c>(
        &mut self,
        bus: &mut B,
        plan: FixedPdoPlan,
    ) -> Result<(), Error<B::Error>> {
        self.modify_protected(bus, register::PD_CONTROL, 0x01, 0)
            .await?;
        self.write_protected(bus, register::PD_VOLTAGE_ENABLE, plan.enabled_voltage_bits)
            .await?;

        let current_control = 0x20 | (plan.current_5v_10ma.to_le_bytes()[0] & 0x03);
        self.modify_protected(
            bus,
            register::PD_FIXED_CURRENT_CONTROL,
            0xF3,
            current_control,
        )
        .await?;
        for (reg, value) in plan.current_registers() {
            self.write_protected(bus, reg, value).await?;
        }
        self.modify_protected(bus, register::PD_CONTROL, 0x01, u8::from(plan.pd_enabled))
            .await
    }

    /// Check the programmed fixed-PDO fields and that cable-marker policy is enabled.
    pub async fn verify_fixed_pdo_plan<B: I2c>(
        &mut self,
        bus: &mut B,
        plan: FixedPdoPlan,
    ) -> Result<bool, Error<B::Error>> {
        let pd = self.read_register(bus, register::PD_CONTROL).await?;
        let options = self.read_register(bus, register::PD_VOLTAGE_ENABLE).await?;
        let mode = self
            .read_register(bus, register::PD_FIXED_CURRENT_CONTROL)
            .await?;
        let mut matches = pd & 3 == (2 | u8::from(plan.pd_enabled))
            && options == plan.enabled_voltage_bits
            && mode & 0xf3 == (0x20 | (plan.current_5v_10ma.to_le_bytes()[0] & 3));
        for (reg, expected) in plan.current_registers() {
            matches &= self.read_register(bus, reg).await? == expected;
        }
        self.return_to_base_bank(bus).await?;
        Ok(matches)
    }

    /// Port 1 CC undrive, DP/DM protocol enable, PD enable, and optional PDOs.
    /// SW3538 register list, sections 2.11, 2.38, 2.45 and 2.46.
    pub async fn port_controls<B: I2c>(&mut self, bus: &mut B) -> Result<[u8; 4], Error<B::Error>> {
        let mut state = [0; 4];
        for (value, (reg, mask)) in state.iter_mut().zip(Self::PORT_CONTROLS) {
            *value = self.read_register(bus, reg).await? & mask;
        }
        self.return_to_base_bank(bus).await?;
        Ok(state)
    }

    const PORT_CONTROLS: [(u16, u8); 4] = [
        (register::PORT_CONTROL, 2),
        (0x116, 0x80),
        (register::PD_CONTROL, 1),
        (register::PD_VOLTAGE_ENABLE, 0xff),
    ];

    pub async fn apply_port_controls<B: I2c>(
        &mut self,
        bus: &mut B,
        desired: [u8; 4],
    ) -> Result<(), Error<B::Error>> {
        let previous = self.port_controls(bus).await?;
        for ((reg, mask), (before, after)) in Self::PORT_CONTROLS
            .into_iter()
            .zip(previous.into_iter().zip(desired))
        {
            if before != after {
                self.modify_protected(bus, reg, mask, after).await?;
            }
        }
        if desired[0] == 0
            && desired[2] != 0
            && (previous[3] != desired[3] || previous[2] != desired[2])
        {
            self.send_source_capabilities(bus).await?;
        }
        Ok(())
    }

    /// SW3538 register list sections 2.5 and 2.37 (single Type-C port).
    pub async fn typec_current_registers<B: I2c>(
        &mut self,
        bus: &mut B,
    ) -> Result<[u8; 2], Error<B::Error>> {
        let config = self.read_register(bus, 0x115).await?;
        let limit = self.read_register(bus, 0x07).await?;
        Ok([config, limit])
    }

    pub async fn set_typec_3a<B: I2c>(
        &mut self,
        bus: &mut B,
        enabled: bool,
    ) -> Result<(), Error<B::Error>> {
        self.modify_protected(bus, 0x115, 8, u8::from(enabled) << 3)
            .await
    }

    pub async fn usb_c_path<B: I2c>(
        &mut self,
        bus: &mut B,
        ignore_no_load: bool,
    ) -> Result<[u8; 3], Error<B::Error>> {
        if ignore_no_load {
            self.modify_protected(bus, 0x10f, 0x20, 0).await?;
        }
        let regs = [
            self.read_register(bus, 0x114).await?,
            self.read_register(bus, 0x0a).await?,
            self.read_register(bus, 0x10f).await?,
        ];
        self.return_to_base_bank(bus).await?;
        Ok(regs)
    }

    pub async fn set_cc_undriven<B: I2c>(
        &mut self,
        bus: &mut B,
        undriven: bool,
    ) -> Result<(), Error<B::Error>> {
        self.modify_protected(bus, register::PORT_CONTROL, 0x02, u8::from(undriven) << 1)
            .await
    }

    /// Read the enabled optional fixed PDOs, preserving the complete register for restoration.
    pub async fn pdo_settings<B: I2c>(&mut self, bus: &mut B) -> Result<[u8; 4], Error<B::Error>> {
        let policy = self.read_register(bus, register::PD_CONTROL).await?;
        let mode = self
            .read_register(bus, register::PD_FIXED_CURRENT_CONTROL)
            .await?;
        let high = self
            .read_register(bus, register::PD_20V_CURRENT_HIGH)
            .await?;
        let low = self
            .read_register(bus, register::PD_FIXED_CURRENT_LOW)
            .await?;
        self.return_to_base_bank(bus).await?;
        Ok([policy, mode, high, low])
    }

    /// Bench-only: change only Reg0x122 bit 1; the caller must bound the
    /// programmed current and restore defaults by power cycling the module.
    pub async fn ignore_marker_for_advertisement<B: I2c>(
        &mut self,
        bus: &mut B,
    ) -> Result<(), Error<B::Error>> {
        self.modify_protected(bus, register::PD_CONTROL, 2, 0)
            .await?;
        self.send_source_capabilities(bus).await
    }

    pub async fn voltage_options<B: I2c>(&mut self, bus: &mut B) -> Result<u8, Error<B::Error>> {
        let value = self.read_register(bus, register::PD_VOLTAGE_ENABLE).await?;
        self.return_to_base_bank(bus).await?;
        Ok(value)
    }

    pub async fn advertise_voltage_options<B: I2c>(
        &mut self,
        bus: &mut B,
        options: u8,
    ) -> Result<(), Error<B::Error>> {
        self.write_protected(bus, register::PD_VOLTAGE_ENABLE, options)
            .await?;
        self.send_source_capabilities(bus).await
    }

    pub async fn send_source_capabilities<B: I2c>(
        &mut self,
        bus: &mut B,
    ) -> Result<(), Error<B::Error>> {
        self.write_protected(bus, register::PD_COMMAND, 10).await
    }

    async fn modify_protected<B: I2c>(
        &mut self,
        bus: &mut B,
        register: u16,
        mask: u8,
        value: u8,
    ) -> Result<(), Error<B::Error>> {
        let current = self.read_register(bus, register).await?;
        self.write_protected(bus, register, (current & !mask) | (value & mask))
            .await
    }

    pub(crate) async fn read_register<B: I2c>(
        &mut self,
        bus: &mut B,
        register: u16,
    ) -> Result<u8, Error<B::Error>> {
        self.select_bank(bus, register).await?;
        let mut value = [0];
        if let Err(error) = bus
            .write_read(self.address, &[register.to_le_bytes()[0]], &mut value)
            .await
        {
            self.bank = Bank::Unknown;
            return Err(Error::Bus(error));
        }
        #[cfg(feature = "recovery-observer")]
        recovery_observer::read(register, value[0]);
        Ok(value[0])
    }

    pub(crate) async fn write_protected<B: I2c>(
        &mut self,
        bus: &mut B,
        register: u16,
        value: u8,
    ) -> Result<(), Error<B::Error>> {
        #[cfg(feature = "recovery-observer")]
        recovery_observer::write_attempt(register);
        self.return_to_base_bank(bus).await?;
        for unlock in WRITE_ENABLE_SEQUENCE {
            self.write_wire(bus, register::I2C_ENABLE_AND_BANK.to_le_bytes()[0], unlock)
                .await?;
        }
        if register >= 0x0100 {
            if register > 0x014F {
                return Err(Error::UnsupportedRegister(register));
            }
            self.write_wire(bus, register::I2C_ENABLE_AND_BANK.to_le_bytes()[0], 0x81)
                .await?;
            self.bank = Bank::Extended;
        }
        self.write_wire(bus, register.to_le_bytes()[0], value)
            .await?;
        if register >= 0x0100 {
            self.return_to_base_bank(bus).await?;
        }
        Ok(())
    }

    async fn select_bank<B: I2c>(
        &mut self,
        bus: &mut B,
        register: u16,
    ) -> Result<(), Error<B::Error>> {
        match register {
            0x0000..=0x00FF => self.return_to_base_bank(bus).await,
            0x0100..=0x014F => {
                if self.bank == Bank::Extended {
                    return Ok(());
                }
                self.return_to_base_bank(bus).await?;
                for unlock in WRITE_ENABLE_SEQUENCE {
                    self.write_wire(bus, register::I2C_ENABLE_AND_BANK.to_le_bytes()[0], unlock)
                        .await?;
                }
                self.write_wire(bus, register::I2C_ENABLE_AND_BANK.to_le_bytes()[0], 0x81)
                    .await?;
                self.bank = Bank::Extended;
                Ok(())
            }
            _ => Err(Error::UnsupportedRegister(register)),
        }
    }

    pub(crate) async fn return_to_base_bank<B: I2c>(
        &mut self,
        bus: &mut B,
    ) -> Result<(), Error<B::Error>> {
        match self.bank {
            Bank::Base => Ok(()),
            Bank::Extended => {
                self.write_wire(bus, register::RETURN_TO_BASE_BANK.to_le_bytes()[0], 0)
                    .await?;
                self.bank = Bank::Base;
                Ok(())
            }
            Bank::Unknown => Err(Error::BankStateUnknown),
        }
    }

    async fn write_wire<B: I2c>(
        &mut self,
        bus: &mut B,
        wire_register: u8,
        value: u8,
    ) -> Result<(), Error<B::Error>> {
        if let Err(error) = bus.write(self.address, &[wire_register, value]).await {
            self.bank = Bank::Unknown;
            return Err(Error::Bus(error));
        }
        Ok(())
    }
}

#[cfg(feature = "recovery-observer")]
pub mod recovery_observer {
    // Single I2C owner. This witness survives driver reconstruction but clears on MCU reset.
    use core::sync::atomic::{AtomicU16, Ordering::Relaxed};
    const EMPTY: u16 = u16::MAX;
    static BASE: AtomicU16 = AtomicU16::new(EMPTY);
    static EXT: AtomicU16 = AtomicU16::new(EMPTY);
    static FIRST_WRITE: AtomicU16 = AtomicU16::new(EMPTY);

    pub(super) fn read(reg: u16, value: u8) {
        if FIRST_WRITE.load(Relaxed) != EMPTY {
            return;
        }
        let slot = match reg {
            0x24 => &BASE,
            0x124 => &EXT,
            _ => return,
        };
        if slot.load(Relaxed) == EMPTY {
            slot.store(u16::from(value), Relaxed);
        }
    }

    pub(super) fn write_attempt(reg: u16) {
        if FIRST_WRITE.load(Relaxed) == EMPTY {
            FIRST_WRITE.store(reg, Relaxed);
        }
    }

    pub fn snapshot() -> [u16; 3] {
        [
            BASE.load(Relaxed),
            EXT.load(Relaxed),
            FIRST_WRITE.load(Relaxed),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::convert::Infallible;
    use embedded_hal_async::i2c::{ErrorType, Operation};
    use futures_lite::future::block_on;
    use std::collections::VecDeque;
    use std::vec;
    use std::vec::Vec;

    const DEVICE_ADDRESS: u8 = 0x3C;

    #[derive(Debug)]
    enum Expected {
        Write(Vec<u8>),
        WriteRead { register: u8, response: u8 },
    }

    struct FakeBus {
        expected: VecDeque<Expected>,
    }

    impl FakeBus {
        fn new(expected: impl IntoIterator<Item = Expected>) -> Self {
            Self {
                expected: expected.into_iter().collect(),
            }
        }

        fn assert_done(&self) {
            assert!(
                self.expected.is_empty(),
                "unused steps: {:?}",
                self.expected
            );
        }
    }

    impl ErrorType for FakeBus {
        type Error = Infallible;
    }

    #[allow(clippy::unused_async_trait_impl)]
    impl I2c for FakeBus {
        async fn write(&mut self, address: u8, bytes: &[u8]) -> Result<(), Self::Error> {
            assert_eq!(address, DEVICE_ADDRESS);
            let Expected::Write(expected) = self.expected.pop_front().expect("unexpected write")
            else {
                panic!("expected a read transaction")
            };
            assert_eq!(bytes, expected);
            Ok(())
        }

        async fn write_read(
            &mut self,
            address: u8,
            write: &[u8],
            read: &mut [u8],
        ) -> Result<(), Self::Error> {
            assert_eq!(address, DEVICE_ADDRESS);
            let Expected::WriteRead { register, response } =
                self.expected.pop_front().expect("unexpected write-read")
            else {
                panic!("expected a write transaction")
            };
            assert_eq!(write, [register]);
            assert_eq!(read.len(), 1);
            read[0] = response;
            Ok(())
        }

        async fn transaction(
            &mut self,
            _address: u8,
            _operations: &mut [Operation<'_>],
        ) -> Result<(), Self::Error> {
            unreachable!("the driver uses explicit write/write-read operations")
        }
    }

    #[test]
    fn retained_bank_recovery_verifies_base_before_exposing_registers() {
        use Expected::{Write, WriteRead};
        let read = |register, response| WriteRead { register, response };
        let mut device = Sw3538::assuming_base_bank(DEVICE_ADDRESS);
        let mut bus = FakeBus::new([
            read(0x16, 0xff),
            read(0x18, 0x7f),
            Write(vec![0x80, 0]),
            read(0x16, 1),
            read(0x18, 0xe2),
        ]);
        block_on(device.synchronize_retained_bank(&mut bus)).unwrap();
        assert_eq!(device.bank, Bank::Base);
        bus.assert_done();

        let mut ambiguous = FakeBus::new([read(0x16, 0xff), read(0x18, 0)]);
        assert!(matches!(
            block_on(device.synchronize_retained_bank(&mut ambiguous)),
            Err(Error::BankStateUnknown)
        ));
        assert_eq!(device.bank, Bank::Unknown);
        ambiguous.assert_done();

        let mut base = FakeBus::new([read(0x16, 0), read(0x18, 0x40)]);
        block_on(device.synchronize_retained_bank(&mut base)).unwrap();
        base.assert_done();

        let mut stuck = FakeBus::new([
            read(0x16, 0xff),
            read(0x18, 0x7f),
            Write(vec![0x80, 0]),
            read(0x16, 0xff),
            read(0x18, 0x7f),
        ]);
        assert!(matches!(
            block_on(device.synchronize_retained_bank(&mut stuck)),
            Err(Error::BankStateUnknown)
        ));
        assert_eq!(device.bank, Bank::Unknown);
        stuck.assert_done();
    }

    fn unlock_steps() -> [Expected; 3] {
        [
            Expected::Write(vec![0x10, 0x20]),
            Expected::Write(vec![0x10, 0x40]),
            Expected::Write(vec![0x10, 0x80]),
        ]
    }

    #[test]
    fn write_enable_sequence_matches_registry_order() {
        assert_eq!(WRITE_ENABLE_SEQUENCE, [0x20, 0x40, 0x80]);
        assert!(
            WRITE_ENABLE_WRITES
                .iter()
                .all(|write| write.register == register::I2C_ENABLE_AND_BANK)
        );
    }

    #[test]
    fn nonstandard_seven_amp_policy_is_rejected() {
        let policy = CarrierPolicy {
            enabled: true,
            pd_limits: Some(PdLimits {
                max_voltage_mv: 20_000,
                max_current_ma: 7_000,
                max_power_mw: 100_000,
            }),
        };
        assert_eq!(
            validate_v1_policy(policy),
            Err(PolicyError::Limits(InvalidPdLimits::Current))
        );
    }

    #[test]
    fn identity_reads_only_documented_base_registers() {
        let mut bus = FakeBus::new([
            Expected::WriteRead {
                register: 0x00,
                response: 0x02,
            },
            Expected::WriteRead {
                register: 0x02,
                response: 100,
            },
        ]);
        let identity =
            block_on(Sw3538::assuming_base_bank(DEVICE_ADDRESS).read_identity(&mut bus)).unwrap();
        assert_eq!(
            identity,
            Identity {
                chip_version: 2,
                system_max_power_w: 100,
            }
        );
        bus.assert_done();
    }

    #[test]
    fn adc_read_unlocks_selects_and_then_reads_the_latched_pair() {
        let mut expected = Vec::from(unlock_steps());
        expected.extend([
            Expected::Write(vec![0x40, AdcChannel::OutputVoltage as u8]),
            Expected::WriteRead {
                register: 0x41,
                response: 0x34,
            },
            Expected::WriteRead {
                register: 0x42,
                response: 0x02,
            },
        ]);
        let mut bus = FakeBus::new(expected);
        let sample = block_on(
            Sw3538::assuming_base_bank(DEVICE_ADDRESS)
                .read_adc(&mut bus, AdcChannel::OutputVoltage),
        )
        .unwrap();
        assert_eq!(sample.raw, 0x234);
        assert_eq!(sample.unit, AdcUnit::Microvolts);
        assert_eq!(sample.value(), 0x234 * 6_000);
        bus.assert_done();
    }

    #[test]
    fn fixed_offers_obey_encoding_boundaries_and_ceilings() {
        for enabled in [true, false] {
            for mv in [
                4_999, 5_000, 5_001, 8_999, 9_000, 11_999, 12_000, 14_999, 15_000, 19_999, 20_000,
            ] {
                for ma in [1, 9, 10, 11, 2_500, 5_000] {
                    for mw in [49, 50, 51, 89, 90, 119, 120, 150, 200, 18_000, 100_000] {
                        let policy = CarrierPolicy {
                            enabled,
                            pd_limits: Some(PdLimits {
                                max_voltage_mv: mv,
                                max_current_ma: ma,
                                max_power_mw: mw,
                            }),
                        };
                        let result = FixedPdoPlan::from_policy(policy);
                        let valid = !enabled || (mv >= 5_000 && ma >= 10 && mw >= 50);
                        assert_eq!(validate_v1_policy(policy).is_ok(), valid);
                        assert_eq!(result.is_ok(), valid);
                        if let Ok(plan) = result {
                            assert_eq!(plan.pd_enabled, enabled);
                            assert_eq!(plan.enabled_voltage_bits & 0xf0, 0);
                            for (voltage, present, units) in [
                                (5_000, plan.pd_enabled, plan.current_5v_10ma),
                                (
                                    9_000,
                                    plan.enabled_voltage_bits & 1 != 0,
                                    plan.current_9v_10ma,
                                ),
                                (
                                    12_000,
                                    plan.enabled_voltage_bits & 2 != 0,
                                    plan.current_12v_10ma,
                                ),
                                (
                                    15_000,
                                    plan.enabled_voltage_bits & 4 != 0,
                                    plan.current_15v_10ma,
                                ),
                                (
                                    20_000,
                                    plan.enabled_voltage_bits & 8 != 0,
                                    plan.current_20v_10ma,
                                ),
                            ] {
                                let expected = if enabled && voltage <= mv {
                                    ma.min(mw * 1000 / voltage) / 10
                                } else {
                                    0
                                };
                                assert_eq!(u32::from(units), expected);
                                assert_eq!(present, expected > 0);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn fixed_pdo_plan_never_exceeds_current_power_or_voltage_policy() {
        let plan = FixedPdoPlan::from_policy(CarrierPolicy {
            enabled: true,
            pd_limits: Some(PdLimits {
                max_voltage_mv: 20_000,
                max_current_ma: 5_000,
                max_power_mw: 60_000,
            }),
        })
        .unwrap();
        assert_eq!(plan.enabled_voltage_bits, 0x0F);
        assert_eq!(plan.current_5v_10ma, 500);
        assert_eq!(plan.current_9v_10ma, 500);
        assert_eq!(plan.current_12v_10ma, 500);
        assert_eq!(plan.current_15v_10ma, 400);
        assert_eq!(plan.current_20v_10ma, 300);

        let lower_voltage = FixedPdoPlan::from_policy(CarrierPolicy {
            enabled: true,
            pd_limits: Some(PdLimits {
                max_voltage_mv: 12_000,
                max_current_ma: 5_000,
                max_power_mw: 60_000,
            }),
        })
        .unwrap();
        assert_eq!(lower_voltage.enabled_voltage_bits, 0x03);
        assert_eq!(lower_voltage.current_15v_10ma, 0);
        assert_eq!(lower_voltage.current_20v_10ma, 0);
    }

    #[test]
    fn successful_extended_write_restores_the_base_bank() {
        let mut expected = Vec::from(unlock_steps());
        expected.extend([
            Expected::Write(vec![0x10, 0x81]),
            Expected::Write(vec![0x22, 0x01]),
            Expected::Write(vec![0x80, 0x00]),
            Expected::WriteRead {
                register: 0x00,
                response: 0x02,
            },
            Expected::WriteRead {
                register: 0x02,
                response: 100,
            },
        ]);
        let mut bus = FakeBus::new(expected);
        let mut device = Sw3538::assuming_base_bank(DEVICE_ADDRESS);

        block_on(device.write_protected(&mut bus, register::PD_CONTROL, 1)).unwrap();
        block_on(device.read_identity(&mut bus)).unwrap();
        bus.assert_done();
    }

    #[test]
    fn forced_current_encoding_rounds_down_and_holds_the_v1_cap() {
        assert_eq!(
            encode_forced_current_limit(1_049),
            Ok(ForcedCurrentLimit {
                register_value: 0,
                effective_ma: 1_000,
            })
        );
        assert_eq!(
            encode_forced_current_limit(5_000),
            Ok(ForcedCurrentLimit {
                register_value: 80,
                effective_ma: 5_000,
            })
        );
        assert_eq!(
            encode_forced_current_limit(5_001),
            Err(ForcedCurrentEncodingError::AboveV1Maximum)
        );
    }
}
