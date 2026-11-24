//! Volatile commands for one diagnostic carrier on an isolated bench CAN bus.
//! CAN-FD requests carry version, operation, little-endian request ID, then six
//! reserved zero bytes. Replies echo the first ten bytes, followed by result,
//! PD_ENABLE output latch, and four operation-specific bytes.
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

/// FD-only 48-byte replies contain signed little-endian i32 fields at offset 12.
pub const INA_SAMPLE: u8 = 8;
pub const MODULE_SAMPLE: u8 = 9;
pub const PDO_SETTINGS: u8 = 10;
pub const PDO_100W: u8 = 11;
pub const PDO_100W_UNMARKED: u8 = 12;
