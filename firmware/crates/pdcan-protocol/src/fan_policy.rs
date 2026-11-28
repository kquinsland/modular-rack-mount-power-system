//! Rev A backplane fan profile operations on the bench CAN FD channel.
use crate::{CommandResult, diag};
use pdcan_types::{FanCalibration, FanId};

pub type Frame = [u8; 24];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Read,
    Save(FanCalibration),
    Clear,
}

pub fn decode(request: &Frame) -> Result<(FanId, Action), CommandResult> {
    if request[..2] != [diag::VERSION, diag::FAN_POLICY] || request[20..] != [0; 4] {
        return Err(CommandResult::InvalidArgument);
    }
    let fan = FanId::new(request[11]).map_err(|_| CommandResult::InvalidTarget)?;
    let bytes = request[12..20].try_into().expect("fixed policy field");
    let action = match request[10] {
        0 if bytes == [0; 8] => Action::Read,
        1 => Action::Save(FanCalibration::decode(bytes).ok_or(CommandResult::InvalidArgument)?),
        2 if bytes == [0; 8] => Action::Clear,
        _ => return Err(CommandResult::InvalidArgument),
    };
    Ok((fan, action))
}

/// Recognize late retries of mutating requests, including after a newer write.
#[derive(Default)]
pub struct RecentWrites {
    entries: [Option<(Frame, CommandResult)>; 8],
    next: usize,
}

impl RecentWrites {
    pub fn lookup(&self, request: &Frame) -> Option<CommandResult> {
        self.entries
            .iter()
            .flatten()
            .find(|(previous, _)| previous[2..10] == request[2..10])
            .map(|(previous, result)| {
                if previous == request {
                    *result
                } else {
                    CommandResult::InvalidArgument
                }
            })
    }

    pub fn remember(&mut self, request: Frame, result: CommandResult) {
        self.entries[self.next] = Some((request, result));
        self.next = (self.next + 1) % self.entries.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_canonical_profiles_and_requests_can_modify_a_channel() {
        let mut req = [0; 24];
        req[..2].copy_from_slice(&[diag::VERSION, diag::FAN_POLICY]);
        assert_eq!(decode(&req).unwrap().1, Action::Read);
        req[10] = 1;
        assert!(decode(&req).is_err());
        req[12..20].copy_from_slice(&[90, 96, 89, 97, 3, 2, 80, 2]);
        assert!(matches!(decode(&req), Ok((_, Action::Save(_)))));
        let mut recent = RecentWrites::default();
        recent.remember(req, CommandResult::Ok);
        assert_eq!(recent.lookup(&req), Some(CommandResult::Ok));
        req[10] = 2;
        assert!(decode(&req).is_err());
        req[12..20].fill(0);
        assert_eq!(decode(&req).unwrap().1, Action::Clear);
        assert_eq!(recent.lookup(&req), Some(CommandResult::InvalidArgument));
        req[11] = 2;
        assert_eq!(decode(&req), Err(CommandResult::InvalidTarget));
        req[11] = 0;
        req[23] = 1;
        assert_eq!(decode(&req), Err(CommandResult::InvalidArgument));
    }
}
