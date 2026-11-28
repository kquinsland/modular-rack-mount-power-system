use super::{Binding, SLOT_COUNT, Session, SlotMessage};
use pdcan_types::{NodeId, NodeUid};

// All times are milliseconds on the local monotonic clock. The CAN transmitter must
// confirm delivery or cancel the exchange before allowing the selector to advance.
const RESERVE_MS: u64 = 80;
const SETTLE_MS: u64 = 25;
const ANSWER_MS: u64 = 120;
const LEASE_MS: u64 = 650;
const RESURVEY_MS: u64 = 10_000;
const MAX_CONTENTIONS: u8 = 6;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlotState {
    Unsurveyed,
    /// A silent, unpowered, or absent carrier cannot be distinguished by this wiring.
    NoReply,
    Occupied(NodeUid),
    ConflictingReplies,
    ConfirmationTimeout,
    ContentionTimeout,
}

impl SlotState {
    pub const fn fault(self) -> Option<pdcan_types::allocation::AllocationFault> {
        use pdcan_types::allocation::AllocationFault;
        match self {
            Self::ConflictingReplies => Some(AllocationFault::MultipleSlotResponders),
            Self::ConfirmationTimeout => Some(AllocationFault::SlotConfirmationTimeout),
            Self::ContentionTimeout => Some(AllocationFault::SlotContentionTimeout),
            Self::Unsurveyed | Self::NoReply | Self::Occupied(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Idle,
    Reserve(Session),
    Settle(Session),
    Collect(Session),
    Verify(Session, NodeUid),
}

/// Drives at most one normally released selector at a time. After every call,
/// apply `selected_slot()` to the physical outputs (None releases all six).
/// Apply the outputs before sending a returned message.
pub struct BackplaneSurvey {
    uid: NodeUid,
    base: Option<NodeId>,
    slots: [SlotState; SLOT_COUNT as usize],
    slot: u8,
    phase: Phase,
    deadline: u64,
    peer_until: u64,
    lease_until: u64,
    nonce: u64,
    witness: Option<NodeUid>,
    ambiguous: bool,
    confirmed: bool,
    contentions: u8,
}

impl BackplaneSurvey {
    pub const fn new(uid: NodeUid) -> Self {
        Self {
            uid,
            base: None,
            slots: [SlotState::Unsurveyed; SLOT_COUNT as usize],
            slot: 1,
            phase: Phase::Idle,
            deadline: 0,
            peer_until: 0,
            lease_until: 0,
            nonce: 0,
            witness: None,
            ambiguous: false,
            confirmed: false,
            contentions: 0,
        }
    }

    /// Call after claim loss or failed CAN transmission, and immediately release all selectors.
    pub fn cancel(&mut self) {
        self.base = None;
        self.phase = Phase::Idle;
        self.slot = 1;
        self.deadline = 0;
        self.contentions = 0;
        self.slots.fill(SlotState::Unsurveyed);
    }

    pub const fn slots(&self) -> &[SlotState; SLOT_COUNT as usize] {
        &self.slots
    }

    pub const fn selected_slot(&self) -> Option<u8> {
        match self.phase {
            Phase::Settle(s) | Phase::Collect(s) | Phase::Verify(s, _) => Some(s.slot),
            Phase::Idle | Phase::Reserve(_) => None,
        }
    }

    fn advance(&mut self, now: u64, state: SlotState) {
        self.slots[usize::from(self.slot - 1)] = state;
        self.contentions = 0;
        self.deadline = if self.slot == SLOT_COUNT {
            now + RESURVEY_MS
        } else {
            now + SETTLE_MS
        };
        self.slot = self.slot % SLOT_COUNT + 1;
        self.phase = Phase::Idle;
    }

    /// A foreign Start reserves the bus while all selectors are released. If two
    /// Start frames cross, both parents release their lines and stagger their retry
    /// using their distinct claimed blocks. Abandoned reservations expire.
    pub fn receive(&mut self, msg: SlotMessage, now: u64) {
        if let SlotMessage::Start(s) = msg
            && s.parent != self.uid
        {
            self.peer_until = now + LEASE_MS;
            if self.phase != Phase::Idle {
                self.phase = Phase::Idle;
                self.contentions += 1;
                if self.contentions == MAX_CONTENTIONS {
                    self.advance(now, SlotState::ContentionTimeout);
                }
            }
            // Different blocks get different earliest retry times even when they
            // received both crossing Start frames in the same scheduler tick.
            self.deadline = self
                .deadline
                .max(self.peer_until + u64::from(self.base.map_or(0, NodeId::get)) * 2);
            return;
        }
        match (self.phase, msg) {
            (Phase::Collect(s) | Phase::Verify(s, _), SlotMessage::Seen { session, carrier })
                if s == session =>
            {
                if self.witness.is_some_and(|known| known != carrier) {
                    self.ambiguous = true;
                }
                self.witness = Some(carrier);
            }
            (Phase::Verify(s, expected), SlotMessage::Confirm { session, carrier })
                if s == session && carrier == expected =>
            {
                self.confirmed = true;
            }
            _ => {}
        }
    }

    /// Run only after the block is owned and while its selector pins are available.
    pub fn poll(&mut self, base: NodeId, now: u64) -> Option<SlotMessage> {
        if self.base != Some(base) {
            self.cancel();
            self.base = Some(base);
        }
        if now < self.deadline || now < self.peer_until {
            return None;
        }
        if let Phase::Reserve(s) | Phase::Settle(s) | Phase::Collect(s) | Phase::Verify(s, _) =
            self.phase
            && now >= self.lease_until
        {
            // The task was stalled. A peer may have outlived our reservation.
            self.advance(now, SlotState::ConfirmationTimeout);
            return Some(SlotMessage::Withdraw(s));
        }
        match self.phase {
            Phase::Idle => {
                self.nonce = self.nonce.wrapping_add(1);
                let s = Session {
                    parent: self.uid,
                    base,
                    slot: self.slot,
                    nonce: now.rotate_left(24) ^ self.nonce,
                };
                if !s.valid() {
                    return None;
                }
                self.witness = None;
                self.ambiguous = false;
                self.confirmed = false;
                self.phase = Phase::Reserve(s);
                self.lease_until = now + LEASE_MS;
                self.deadline = now + RESERVE_MS;
                Some(SlotMessage::Start(s))
            }
            Phase::Reserve(s) => {
                self.phase = Phase::Settle(s);
                self.deadline = now + SETTLE_MS;
                None
            }
            Phase::Settle(s) => {
                self.phase = Phase::Collect(s);
                self.deadline = now + ANSWER_MS;
                Some(SlotMessage::Probe(s))
            }
            Phase::Collect(s) => {
                if let Some(carrier) = self.witness
                    && !self.ambiguous
                {
                    self.phase = Phase::Verify(s, carrier);
                    self.deadline = now + ANSWER_MS;
                    Some(SlotMessage::Assign {
                        session: s,
                        carrier,
                    })
                } else {
                    self.advance(
                        now,
                        if self.ambiguous {
                            SlotState::ConflictingReplies
                        } else {
                            SlotState::NoReply
                        },
                    );
                    Some(SlotMessage::End(s))
                }
            }
            Phase::Verify(s, uid) => {
                let state = if self.ambiguous {
                    SlotState::ConflictingReplies
                } else if self.confirmed {
                    SlotState::Occupied(uid)
                } else {
                    SlotState::ConfirmationTimeout
                };
                self.advance(now, state);
                Some(if matches!(state, SlotState::Occupied(_)) {
                    SlotMessage::End(s)
                } else {
                    SlotMessage::Withdraw(s)
                })
            }
        }
    }
}

/// Volatile carrier-side assignment. Recreating the service after a reset naturally
/// returns the carrier to commissioning without writing to flash.
pub struct CarrierSurvey {
    uid: NodeUid,
    binding: Option<Binding>,
    pending: Option<Session>,
    deadline: u64,
    witnessed: bool,
    previous: Option<Binding>,
}
impl CarrierSurvey {
    pub const fn new(uid: NodeUid) -> Self {
        Self {
            uid,
            binding: None,
            pending: None,
            deadline: 0,
            witnessed: false,
            previous: None,
        }
    }
    pub const fn binding(&self) -> Option<Binding> {
        self.binding
    }
    pub fn receive(&mut self, msg: SlotMessage, selected: bool, now: u64) -> Option<SlotMessage> {
        if now >= self.deadline {
            self.pending = None;
            self.witnessed = false;
        }
        if let SlotMessage::Recall { parent, nonce } = msg {
            return self
                .binding
                .filter(|b| b.parent == parent)
                .map(|binding| SlotMessage::RecallReply { binding, nonce });
        }
        let session = msg.session()?;
        if !session.valid() {
            return None;
        }
        match msg {
            SlotMessage::Start(_) => {
                if self.pending.is_some_and(|other| other != session) {
                    // Crossed survey reservations: neither may use this selection.
                    self.binding = self.previous;
                    self.pending = None;
                    self.witnessed = false;
                    self.deadline = now + LEASE_MS;
                } else if !selected && (self.pending.is_some() || now >= self.deadline) {
                    self.previous = self.binding;
                    self.pending = Some(session);
                    self.witnessed = false;
                    self.deadline = now + LEASE_MS;
                }
                None
            }
            SlotMessage::End(_) | SlotMessage::Withdraw(_) if self.pending == Some(session) => {
                if matches!(msg, SlotMessage::Withdraw(_)) {
                    self.binding = self.previous;
                }
                self.pending = None;
                self.deadline = now;
                self.witnessed = false;
                None
            }
            SlotMessage::Probe(_) if self.pending == Some(session) && selected => {
                self.witnessed = true;
                Some(SlotMessage::Seen {
                    session,
                    carrier: self.uid,
                })
            }
            SlotMessage::Assign { carrier, .. }
                if self.pending == Some(session)
                    && selected
                    && self.witnessed
                    && carrier == self.uid =>
            {
                self.binding = Some(session.bind(carrier));
                Some(SlotMessage::Confirm { session, carrier })
            }
            _ => None,
        }
    }
}
