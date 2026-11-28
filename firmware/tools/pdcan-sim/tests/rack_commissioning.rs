//! Deterministic rack with independent clocks stepped together on a shared CAN
//! bus. Only the clock, frame delivery and slot select wires are simulated.
use pdcan_core::allocation::{Allocator, Pool};
use pdcan_protocol::{
    WireFrame,
    allocation::{decode_claim, encode_claim},
    slots::{BackplaneSurvey, Binding, CarrierSurvey, SlotMessage, SlotState},
};
use pdcan_types::{NodeId, NodeUid};
use std::collections::{BTreeSet, VecDeque};

fn uid(serial: u8) -> NodeUid {
    NodeUid::from_bytes([serial; 12])
}

struct Backplane {
    uid: NodeUid,
    claim: Allocator,
    survey: BackplaneSurvey,
}

impl Backplane {
    fn new(uid: NodeUid, retained: Option<NodeId>, now: u64) -> Self {
        Self {
            uid,
            claim: Allocator::new(uid, Pool::Backplane, retained, now),
            survey: BackplaneSurvey::new(uid),
        }
    }
}

struct Carrier {
    uid: NodeUid,
    parent: usize,
    slot: u8,
    survey: CarrierSurvey,
}

#[derive(Default)]
struct Rack {
    now: u64,
    boards: Vec<Backplane>,
    carriers: Vec<Carrier>,
    frames: VecDeque<WireFrame>,
}

impl Rack {
    fn add_backplane(&mut self, serial: u8) -> usize {
        self.boards
            .push(Backplane::new(uid(serial), None, self.now));
        self.boards.len() - 1
    }

    fn add_carrier(&mut self, serial: u8, parent: usize, slot: u8) -> usize {
        self.carriers.push(Carrier {
            uid: uid(serial),
            parent,
            slot,
            survey: CarrierSurvey::new(uid(serial)),
        });
        self.carriers.len() - 1
    }

    fn base(&self, board: usize) -> NodeId {
        self.boards[board]
            .claim
            .node_id()
            .expect("commissioned backplane")
    }

    fn verified(&self, carrier: usize) -> bool {
        let carrier = &self.carriers[carrier];
        let parent = &self.boards[carrier.parent];
        let Some(base) = parent.claim.node_id() else {
            return false;
        };
        parent.survey.slots()[usize::from(carrier.slot - 1)] == SlotState::Occupied(carrier.uid)
            && carrier.survey.binding()
                == Some(Binding {
                    parent: parent.uid,
                    base,
                    slot: carrier.slot,
                    carrier: carrier.uid,
                })
    }

    fn tick(&mut self) {
        self.now += 10;
        // Collect every sender before delivering, including simultaneous contenders.
        for parent in &mut self.boards {
            if let Some(claim) = parent.claim.poll(self.now) {
                self.frames.push_back(encode_claim(claim).unwrap());
                parent.claim.transmitted(claim, self.now);
            }
            if let Some(base) = parent.claim.node_id()
                && let Some(message) = parent.survey.poll(base, self.now)
            {
                self.frames.push_back(message.encode());
            }
        }

        self.frames
            .make_contiguous()
            .sort_by_key(|frame| frame.id().get());
        while let Some(frame) = self.frames.pop_front() {
            if let Ok(claim) = decode_claim(frame.id(), frame.payload()) {
                for parent in &mut self.boards {
                    parent.claim.observe(claim, self.now);
                }
            } else {
                let msg =
                    SlotMessage::decode(frame.id(), frame.payload()).expect("valid slot frame");
                for parent in &mut self.boards {
                    parent.survey.receive(msg, self.now);
                }
                for carrier in &mut self.carriers {
                    let selected =
                        self.boards[carrier.parent].survey.selected_slot() == Some(carrier.slot);
                    if let Some(reply) = carrier.survey.receive(msg, selected, self.now) {
                        self.frames.push_back(reply.encode());
                    }
                }
            }
        }
        let mut addresses = BTreeSet::new();
        for parent in &self.boards {
            if let Some(node) = parent.claim.node_id() {
                assert!(
                    addresses.insert(node),
                    "duplicate active block at t={} ms",
                    self.now
                );
            }
        }
        for carrier in &self.carriers {
            if let Some(binding) = carrier.survey.binding() {
                assert!(
                    addresses.insert(binding.node()),
                    "duplicate carrier address at t={} ms",
                    self.now
                );
            }
        }
    }

    fn until(&mut self, ready: impl Fn(&Self) -> bool, invariant: impl Fn(&Self)) {
        let deadline = self.now + 60_000;
        while !ready(self) {
            assert!(
                self.now < deadline,
                "rack did not converge by t={deadline} ms"
            );
            self.tick();
            invariant(self);
        }
    }
}

#[test]
fn empty_parent_warm_restart_and_late_join_preserve_neighbor_assignments() {
    let mut rack = Rack::default();
    let empty = rack.add_backplane(80);
    let loaded = rack.add_backplane(60);
    let load = rack.add_carrier(61, loaded, 3);
    rack.until(
        |r| {
            r.verified(load)
                && r.boards[empty]
                    .survey
                    .slots()
                    .iter()
                    .all(|&s| s == SlotState::NoReply)
        },
        |_| {},
    );
    let old_base = rack.base(empty);
    let neighbor_base = rack.base(loaded);
    let neighbor_binding = rack.carriers[load].survey.binding().unwrap();
    let neighbor_unchanged = |r: &Rack| {
        assert_eq!(r.boards[loaded].claim.node_id(), Some(neighbor_base));
        assert_eq!(r.carriers[load].survey.binding(), Some(neighbor_binding));
    };

    // No witness on the empty backplane. Its only startup hint is the base
    // passed from retained SRAM. Its first proposal must use that hint.
    rack.boards[empty] = Backplane::new(uid(80), Some(old_base), rack.now);
    assert_ne!(old_base, Pool::Backplane.first());
    assert_eq!(rack.boards[empty].claim.candidate(), old_base);
    rack.until(
        |r| r.boards[empty].claim.node_id().is_some(),
        neighbor_unchanged,
    );
    assert_eq!(rack.base(empty), old_base);
    let new = rack.add_backplane(10);
    let new_carrier = rack.add_carrier(11, new, 3);
    rack.until(
        |r| r.verified(new_carrier),
        |r| {
            neighbor_unchanged(r);
            assert_eq!(r.boards[empty].claim.node_id(), Some(old_base));
        },
    );
    assert_ne!(rack.base(new), old_base);
    assert_ne!(rack.base(new), neighbor_base);

    // One carrier restarts, owning no address until its parent reselects the slot.
    let expected = rack.carriers[new_carrier].survey.binding().unwrap();
    rack.carriers[new_carrier].survey = CarrierSurvey::new(uid(11));
    assert!(rack.carriers[new_carrier].survey.binding().is_none());
    rack.until(|r| r.verified(new_carrier), neighbor_unchanged);
    assert_eq!(rack.carriers[new_carrier].survey.binding(), Some(expected));
}

#[test]
fn two_carriers_on_one_selector_do_not_receive_the_same_slot_address() {
    let mut rack = Rack::default();
    let broken = rack.add_backplane(1);
    let healthy = rack.add_backplane(2);
    let first = rack.add_carrier(3, broken, 1);
    let second = rack.add_carrier(4, broken, 1);
    let neighbor = rack.add_carrier(5, healthy, 1);
    rack.until(
        |r| {
            r.boards[broken].survey.slots()[0] == SlotState::ConflictingReplies
                && r.verified(neighbor)
        },
        |r| {
            assert!(r.carriers[first].survey.binding().is_none());
            assert!(r.carriers[second].survey.binding().is_none());
        },
    );
}

#[test]
fn running_carrier_supplies_block_hint_when_parent_loses_sram() {
    let mut rack = Rack::default();
    let neighbor = rack.add_backplane(20);
    let restarted = rack.add_backplane(80);
    let witness = rack.add_carrier(81, restarted, 4);
    let unaffected = rack.add_carrier(21, neighbor, 2);
    rack.until(|r| r.verified(witness) && r.verified(unaffected), |_| {});
    let old_base = rack.base(restarted);
    assert_ne!(old_base, Pool::Backplane.first());
    let old_binding = rack.carriers[witness].survey.binding().unwrap();
    let neighbor_base = rack.base(neighbor);
    let neighbor_binding = rack.carriers[unaffected].survey.binding().unwrap();

    rack.boards[restarted] = Backplane::new(old_binding.parent, None, rack.now);
    assert_ne!(rack.boards[restarted].claim.candidate(), old_base);
    let nonce = 492;
    let request = SlotMessage::Recall {
        parent: old_binding.parent,
        nonce,
    }
    .encode();
    let mut witnesses = 0;
    for c in &mut rack.carriers {
        let received = SlotMessage::decode(request.id(), request.payload()).unwrap();
        if let Some(reply) = c.survey.receive(received, false, rack.now) {
            let wire = reply.encode();
            let Some(SlotMessage::RecallReply {
                binding,
                nonce: echoed,
            }) = SlotMessage::decode(wire.id(), wire.payload())
            else {
                panic!("unexpected recall reply");
            };
            assert_eq!(binding, old_binding);
            assert_eq!(echoed, nonce);
            assert!(rack.boards[restarted].claim.hint(binding.base, rack.now));
            witnesses += 1;
        }
    }
    assert_eq!(witnesses, 1);
    assert_eq!(rack.boards[restarted].claim.candidate(), old_base);
    rack.until(
        |r| r.verified(witness),
        |r| {
            assert_eq!(r.boards[neighbor].claim.node_id(), Some(neighbor_base));
            assert_eq!(
                r.carriers[unaffected].survey.binding(),
                Some(neighbor_binding)
            );
            assert_eq!(r.carriers[witness].survey.binding(), Some(old_binding));
        },
    );
    assert_eq!(rack.base(restarted), old_base);
}
