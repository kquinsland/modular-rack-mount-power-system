//! Hostless address claims. This state machine operates only on CAN routing;
//! no transition changes the board's saved settings or controls its loads.
pub use pdcan_types::allocation::{AllocationFault, Claim, Pool};
use pdcan_types::{CommissioningState, HardwareRevision, NodeId, NodeUid};

const PROBE_MS: u64 = 100;
const QUIET_MS: u64 = 180;
const ANNOUNCE_MS: u64 = 3000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Listen,
    SecondProbe,
    Quiet,
    Online,
    Fault(AllocationFault),
}

#[derive(Debug)]
pub struct Allocator {
    uid: NodeUid,
    pool: Pool,
    candidate: NodeId,
    exact: bool,
    hint: Option<NodeId>,
    witnessed: bool,
    phase: Phase,
    retried: bool,
    failed_tx: u8,
    due: u64,
    nonce: u16,
    // Already defended or lost in this allocation round. Bounded pool search
    // prevents a busy rack from producing indefinite renumbering traffic.
    taken: [u8; 32],
}

fn stagger(uid: NodeUid, salt: u16) -> u64 {
    let hash = uid.as_bytes().iter().fold(u32::from(salt), |n, &b| {
        (n ^ u32::from(b)).wrapping_mul(16_777_619)
    });
    u64::from((hash ^ (hash >> 16)) & 127)
}

impl Allocator {
    pub fn new(uid: NodeUid, pool: Pool, preferred: Option<NodeId>, now_ms: u64) -> Self {
        let hint = preferred.filter(|&p| pool.contains(p));
        let listen_ms = if hint.is_some() { 160 } else { 550 };
        Self {
            uid,
            pool,
            candidate: hint.unwrap_or_else(|| pool.first()),
            exact: false,
            witnessed: false,
            hint,
            retried: false,
            failed_tx: 0,
            phase: Phase::Listen,
            due: now_ms + listen_ms + stagger(uid, 0),
            nonce: 0,
            taken: [0; 32],
        }
    }

    /// A bench assignment fails with an address conflict when that exact route
    /// is occupied; the host may propose another address using the UID.
    pub fn try_explicit(uid: NodeUid, node: NodeId, now_ms: u64) -> Option<Self> {
        if !Pool::Individual.contains(node) {
            return None;
        }
        let mut this = Self::new(uid, Pool::Individual, Some(node), now_ms);
        this.exact = true;
        Some(this)
    }

    pub const fn candidate(&self) -> NodeId {
        self.candidate
    }
    pub const fn node_id(&self) -> Option<NodeId> {
        if matches!(self.phase, Phase::Online) {
            Some(self.candidate)
        } else {
            None
        }
    }
    pub const fn fault(&self) -> Option<AllocationFault> {
        if let Phase::Fault(reason) = self.phase {
            Some(reason)
        } else {
            None
        }
    }
    pub const fn state(&self) -> CommissioningState {
        match self.phase {
            Phase::Online => CommissioningState::Commissioned,
            Phase::Fault(_) => CommissioningState::AddressConflict,
            _ => CommissioningState::Claiming,
        }
    }

    /// Consume an assignment witnessed by a carrier during initial listening.
    /// Contradictory witnesses require local recovery, even after the window.
    pub fn hint(&mut self, base: NodeId, _now_ms: u64) -> bool {
        if !self.pool.contains(base) || self.exact || self.fault().is_some() {
            return false;
        }
        if self.hint.is_some_and(|old| old != base) {
            self.binding_conflict();
            return false;
        }
        if self.phase != Phase::Listen || self.retried {
            if self.candidate != base {
                self.binding_conflict();
                return false;
            }
        } else if self.is_taken(base) {
            self.binding_conflict();
            return false;
        } else {
            self.candidate = base;
        }
        self.hint = Some(base);
        self.witnessed = true;
        true
    }

    pub fn binding_conflict(&mut self) {
        self.phase = Phase::Fault(AllocationFault::InconsistentBinding);
    }

    pub fn restart(&mut self, now_ms: u64) {
        let exact = self.exact;
        *self = Self::new(self.uid, self.pool, Some(self.candidate), now_ms);
        self.exact = exact;
    }

    /// A pending claim remains available until `transmitted()` confirms it.
    pub fn poll(&self, now_ms: u64) -> Option<Claim> {
        if now_ms < self.due || self.fault().is_some() {
            return None;
        }
        let state = match self.phase {
            Phase::Listen | Phase::SecondProbe => CommissioningState::Claiming,
            Phase::Quiet | Phase::Online => CommissioningState::Commissioned,
            Phase::Fault(_) => return None,
        };
        Some(Claim {
            uid: self.uid,
            node_id: self.candidate,
            state,
            nonce: self.nonce,
        })
    }

    pub fn transmitted(&mut self, claim: Claim, now_ms: u64) {
        if self.poll(now_ms) != Some(claim) {
            return;
        }
        self.failed_tx = 0;
        self.nonce = self.nonce.wrapping_add(1);
        let interval = match self.phase {
            Phase::Listen => {
                self.phase = Phase::SecondProbe;
                PROBE_MS
            }
            Phase::SecondProbe => {
                self.phase = Phase::Quiet;
                QUIET_MS
            }
            Phase::Quiet | Phase::Online => {
                self.phase = Phase::Online;
                ANNOUNCE_MS
            }
            Phase::Fault(_) => return,
        };
        self.due = now_ms + interval + stagger(self.uid, self.nonce);
    }

    /// A missing TX acknowledgement can mean nobody else is powered. Retry
    /// with a new arbitration token and bounded backoff. Restart the probe
    /// sequence before establishing a route across a transport outage.
    pub fn transmit_failed(&mut self, claim: Claim, now_ms: u64) {
        if self.poll(now_ms) != Some(claim) {
            return;
        }
        self.failed_tx = self.failed_tx.saturating_add(1).min(5);
        self.nonce = self.nonce.wrapping_add(1);
        if self.phase != Phase::Online {
            self.phase = Phase::Listen;
            self.retried = true;
        }
        self.due = now_ms + (30_u64 << self.failed_tx) + stagger(self.uid, self.nonce);
    }

    fn is_taken(&self, node: NodeId) -> bool {
        self.taken[usize::from(node.get() / 8)] & (1 << (node.get() % 8)) != 0
    }

    pub fn observe(&mut self, other: Claim, now_ms: u64) {
        if other.uid == self.uid || !self.pool.contains(other.node_id) || self.fault().is_some() {
            return;
        }
        if !matches!(
            other.state,
            CommissioningState::Commissioned | CommissioningState::Claiming
        ) {
            return;
        }
        let same = other.node_id == self.candidate;
        let established = self.phase == Phase::Online;
        let peer_established = other.state == CommissioningState::Commissioned;
        // A settled owner wins over a candidate. With equal standing the
        // lexicographically lower canonical factory UID wins.
        let lost = if established == peer_established {
            other.uid < self.uid
        } else {
            peer_established
        };
        if !same {
            if peer_established {
                self.mark_taken(other.node_id);
            }
            return;
        }
        if !lost {
            if established && !peer_established {
                self.due = now_ms;
            }
            return;
        }
        self.mark_taken(other.node_id);
        if self.witnessed {
            // The old block still has children running at their assigned routes.
            // A second owner for that block must be resolved before renumbering.
            self.binding_conflict();
            return;
        }
        if self.exact {
            self.phase = Phase::Fault(AllocationFault::AddressInUse);
            return;
        }
        let mut next = self.pool.next(self.candidate);
        while next != self.candidate && self.is_taken(next) {
            next = self.pool.next(next);
        }
        if self.is_taken(next) {
            self.phase = Phase::Fault(AllocationFault::PoolExhausted);
            return;
        }
        self.candidate = next;
        self.phase = Phase::Listen;
        self.retried = true;
        self.nonce = self.nonce.wrapping_add(1);
        self.due = now_ms + PROBE_MS + stagger(self.uid, self.nonce);
    }

    fn mark_taken(&mut self, node: NodeId) {
        self.taken[usize::from(node.get() / 8)] |= 1 << (node.get() % 8);
    }

    pub const fn indication(&self) -> Indication {
        match self.phase {
            Phase::Listen if self.retried => Indication::Retrying,
            Phase::Listen => Indication::Listening,
            Phase::SecondProbe | Phase::Quiet => Indication::Claiming,
            Phase::Online => Indication::Operating,
            Phase::Fault(_) => Indication::Attention,
        }
    }
}

/// Monochrome patterns. Boards may select Surveying while slot discovery is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Indication {
    Listening,
    Claiming,
    Surveying,
    Operating,
    Retrying,
    Attention,
}

impl Indication {
    pub fn lit(self, elapsed_ms: u64) -> bool {
        let t = elapsed_ms % 2000;
        match self {
            Self::Listening => t < 600,
            Self::Claiming => t < 120 || (240..360).contains(&t),
            Self::Surveying => elapsed_ms % 400 < 100,
            Self::Operating => elapsed_ms % 3500 < 60,
            Self::Retrying => t < 120 || (240..360).contains(&t) || (480..600).contains(&t),
            Self::Attention => t < 500 || (650..780).contains(&t) || (930..1430).contains(&t),
        }
    }

    pub fn drive(self, revision: HardwareRevision, elapsed_ms: u64) -> Option<bool> {
        if revision == HardwareRevision::REV_A {
            None
        } else {
            Some(self.lit(elapsed_ms))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uid(n: u8) -> NodeUid {
        NodeUid::from_bytes([n; 12])
    }
    fn node(n: u8) -> NodeId {
        NodeId::new(n).unwrap()
    }
    fn event(uid_byte: u8, id: u8, state: CommissioningState) -> Claim {
        Claim {
            uid: uid(uid_byte),
            node_id: node(id),
            state,
            nonce: 1,
        }
    }

    // Deliver simultaneous proposals even when both were generated before
    // either participant observed the other (the tie case on real CAN).
    fn run(nodes: &mut [Allocator], start_ms: u64, end_ms: u64) {
        for t in (start_ms..=end_ms).step_by(10) {
            let mut emitted = [None; 5];
            for (i, n) in nodes.iter_mut().enumerate() {
                emitted[i] = n.poll(t);
                if let Some(frame) = emitted[i] {
                    n.transmitted(frame, t);
                }
            }
            for frame in emitted.into_iter().flatten() {
                for n in &mut *nodes {
                    n.observe(frame, t);
                }
            }
        }
    }

    #[test]
    fn simultaneous_claims_converge_then_late_join_leaves_incumbents_in_service() {
        let mut rack = [
            Allocator::new(uid(8), Pool::Backplane, None, 0),
            Allocator::new(uid(2), Pool::Backplane, None, 0),
            Allocator::new(uid(9), Pool::Individual, None, 0),
            Allocator::new(uid(1), Pool::Individual, None, 0),
            Allocator::new(uid(0), Pool::Backplane, None, 1600),
        ];
        run(&mut rack[..4], 0, 1590);
        let incumbents = [
            rack[0].node_id(),
            rack[1].node_id(),
            rack[2].node_id(),
            rack[3].node_id(),
        ];
        assert_eq!(
            incumbents,
            [
                Some(node(0x28)),
                Some(node(0x20)),
                Some(node(2)),
                Some(node(1))
            ]
        );
        for t in (1600..4000).step_by(10) {
            run(&mut rack, t, t);
            for (n, original) in rack.iter().zip(incumbents) {
                assert_eq!(n.node_id(), original);
            }
        }
        assert_eq!(rack[4].node_id(), Some(node(0x30)));
    }

    #[test]
    fn retained_empty_block_reclaims_without_host_or_carrier() {
        let mut rack = [
            Allocator::new(uid(1), Pool::Backplane, Some(node(0x38)), 0),
            Allocator::new(uid(2), Pool::Backplane, Some(node(0x40)), 0),
        ];
        run(&mut rack, 0, 1500);
        assert_eq!(rack[0].node_id(), Some(node(0x38)));
        rack[0] = Allocator::new(uid(1), Pool::Backplane, rack[0].node_id(), 1600);
        for t in (1600..3500).step_by(10) {
            run(&mut rack, t, t);
            assert_eq!(rack[1].node_id(), Some(node(0x40)));
        }
        assert_eq!(rack[0].node_id(), Some(node(0x38)));
    }

    #[test]
    fn no_address_before_transmission_confirmation_and_two_quiet_windows() {
        let mut n = Allocator::new(uid(2), Pool::Individual, None, 0);
        let p1 = n.poll(3000).unwrap();
        assert_eq!(n.poll(30000), Some(p1));
        assert_eq!(n.node_id(), None);
        n.transmitted(p1, 30000);
        assert!(n.poll(30001).is_none());
        let p2 = n.poll(30500).unwrap();
        assert_ne!(p1.nonce, p2.nonce);
        n.transmitted(p2, 30500);
        assert!(n.poll(30600).is_none());
        let announcement = n.poll(31000).unwrap();
        assert_eq!(announcement.state, CommissioningState::Commissioned);
        assert_eq!(n.node_id(), None);
        n.transmitted(announcement, 31000);
        assert_eq!(n.node_id(), Some(node(1)));
    }

    #[test]
    fn lost_ack_generates_fresh_token_and_repeats_two_probes() {
        let mut n = Allocator::new(uid(9), Pool::Backplane, None, 0);
        for t in [1000, 1600] {
            let claim = n.poll(t).unwrap();
            assert_eq!(claim.state, CommissioningState::Claiming);
            n.transmitted(claim, t);
        }
        let announce = n.poll(2500).unwrap();
        assert_eq!(announce.state, CommissioningState::Commissioned);
        n.transmit_failed(announce, 2500);
        assert_eq!(n.poll(2501), None);
        let retry = n.poll(3000).unwrap();
        assert_ne!(retry.nonce, announce.nonce);
        assert_eq!(retry.state, CommissioningState::Claiming);
        assert_eq!(n.node_id(), None);
        run(core::slice::from_mut(&mut n), 3000, 4200);
        assert_eq!(n.node_id(), Some(node(0x20)));
    }

    #[test]
    fn persistent_conflict_faults_locally_and_explicit_restart_is_bounded() {
        let mut n = Allocator::new(uid(3), Pool::Backplane, None, 0);
        let mut attempts = 0;
        while n.fault().is_none() {
            n.observe(
                event(1, n.candidate().get(), CommissioningState::Commissioned),
                200,
            );
            attempts += 1;
            assert!(attempts <= 12);
        }
        assert_eq!(
            (attempts, n.fault()),
            (12, Some(AllocationFault::PoolExhausted))
        );
        assert_eq!(n.node_id(), None);
        assert!(n.poll(10000).is_none());
        n.restart(12000);
        assert!(n.poll(13000).is_some());
        let mut single = Allocator::try_explicit(uid(4), node(0x83), 0).unwrap();
        single.observe(event(5, 0x83, CommissioningState::Commissioned), 100);
        assert_eq!(single.fault(), Some(AllocationFault::AddressInUse));
        assert!(Allocator::try_explicit(uid(4), node(0x21), 0).is_none());
    }

    #[test]
    fn slot_witnesses_recover_cold_parent_without_using_a_disputed_route() {
        let mut n = Allocator::new(uid(3), Pool::Backplane, None, 0);
        assert!(n.hint(node(0x50), 30));
        assert!(n.hint(node(0x50), 100));
        assert!(!n.hint(node(0x40), 120));
        assert_eq!(n.fault(), Some(AllocationFault::InconsistentBinding));
        let mut orphan = Allocator::new(uid(8), Pool::Backplane, None, 0);
        orphan.observe(event(1, 0x70, CommissioningState::Commissioned), 20);
        assert!(!orphan.hint(node(0x70), 40));
        assert_eq!(orphan.fault(), Some(AllocationFault::InconsistentBinding));
    }

    #[test]
    fn incumbent_after_live_binding_preserves_disputed_block_for_uid_recovery() {
        let occupied = event(1, 0x48, CommissioningState::Commissioned);
        let mut confirmed = Allocator::new(uid(3), Pool::Backplane, None, 0);
        assert!(confirmed.hint(node(0x48), 50));
        confirmed.observe(occupied, 80);
        assert_eq!(confirmed.candidate(), node(0x48));
        assert_eq!(confirmed.node_id(), None);
        assert_eq!(
            confirmed.fault(),
            Some(AllocationFault::InconsistentBinding)
        );
        assert!(confirmed.poll(10000).is_none());

        // The retained cookie alone carries no evidence of orphan carriers.
        let mut warm = Allocator::new(uid(3), Pool::Backplane, Some(node(0x48)), 0);
        warm.observe(occupied, 80);
        run(core::slice::from_mut(&mut warm), 100, 1800);
        assert_eq!(warm.node_id(), Some(node(0x50)));
    }

    #[test]
    fn two_incumbents_converge_and_duplicate_proposals_are_idempotent() {
        let mut first = Allocator::new(uid(1), Pool::Backplane, None, 0);
        let mut other = Allocator::new(uid(2), Pool::Backplane, None, 0);
        for n in [&mut first, &mut other] {
            run(core::slice::from_mut(n), 0, 1800);
        }
        let mut rack = [first, other];
        run(&mut rack, 1800, 8000);
        assert_eq!(rack[0].node_id(), Some(node(0x20)));
        assert_eq!(rack[1].node_id(), Some(node(0x28)));
        let claim = event(8, 0x20, CommissioningState::Claiming);
        rack[0].observe(claim, 8001);
        rack[0].observe(claim, 8001);
        let defend = rack[0].poll(8001).unwrap();
        assert_eq!(defend.state, CommissioningState::Commissioned);
        rack[0].transmitted(defend, 8001);
        assert!(rack[0].poll(8001).is_none());
    }

    #[test]
    fn hardware_revision_gate_suppresses_every_pattern_on_rev_a() {
        let states = [
            Indication::Listening,
            Indication::Claiming,
            Indication::Surveying,
            Indication::Operating,
            Indication::Retrying,
            Indication::Attention,
        ];
        for (i, &a) in states.iter().enumerate() {
            assert_eq!(a.drive(HardwareRevision::REV_A, 0), None);
            for &b in &states[..i] {
                assert!((0..4000).step_by(10).any(|t| a.lit(t) != b.lit(t)));
            }
        }
    }
}
