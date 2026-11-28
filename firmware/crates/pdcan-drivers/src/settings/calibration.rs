//! Each backplane settings slot keeps an optional calibration record immediately
//! after the original record. Its generation matches the duty record. Write and
//! verify the extension first so the original record's commit word publishes both.
//! Duty-only firmware can still read the leading record after an OTA rollback.
use super::{Error, FanCalibration, NorFlash, Payload, RECORD_BYTES, Record, RecordKind, codec};

const VERSION: u8 = 1;
const PROFILE_BYTES: usize = 8;
const ABSENT: [u8; PROFILE_BYTES] = [0; PROFILE_BYTES];

fn extension_address(slot: u32) -> u32 {
    slot + u32::try_from(RECORD_BYTES).expect("record fits one flash page")
}

pub(super) fn load<F: NorFlash>(
    flash: &mut F,
    address: u32,
    generation: u32,
) -> Result<[Option<FanCalibration>; 2], Error> {
    let mut bytes = [0; RECORD_BYTES];
    flash
        .read(extension_address(address), &mut bytes)
        .map_err(|_| Error::Storage)?;
    if bytes == [0xff; RECORD_BYTES] {
        return Ok([None; 2]);
    }
    let record = codec::decode(&bytes).map_err(|_| Error::Storage)?;
    let [VERSION, profiles @ ..] = record.payload.as_bytes() else {
        return Err(Error::Storage);
    };
    let (chunks, remainder) = profiles.as_chunks::<PROFILE_BYTES>();
    if record.kind != RecordKind::BackplaneConfiguration
        || record.generation != generation
        || !remainder.is_empty()
        || chunks.len() != 2
    {
        return Err(Error::Storage);
    }
    let mut result = [None; 2];
    for (dst, raw) in result.iter_mut().zip(chunks) {
        if *raw != ABSENT {
            *dst = Some(FanCalibration::decode(*raw).ok_or(Error::Storage)?);
        }
    }
    Ok(result)
}

pub(super) fn write<F: NorFlash>(
    flash: &mut F,
    address: u32,
    generation: u32,
    profiles: [Option<FanCalibration>; 2],
) -> Result<(), Error> {
    let mut payload = [0; 1 + 2 * PROFILE_BYTES];
    payload[0] = VERSION;
    for (dst, profile) in payload[1..]
        .as_chunks_mut::<PROFILE_BYTES>()
        .0
        .iter_mut()
        .zip(profiles)
    {
        *dst = profile.map_or(ABSENT, FanCalibration::encode);
    }
    let bytes = codec::encode(Record {
        kind: RecordKind::BackplaneConfiguration,
        generation,
        payload: Payload::new(&payload).expect("two profiles fit one CONFIG record"),
    });
    flash
        .write(extension_address(address), &bytes)
        .map_err(|_| Error::Storage)?;
    let mut check = [0; RECORD_BYTES];
    flash
        .read(extension_address(address), &mut check)
        .map_err(|_| Error::Storage)?;
    if check != bytes {
        return Err(Error::VerifyFailed);
    }
    Ok(())
}
