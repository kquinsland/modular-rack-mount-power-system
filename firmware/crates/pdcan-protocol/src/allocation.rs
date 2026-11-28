//! `NODE_CLAIM` advertises a whole block when the address is an aligned block
//! base. A fault report accompanies UID discovery even with no usable address.
use super::{
    CodecError, CommissioningHeader, CommissioningMessage, ExtendedId, PayloadError, WireFrame,
    commissioning_token, decode_commissioning, encode_commissioning, read_u64, read_uid,
    require_host_requester, require_len, require_priority, require_token, require_zero_range,
};
use pdcan_types::{
    CommissioningState, NodeId, RequesterId,
    allocation::{AllocationFault, Claim, FaultReport, Pool},
};

pub const FAULT_OPCODE: u8 = 7;

fn validate_claim(claim: Claim) -> Result<Claim, CodecError> {
    if !Pool::Individual.contains(claim.node_id) && !Pool::Backplane.contains(claim.node_id) {
        return Err(PayloadError::InvalidNodeId(claim.node_id.get()).into());
    }
    if !matches!(
        claim.state,
        CommissioningState::Claiming | CommissioningState::Commissioned
    ) {
        return Err(PayloadError::InvalidValue {
            offset: 13,
            value: claim.state as u8,
        }
        .into());
    }
    Ok(claim)
}

pub fn encode_claim(claim: Claim) -> Result<WireFrame, CodecError> {
    validate_claim(claim)?;
    encode_commissioning(
        RequesterId::PROTOCOL,
        CommissioningMessage::NodeClaim {
            uid: claim.uid,
            node_id: claim.node_id,
            state: claim.state,
            claim_nonce: claim.nonce,
        },
    )
}

pub fn decode_claim(id: ExtendedId, payload: &[u8]) -> Result<Claim, CodecError> {
    let (header, message) = decode_commissioning(id, payload)?;
    if let CommissioningMessage::NodeClaim {
        uid,
        node_id,
        state,
        claim_nonce,
    } = message
    {
        validate_claim(Claim {
            uid,
            node_id,
            state,
            nonce: claim_nonce,
        })
    } else {
        Err(CodecError::UnknownOpcode(header.opcode))
    }
}

pub fn encode_fault(requester: RequesterId, report: FaultReport) -> Result<WireFrame, CodecError> {
    require_host_requester(requester)?;
    let header = CommissioningHeader::new(
        6,
        commissioning_token(report.uid, report.nonce),
        requester,
        FAULT_OPCODE,
    )?;
    let mut payload = [0u8; 24];
    payload[..12].copy_from_slice(report.uid.as_bytes());
    payload[12] = report.node_id.get();
    payload[13] = report.reason as u8;
    payload[16..].copy_from_slice(&report.nonce.to_le_bytes());
    WireFrame::new(header.encode(), &payload).map_err(Into::into)
}

pub fn decode_fault(
    id: ExtendedId,
    payload: &[u8],
) -> Result<(RequesterId, FaultReport), CodecError> {
    let header = CommissioningHeader::decode(id)?;
    require_priority(header.priority, 6)?;
    require_host_requester(header.requester)?;
    if header.opcode != FAULT_OPCODE {
        return Err(CodecError::UnknownOpcode(header.opcode));
    }
    require_len(payload, 24)?;
    require_zero_range(payload, 14, 16)?;
    let uid = read_uid(payload, 0);
    let nonce = read_u64(payload, 16);
    require_token(header.token, commissioning_token(uid, nonce))?;
    let node_id = NodeId::new(payload[12]).map_err(|_| PayloadError::InvalidNodeId(payload[12]))?;
    let reason = match payload[13] {
        1 => AllocationFault::AddressInUse,
        2 => AllocationFault::PoolExhausted,
        3 => AllocationFault::InconsistentBinding,
        4 => AllocationFault::MultipleSlotResponders,
        5 => AllocationFault::SlotConfirmationTimeout,
        6 => AllocationFault::SlotContentionTimeout,
        value => return Err(PayloadError::InvalidValue { offset: 13, value }.into()),
    };
    Ok((
        header.requester,
        FaultReport {
            uid,
            node_id,
            reason,
            nonce,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdcan_types::NodeUid;

    #[test]
    fn block_and_singleton_claims_roundtrip_and_never_accept_slot_addresses() {
        for (raw, valid) in [
            (1, true),
            (0x20, true),
            (0x21, false),
            (0x78, true),
            (0x7f, false),
            (0x80, true),
            (254, true),
        ] {
            let claim = Claim {
                uid: NodeUid::from_bytes([9; 12]),
                node_id: NodeId::new(raw).unwrap(),
                nonce: 32,
                state: CommissioningState::Claiming,
            };
            let frame = encode_claim(claim);
            assert_eq!(frame.is_ok(), valid);
            if let Ok(frame) = frame {
                assert_eq!(decode_claim(frame.id(), frame.payload()), Ok(claim));
            }
        }
    }

    #[test]
    fn fault_reports_correlate_discovery_nonce_uid_and_requester() {
        let report = FaultReport {
            uid: NodeUid::from_bytes([8; 12]),
            node_id: NodeId::new(40).unwrap(),
            reason: AllocationFault::InconsistentBinding,
            nonce: 1234,
        };
        let who = RequesterId::PDCAN_DEFAULT;
        let frame = encode_fault(who, report).unwrap();
        assert_eq!(decode_fault(frame.id(), frame.payload()), Ok((who, report)));
        let mut payload: [u8; 24] = frame.payload().try_into().unwrap();
        payload[16] ^= 1;
        assert!(decode_fault(frame.id(), &payload).is_err());
        payload[16] ^= 1;
        payload[14] = 1;
        assert!(decode_fault(frame.id(), &payload).is_err());
        assert!(encode_fault(RequesterId::PROTOCOL, report).is_err());
    }
}
