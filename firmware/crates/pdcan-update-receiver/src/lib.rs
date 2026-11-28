#![no_std]

//! Addressed STM32C092 A/B update receiver. Staging never changes the bootloader state.
use embedded_storage::nor_flash::NorFlash;
use pdcan_core::{ChunkDisposition, UpdateController};
use pdcan_protocol::{
    ExtendedId, FIRMWARE_CHUNK_BYTES, FirmwareAck, FirmwareRequest, FirmwareStatus, WireFrame,
    decode_firmware_request, encode_firmware_ack, encode_firmware_status,
};
use pdcan_types::{
    FirmwareVersion, ImageTarget, RequestId, Sha256Digest, UpdateError, UpdateSessionId,
    UpdateState,
};
use sha2::{Digest, Sha256};

pub struct Receiver<F> {
    flash: F,
    node: Option<pdcan_types::NodeId>,
    impact: pdcan_types::UpdateImpact,
    version: FirmwareVersion,
    control: UpdateController,
    last_error: UpdateError,
    staging_allowed: bool,
}

impl<F: NorFlash> Receiver<F> {
    /// The caller supplies only the DFU partition. During trial boot it contains
    /// the rollback image, so all writes must be refused.
    pub fn new(
        flash: F,
        staging_allowed: bool,
        node: pdcan_types::NodeId,
        target: ImageTarget,
        impact: pdcan_types::UpdateImpact,
        version: FirmwareVersion,
    ) -> Self {
        assert!(F::READ_SIZE == 1 && FIRMWARE_CHUNK_BYTES.is_multiple_of(F::WRITE_SIZE));
        Self {
            flash,
            node: Some(node),
            impact,
            version,
            control: UpdateController::new(target, impact),
            last_error: UpdateError::None,
            staging_allowed,
        }
    }

    /// A lease change invalidates all unstaged/staged transfer metadata in RAM.
    /// Flash contents, bootloader markers and safety policy are untouched.
    pub fn set_node(&mut self, node: Option<pdcan_types::NodeId>) {
        if self.node != node {
            self.control.reset_session();
            self.last_error = UpdateError::None;
            self.node = node;
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "keep the six wire requests and their shared acknowledgement in one dispatch"
    )]
    pub fn respond(
        &mut self,
        id: ExtendedId,
        payload: &[u8],
        mark_updated: impl FnOnce() -> Result<(), UpdateError>,
    ) -> Option<WireFrame> {
        let (node, requester, request) = decode_firmware_request(id, payload).ok()?;
        if Some(node) != self.node {
            return None;
        }
        let state = self.control.state();
        let manifest = self.control.manifest();
        let (request_id, session, result) = match request {
            FirmwareRequest::Status { request_id } => {
                return encode_firmware_status(FirmwareStatus {
                    node: node.get(),
                    requester,
                    request_id,
                    state,
                    error: self.last_error,
                    impact: self.impact,
                    running: self.version,
                    staged: manifest
                        .filter(|_| state == UpdateState::Staged)
                        .map(|m| m.version),
                    session: self.control.session(),
                    next_offset: self.control.next_offset(),
                    digest: manifest.map_or(Sha256Digest::from_bytes([0; 32]), |m| m.digest),
                })
                .ok();
            }
            FirmwareRequest::Begin {
                request_id,
                session,
                manifest: incoming,
            } => {
                let result = if !self.staging_allowed {
                    Err(UpdateError::SafetyFault)
                } else if state == UpdateState::Receiving
                    && session == self.control.session()
                    && manifest == Some(incoming)
                {
                    Ok(())
                } else {
                    self.control.begin(session, incoming)
                };
                (request_id, session, result)
            }
            FirmwareRequest::Data {
                session,
                offset,
                len,
                bytes,
            } => {
                let result = self.chunk(session, offset, &bytes[..usize::from(len)]);
                (RequestId(0), session, result)
            }
            FirmwareRequest::Finish {
                request_id,
                session,
            } => {
                let result = if state == UpdateState::Staged && session == self.control.session() {
                    Ok(())
                } else {
                    self.verify(session)
                };
                (request_id, session, result)
            }
            FirmwareRequest::Abort {
                request_id,
                session,
            } => (request_id, session, self.control.abort(session)),
            FirmwareRequest::Activate {
                request_id,
                session,
                allow_interruption,
            } => {
                let mut next = self.control;
                let result = next.activate(session, allow_interruption).and_then(|_| {
                    let len = manifest.ok_or(UpdateError::InvalidManifest)?.image_size;
                    let mut vectors = [0; 8];
                    self.flash
                        .read(0, &mut vectors)
                        .map_err(|_| UpdateError::Storage)?;
                    let stack = u32::from_le_bytes(vectors[..4].try_into().unwrap());
                    let reset = u32::from_le_bytes(vectors[4..].try_into().unwrap());
                    if !(0x2000_0001..=0x2000_7800).contains(&stack)
                        || stack % 8 != 0
                        || reset & 1 == 0
                        || !(0x0800_6008..0x0800_6000 + len).contains(&(reset & !1))
                    {
                        return Err(UpdateError::InvalidManifest);
                    }
                    mark_updated()?;
                    self.control = next;
                    Ok(())
                });
                (request_id, session, result)
            }
        };
        self.last_error = result.err().unwrap_or(UpdateError::None);
        encode_firmware_ack(FirmwareAck {
            node: node.get(),
            requester,
            request_id,
            session,
            next_offset: self.control.next_offset(),
            state: self.control.state(),
            error: self.last_error,
            window_frames: 1,
            detail: 0,
        })
        .ok()
    }

    pub fn activating(&self) -> bool {
        self.control.state() == UpdateState::Activating
    }

    fn chunk(
        &mut self,
        session: UpdateSessionId,
        offset: u32,
        data: &[u8],
    ) -> Result<(), UpdateError> {
        let mut next = self.control;
        let len = u8::try_from(data.len()).map_err(|_| UpdateError::Offset)?;
        match next.accept_chunk(session, offset, len)? {
            ChunkDisposition::Duplicate => {
                let mut saved = [0; FIRMWARE_CHUNK_BYTES];
                self.flash
                    .read(offset, &mut saved[..data.len()])
                    .map_err(|_| UpdateError::Storage)?;
                if &saved[..data.len()] != data {
                    return Err(UpdateError::ConflictingData);
                }
            }
            ChunkDisposition::Write => {
                // Full wire chunks are 48 bytes, a multiple of STM32C0's
                // eight-byte flash word. Pad only the final flash word.
                let end = next.next_offset();
                if !(offset as usize).is_multiple_of(F::WRITE_SIZE)
                    || (!data.len().is_multiple_of(F::WRITE_SIZE)
                        && next.manifest().is_none_or(|m| end != m.image_size))
                {
                    return Err(UpdateError::Offset);
                }
                let mut padded = [0xff; FIRMWARE_CHUNK_BYTES];
                padded[..data.len()].copy_from_slice(data);
                let size = data.len().next_multiple_of(F::WRITE_SIZE);
                // Erase each page once, including when a chunk crosses a page.
                let page_size = u32::try_from(F::ERASE_SIZE).map_err(|_| UpdateError::Storage)?;
                let first = offset.next_multiple_of(page_size);
                let padded_end = offset + u32::try_from(size).map_err(|_| UpdateError::Offset)?;
                let result = (first..padded_end)
                    .step_by(F::ERASE_SIZE)
                    .try_for_each(|page| self.flash.erase(page, page + page_size))
                    .and_then(|()| self.flash.write(offset, &padded[..size]));
                if result.is_err() {
                    // A partially programmed flash word cannot be retried in place.
                    self.control.abort(session)?;
                    return Err(UpdateError::Storage);
                }
            }
        }
        self.control = next;
        Ok(())
    }

    fn verify(&mut self, session: UpdateSessionId) -> Result<(), UpdateError> {
        let mut next = self.control;
        let manifest = next.begin_verification(session)?;
        let mut hash = Sha256::new();
        let mut buf = [0; 256];
        for offset in (0..manifest.image_size).step_by(buf.len()) {
            let n = buf.len().min((manifest.image_size - offset) as usize);
            self.flash
                .read(offset, &mut buf[..n])
                .map_err(|_| UpdateError::Storage)?;
            hash.update(&buf[..n]);
        }
        let digest: [u8; 32] = hash.finalize().into();
        let result = next.verification_complete(&digest == manifest.digest.as_bytes());
        self.control = next;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embedded_storage::nor_flash::{ErrorType, ReadNorFlash};
    use pdcan_protocol::{decode_firmware_ack, encode_firmware_request};
    use pdcan_types::{NodeId, RequesterId, UpdateManifest};

    struct Flash([u8; 4096]);
    impl ErrorType for Flash {
        type Error = core::convert::Infallible;
    }
    impl ReadNorFlash for Flash {
        const READ_SIZE: usize = 1;
        fn capacity(&self) -> usize {
            self.0.len()
        }
        fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
            bytes.copy_from_slice(&self.0[offset as usize..offset as usize + bytes.len()]);
            Ok(())
        }
    }
    impl NorFlash for Flash {
        const ERASE_SIZE: usize = 2048;
        const WRITE_SIZE: usize = 8;
        fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
            assert_eq!(from % 2048, 0);
            assert_eq!(to - from, 2048);
            self.0[from as usize..to as usize].fill(0xff);
            Ok(())
        }
        fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
            assert_eq!(offset % 8, 0);
            assert_eq!(bytes.len() % 8, 0);
            let region = &mut self.0[offset as usize..offset as usize + bytes.len()];
            assert!(region.iter().all(|b| *b == 0xff));
            region.copy_from_slice(bytes);
            Ok(())
        }
    }
    const TARGET: ImageTarget = ImageTarget {
        role: pdcan_types::NodeRole::Backplane,
        carrier_profile: None,
        hardware_revision: pdcan_types::HardwareRevision::REV_A,
        partition_layout: 1,
    };
    fn receiver(allowed: bool) -> Receiver<Flash> {
        Receiver::new(
            Flash([0; 4096]),
            allowed,
            NodeId::new(2).unwrap(),
            TARGET,
            pdcan_types::UpdateImpact::Interrupt,
            FirmwareVersion {
                major: 0,
                minor: 1,
                patch: 0,
            },
        )
    }
    #[test]
    fn ignores_other_node_status_requests() {
        let mut rx = receiver(true);
        let frame = encode_firmware_request(
            NodeId::new(1).unwrap(),
            RequesterId::PDCAN_DEFAULT,
            FirmwareRequest::Status {
                request_id: RequestId(1),
            },
        )
        .unwrap();
        assert!(
            rx.respond(frame.id(), frame.payload(), || unreachable!())
                .is_none()
        );
    }
    fn begin(receiver: &mut Receiver<Flash>, image: &[u8]) -> FirmwareAck {
        let frame = encode_firmware_request(
            NodeId::new(2).unwrap(),
            RequesterId::PDCAN_DEFAULT,
            FirmwareRequest::Begin {
                request_id: RequestId(99),
                session: UpdateSessionId(123),
                manifest: UpdateManifest {
                    target: TARGET,
                    version: FirmwareVersion {
                        major: 1,
                        minor: 2,
                        patch: 3,
                    },
                    image_size: u32::try_from(image.len()).unwrap(),
                    digest: Sha256Digest::from_bytes(Sha256::digest(image).into()),
                },
            },
        )
        .unwrap();
        let reply = receiver
            .respond(frame.id(), frame.payload(), || unreachable!())
            .unwrap();
        decode_firmware_ack(reply.id(), reply.payload()).unwrap()
    }
    #[test]
    fn changing_lease_invalidates_stage_and_silences_the_old_address() {
        let mut rx = receiver(true);
        let old = NodeId::new(2).unwrap();
        let new = NodeId::new(3).unwrap();
        let image = [7; 8];
        let ack = begin(&mut rx, &image);
        rx.chunk(ack.session, 0, &image).unwrap();
        rx.verify(ack.session).unwrap();
        rx.set_node(Some(old));
        assert_eq!(rx.control.state(), UpdateState::Staged);
        let query = |id| {
            encode_firmware_request(
                id,
                RequesterId::PDCAN_DEFAULT,
                FirmwareRequest::Status {
                    request_id: RequestId(9),
                },
            )
            .unwrap()
        };
        let frame = query(old);
        rx.set_node(None);
        assert!(
            rx.respond(frame.id(), frame.payload(), || unreachable!())
                .is_none()
        );
        rx.set_node(Some(new));
        assert!(
            rx.respond(frame.id(), frame.payload(), || unreachable!())
                .is_none()
        );
        let frame = query(new);
        let reply = rx
            .respond(frame.id(), frame.payload(), || unreachable!())
            .unwrap();
        let s = pdcan_protocol::decode_firmware_status(reply.id(), reply.payload()).unwrap();
        assert_eq!(s.state, UpdateState::Idle);
        assert_eq!(s.staged, None);
        assert_eq!(s.node, new.get());
    }
    #[test]
    fn page_crossing_retry_and_odd_length_readback() {
        let mut rx = receiver(true);
        let image = [0x52; 2101];
        let ack = begin(&mut rx, &image);
        assert_eq!(ack.error, UpdateError::None);
        for (i, part) in image.chunks(48).enumerate() {
            rx.chunk(ack.session, u32::try_from(i * 48).unwrap(), part)
                .unwrap();
        }
        assert_eq!(begin(&mut rx, &image).next_offset, 2101);
        rx.chunk(ack.session, 2016, &image[2016..2064]).unwrap();
        assert_eq!(
            rx.chunk(ack.session, 2016, &[0; 48]),
            Err(UpdateError::ConflictingData)
        );
        assert_eq!(rx.flash.0[2101], 0xff);
        rx.verify(ack.session).unwrap();
        assert_eq!(rx.control.state(), UpdateState::Staged);
    }
    #[test]
    fn digest_covers_stored_bytes_and_trial_protects_rollback() {
        let mut rx = receiver(false);
        assert_eq!(begin(&mut rx, &[7; 9]).error, UpdateError::SafetyFault);
        assert_eq!(rx.flash.0, [0; 4096]);
        rx.staging_allowed = true;
        let ack = begin(&mut rx, &[7; 9]);
        rx.chunk(ack.session, 0, &[7; 9]).unwrap();
        rx.flash.0[8] = 6;
        assert_eq!(rx.verify(ack.session), Err(UpdateError::Digest));
    }
}
