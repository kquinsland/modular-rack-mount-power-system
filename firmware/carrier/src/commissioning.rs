//! Volatile carrier addresses. Discovery and UID recovery remain available at address zero.
use pdcan_core::allocation::Allocator;
use pdcan_protocol::{
    CommandResult as ResultCode, CommissioningMessage as Message, ExtendedId, WireFrame,
    allocation::{decode_claim, encode_claim, encode_fault},
    commissioning_opcode, decode_commissioning, encode_commissioning,
    slots::{CarrierSurvey, SlotMessage},
};
use pdcan_types::{
    CommissioningState, NodeId, NodeUid, RequestId, RequesterId,
    allocation::{AllocationFault, Claim, FaultReport},
};

#[derive(Clone, Copy, Eq, PartialEq)]
struct Request {
    host: RequesterId,
    id: RequestId,
    // None represents CLEAR; Some(address) represents ASSIGN.
    address: Option<NodeId>,
}

pub struct Lease {
    uid: NodeUid,
    standalone: Option<Allocator>,
    slots: CarrierSurvey,
    slot_conflict: bool,
    pending: Option<Request>,
    // One cache per transition prevents a delayed retry of CLEAR from undoing
    // a newer assignment, or a retry of ASSIGN from resurrecting a cleared lease.
    recent: [Option<(Request, ResultCode)>; 4],
}

impl Lease {
    pub const fn new(uid: NodeUid) -> Self {
        Self {
            uid,
            standalone: None,
            slots: CarrierSurvey::new(uid),
            slot_conflict: false,
            pending: None,
            recent: [None; 4],
        }
    }

    pub fn node(&self) -> Option<NodeId> {
        if self.slot_conflict {
            return None;
        }
        self.slots
            .binding()
            .map(pdcan_protocol::slots::Binding::node)
            .or_else(|| self.standalone.as_ref().and_then(Allocator::node_id))
    }

    pub fn state(&self) -> CommissioningState {
        if self.slot_conflict {
            CommissioningState::AddressConflict
        } else if self.slots.binding().is_some() {
            CommissioningState::Commissioned
        } else {
            self.standalone
                .as_ref()
                .map_or(CommissioningState::Uncommissioned, Allocator::state)
        }
    }

    pub fn poll_claim(&mut self, now_ms: u64) -> Option<Claim> {
        self.standalone.as_mut()?.poll(now_ms)
    }

    pub fn complete_send(&mut self, claim: Claim, delivered: bool, now_ms: u64) {
        if let Some(claimant) = &mut self.standalone {
            if delivered {
                claimant.transmitted(claim, now_ms);
            } else {
                claimant.transmit_failed(claim, now_ms);
            }
        }
    }

    fn reply(&self, req: Request, result: ResultCode) -> Option<WireFrame> {
        encode_commissioning(
            req.host,
            Message::Result {
                request_id: req.id,
                uid: self.uid,
                request_opcode: if req.address.is_some() {
                    commissioning_opcode::ASSIGN_NODE
                } else {
                    commissioning_opcode::CLEAR_NODE
                },
                result,
                node_id: self.node(),
                state: self.state(),
            },
        )
        .ok()
    }

    fn finish(&mut self, req: Request, result: ResultCode) -> Option<WireFrame> {
        self.recent.rotate_right(1);
        self.recent[0] = Some((req, result));
        self.reply(req, result)
    }

    /// A successful ASSIGN acknowledges the confirmed route after contention.
    pub fn take_result(&mut self) -> Option<WireFrame> {
        let req = self.pending?;
        let result = match self.state() {
            CommissioningState::Commissioned => ResultCode::Ok,
            CommissioningState::AddressConflict => ResultCode::AddressConflict,
            _ => return None,
        };
        self.pending = None;
        self.finish(req, result)
    }

    /// Include the confirmed slot witness in a matched live scan.
    pub fn placement_reply(&self, id: ExtendedId, data: &[u8]) -> Option<WireFrame> {
        if self.slot_conflict {
            return None;
        }
        let binding = self.slots.binding()?;
        let (_, Message::Discover { nonce }) = decode_commissioning(id, data).ok()? else {
            return None;
        };
        Some(SlotMessage::RecallReply { binding, nonce }.encode())
    }

    pub fn fault_reply(&self, id: ExtendedId, data: &[u8]) -> Option<WireFrame> {
        let (candidate, reason) = if self.slot_conflict {
            (
                self.slots.binding()?.base,
                AllocationFault::InconsistentBinding,
            )
        } else {
            let alloc = self.standalone.as_ref()?;
            (alloc.candidate(), alloc.fault()?)
        };
        let (header, Message::Discover { nonce }) = decode_commissioning(id, data).ok()? else {
            return None;
        };
        encode_fault(
            header.requester,
            FaultReport {
                uid: self.uid,
                node_id: candidate,
                reason,
                nonce,
            },
        )
        .ok()
    }

    fn observe_claim(&mut self, claim: Claim, now_ms: u64) -> Option<WireFrame> {
        if let Some(binding) = self.slots.binding() {
            if !self.slot_conflict && claim.uid != binding.parent && claim.node_id == binding.base {
                if claim.state == CommissioningState::Claiming {
                    // All carriers defending this owner emit identical bits.
                    return encode_claim(Claim {
                        uid: binding.parent,
                        state: CommissioningState::Commissioned,
                        ..claim
                    })
                    .ok();
                }
                self.slot_conflict = true;
            }
        } else if let Some(alloc) = &mut self.standalone {
            alloc.observe(claim, now_ms);
        }
        None
    }

    pub fn receive(
        &mut self,
        id: ExtendedId,
        data: &[u8],
        selected: bool,
        now_ms: u64,
    ) -> Option<WireFrame> {
        if let Ok(claim) = decode_claim(id, data) {
            return self.observe_claim(claim, now_ms);
        }
        if let Some(message) = SlotMessage::decode(id, data) {
            if self.standalone.is_some() || self.slot_conflict {
                return None;
            }
            return self
                .slots
                .receive(message, selected, now_ms)
                .map(SlotMessage::encode);
        }
        let (header, message) = decode_commissioning(id, data).ok()?;
        let (uid, request_id, address) = match message {
            Message::AssignNode {
                uid,
                request_id,
                node_id,
            } => (uid, request_id, Some(node_id)),
            Message::ClearNode { uid, request_id } => (uid, request_id, None),
            Message::Identify {
                uid, request_id, ..
            } if uid == self.uid => {
                // LED1 has no working output on Rev A.
                return encode_commissioning(
                    header.requester,
                    Message::Result {
                        uid,
                        request_id,
                        request_opcode: commissioning_opcode::IDENTIFY,
                        result: ResultCode::Unsupported,
                        node_id: self.node(),
                        state: self.state(),
                    },
                )
                .ok();
            }
            _ => return None,
        };
        if uid != self.uid {
            return None;
        }
        let req = Request {
            host: header.requester,
            id: request_id,
            address,
        };
        if let Some((prior, result)) = self
            .recent
            .iter()
            .flatten()
            .find(|(r, _)| r.host == req.host && r.id == req.id)
        {
            return self.reply(
                req,
                if *prior != req {
                    ResultCode::InvalidArgument
                } else if *result == ResultCode::Ok && self.node() != req.address {
                    ResultCode::NotReady
                } else {
                    *result
                },
            );
        }
        if let Some(pending) = self.pending
            && pending.host == req.host
            && pending.id == req.id
        {
            return if pending == req {
                None
            } else {
                self.reply(req, ResultCode::InvalidArgument)
            };
        }
        if self.pending.is_some() && address.is_some() {
            return self.reply(req, ResultCode::Busy);
        }
        if let Some(address) = address {
            if self.slots.binding().is_some() {
                return self.finish(req, ResultCode::Busy);
            }
            if self.node() == Some(address) {
                return self.finish(req, ResultCode::Ok);
            }
            let Some(claimant) = Allocator::try_explicit(self.uid, address, now_ms) else {
                return self.finish(req, ResultCode::InvalidArgument);
            };
            self.standalone = Some(claimant);
            self.pending = Some(req);
            return None;
        }
        if let Some(canceled) = self.pending.take() {
            self.finish(canceled, ResultCode::NotReady);
        }
        self.standalone = None;
        self.slots = CarrierSurvey::new(self.uid);
        self.slot_conflict = false;
        self.finish(req, ResultCode::Ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdcan_protocol::slots::Session;

    fn uid(n: u8) -> NodeUid {
        NodeUid::from_bytes([n; 12])
    }
    fn node(n: u8) -> NodeId {
        NodeId::new(n).unwrap()
    }
    fn host(req: Message) -> WireFrame {
        encode_commissioning(RequesterId::PDCAN_DEFAULT, req).unwrap()
    }
    fn assign(owner: u8, address: u8, id: u64) -> WireFrame {
        host(Message::AssignNode {
            uid: uid(owner),
            node_id: node(address),
            request_id: RequestId(id),
        })
    }
    fn send(lease: &mut Lease, frame: &WireFrame, now: u64) -> Option<WireFrame> {
        lease.receive(frame.id(), frame.payload(), false, now)
    }
    fn result(frame: WireFrame) -> ResultCode {
        let (_, Message::Result { result, .. }) =
            decode_commissioning(frame.id(), frame.payload()).unwrap()
        else {
            panic!()
        };
        result
    }

    #[test]
    fn standalone_assignment_is_uid_scoped_volatile_and_acknowledged_after_claim() {
        let mut a = Lease::new(uid(1));
        let mut b = Lease::new(uid(2));
        let req = assign(1, 4, 100);
        assert!(send(&mut b, &req, 0).is_none());
        assert_eq!(b.state(), CommissioningState::Uncommissioned);
        assert!(send(&mut a, &req, 0).is_none());
        assert!(send(&mut a, &req, 1).is_none());
        assert_eq!(a.node(), None);
        for t in [500, 850, 1300] {
            let claim = a.poll_claim(t).unwrap();
            a.complete_send(claim, true, t);
        }
        assert_eq!(a.node(), Some(node(4)));
        assert_eq!(result(a.take_result().unwrap()), ResultCode::Ok);
        let clear = host(Message::ClearNode {
            uid: uid(1),
            request_id: RequestId(101),
        });
        assert_eq!(result(send(&mut a, &clear, 1400).unwrap()), ResultCode::Ok);
        assert_eq!(a.node(), None);
        send(&mut a, &req, 1401);
        assert_eq!(a.state(), CommissioningState::Uncommissioned);
        assert_eq!(Lease::new(uid(1)).node(), None);
    }

    #[test]
    fn occupied_standalone_address_stays_silent_until_uid_recovery() {
        let mut carrier = Lease::new(uid(2));
        assert_eq!(
            result(send(&mut carrier, &assign(2, 0x21, 1), 0).unwrap()),
            ResultCode::InvalidArgument
        );
        send(&mut carrier, &assign(2, 4, 2), 1);
        let owner = encode_claim(Claim {
            uid: uid(1),
            node_id: node(4),
            state: CommissioningState::Commissioned,
            nonce: 7,
        })
        .unwrap();
        send(&mut carrier, &owner, 600);
        assert_eq!(
            result(carrier.take_result().unwrap()),
            ResultCode::AddressConflict
        );
        assert_eq!(carrier.node(), None);
        let discover = host(Message::Discover { nonce: 77 });
        let report = carrier
            .fault_reply(discover.id(), discover.payload())
            .unwrap();
        let (_, fault) =
            pdcan_protocol::allocation::decode_fault(report.id(), report.payload()).unwrap();
        assert_eq!(fault.uid, uid(2));
        assert_eq!(fault.reason, AllocationFault::AddressInUse);
        send(&mut carrier, &assign(2, 5, 3), 650);
        assert_eq!(carrier.state(), CommissioningState::Claiming);
    }

    #[test]
    fn slotted_carrier_defends_the_absent_parent_and_quarantines_a_conflicting_owner() {
        let mut carrier = Lease::new(uid(2));
        let session = Session {
            parent: uid(1),
            base: node(0x20),
            slot: 3,
            nonce: 8,
        };
        for (msg, selected) in [
            (SlotMessage::Start(session), false),
            (SlotMessage::Probe(session), true),
            (
                SlotMessage::Assign {
                    session,
                    carrier: uid(2),
                },
                true,
            ),
        ] {
            let f = msg.encode();
            carrier.receive(f.id(), f.payload(), selected, 1);
        }
        assert_eq!(carrier.node(), Some(node(0x23)));
        let rival = Claim {
            uid: uid(3),
            node_id: node(0x20),
            state: CommissioningState::Claiming,
            nonce: 2,
        };
        let defend = send(&mut carrier, &encode_claim(rival).unwrap(), 5).unwrap();
        assert_eq!(
            decode_claim(defend.id(), defend.payload()).unwrap().uid,
            uid(1)
        );
        let rival = Claim {
            state: CommissioningState::Commissioned,
            ..rival
        };
        send(&mut carrier, &encode_claim(rival).unwrap(), 8);
        assert_eq!(carrier.node(), None);
        assert_eq!(carrier.state(), CommissioningState::AddressConflict);
    }
}
