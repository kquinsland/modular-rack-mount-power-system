//! Address-based bench I2C access, serialized with board telemetry.
use crate::sw3538::{Error as SwError, Sw3538};
use embedded_hal_async::i2c::{ErrorKind, I2c};
use pdcan_protocol::diag_bus as wire;

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err transfers ownership of the HAL error"
)]
fn bus_error<E: embedded_hal_async::i2c::Error>(e: E) -> u8 {
    if matches!(e.kind(), ErrorKind::NoAcknowledge(_)) {
        wire::NACK
    } else {
        wire::BUS_ERROR
    }
}
fn sw_error<E: embedded_hal_async::i2c::Error>(e: SwError<E>) -> u8 {
    match e {
        SwError::Bus(e) => bus_error(e),
        SwError::BankStateUnknown => wire::BANK_UNKNOWN,
        SwError::UnsupportedRegister(_) => wire::INVALID,
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "wire::valid limits transfers to 32 bytes"
)]
async fn read<B: I2c>(
    bus: &mut B,
    module: &mut Option<&mut Sw3538>,
    f: &wire::Frame,
    out: &mut [u8],
) -> Result<(), u8> {
    if let Some(sw) = module {
        for (offset, byte) in out.iter_mut().enumerate() {
            *byte = sw
                .read_register(bus, u16::from_be_bytes([f[14], f[15]]) + offset as u16)
                .await
                .map_err(sw_error)?;
        }
        sw.return_to_base_bank(bus).await.map_err(sw_error)
    } else {
        bus.write_read(f[12], &f[16 - usize::from(f[13])..16], out)
            .await
            .map_err(bus_error)
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "wire::valid limits transfers to 32 bytes"
)]
async fn write<B: I2c>(
    bus: &mut B,
    module: &mut Option<&mut Sw3538>,
    f: &wire::Frame,
    data: &[u8],
) -> Result<(), u8> {
    if let Some(sw) = module {
        for (offset, byte) in data.iter().enumerate() {
            sw.write_protected(
                bus,
                u16::from_be_bytes([f[14], f[15]]) + offset as u16,
                *byte,
            )
            .await
            .map_err(sw_error)?;
        }
        Ok(())
    } else {
        let n = usize::from(f[13]);
        let mut buf = [0; wire::MAX + 2];
        buf[..n].copy_from_slice(&f[16 - n..16]);
        buf[n..n + data.len()].copy_from_slice(data);
        bus.write(f[12], &buf[..n + data.len()])
            .await
            .map_err(bus_error)
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "wire::valid limits transfers to 32 bytes"
)]
async fn execute<B: I2c>(
    bus: &mut B,
    mut module: Option<&mut Sw3538>,
    f: &wire::Frame,
    out: &mut [u8],
) -> Result<usize, u8> {
    let address = f[12];
    let data = &f[19..19 + usize::from(f[16])];
    let count = usize::from(f[17]);
    if module.is_some() {
        let reg = u16::from_be_bytes([f[14], f[15]]);
        let len = match f[1] {
            wire::READ => count,
            wire::WRITE => data.len(),
            _ => 1,
        };
        let end = reg.saturating_add((len - 1) as u16);
        if end > 0x14f || (reg <= 0x10 && end >= 0x10 && matches!(f[1], wire::WRITE | wire::UPDATE))
        {
            return Err(wire::INVALID);
        }
    }
    match f[1] {
        wire::PROBE => {
            bus.write(address, &[]).await.map_err(bus_error)?;
            Ok(0)
        }
        wire::TRANSFER => {
            if let Some(sw) = module {
                // Raw commands start in the base bank. Keep the driver's
                // bank selector exclusively owned by the register helper.
                if data.len() > 1 {
                    let start = usize::from(data[0]);
                    let end = start + data.len() - 2;
                    if end > 255 || (start..=end).contains(&0x10) {
                        return Err(wire::INVALID);
                    }
                }
                sw.return_to_base_bank(bus).await.map_err(sw_error)?;
            }
            if data.is_empty() {
                bus.read(address, &mut out[..count]).await
            } else if count == 0 {
                bus.write(address, data).await
            } else {
                bus.write_read(address, data, &mut out[..count]).await
            }
            .map_err(bus_error)?;
            Ok(count)
        }
        wire::READ => {
            read(bus, &mut module, f, &mut out[..count]).await?;
            Ok(count)
        }
        wire::WRITE => {
            write(bus, &mut module, f, data).await?;
            Ok(0)
        }
        wire::UPDATE => {
            read(bus, &mut module, f, &mut out[..1]).await?;
            out[1] = (out[0] & !data[0]) | (data[1] & data[0]);
            write(bus, &mut module, f, &out[1..2]).await?;
            read(bus, &mut module, f, &mut out[2..3]).await?;
            Ok(3)
        }
        _ => Err(wire::INVALID),
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "wire::valid limits transfers to 32 bytes"
)]
pub async fn handle<B: I2c>(
    bus: &mut B,
    module: Option<&mut Sw3538>,
    powered: bool,
    cache: &mut wire::Replay,
    f: &wire::Frame,
) -> wire::Frame {
    if !wire::valid(f) {
        return wire::reply(f, wire::INVALID);
    }
    if let Some(reply) = cache.lookup(f) {
        return reply;
    }
    let mut reply = wire::reply(f, 0);
    if module.is_some() && !powered && f[1] != wire::PROBE {
        reply[18] = wire::POWER_OFF;
    } else {
        match execute(bus, module, f, &mut reply[20..]).await {
            Ok(n) => reply[19] = n as u8,
            Err(code) => reply[18] = code,
        }
    }
    cache.save(*f, reply);
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use embedded_hal_async::i2c::{ErrorType, NoAcknowledgeSource, Operation};
    use futures_lite::future::block_on;
    use std::vec::Vec;

    #[derive(Default)]
    struct Bus {
        writes: Vec<Vec<u8>>,
        reads: Vec<usize>,
        value: u8,
        error: Option<ErrorKind>,
    }
    impl ErrorType for Bus {
        type Error = ErrorKind;
    }
    impl I2c for Bus {
        #[expect(
            clippy::unused_async_trait_impl,
            reason = "the mock implements the async I2C trait synchronously"
        )]
        async fn transaction(
            &mut self,
            _address: u8,
            ops: &mut [Operation<'_>],
        ) -> Result<(), ErrorKind> {
            if let Some(e) = self.error {
                return Err(e);
            }
            for op in ops {
                match op {
                    Operation::Write(bytes) => {
                        self.writes.push(bytes.to_vec());
                        if bytes.len() == 2 {
                            self.value = bytes[1];
                        }
                    }
                    Operation::Read(bytes) => {
                        self.reads.push(bytes.len());
                        bytes.fill(self.value);
                    }
                }
            }
            Ok(())
        }
    }
    fn request(op: u8, w: u8, r: u8) -> wire::Frame {
        let mut f = [0; 64];
        f[..2].copy_from_slice(&[1, op]);
        f[10..13].copy_from_slice(&[1, 15, 0x40]);
        f[16] = w;
        f[17] = r;
        f
    }
    #[test]
    fn scan_distinguishes_empty_ack_nack_and_bus_failure() {
        let mut bus = Bus::default();
        let f = request(wire::PROBE, 0, 0);
        for (err, code) in [
            (None, 0),
            (
                Some(ErrorKind::NoAcknowledge(NoAcknowledgeSource::Address)),
                wire::NACK,
            ),
            (Some(ErrorKind::Bus), wire::BUS_ERROR),
        ] {
            bus.error = err;
            assert_eq!(
                block_on(handle(
                    &mut bus,
                    None,
                    true,
                    &mut wire::Replay::default(),
                    &f
                ))[18],
                code
            );
        }
        assert_eq!(bus.writes, [Vec::new()]);
        assert_eq!(bus.reads, [] as [usize; 0]);
    }
    #[test]
    fn update_replay_does_not_touch_bus_even_after_cache_loss() {
        let mut bus = Bus {
            value: 0xaf,
            ..Bus::default()
        };
        let mut cache = wire::Replay::default();
        let mut f = request(wire::UPDATE, 2, 0);
        f[13] = 1;
        f[15] = 0x20;
        f[19..21].copy_from_slice(&[0x0f, 0x03]);
        let out = block_on(handle(&mut bus, None, true, &mut cache, &f));
        assert_eq!(&out[18..23], &[0, 3, 0xaf, 0xa3, 0xa3]);
        let n = bus.writes.len();
        f[18] = 1;
        assert_eq!(block_on(handle(&mut bus, None, true, &mut cache, &f)), out);
        f[20] = 4;
        assert_eq!(
            block_on(handle(&mut bus, None, true, &mut cache, &f))[18],
            wire::CONFLICT
        );
        assert_eq!(
            block_on(handle(
                &mut bus,
                None,
                true,
                &mut wire::Replay::default(),
                &f
            ))[18],
            wire::UNKNOWN_RESULT
        );
        assert_eq!(bus.writes.len(), n);
    }
    #[test]
    fn address_width_and_banked_access() {
        let mut bus = Bus::default();
        let mut f = request(wire::READ, 0, 2);
        f[13..16].copy_from_slice(&[2, 1, 0x15]);
        let mut cache = wire::Replay::default();
        assert_eq!(
            block_on(handle(&mut bus, None, true, &mut cache, &f))[19],
            2
        );
        assert_eq!(bus.writes[0], [1, 0x15]);
        assert_eq!(bus.reads, [2]);
        let mut sw = Sw3538::assuming_base_bank(wire::SW_ADDRESS);
        f[12] = wire::SW_ADDRESS;
        f[17] = 1;
        f[2] += 1;
        bus.writes.clear();
        assert_eq!(
            block_on(handle(&mut bus, Some(&mut sw), true, &mut cache, &f))[18],
            0
        );
        assert_eq!(
            bus.writes,
            [
                std::vec![0x10, 0x20],
                std::vec![0x10, 0x40],
                std::vec![0x10, 0x80],
                std::vec![0x10, 0x81],
                std::vec![0x15],
                std::vec![0x80, 0]
            ]
        );
        f[1] = wire::WRITE;
        f[16] = 1;
        f[17] = 0;
        f[14] = 0;
        f[15] = 0x10;
        f[2] += 1;
        assert_eq!(
            block_on(handle(&mut bus, Some(&mut sw), true, &mut cache, &f))[18],
            wire::INVALID
        );
    }
}
