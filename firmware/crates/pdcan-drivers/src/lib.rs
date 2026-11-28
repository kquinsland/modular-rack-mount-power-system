#![no_std]

#[cfg(test)]
extern crate std;

pub mod config_record;
pub mod diag_bus;
pub mod ds18b20;
pub mod ina237;
pub mod settings;
pub mod sw3538;

/// Read the installed loader's identity from the beginning of the MCU flash bank.
pub fn bootloader_version(
    flash: &mut impl embedded_storage::nor_flash::ReadNorFlash,
) -> (
    pdcan_types::FirmwareVersion,
    Option<pdcan_types::BuildStamp>,
) {
    use pdcan_types::{FirmwareVersion, boot_identity};
    let mut bytes = [0u8; boot_identity::SIZE];
    match flash.read(boot_identity::OFFSET, &mut bytes) {
        Ok(()) => boot_identity::decode(&bytes),
        Err(_) => (FirmwareVersion::ZERO, None),
    }
}

#[cfg(all(target_arch = "arm", target_os = "none"))]
pub mod fdcan;

#[cfg(all(target_arch = "arm", target_os = "none"))]
pub mod slot_gpio;
