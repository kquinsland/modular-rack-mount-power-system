//! Carrier diagnostic update endpoint on the isolated bench.
use embedded_storage::nor_flash::NorFlash;
use pdcan_types::{FirmwareVersion, ImageTarget, NodeId};

pub fn receiver<F: NorFlash>(flash: F, writable: bool) -> pdcan_update_receiver::Receiver<F> {
    let board = crate::DESCRIPTOR;
    pdcan_update_receiver::Receiver::new(
        flash,
        writable,
        NodeId::new(crate::NODE).unwrap(),
        ImageTarget {
            role: board.role,
            carrier_profile: board.carrier_profile,
            hardware_revision: board.hardware_revision,
            partition_layout: crate::PARTITION_LAYOUT_VERSION,
        },
        board.update_impact,
        VERSION,
    )
}

pub const VERSION: FirmwareVersion =
    match (cfg!(feature = "deploy"), pdcan_types::DISTRIBUTION_VERSION) {
        (true, Some(version)) => version,
        _ => LOCAL_VERSION,
    };

const LOCAL_VERSION: FirmwareVersion = FirmwareVersion {
    major: 0,
    minor: 1,
    patch: if cfg!(feature = "diag-startup-trace") {
        28
    } else if cfg!(feature = "stable-bench") {
        29
    } else if cfg!(feature = "persistent-settings") {
        17
    } else if cfg!(feature = "diag-watchdog-trial") {
        65001 // Reserved for the deliberately non-confirming bench image.
    } else if cfg!(feature = "diag-watchdog-stale-marker") {
        65003
    } else if cfg!(feature = "diag-watchdog-running") {
        65002
    } else if cfg!(feature = "diag-policy-9v") {
        16
    } else if cfg!(feature = "diag-policy-recovery") {
        15
    } else if cfg!(feature = "diag-recovery-test") {
        14
    } else if cfg!(feature = "diag-irq-test") {
        11
    } else if cfg!(feature = "diag-port-transitions") {
        9
    } else {
        cfg!(feature = "diag-trial-image") as u16
    },
};
