//! Volatile commands for one diagnostic carrier on an isolated bench CAN bus.
//! CAN-FD requests carry version, operation, little-endian request ID, then six
//! reserved zero bytes. Replies echo the first ten bytes, followed by result,
//! `PD_ENABLE` output latch, and four operation-specific bytes.
use crate::{ExtendedId, Header, MessageClass, NODE_TARGET};
use pdcan_types::{NodeId, RequesterId};

/// Deployed diagnostics use an operational route; standard IDs below are for isolated fixtures.
pub fn addressed_id(node: NodeId, requester: RequesterId, reply: bool) -> ExtendedId {
    Header::new(
        6,
        MessageClass::Debug,
        node.get(),
        NODE_TARGET,
        requester,
        u8::from(reply),
    )
    .expect("validated diagnostic route")
    .encode()
}

pub fn addressed_request(id: ExtendedId, local_node: NodeId) -> Option<RequesterId> {
    let header = Header::decode(id).ok()?;
    (header.requester != RequesterId::PROTOCOL
        && id == addressed_id(local_node, header.requester, false))
    .then_some(header.requester)
}

pub const REQUEST_ID: u16 = 0x675;
pub const RESPONSE_ID: u16 = 0x676;
/// Isolated bench channel for the aggregate monitor on the single backplane.
pub const BACKPLANE_REQUEST_ID: u16 = 0x677;
pub const BACKPLANE_RESPONSE_ID: u16 = 0x678;
pub const VERSION: u8 = 1;
pub const STATUS: u8 = 1;
pub const ON: u8 = 2;
pub const OFF: u8 = 3;
pub const IDENTITY: u8 = 4;
pub const MODULE_STATUS: u8 = 5;
pub const FIVE_VOLTS: u8 = 6;
pub const RESTORE: u8 = 7;

/// Classic requests retain the low 48 bits of the request ID. Replies echo
/// version, operation and the low request-ID byte, then pack the latch into
/// bit 7 of the result byte. Bytes 4..8 hold the full operation result.
pub fn expand_classic_request(data: &[u8]) -> Option<[u8; 16]> {
    let mut expanded = [0; 16];
    expanded[..8].copy_from_slice(<&[u8; 8]>::try_from(data).ok()?);
    Some(expanded)
}

pub fn classic_response(response: &[u8; 16]) -> [u8; 8] {
    let mut compact = [0; 8];
    compact[..3].copy_from_slice(&response[..3]);
    compact[3] = response[10] | (response[11] << 7);
    compact[4..].copy_from_slice(&response[12..]);
    compact
}

pub fn expand_classic_response(data: &[u8], request: &[u8; 16]) -> Option<[u8; 16]> {
    if data.len() != 8 || data[..3] != request[..3] {
        return None;
    }
    let mut response = *request;
    response[10] = data[3] & 0x7f;
    response[11] = data[3] >> 7;
    response[12..].copy_from_slice(&data[4..]);
    Some(response)
}

/// FD-only 48-byte replies contain signed little-endian i32 fields at offset 12.
pub const INA_SAMPLE: u8 = 8;
/// Backplane-only 48-byte reply. From byte 12, five little-endian u32 fields:
/// window sequence, elapsed us, J9 and J11 rising edges, maximum sample gap us.
pub const FAN_TACH_SAMPLE: u8 = 26;
/// Volatile 30-second calibration override. Bytes 10/11 set J9/J11 percent.
pub const FAN_DUTY: u8 = 31;
pub const MODULE_SAMPLE: u8 = 9;
pub const PDO_SETTINGS: u8 = 10;
pub const PDO_100W: u8 = 11;
pub const PDO_100W_UNMARKED: u8 = 12;

pub const PORT_CONTROLS: u8 = 13;
pub const CC_UNDRIVE: u8 = 14;
pub const FIXED_5V: u8 = 15;
pub const TYPEC_ONLY: u8 = 16;
pub const PORT_RESTORE: u8 = 17;
pub const TYPEC_LIMIT: u8 = 18;
pub const TYPEC_1500: u8 = 19;
pub const TYPEC_3000: u8 = 20;
pub const USB_C_PATH: u8 = 24;
pub const USB_C_IGNORE_NO_LOAD: u8 = 25;

/// Read-only persistent settings and emergency marker from either Rev A node.
pub const SETTINGS: u8 = 32;
/// Backplane per-channel persisted 50 Hz calibration. Both FD payloads are 24 bytes.
pub const FAN_POLICY: u8 = 34;
/// End the backplane's volatile calibration lease. Request and reply are 16 bytes.
pub const FAN_RELEASE: u8 = 35;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classic_reply_matches_request_and_preserves_all_fields() {
        let request = expand_classic_request(&[VERSION, MODULE_STATUS, 1, 2, 3, 4, 5, 6]).unwrap();
        let mut reply = request;
        reply[10..].copy_from_slice(&[4, 1, 22, 33, 44, 55]);
        let compact = classic_response(&reply);
        assert_eq!(expand_classic_response(&compact, &request), Some(reply));
        let mut unrelated = request;
        unrelated[2] ^= 1;
        assert_eq!(expand_classic_response(&compact, &unrelated), None);
        assert_eq!(expand_classic_response(&compact[..7], &request), None);
        assert_eq!(expand_classic_request(&compact[..7]), None);
    }
}
