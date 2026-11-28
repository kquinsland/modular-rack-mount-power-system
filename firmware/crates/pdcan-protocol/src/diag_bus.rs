//! Local diagnostic CAN FD request/reply layout. Both directions use 64 bytes.
pub type Frame = [u8; 64];
pub const MAX: usize = 32;
pub const PROBE: u8 = 26;
pub const TRANSFER: u8 = 27;
pub const READ: u8 = 28;
pub const WRITE: u8 = 29;
pub const UPDATE: u8 = 30;
pub const NACK: u8 = 1;
pub const BUS_ERROR: u8 = 2;
pub const INVALID: u8 = 3;
pub const UNKNOWN_RESULT: u8 = 4;
pub const CONFLICT: u8 = 5;
pub const POWER_OFF: u8 = 6;
pub const BANK_UNKNOWN: u8 = 7;
pub const SW_ADDRESS: u8 = 0x3c;

pub fn valid(f: &Frame) -> bool {
    let (w, r) = (usize::from(f[16]), usize::from(f[17]));
    if f[0] != crate::diag::VERSION
        || !(1..=15).contains(&f[11])
        || !(0x08..=0x77).contains(&f[12])
        || w > MAX
        || r > MAX
        || f[18] > 1
        || f[19 + w..].iter().any(|&b| b != 0)
    {
        return false;
    }
    let reg = u16::from_be_bytes([f[14], f[15]]);
    if matches!(f[1], PROBE | TRANSFER) {
        return f[13..16] == [0; 3] && if f[1] == PROBE { w + r == 0 } else { w + r > 0 };
    }
    matches!(f[13], 1 | 2)
        && (f[13] == 2 || reg <= 255)
        && match f[1] {
            READ => r > 0 && w == 0,
            WRITE => w > 0 && r == 0,
            UPDATE => w == 2 && r == 0,
            _ => false,
        }
}

pub fn reply(f: &Frame, status: u8) -> Frame {
    let mut out = [0; 64];
    out[..18].copy_from_slice(&f[..18]);
    out[18] = status;
    out
}

/// Retransmissions request a cached result only. A reboot or eviction can
/// lose the result but will never cause a retry to execute another I2C write.
#[derive(Default)]
pub struct Replay {
    last: Option<(Frame, Frame)>,
}
impl Replay {
    pub fn lookup(&self, f: &Frame) -> Option<Frame> {
        if let Some((request, response)) = &self.last
            && request[2..12] == f[2..12]
        {
            return Some(if request[..18] == f[..18] && request[19..] == f[19..] {
                *response
            } else {
                reply(f, CONFLICT)
            });
        }
        (f[18] == 1).then(|| reply(f, UNKNOWN_RESULT))
    }
    pub fn save(&mut self, f: Frame, r: Frame) {
        self.last = Some((f, r));
    }
}
