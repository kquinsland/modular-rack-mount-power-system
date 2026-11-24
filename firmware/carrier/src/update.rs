//! Carrier diagnostic update endpoint on the isolated bench.
use embedded_storage::nor_flash::NorFlash;
use pdcan_types::{FirmwareVersion, ImageTarget, NodeId};

pub fn receiver<F: NorFlash>(flash: F, writable: bool) -> pdcan_update_receiver::Receiver<F> {
    let board = crate::DESCRIPTOR;
    pdcan_update_receiver::Receiver::new(
        flash,
        writable,
        NodeId::new(1).unwrap(),
        ImageTarget {
            role: board.role,
            carrier_profile: board.carrier_profile,
            hardware_revision: board.hardware_revision,
            partition_layout: crate::PARTITION_LAYOUT_VERSION,
        },
        board.update_impact,
        FirmwareVersion {
            major: 0,
            minor: 1,
            patch: u16::from(cfg!(feature = "diag-trial-image")),
        },
    )
}
