//! Hold a single unpersisted enable while the MOD1 input discharges.
use pdcan_drivers::settings::RecentCommands;
use pdcan_protocol::{CommandResult, ControlCommand, ControlRequest};

const MIN_OFF_US: u64 = 350_000;

/// The unobserved off interval at MCU reset starts conservatively at GPIO takeover.
pub struct MinimumOff {
    earliest_us: u64,
}

impl MinimumOff {
    pub const fn new(now_us: u64) -> Self {
        Self {
            earliest_us: now_us.saturating_add(MIN_OFF_US),
        }
    }

    pub fn observe_low(&mut self, was_high: bool, now_us: u64) {
        if was_high {
            *self = Self::new(now_us);
        }
    }

    pub const fn eligible(&self, now_us: u64) -> bool {
        now_us >= self.earliest_us
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Dispatch {
    Execute,
    Wait,
    Reply(Result<(), CommandResult>),
}

#[derive(Default)]
pub struct DeferredEnable {
    pending: Option<ControlRequest>,
    cancellation: Option<(ControlRequest, CommandResult)>,
    yielded: bool,
}

impl DeferredEnable {
    pub const fn waiting(&self) -> bool {
        self.pending.is_some()
    }

    pub fn dispatch(
        &mut self,
        req: ControlRequest,
        defer_enable: bool,
        recent: &mut RecentCommands,
    ) -> Dispatch {
        // A replayed older disable or enable must not disturb newer intent.
        if let Some(previous) = recent.lookup(req) {
            return Dispatch::Reply(previous);
        }
        if let Some(previous) = self.pending {
            if previous == req {
                return Dispatch::Wait;
            }
            if req.command != ControlCommand::EmergencyDisable
                && previous.requester == req.requester
                && previous.request_id == req.request_id
            {
                return Dispatch::Reply(Err(CommandResult::InvalidArgument));
            }
        }
        match req.command {
            ControlCommand::EmergencyDisable => {
                self.cancel(CommandResult::EmergencyLatched, recent);
            }
            ControlCommand::SetCarrierPolicy(_) => self.cancel(CommandResult::NotReady, recent),
            _ => {}
        }
        if defer_enable && matches!(req.command, ControlCommand::SetCarrierPolicy(p) if p.enabled) {
            self.pending = Some(req);
            self.yielded = false;
            Dispatch::Wait
        } else {
            Dispatch::Execute
        }
    }

    pub fn cancel(&mut self, reason: CommandResult, recent: &mut RecentCommands) {
        if let Some(req) = self.pending.take() {
            recent.remember(req, Err(reason));
            self.cancellation = Some((req, reason));
        }
    }

    pub fn take_cancellation(&mut self) -> Option<(ControlRequest, CommandResult)> {
        self.cancellation.take()
    }

    /// At the deadline allow one CAN receive turn first, including an already queued
    /// emergency. A stream of unrelated telemetry cannot postpone activation indefinitely.
    pub fn due(&mut self, eligible: bool) -> Option<ControlRequest> {
        if !eligible || !self.waiting() {
            return None;
        }
        if !self.yielded {
            self.yielded = true;
            return None;
        }
        self.pending.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdcan_types::{CarrierPolicy, RequestId, RequesterId};

    fn request(id: u64, on: bool) -> ControlRequest {
        ControlRequest {
            node: 1,
            requester: RequesterId::PDCAN_DEFAULT,
            request_id: RequestId(id),
            command: ControlCommand::SetCarrierPolicy(CarrierPolicy {
                enabled: on,
                ..CarrierPolicy::SW3538_SAFE_DISABLED
            }),
        }
    }
    #[test]
    fn only_a_falling_edge_restarts_the_350_ms_clock() {
        let mut clock = MinimumOff::new(0);
        assert!(!clock.eligible(349_999));
        assert!(clock.eligible(350_000));
        clock.observe_low(true, 500_000);
        clock.observe_low(false, 700_000);
        assert!(!clock.eligible(849_999));
        assert!(clock.eligible(850_000));
    }

    #[test]
    fn deferred_request_and_retries_execute_once_after_an_rx_turn() {
        let mut gate = DeferredEnable::default();
        let mut recent = RecentCommands::default();
        let a = request(1, true);
        assert_eq!(gate.dispatch(a, true, &mut recent), Dispatch::Wait);
        assert_eq!(gate.due(false), None);
        assert_eq!(gate.dispatch(a, true, &mut recent), Dispatch::Wait);
        assert_eq!(
            gate.dispatch(request(1, false), false, &mut recent),
            Dispatch::Reply(Err(CommandResult::InvalidArgument))
        );
        assert_eq!(gate.due(true), None);
        assert_eq!(gate.due(true), Some(a));
        assert_eq!(gate.dispatch(a, false, &mut recent), Dispatch::Execute);
        recent.remember(a, Ok(()));
        assert_eq!(
            gate.dispatch(a, false, &mut recent),
            Dispatch::Reply(Ok(()))
        );
        assert_eq!(gate.due(true), None);
    }
    #[test]
    fn superseding_commands_cancel_only_the_live_request() {
        let mut gate = DeferredEnable::default();
        let mut recent = RecentCommands::default();
        let a = request(1, true);
        let b = request(2, true);
        let off = request(3, false);
        recent.remember(off, Ok(()));
        assert_eq!(gate.dispatch(a, true, &mut recent), Dispatch::Wait);
        assert_eq!(
            gate.dispatch(off, false, &mut recent),
            Dispatch::Reply(Ok(()))
        );
        assert!(gate.waiting());
        assert_eq!(gate.dispatch(b, true, &mut recent), Dispatch::Wait);
        assert_eq!(gate.take_cancellation(), Some((a, CommandResult::NotReady)));
        assert_eq!(
            gate.dispatch(a, true, &mut recent),
            Dispatch::Reply(Err(CommandResult::NotReady))
        );
        assert_eq!(
            gate.dispatch(request(4, false), false, &mut recent),
            Dispatch::Execute
        );
        assert_eq!(gate.take_cancellation(), Some((b, CommandResult::NotReady)));
        assert!(!gate.waiting());
    }
    #[test]
    fn emergency_and_fault_cancellation_survive_duplicate_enable_after_clear() {
        for reason in [
            CommandResult::EmergencyLatched,
            CommandResult::HardwareFault,
            CommandResult::NotReady,
        ] {
            let mut gate = DeferredEnable::default();
            let mut recent = RecentCommands::default();
            let a = request(1, true);
            assert_eq!(gate.dispatch(a, true, &mut recent), Dispatch::Wait);
            if reason == CommandResult::EmergencyLatched {
                let emergency = ControlRequest {
                    request_id: RequestId(9),
                    command: ControlCommand::EmergencyDisable,
                    ..a
                };
                assert_eq!(
                    gate.dispatch(emergency, false, &mut recent),
                    Dispatch::Execute
                );
            } else {
                gate.cancel(reason, &mut recent);
            }
            assert_eq!(gate.take_cancellation(), Some((a, reason)));
            assert_eq!(gate.due(true), None);
            assert_eq!(
                gate.dispatch(a, false, &mut recent),
                Dispatch::Reply(Err(reason))
            );
        }
    }
}
