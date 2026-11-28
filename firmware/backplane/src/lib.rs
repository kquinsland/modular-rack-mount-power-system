#![no_std]

pub mod fan_control;

use pdcan_drivers::ina237::{AdcRange, Config as Ina237Config};
use pdcan_types::{CapabilityFlags, NodeDescriptor, UpdateImpact};

/// Isolated bring-up image address. A deployed backplane claims a block on CAN.
pub const NODE: u8 = 2;

pub const MCU: &str = "STM32C092GCU6";
pub const CAN_NOMINAL_BITRATE: u32 = 500_000;
pub const CAN_DATA_BITRATE: u32 = 2_000_000;
pub const PARTITION_LAYOUT_VERSION: u8 = 1;

pub use pdcan_types::hardware::{BACKPLANE as HARDWARE, GpioPort, Pin, backplane_rev_a as pins};

pub const CAPABILITIES: CapabilityFlags = CapabilityFlags::FIRMWARE_UPDATE
    .union(CapabilityFlags::FAN_CONTROL)
    .union(CapabilityFlags::FAN_TACHOMETER)
    .union(CapabilityFlags::INTERNAL_TEMPERATURE)
    .union(CapabilityFlags::EXTERNAL_TEMPERATURE)
    .union(CapabilityFlags::AGGREGATE_POWER);

pub const DESCRIPTOR: NodeDescriptor = NodeDescriptor {
    role: HARDWARE.role,
    carrier_profile: HARDWARE.profile,
    hardware_revision: HARDWARE.revision,
    capabilities: CAPABILITIES,
    update_impact: UpdateImpact::Interrupt,
    output_count: 0,
    fan_count: 2,
    external_temperature_capacity: 0xFF,
};

/// The 1 mOhm aggregate shunt uses the INA237 narrow range. A 1 mA current LSB
/// covers the intended 30 A working range while retaining useful resolution.
pub const INA237_CONFIG: Ina237Config = Ina237Config {
    adc_range: AdcRange::Narrow,
    adc_config: 0xFB68,
    shunt_microohms: 1_000,
    current_lsb_microamps: 1_000,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finalized_descriptor_has_two_fans_and_dynamic_one_wire_capacity() {
        assert_eq!(DESCRIPTOR.validate(), Ok(DESCRIPTOR));
        assert_eq!(DESCRIPTOR.fan_count, 2);
        assert_eq!(DESCRIPTOR.external_temperature_capacity, 0xFF);
        assert!(CAPABILITIES.contains(CapabilityFlags::FIRMWARE_UPDATE));
    }

    #[test]
    fn host_selects_the_map_only_for_the_advertised_variant() {
        use pdcan_types::{CarrierProfile, HardwareRevision, hardware::for_descriptor};
        let map = for_descriptor(DESCRIPTOR).unwrap();
        assert_eq!(map.fans[0].connector, "J9");
        assert_eq!(map.fans[1].connector, "J11");
        assert!(
            for_descriptor(NodeDescriptor {
                hardware_revision: HardwareRevision::SIMULATOR,
                ..DESCRIPTOR
            })
            .is_none()
        );
        assert!(
            for_descriptor(NodeDescriptor {
                carrier_profile: Some(CarrierProfile::Basic),
                ..DESCRIPTOR
            })
            .is_none()
        );
    }

    #[test]
    fn pin_contract_matches_the_newest_production_netlist() {
        assert_eq!(pins::CAN_RX, Pin::new(GpioPort::B, 0));
        assert_eq!(pins::CAN_TX, Pin::new(GpioPort::B, 1));
        assert_eq!(pins::LED_DATA, Pin::new(GpioPort::A, 1));
        assert_eq!(pins::FAN_1_PWM, Pin::new(GpioPort::A, 2));
        assert_eq!(pins::FAN_1_TACH, Pin::new(GpioPort::B, 8));
        assert_eq!(pins::FAN_2_PWM, Pin::new(GpioPort::A, 0));
        assert_eq!(pins::FAN_2_TACH, Pin::new(GpioPort::A, 8));
        assert_eq!(pins::DS18B20_DATA, Pin::new(GpioPort::A, 15));
    }

    #[test]
    fn aggregate_ina237_configuration_matches_the_one_milliohm_shunt() {
        assert_eq!(INA237_CONFIG.shunt_calibration(), Ok(3_277));
        assert_eq!(INA237_CONFIG.adc_range, AdcRange::Narrow);
    }
}
