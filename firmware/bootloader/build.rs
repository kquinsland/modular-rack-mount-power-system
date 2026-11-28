use pdcan_types::{FirmwareVersion, boot_identity};
use std::{env, fs, path::PathBuf};

fn main() {
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo"));
    let version = FirmwareVersion {
        major: env!("CARGO_PKG_VERSION_MAJOR").parse().unwrap(),
        minor: env!("CARGO_PKG_VERSION_MINOR").parse().unwrap(),
        patch: env!("CARGO_PKG_VERSION_PATCH").parse().unwrap(),
    };
    let fixture = env::var_os("CARGO_FEATURE_BENCH_SWAP_WATCHDOG").is_some()
        || env::var_os("CARGO_FEATURE_BENCH_REVERT_WATCHDOG").is_some();
    // A fault-injecting bench loader must never identify as a production loader.
    let record = if fixture {
        [0; boot_identity::SIZE]
    } else {
        boot_identity::encode(version, pdcan_types::SOURCE_BUILD)
    };
    let contents = record
        .iter()
        .map(|b| format!("BYTE(0x{b:02x});"))
        .collect::<Vec<_>>()
        .join(" ");
    let script = fs::read_to_string("memory.x")
        .unwrap()
        .replace("@IDENTITY_OFFSET@", &boot_identity::OFFSET.to_string())
        .replace("@IDENTITY_SIZE@", &boot_identity::SIZE.to_string())
        .replace("@IDENTITY_BYTES@", &contents);
    fs::write(output.join("memory.x"), script).expect("write bootloader linker script");
    println!("cargo:rustc-link-search={}", output.display());
    println!("cargo:rerun-if-changed=memory.x");
}
