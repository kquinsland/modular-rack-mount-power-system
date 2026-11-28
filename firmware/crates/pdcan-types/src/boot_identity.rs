//! SWD-provisioned bootloader identity, inside the first flash erase page.
use crate::{BuildStamp, CommitHash, FirmwareVersion};

pub const OFFSET: u32 = 0x100;
pub const SIZE: usize = 32;
const MAGIC: [u8; 4] = *b"PDBL";
const FORMAT: u8 = 2;

pub fn encode(version: FirmwareVersion, build: Option<BuildStamp>) -> [u8; SIZE] {
    let mut record = [0; SIZE];
    record[..4].copy_from_slice(&MAGIC);
    record[4] = FORMAT;
    if let Some(build) = build {
        record[5] = if build.dirty { 3 } else { 1 };
        record[12..16].copy_from_slice(&build.commit.0);
    }
    record[6..8].copy_from_slice(&version.major.to_le_bytes());
    record[8..10].copy_from_slice(&version.minor.to_le_bytes());
    record[10..12].copy_from_slice(&version.patch.to_le_bytes());
    for i in 0..16 {
        record[16 + i] = !record[i];
    }
    record
}

pub fn decode(record: &[u8; SIZE]) -> (FirmwareVersion, Option<BuildStamp>) {
    if record[..4] != MAGIC || record[4] != FORMAT || (0..16).any(|i| record[i] != !record[i + 16])
    {
        return (FirmwareVersion::ZERO, None);
    }
    let build = match record[5] {
        0 if record[12..16] == [0; 4] => None,
        flags @ (1 | 3) => Some(BuildStamp {
            commit: CommitHash(record[12..16].try_into().unwrap()),
            dirty: flags == 3,
        }),
        _ => return (FirmwareVersion::ZERO, None),
    };
    (
        FirmwareVersion {
            major: u16::from_le_bytes([record[6], record[7]]),
            minor: u16::from_le_bytes([record[8], record[9]]),
            patch: u16::from_le_bytes([record[10], record[11]]),
        },
        build,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_erased_and_corrupt_records_are_unknown() {
        let version = FirmwareVersion {
            major: 1,
            minor: 258,
            patch: 65534,
        };
        for build in [
            None,
            Some(BuildStamp {
                commit: CommitHash([0, 0xab, 0xcd, 0xef]),
                dirty: true,
            }),
        ] {
            let valid = encode(version, build);
            assert_eq!(decode(&valid), (version, build));
            assert_eq!(decode(&[0xff; SIZE]), (FirmwareVersion::ZERO, None));
            for i in 0..SIZE {
                let mut corrupt = valid;
                corrupt[i] ^= 1;
                assert_eq!(decode(&corrupt), (FirmwareVersion::ZERO, None));
            }
        }
    }
}
