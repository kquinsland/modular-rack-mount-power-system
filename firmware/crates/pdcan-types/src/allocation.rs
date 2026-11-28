//! Volatile operational address leases. Bases 0x20..0x78 reserve eight
//! consecutive addresses each, including the backplane and six slots.
use crate::{CommissioningState, NodeId, NodeUid};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pool {
    Backplane,
    Individual,
}

impl Pool {
    pub const fn contains(self, id: NodeId) -> bool {
        let id = id.get();
        match self {
            Self::Backplane => id >= 0x20 && id <= 0x78 && id.is_multiple_of(8),
            Self::Individual => id < 0x20 || id >= 0x80,
        }
    }
    pub fn first(self) -> NodeId {
        match self {
            Self::Backplane => NodeId::new(0x20).unwrap(),
            Self::Individual => NodeId::new(1).unwrap(),
        }
    }
    pub fn next(self, id: NodeId) -> NodeId {
        let raw = id.get();
        match self {
            Self::Backplane if raw < 0x78 => NodeId::new(raw + 8).unwrap(),
            Self::Individual if raw == 0x1f => NodeId::new(0x80).unwrap(),
            Self::Individual if raw < 254 => NodeId::new(raw + 1).unwrap(),
            _ => self.first(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Claim {
    pub uid: NodeUid,
    pub node_id: NodeId,
    pub state: CommissioningState,
    pub nonce: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum AllocationFault {
    AddressInUse = 1,
    PoolExhausted = 2,
    InconsistentBinding = 3,
    MultipleSlotResponders = 4,
    SlotConfirmationTimeout = 5,
    SlotContentionTimeout = 6,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FaultReport {
    pub uid: NodeUid,
    pub node_id: NodeId,
    pub reason: AllocationFault,
    pub nonce: u64,
}
