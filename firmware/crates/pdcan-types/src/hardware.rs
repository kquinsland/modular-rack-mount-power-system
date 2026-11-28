//! Pin assignments for the hardware identities advertised in discovery.
use crate::{CarrierProfile, HardwareRevision, NodeDescriptor, NodeRole};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GpioPort {
    A,
    B,
    C,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Pin {
    pub port: GpioPort,
    pub number: u8,
}

impl Pin {
    pub const fn new(port: GpioPort, number: u8) -> Self {
        Self { port, number }
    }
}

impl core::fmt::Display for Pin {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "P{:?}{}", self.port, self.number)
    }
}

pub struct FanHeader {
    pub label: &'static str,
    pub connector: &'static str,
    pub pwm: Pin,
    pub tach: Pin,
}

// Emit the typed pins used by board firmware and the iterable signal list together.
macro_rules! signals {
    ($($name:ident: $port:ident $pin:literal),+ $(,)?) => {
        $(pub const $name: Pin = Pin::new(GpioPort::$port, $pin);)+
        pub const SIGNALS: &[(&str, Pin)] = &[$((stringify!($name), $name)),+];
    };
}

pub mod backplane_rev_a {
    use super::{GpioPort, Pin};
    pub const FAN_1_PWM: Pin = Pin::new(GpioPort::A, 2);
    pub const FAN_1_TACH: Pin = Pin::new(GpioPort::B, 8);
    pub const FAN_2_PWM: Pin = Pin::new(GpioPort::A, 0);
    pub const FAN_2_TACH: Pin = Pin::new(GpioPort::A, 8);
    signals! {
        LED_DATA: A 1,
        TWELVE_VOLT_POWER_GOOD: A 3,
        INA_ALERT: A 4,
        I2C_SDA: A 6,
        I2C_SCL: A 7,
        CAN_RX: B 0,
        CAN_TX: B 1,
        DS18B20_DATA: A 15,
    }
    /// Entries are in wire fan-ID order (0, 1).
    pub const FANS: [super::FanHeader; 2] = [
        super::FanHeader {
            label: "FAN1",
            connector: "J9",
            pwm: FAN_1_PWM,
            tach: FAN_1_TACH,
        },
        super::FanHeader {
            label: "FAN2",
            connector: "J11",
            pwm: FAN_2_PWM,
            tach: FAN_2_TACH,
        },
    ];
}

pub mod sw3538_rev_a {
    use super::{GpioPort, Pin};
    signals! {
        USER_BUTTON: C 15,
        CAN_RX: B 0,
        CAN_TX: B 1,
        BUCK_POWER_GOOD: A 8,
        PD_IRQ: C 6,
        PD_POWER_GOOD: A 15,
        PD_ENABLE: B 3,
        INA_ALERT: B 5,
        I2C_SCL: B 6,
        I2C_SDA: B 7,
        LED_DATA: B 8,
    }
}

pub struct BoardMap {
    pub role: NodeRole,
    pub profile: Option<CarrierProfile>,
    pub revision: HardwareRevision,
    pub name: &'static str,
    pub signals: &'static [(&'static str, Pin)],
    pub fans: &'static [FanHeader],
}

pub const BACKPLANE: BoardMap = BoardMap {
    name: "Rev A backplane",
    role: NodeRole::Backplane,
    profile: None,
    revision: HardwareRevision::REV_A,
    signals: backplane_rev_a::SIGNALS,
    fans: &backplane_rev_a::FANS,
};
pub const SW3538: BoardMap = BoardMap {
    name: "Rev A SW3538 carrier",
    role: NodeRole::Carrier,
    profile: Some(CarrierProfile::Sw3538),
    revision: HardwareRevision::REV_A,
    signals: sw3538_rev_a::SIGNALS,
    fans: &[],
};
pub const BOARDS: &[&BoardMap] = &[&BACKPLANE, &SW3538];

pub fn for_descriptor(desc: NodeDescriptor) -> Option<&'static BoardMap> {
    BOARDS.iter().copied().find(|b| {
        b.role == desc.role
            && b.profile == desc.carrier_profile
            && b.revision == desc.hardware_revision
    })
}
