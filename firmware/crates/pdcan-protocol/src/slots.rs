//! Volatile Rev 1.1 slot assignments. GPIO selection is normally released;
//! commissioning and all measurement/control traffic travel over CAN.
use crate::{CommissioningHeader, ExtendedId, WireFrame, commissioning_token};
use pdcan_types::{NodeId, NodeUid, RequesterId};

mod survey;
pub use survey::{BackplaneSurvey, CarrierSurvey, SlotState};

pub(super) const fn definition(
    name: &'static str,
    opcode: u8,
    len: u8,
) -> crate::MessageDefinition {
    crate::message(
        name,
        crate::MessageClass::Commissioning,
        opcode,
        6,
        crate::TargetKind::Commissioning,
        len,
        false,
        false,
        crate::MessageSender::Node,
    )
}

pub const SLOT_COUNT: u8 = 6;

/// One exchange on one physical slot. The parent generates a fresh nonce each time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Session {
    pub parent: NodeUid,
    pub base: NodeId,
    pub slot: u8,
    pub nonce: u64,
}

impl Session {
    pub fn valid(self) -> bool {
        pdcan_types::allocation::Pool::Backplane.contains(self.base)
            && (1..=SLOT_COUNT).contains(&self.slot)
    }

    fn bind(self, carrier: NodeUid) -> Binding {
        Binding {
            parent: self.parent,
            carrier,
            base: self.base,
            slot: self.slot,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Binding {
    pub parent: NodeUid,
    pub carrier: NodeUid,
    pub base: NodeId,
    pub slot: u8,
}

impl Binding {
    /// Session validation constrains the block and slot to the reserved address pool.
    pub fn node(self) -> NodeId {
        NodeId::new(self.base.get() + self.slot).expect("valid slot binding")
    }

    fn session(self, nonce: u64) -> Session {
        Session {
            parent: self.parent,
            base: self.base,
            slot: self.slot,
            nonce,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlotMessage {
    Start(Session),
    Probe(Session),
    Seen {
        session: Session,
        carrier: NodeUid,
    },
    Assign {
        session: Session,
        carrier: NodeUid,
    },
    Confirm {
        session: Session,
        carrier: NodeUid,
    },
    End(Session),
    /// Abort a provisional assignment made by this exchange.
    Withdraw(Session),
    Recall {
        parent: NodeUid,
        nonce: u64,
    },
    RecallReply {
        binding: Binding,
        nonce: u64,
    },
}

impl SlotMessage {
    fn fields(self) -> (u8, NodeUid, u64, Option<Session>, Option<NodeUid>) {
        let (opcode, session, carrier) = match self {
            Self::Start(s) => (16, s, None),
            Self::Probe(s) => (17, s, None),
            Self::Seen { session, carrier } => (18, session, Some(carrier)),
            Self::Assign { session, carrier } => (19, session, Some(carrier)),
            Self::Confirm { session, carrier } => (20, session, Some(carrier)),
            Self::End(s) | Self::Withdraw(s) => (21, s, None),
            Self::Recall { parent, nonce } => return (22, parent, nonce, None, None),
            Self::RecallReply { binding, nonce } => {
                (23, binding.session(nonce), Some(binding.carrier))
            }
        };
        (
            opcode,
            session.parent,
            session.nonce,
            Some(session),
            carrier,
        )
    }

    fn session(self) -> Option<Session> {
        self.fields().3
    }

    pub fn encode(self) -> WireFrame {
        let (opcode, parent, nonce, session, carrier) = self.fields();
        let mut data = [0; 48];
        data[..12].copy_from_slice(parent.as_bytes());
        data[12..20].copy_from_slice(&nonce.to_le_bytes());
        let mut len = 20;
        if let Some(s) = session {
            data[20] = s.base.get();
            data[21] = s.slot;
            len = 24;
        }
        if let Some(uid) = carrier {
            data[22..34].copy_from_slice(uid.as_bytes());
            len = 48;
        }
        if matches!(self, Self::Withdraw(_)) {
            data[22] = 1;
        }
        let token = commissioning_token(carrier.unwrap_or(parent), nonce);
        let header = CommissioningHeader::new(6, token, RequesterId::PROTOCOL, opcode).unwrap();
        WireFrame::new(header.encode(), &data[..len]).unwrap()
    }

    pub fn decode(id: ExtendedId, data: &[u8]) -> Option<Self> {
        let header = CommissioningHeader::decode(id).ok()?;
        if header.priority != 6 || header.requester != RequesterId::PROTOCOL {
            return None;
        }
        let parent = NodeUid::from_bytes(data.get(..12)?.try_into().ok()?);
        let nonce = u64::from_le_bytes(data.get(12..20)?.try_into().ok()?);
        let msg = if header.opcode == 22 {
            Self::Recall { parent, nonce }
        } else {
            let session = Session {
                parent,
                nonce,
                base: NodeId::new(*data.get(20)?).ok()?,
                slot: *data.get(21)?,
            };
            if !session.valid() {
                return None;
            }
            match header.opcode {
                16 => Self::Start(session),
                17 => Self::Probe(session),
                21 if data.get(22) == Some(&1) => Self::Withdraw(session),
                21 => Self::End(session),
                18..=20 | 23 => {
                    let carrier = NodeUid::from_bytes(data.get(22..34)?.try_into().ok()?);
                    if carrier == parent {
                        return None;
                    }
                    match header.opcode {
                        18 => Self::Seen { session, carrier },
                        19 => Self::Assign { session, carrier },
                        20 => Self::Confirm { session, carrier },
                        _ => Self::RecallReply {
                            binding: session.bind(carrier),
                            nonce,
                        },
                    }
                }
                _ => return None,
            }
        };
        // Match canonical DLC, reserved bytes and arbitration token for this operation.
        let canonical = msg.encode();
        (canonical.id() == id && canonical.payload() == data).then_some(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uid(id: u8) -> NodeUid {
        NodeUid::from_bytes([id; 12])
    }
    fn node(n: u8) -> NodeId {
        NodeId::new(n).unwrap()
    }
    fn session() -> Session {
        Session {
            parent: uid(10),
            base: node(0x20),
            slot: 1,
            nonce: 9981,
        }
    }
    fn wire(msg: SlotMessage) -> SlotMessage {
        let f = msg.encode();
        SlotMessage::decode(f.id(), f.payload()).unwrap()
    }

    #[test]
    fn codec_rejects_noncanonical_frames() {
        let s = session();
        let carrier = uid(1);
        for msg in [
            SlotMessage::Start(s),
            SlotMessage::Probe(s),
            SlotMessage::Seen {
                session: s,
                carrier,
            },
            SlotMessage::Assign {
                session: s,
                carrier,
            },
            SlotMessage::Confirm {
                session: s,
                carrier,
            },
            SlotMessage::End(s),
            SlotMessage::Withdraw(s),
            SlotMessage::Recall {
                parent: s.parent,
                nonce: s.nonce,
            },
            SlotMessage::RecallReply {
                binding: s.bind(carrier),
                nonce: s.nonce,
            },
        ] {
            assert_eq!(wire(msg), msg);
            let f = msg.encode();
            assert_eq!(
                SlotMessage::decode(f.id(), &f.payload()[..f.payload().len() - 1]),
                None
            );
            let wrong = ExtendedId::new(f.id().get() ^ (1 << 10)).unwrap();
            assert_eq!(SlotMessage::decode(wrong, f.payload()), None);
        }
        let f = SlotMessage::Probe(s).encode();
        let mut bad = [0; 24];
        bad.copy_from_slice(f.payload());
        bad[23] = 1;
        assert_eq!(SlotMessage::decode(f.id(), &bad), None);
        bad[23] = 0;
        bad[21] = 7;
        assert_eq!(SlotMessage::decode(f.id(), &bad), None);
    }

    #[test]
    fn requires_released_before_start_and_selected_through_assignment() {
        let s = session();
        let mut c = CarrierSurvey::new(uid(1));
        let start = SlotMessage::Start(s);
        let probe = SlotMessage::Probe(s);
        let assign = SlotMessage::Assign {
            session: s,
            carrier: uid(1),
        };
        c.receive(start, true, 0);
        assert_eq!(c.receive(probe, true, 101), None, "stuck-low line");
        c.receive(start, false, 102);
        assert_eq!(
            c.receive(probe, false, 105),
            None,
            "different slot is selected"
        );
        assert_eq!(c.receive(assign, true, 106), None, "no witnessed challenge");
        assert_eq!(
            c.receive(probe, true, 107),
            Some(SlotMessage::Seen {
                session: s,
                carrier: uid(1)
            })
        );
        assert_eq!(
            c.receive(assign, false, 108),
            None,
            "selector released too early"
        );
        let stale = Session {
            nonce: s.nonce - 1,
            ..s
        };
        assert_eq!(
            c.receive(
                SlotMessage::Assign {
                    session: stale,
                    carrier: uid(1)
                },
                true,
                109
            ),
            None
        );
        assert_eq!(c.receive(assign, true, 1000), None, "challenge expired");
        assert!(c.binding().is_none());
    }

    #[test]
    fn late_duplicate_response_withdraws_new_lease_and_does_not_erase_an_old_one() {
        let s = session();
        let mut c = CarrierSurvey::new(uid(1));
        let claim = |c: &mut CarrierSurvey, s, t| {
            c.receive(SlotMessage::Start(s), false, t);
            c.receive(SlotMessage::Probe(s), true, t + 100).unwrap();
            c.receive(
                SlotMessage::Assign {
                    session: s,
                    carrier: uid(1),
                },
                true,
                t + 225,
            )
            .unwrap();
        };
        claim(&mut c, s, 0);
        assert_eq!(c.binding(), Some(s.bind(uid(1))));
        c.receive(SlotMessage::Withdraw(s), false, 350);
        assert_eq!(c.binding(), None);
        let stable = Session {
            nonce: s.nonce + 1,
            ..s
        };
        claim(&mut c, stable, 400);
        c.receive(SlotMessage::End(stable), false, 750);
        let contested = Session {
            nonce: s.nonce + 2,
            ..s
        };
        claim(&mut c, contested, 800);
        c.receive(SlotMessage::Withdraw(contested), false, 1150);
        assert_eq!(c.binding(), Some(stable.bind(uid(1))));
    }

    #[test]
    fn truncated_bus_service_releases_selector_and_cannot_issue_a_stale_assignment() {
        let mut bp = BackplaneSurvey::new(uid(10));
        let base = node(0x20);
        let SlotMessage::Start(s) = bp.poll(base, 0).unwrap() else {
            panic!()
        };
        bp.poll(base, 80);
        assert_eq!(bp.selected_slot(), Some(1));
        assert_eq!(bp.poll(base, 800), Some(SlotMessage::Withdraw(s)));
        assert_eq!(bp.selected_slot(), None);
        assert_eq!(bp.slots()[0], SlotState::ConfirmationTimeout);
    }

    #[test]
    fn overlapping_parent_reservations_never_bind_the_other_parents_slot() {
        let mut first = BackplaneSurvey::new(uid(10));
        let mut second = BackplaneSurvey::new(uid(20));
        let mut c = CarrierSurvey::new(uid(30));
        let (a, b) = (node(0x20), node(0x28));
        let fa = first.poll(a, 0).unwrap();
        let fb = second.poll(b, 0).unwrap();
        first.receive(wire(fb), 1);
        second.receive(wire(fa), 1);
        c.receive(fa, false, 1);
        c.receive(fb, false, 2);
        for msg in [fa, fb] {
            let SlotMessage::Start(s) = msg else { panic!() };
            assert_eq!(c.receive(SlotMessage::Probe(s), true, 150), None);
        }
        assert!(first.poll(a, 200).is_none() && second.poll(b, 200).is_none());
        assert!(first.selected_slot().is_none() && second.selected_slot().is_none());
        let retry = first.poll(a, 715).unwrap();
        second.receive(wire(retry), 715);
        assert!(second.poll(b, 800).is_none());
        assert!(c.binding().is_none());
    }

    #[test]
    fn no_or_multiple_answers_never_assign_a_slot_and_missing_ack_reports_timeout() {
        for count in 0..=2 {
            let mut bp = BackplaneSurvey::new(uid(10));
            let base = node(0x20);
            let first = bp.poll(base, 0).unwrap();
            let SlotMessage::Start(s) = first else {
                panic!()
            };
            assert!(bp.poll(base, 80).is_none());
            assert_eq!(bp.selected_slot(), Some(1));
            assert_eq!(bp.poll(base, 105), Some(SlotMessage::Probe(s)));
            for i in 1..=count {
                bp.receive(
                    wire(SlotMessage::Seen {
                        session: s,
                        carrier: uid(i),
                    }),
                    130,
                );
            }
            let next = bp.poll(base, 225);
            let expected = match count {
                0 => SlotState::NoReply,
                1 => {
                    assert_eq!(
                        next,
                        Some(SlotMessage::Assign {
                            session: s,
                            carrier: uid(1)
                        })
                    );
                    assert_eq!(bp.poll(base, 345), Some(SlotMessage::Withdraw(s)));
                    SlotState::ConfirmationTimeout
                }
                _ => SlotState::ConflictingReplies,
            };
            if count != 1 {
                assert_eq!(next, Some(SlotMessage::End(s)));
            }
            assert_eq!(bp.slots()[0], expected);
            assert_eq!(bp.selected_slot(), None);
        }
    }
}
