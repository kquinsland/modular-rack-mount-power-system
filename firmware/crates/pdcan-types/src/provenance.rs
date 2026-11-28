//! Git identities identify source revisions; firmware bundle SHA-256 identifies bytes.
use crate::FirmwareVersion;
use core::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommitHash(pub [u8; 4]);

impl fmt::Display for CommitHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BuildStamp {
    pub commit: CommitHash,
    pub dirty: bool,
}

include!(concat!(env!("OUT_DIR"), "/source_build.rs"));

impl FirmwareVersion {
    pub fn with_build(self, build: Option<BuildStamp>) -> impl fmt::Display {
        VersionDisplay(self, build)
    }
}

struct VersionDisplay(FirmwareVersion, Option<BuildStamp>);

impl fmt::Display for VersionDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let FirmwareVersion {
            major,
            minor,
            patch,
        } = self.0;
        write!(f, "{major}.{minor}.{patch}")?;
        if let Some(build) = self.1 {
            write!(f, "+{}", build.commit)?;
            if build.dirty {
                f.write_str(".dirty")?;
            }
        }
        Ok(())
    }
}
