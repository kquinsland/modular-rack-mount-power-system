//! Rev A CONFIG partition: two copy-on-write pages, a sticky emergency page,
//! and one reserved page. All offsets below are partition-relative.
use crate::config_record::{self as codec, Payload, RECORD_BYTES, Record, RecordKind};
use embedded_storage::nor_flash::NorFlash;
use pdcan_protocol::{CommandResult as Error, ControlCommand, ControlRequest};
use pdcan_types::{CarrierPolicy, FanCalibration, FanId, FaultFlags, PdLimits};

mod calibration;

/// Signals sampled when an addressed status request arrives.
#[derive(Clone, Copy)]
pub struct LiveStatus {
    pub uptime_seconds: u32,
    pub output_enabled: bool,
    pub power_good: bool,
    pub restore_pending: bool,
}

pub const OFFSET: u32 = 0x3e000;
pub const SIZE: u32 = 8192;
const PAGE: u32 = 2048;
const LATCH: u32 = PAGE * 2;
const WORD: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Settings {
    Carrier(CarrierPolicy),
    Fans([u8; 2]),
}

impl Settings {
    pub const CARRIER: Self = Self::Carrier(CarrierPolicy::SW3538_SAFE_DISABLED);
    pub const FANS: Self = Self::Fans([100; 2]);

    fn record(self, generation: u32) -> Record {
        let (kind, payload) = match self {
            Self::Carrier(p) => {
                let limits = p.pd_limits.expect("validated SW3538 policy");
                let mut bytes = [0; 14];
                bytes[0] = 1; // settings payload version
                bytes[1] = u8::from(p.enabled);
                for (dst, n) in bytes[2..].as_chunks_mut::<4>().0.iter_mut().zip([
                    limits.max_voltage_mv,
                    limits.max_current_ma,
                    limits.max_power_mw,
                ]) {
                    dst.copy_from_slice(&n.to_le_bytes());
                }
                (
                    RecordKind::CarrierConfiguration,
                    Payload::new(&bytes).unwrap(),
                )
            }
            Self::Fans([a, b]) => (
                RecordKind::BackplaneConfiguration,
                Payload::new(&[1, a, b]).unwrap(),
            ),
        };
        Record {
            kind,
            generation,
            payload,
        }
    }

    fn decode(self, record: Record) -> Result<Self, Error> {
        let bytes = record.payload.as_bytes();
        match (self, record.kind, bytes) {
            (Self::Fans(_), RecordKind::BackplaneConfiguration, [1, a, b])
                if *a <= 100 && *b <= 100 =>
            {
                Ok(Self::Fans([*a, *b]))
            }
            (Self::Carrier(_), RecordKind::CarrierConfiguration, [1, enabled, rest @ ..])
                if rest.len() == 12 && *enabled <= 1 =>
            {
                let word = |i| u32::from_le_bytes(rest[i..i + 4].try_into().unwrap());
                let limits = PdLimits {
                    max_voltage_mv: word(0),
                    max_current_ma: word(4),
                    max_power_mw: word(8),
                };
                let enabled = *enabled == 1;
                limits
                    .validate_sw3538(PdLimits::SW3538_SAFE_MAX, enabled)
                    .map_err(|_| Error::Storage)?;
                Ok(Self::Carrier(CarrierPolicy {
                    enabled,
                    pd_limits: Some(limits),
                }))
            }
            _ => Err(Error::Storage),
        }
    }
}

/// Carrier and legacy duty-only CONFIG store.
pub type Store<F> = ConfigStore<F, false>;
/// Backplane CONFIG store with a per-channel calibration extension.
pub type FanStore<F> = ConfigStore<F, true>;

pub struct ConfigStore<F, const CALIBRATED: bool> {
    calibrations: [Option<FanCalibration>; 2],
    flash: F,
    current: Settings,
    slot: Option<(u32, u32)>,
    latched: bool,
    healthy: bool,
}

impl<F: NorFlash, const CALIBRATED: bool> ConfigStore<F, CALIBRATED> {
    pub fn open(flash: F, defaults: Settings) -> Self {
        let mut s = Self {
            flash,
            calibrations: [None; 2],
            current: defaults,
            slot: None,
            latched: true,
            healthy: false,
        };
        s.healthy = s.load().is_ok();
        s
    }

    fn load(&mut self) -> Result<(), Error> {
        if self.flash.capacity() != SIZE as usize
            || F::ERASE_SIZE != PAGE as usize
            || F::WRITE_SIZE != WORD
        {
            return Err(Error::Storage);
        }
        let mut dirty = false;
        for address in [0, PAGE] {
            let mut bytes = [0; RECORD_BYTES];
            self.flash
                .read(address, &mut bytes)
                .map_err(|_| Error::Storage)?;
            if bytes == [0xff; RECORD_BYTES] {
                continue;
            }
            dirty = true;
            let record = match codec::decode(&bytes) {
                Ok(r) => r,
                Err(codec::DecodeError::Uncommitted) => continue,
                Err(_) => return Err(Error::Storage),
            };
            let settings = self.current.decode(record)?;
            if self
                .slot
                .is_none_or(|(_, g)| codec::generation_is_newer(record.generation, g))
            {
                self.current = settings;
                self.slot = Some((address, record.generation));
            }
        }
        if CALIBRATED && let Some((address, generation)) = self.slot {
            self.calibrations = calibration::load(&mut self.flash, address, generation)?;
        }
        let mut marker = [0; WORD];
        self.flash
            .read(LATCH, &mut marker)
            .map_err(|_| Error::Storage)?;
        self.latched = marker != [0xff; WORD];
        if dirty && self.slot.is_none() {
            return Err(Error::Storage);
        }
        Ok(())
    }

    pub fn settings(&self) -> Settings {
        self.current
    }
    pub fn inhibited(&self) -> bool {
        !self.healthy || self.latched
    }
    pub fn healthy(&self) -> bool {
        self.healthy
    }

    /// A retry gets a fresh snapshot, even when settings writes are inhibited.
    pub fn status(
        &self,
        req: ControlRequest,
        info: pdcan_protocol::NodeInfo,
        sequence: &mut u16,
        live: LiveStatus,
    ) -> Option<[pdcan_protocol::WireFrame; 3]> {
        self.status_with_faults(req, info, sequence, live, FaultFlags::NONE)
    }

    /// Include faults sampled by this board's running services in the same snapshot.
    pub fn status_with_faults(
        &self,
        req: ControlRequest,
        info: pdcan_protocol::NodeInfo,
        sequence: &mut u16,
        live: LiveStatus,
        extra: FaultFlags,
    ) -> Option<[pdcan_protocol::WireFrame; 3]> {
        use pdcan_protocol::{NodeState, encode_node_info, encode_node_state};
        use pdcan_types::ServiceState;

        if req.node != info.node || req.command != ControlCommand::RequestStatus {
            return None;
        }
        let mut faults = FaultFlags::NONE;
        if !self.healthy {
            faults = faults.union(FaultFlags::CONFIGURATION);
        }
        if self.latched {
            faults = faults.union(FaultFlags::EMERGENCY_LATCHED);
        }
        if !live.power_good {
            faults = faults.union(FaultFlags::HOUSEKEEPING_POWER_BAD);
        }
        let service = if faults != FaultFlags::NONE {
            ServiceState::Faulted
        } else if live.restore_pending {
            ServiceState::Starting
        } else {
            match self.current {
                Settings::Fans(_) => ServiceState::Enabled,
                Settings::Carrier(_) if live.output_enabled => ServiceState::Enabled,
                Settings::Carrier(policy) if policy.enabled => {
                    // A saved enable failed or supervision removed the enable.
                    faults = faults.union(FaultFlags::OUTPUT_POWER_BAD);
                    ServiceState::Faulted
                }
                Settings::Carrier(_) => ServiceState::Disabled,
            }
        };
        let state = NodeState {
            node: info.node,
            sequence: *sequence,
            service: if extra == FaultFlags::NONE {
                service
            } else {
                ServiceState::Faulted
            },
            faults: faults.union(extra),
            uptime_seconds: live.uptime_seconds,
            output_enabled: live.output_enabled,
            power_good: live.power_good,
            emergency_latched: self.latched,
        };
        *sequence = sequence.wrapping_add(1);
        Some([
            reply(info.node, req, Ok(())),
            encode_node_state(state).expect("operational node ID"),
            encode_node_info(info).expect("known board descriptor"),
        ])
    }

    pub fn readback(&self, request: &[u8]) -> Option<[u8; 48]> {
        if request.len() != 16
            || request[..2]
                != [
                    pdcan_protocol::diag::VERSION,
                    pdcan_protocol::diag::SETTINGS,
                ]
            || request[10..] != [0; 6]
        {
            return None;
        }
        let mut out = [0; 48];
        out[..10].copy_from_slice(&request[..10]);
        out[10] = if self.healthy {
            0
        } else {
            Error::Storage as u8
        };
        out[11] = u8::from(self.latched);
        out[12..16].copy_from_slice(&self.slot.map_or(0, |(_, g)| g).to_le_bytes());
        let record = self.current.record(0);
        let payload = record.payload.as_bytes();
        out[16..16 + payload.len()].copy_from_slice(payload);
        Some(out)
    }

    fn save(&mut self, next: Settings) -> Result<(), Error> {
        if !self.healthy {
            return Err(Error::Storage);
        }
        self.save_with_calibrations(next, self.calibrations)
    }

    fn save_with_calibrations(
        &mut self,
        next: Settings,
        calibrations: [Option<FanCalibration>; 2],
    ) -> Result<(), Error> {
        if self.current == next && (!CALIBRATED || self.calibrations == calibrations) {
            return Ok(());
        }
        let (address, generation) = self
            .slot
            .map_or((0, 1), |(last, g)| (PAGE - last, g.wrapping_add(1)));
        let bytes = codec::encode(next.record(generation));
        // The final CRC-covered padding and commit tag share one STM32 doubleword.
        let end = RECORD_BYTES - WORD;
        self.healthy = false;
        self.flash
            .erase(address, address + PAGE)
            .map_err(|_| Error::Storage)?;
        if CALIBRATED && calibrations != [None; 2] {
            calibration::write(&mut self.flash, address, generation, calibrations)?;
        }
        self.flash
            .write(address, &bytes[..end])
            .map_err(|_| Error::Storage)?;
        self.flash
            .write(
                address + u32::try_from(end).expect("record fits one flash page"),
                &bytes[end..],
            )
            .map_err(|_| Error::Storage)?;
        let mut check = [0; RECORD_BYTES];
        self.flash
            .read(address, &mut check)
            .map_err(|_| Error::Storage)?;
        if check != bytes {
            return Err(Error::VerifyFailed);
        }
        self.current = next;
        if CALIBRATED {
            self.calibrations = calibrations;
        }
        self.slot = Some((address, generation));
        self.healthy = true;
        Ok(())
    }

    /// Caller must impose the safe hardware state before emergency persistence.
    pub fn command(&mut self, command: ControlCommand) -> Result<(), Error> {
        if command == ControlCommand::EmergencyDisable {
            // Even after a failed settings write, attempt the independent emergency marker.
            let was_healthy = self.healthy;
            self.latched = true;
            self.healthy = false;
            if self.flash.capacity() != SIZE as usize || F::WRITE_SIZE != WORD {
                return Err(Error::Storage);
            }
            let mut marker = [0xff; WORD];
            self.flash
                .read(LATCH, &mut marker)
                .map_err(|_| Error::Storage)?;
            if marker == [0xff; WORD] {
                self.flash
                    .write(LATCH, &[0; WORD])
                    .map_err(|_| Error::Storage)?;
                self.flash
                    .read(LATCH, &mut marker)
                    .map_err(|_| Error::Storage)?;
                if marker != [0; WORD] {
                    return Err(Error::VerifyFailed);
                }
            }
            self.healthy = was_healthy;
            return if self.healthy {
                Ok(())
            } else {
                Err(Error::Storage)
            };
        }
        if !self.healthy {
            return Err(Error::Storage);
        }
        match command {
            ControlCommand::AcknowledgeEmergency => {
                if !self.latched {
                    return Ok(());
                }
                self.save(match self.current {
                    Settings::Carrier(mut p) => {
                        p.enabled = false;
                        Settings::Carrier(p)
                    }
                    Settings::Fans(_) => Settings::FANS,
                })?;
                self.healthy = false;
                self.flash
                    .erase(LATCH, LATCH + PAGE)
                    .map_err(|_| Error::Storage)?;
                let mut check = [0; WORD];
                self.flash
                    .read(LATCH, &mut check)
                    .map_err(|_| Error::Storage)?;
                if check != [0xff; WORD] {
                    return Err(Error::VerifyFailed);
                }
                self.latched = false;
                self.healthy = true;
                Ok(())
            }
            ControlCommand::SetCarrierPolicy(mut p) => {
                let Settings::Carrier(old) = self.current else {
                    return Err(Error::Unsupported);
                };
                if self.latched && p.enabled {
                    return Err(Error::EmergencyLatched);
                }
                p.pd_limits = p.pd_limits.or(old.pd_limits);
                p.pd_limits
                    .ok_or(Error::InvalidArgument)?
                    .validate_sw3538(PdLimits::SW3538_SAFE_MAX, p.enabled)
                    .map_err(|_| Error::InvalidArgument)?;
                self.save(Settings::Carrier(p))
            }
            ControlCommand::SetFan { fan, config } => {
                let Settings::Fans(mut fans) = self.current else {
                    return Err(Error::Unsupported);
                };
                if self.latched {
                    return Err(Error::EmergencyLatched);
                }
                config.validate().map_err(|_| Error::InvalidArgument)?;
                if CALIBRATED
                    && let Some(profile) = self.calibrations[fan.index()]
                    && !(profile.min_percent..=profile.max_percent).contains(&config.duty_percent)
                {
                    return Err(Error::InvalidArgument);
                }
                fans[fan.index()] = config.duty_percent;
                self.save(Settings::Fans(fans))
            }
            _ => Err(Error::Unsupported),
        }
    }
}

impl<F: NorFlash> FanStore<F> {
    pub fn calibration(&self, fan: FanId) -> Option<FanCalibration> {
        self.calibrations[fan.index()]
    }

    pub fn set_calibration(
        &mut self,
        fan: FanId,
        calibration: Option<FanCalibration>,
    ) -> Result<(), Error> {
        if !self.healthy {
            return Err(Error::Storage);
        }
        if self.latched {
            return Err(Error::EmergencyLatched);
        }
        let Settings::Fans(mut duties) = self.current else {
            return Err(Error::Unsupported);
        };
        if let Some(profile) = calibration {
            if !profile.valid() {
                return Err(Error::InvalidArgument);
            }
            duties[fan.index()] =
                duties[fan.index()].clamp(profile.min_percent, profile.max_percent);
        }
        let mut profiles = self.calibrations;
        profiles[fan.index()] = calibration;
        self.save_with_calibrations(Settings::Fans(duties), profiles)
    }
}

/// Deduplicate recent host retries, including late retries that straddle an emergency.
#[derive(Default)]
pub struct RecentCommands {
    slots: [Option<(ControlRequest, Result<(), Error>)>; 8],
    next: usize,
}
impl RecentCommands {
    pub fn lookup(&self, req: ControlRequest) -> Option<Result<(), Error>> {
        // Even a reused request ID must be able to put the hardware in its safe state.
        if req.command == ControlCommand::EmergencyDisable {
            return None;
        }
        self.slots
            .iter()
            .flatten()
            .find(|(old, _)| old.requester == req.requester && old.request_id == req.request_id)
            .map(|(old, result)| {
                if *old == req {
                    *result
                } else {
                    Err(Error::InvalidArgument)
                }
            })
    }
    pub fn remember(&mut self, req: ControlRequest, result: Result<(), Error>) {
        if let Some(entry) = self
            .slots
            .iter_mut()
            .flatten()
            .find(|(old, _)| old.requester == req.requester && old.request_id == req.request_id)
        {
            *entry = (req, result);
            return;
        }
        self.slots[self.next] = Some((req, result));
        self.next = (self.next + 1) % self.slots.len();
    }
}
pub fn reply(
    node: u8,
    req: ControlRequest,
    result: Result<(), Error>,
) -> pdcan_protocol::WireFrame {
    pdcan_protocol::encode_command_response(pdcan_protocol::CommandResponse {
        node,
        requester: req.requester,
        request_id: req.request_id,
        request_opcode: req.command.opcode(),
        request_target: match req.command {
            ControlCommand::SetFan { fan, .. } => fan.get(),
            _ => pdcan_protocol::NODE_TARGET,
        },
        result: result.err().unwrap_or(Error::Ok),
        detail: 0,
    })
    .expect("decoded request on an operational node")
}

#[cfg(test)]
mod tests {
    use super::*;
    use embedded_storage::nor_flash::{ErrorType, NorFlashErrorKind, ReadNorFlash};
    use pdcan_types::{FanConfig, FanId};

    #[derive(Clone)]
    struct Flash {
        bytes: std::vec::Vec<u8>,
        mutations: usize,
        fail_at: Option<usize>,
        fail_read: bool,
    }
    impl Default for Flash {
        fn default() -> Self {
            Self {
                bytes: std::vec![0xff;SIZE as usize],
                mutations: 0,
                fail_at: None,
                fail_read: false,
            }
        }
    }
    impl Flash {
        fn modify(&mut self) -> Result<(), NorFlashErrorKind> {
            if self.fail_at == Some(self.mutations) {
                return Err(NorFlashErrorKind::Other);
            }
            self.mutations += 1;
            Ok(())
        }
    }
    impl ErrorType for Flash {
        type Error = NorFlashErrorKind;
    }
    impl ReadNorFlash for Flash {
        const READ_SIZE: usize = 1;
        fn read(&mut self, o: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
            if self.fail_read {
                return Err(NorFlashErrorKind::Other);
            }
            buf.copy_from_slice(&self.bytes[o as usize..][..buf.len()]);
            Ok(())
        }
        fn capacity(&self) -> usize {
            self.bytes.len()
        }
    }
    impl NorFlash for Flash {
        const WRITE_SIZE: usize = 8;
        const ERASE_SIZE: usize = 2048;
        fn write(&mut self, o: u32, buf: &[u8]) -> Result<(), Self::Error> {
            assert_eq!(o % 8, 0);
            assert_eq!(buf.len() % 8, 0);
            for (i, word) in buf.as_chunks::<8>().0.iter().enumerate() {
                self.modify()?;
                let dest = &mut self.bytes[o as usize + 8 * i..][..8];
                assert_eq!(dest, [0xff; 8]);
                dest.copy_from_slice(word);
            }
            Ok(())
        }
        fn erase(&mut self, o: u32, end: u32) -> Result<(), Self::Error> {
            assert_eq!(o % PAGE, 0);
            assert_eq!(end - o, PAGE);
            self.modify()?;
            self.bytes[o as usize..end as usize].fill(0xff);
            Ok(())
        }
    }
    fn fan(channel: u8, percent: u8) -> ControlCommand {
        ControlCommand::SetFan {
            fan: FanId::new(channel).unwrap(),
            config: FanConfig {
                duty_percent: percent,
            },
        }
    }
    fn limited() -> CarrierPolicy {
        CarrierPolicy {
            enabled: true,
            pd_limits: Some(PdLimits {
                max_voltage_mv: 9000,
                max_current_ma: 2500,
                max_power_mw: 18000,
            }),
        }
    }
    fn status_info(node: u8, role: pdcan_types::NodeRole) -> pdcan_protocol::NodeInfo {
        use pdcan_types::{
            CapabilityFlags, CarrierProfile, FirmwareVersion, HardwareRevision, NodeDescriptor,
            NodeRole, UpdateImpact,
        };

        let carrier = role == NodeRole::Carrier;
        pdcan_protocol::NodeInfo {
            node,
            descriptor: NodeDescriptor {
                role,
                carrier_profile: carrier.then_some(CarrierProfile::Sw3538),
                hardware_revision: HardwareRevision::REV_A,
                capabilities: CapabilityFlags::FIRMWARE_UPDATE,
                update_impact: UpdateImpact::Interrupt,
                output_count: u8::from(carrier),
                fan_count: if carrier { 0 } else { 2 },
                external_temperature_capacity: 0,
            },
            firmware: FirmwareVersion {
                major: 0,
                minor: 1,
                patch: if carrier { 23 } else { 9 },
            },
            bootloader: FirmwareVersion::ZERO,
            firmware_build: None,
            bootloader_build: None,
            hardware_design: None,
            partition_layout: 1,
        }
    }

    #[test]
    fn addressed_status_replays_a_fresh_read_only_snapshot_on_both_roles() {
        use pdcan_protocol::{decode_command_response, decode_node_info, decode_node_state};
        use pdcan_types::{FaultFlags, NodeRole, RequestId, RequesterId, ServiceState};
        for (node, role, defaults, idle_service) in [
            (
                1,
                NodeRole::Carrier,
                Settings::CARRIER,
                ServiceState::Disabled,
            ),
            (
                2,
                NodeRole::Backplane,
                Settings::FANS,
                ServiceState::Enabled,
            ),
        ] {
            let info = status_info(node, role);
            let req = ControlRequest {
                node,
                requester: RequesterId::PDCAN_DEFAULT,
                request_id: RequestId(74),
                command: ControlCommand::RequestStatus,
            };
            let live = LiveStatus {
                uptime_seconds: 91,
                power_good: true,
                output_enabled: false,
                restore_pending: false,
            };
            let mut store = Store::open(Flash::default(), defaults);
            let mut sequence = u16::MAX;
            assert!(
                store
                    .status(ControlRequest { node: 3, ..req }, info, &mut sequence, live)
                    .is_none()
            );
            assert!(
                store
                    .status(
                        ControlRequest {
                            command: ControlCommand::AcknowledgeEmergency,
                            ..req
                        },
                        info,
                        &mut sequence,
                        live
                    )
                    .is_none()
            );
            let [ack, state, board] = store.status(req, info, &mut sequence, live).unwrap();
            let ack = decode_command_response(ack.id(), ack.payload()).unwrap();
            assert_eq!(ack.node, node);
            assert_eq!(ack.requester, req.requester);
            assert_eq!(ack.request_id, req.request_id);
            assert_eq!(ack.request_opcode, req.command.opcode());
            assert_eq!(ack.request_target, pdcan_protocol::NODE_TARGET);
            assert_eq!(ack.result, Error::Ok);
            let state = decode_node_state(state.id(), state.payload()).unwrap();
            assert_eq!(state.service, idle_service);
            assert_eq!(state.sequence, u16::MAX);
            assert!(state.power_good && !state.emergency_latched && !state.output_enabled);
            assert_eq!(state.uptime_seconds, 91);
            assert_eq!(decode_node_info(board.id(), board.payload()).unwrap(), info);
            assert_eq!(store.flash.mutations, 0);
            store.command(ControlCommand::EmergencyDisable).unwrap();
            let mutations = store.flash.mutations;
            let [_, state, _] = store
                .status(
                    req,
                    info,
                    &mut sequence,
                    LiveStatus {
                        power_good: false,
                        ..live
                    },
                )
                .unwrap();
            let state = decode_node_state(state.id(), state.payload()).unwrap();
            assert_eq!(state.sequence, 0);
            assert!(state.emergency_latched);
            assert_eq!(state.service, ServiceState::Faulted);
            assert_eq!(
                state.faults,
                FaultFlags::EMERGENCY_LATCHED.union(FaultFlags::HOUSEKEEPING_POWER_BAD)
            );
            assert_eq!(store.flash.mutations, mutations);
        }
    }

    #[test]
    fn backplane_status_merges_live_fan_and_housekeeping_faults() {
        use pdcan_types::{NodeRole, RequestId, RequesterId, ServiceState};

        let store = FanStore::open(Flash::default(), Settings::FANS);
        let info = status_info(2, NodeRole::Backplane);
        let req = ControlRequest {
            node: 2,
            requester: RequesterId::PDCAN_DEFAULT,
            request_id: RequestId(14),
            command: ControlCommand::RequestStatus,
        };
        for (power_good, extra, service, faults) in [
            (
                true,
                FaultFlags::FAN_STALLED,
                ServiceState::Faulted,
                FaultFlags::FAN_STALLED,
            ),
            (
                false,
                FaultFlags::FAN_STALLED,
                ServiceState::Faulted,
                FaultFlags::FAN_STALLED.union(FaultFlags::HOUSEKEEPING_POWER_BAD),
            ),
            (
                true,
                FaultFlags::NONE,
                ServiceState::Enabled,
                FaultFlags::NONE,
            ),
        ] {
            let live = LiveStatus {
                uptime_seconds: 6,
                output_enabled: false,
                power_good,
                restore_pending: false,
            };
            let [_, frame, _] = store
                .status_with_faults(req, info, &mut 0, live, extra)
                .unwrap();
            let state = pdcan_protocol::decode_node_state(frame.id(), frame.payload()).unwrap();
            assert_eq!((state.service, state.faults), (service, faults));
        }
    }

    #[test]
    fn carrier_status_distinguishes_restoring_and_failed_enable_from_powered() {
        use pdcan_types::{FaultFlags, NodeRole, ServiceState};
        let mut store = Store::open(Flash::default(), Settings::CARRIER);
        store
            .command(ControlCommand::SetCarrierPolicy(limited()))
            .unwrap();
        let info = status_info(1, NodeRole::Carrier);
        let req = ControlRequest {
            node: 1,
            requester: pdcan_types::RequesterId::PDCAN_DEFAULT,
            request_id: pdcan_types::RequestId(1),
            command: ControlCommand::RequestStatus,
        };
        for (restore_pending, output_enabled, service, faults) in [
            (true, false, ServiceState::Starting, FaultFlags::NONE),
            (false, true, ServiceState::Enabled, FaultFlags::NONE),
            (
                false,
                false,
                ServiceState::Faulted,
                FaultFlags::OUTPUT_POWER_BAD,
            ),
        ] {
            let live = LiveStatus {
                uptime_seconds: 61,
                output_enabled,
                power_good: true,
                restore_pending,
            };
            let [_, frame, _] = store.status(req, info, &mut 0, live).unwrap();
            let state = pdcan_protocol::decode_node_state(frame.id(), frame.payload()).unwrap();
            assert_eq!(
                (state.service, state.output_enabled, state.faults),
                (service, output_enabled, faults)
            );
        }
    }

    #[test]
    fn late_retry_cannot_reapply_enable_after_emergency() {
        let mut recent = RecentCommands::default();
        let enable = ControlRequest {
            node: 1,
            requester: pdcan_types::RequesterId::PDCAN_DEFAULT,
            request_id: pdcan_types::RequestId(7),
            command: ControlCommand::SetCarrierPolicy(limited()),
        };
        let emergency = ControlRequest {
            request_id: pdcan_types::RequestId(8),
            command: ControlCommand::EmergencyDisable,
            ..enable
        };
        let mut store = Store::open(Flash::default(), Settings::CARRIER);
        for r in [enable, emergency, enable] {
            if recent.lookup(r).is_none() {
                let result = store.command(r.command);
                assert!(result.is_ok());
                recent.remember(r, result);
            }
        }
        assert!(store.inhibited());
        assert_eq!(recent.lookup(emergency), None);
        assert_eq!(
            recent.lookup(ControlRequest {
                command: ControlCommand::EmergencyDisable,
                ..enable
            }),
            None
        );
        assert_eq!(
            recent.lookup(ControlRequest {
                command: ControlCommand::AcknowledgeEmergency,
                ..enable
            }),
            Some(Err(Error::InvalidArgument))
        );
    }

    fn profile() -> FanCalibration {
        FanCalibration {
            min_percent: 70,
            max_percent: 90,
            running_floor_percent: 65,
            start_percent: 80,
            boost_seconds: 5,
            pulses_per_rev: 2,
            full_speed_decihz: 590,
        }
    }

    #[test]
    fn calibration_migrates_legacy_duties_and_enforces_independent_bounds() {
        let first = FanId::new(0).unwrap();
        let second = FanId::new(1).unwrap();
        let mut old = Store::open(Flash::default(), Settings::FANS);
        old.command(fan(0, 55)).unwrap();
        let mut store = FanStore::open(old.flash, Settings::FANS);
        assert_eq!(store.calibration(first), None);
        store.set_calibration(first, Some(profile())).unwrap();
        let second_profile = FanCalibration {
            max_percent: 84,
            ..profile()
        };
        store.set_calibration(second, Some(second_profile)).unwrap();
        assert_eq!(store.settings(), Settings::Fans([70, 84]));
        let mut store = FanStore::open(store.flash, Settings::FANS);
        assert_eq!(store.calibration(first), Some(profile()));
        assert_eq!(store.calibration(second), Some(second_profile));
        let writes = store.flash.mutations;
        store.set_calibration(second, Some(second_profile)).unwrap();
        assert_eq!(store.command(fan(1, 85)), Err(Error::InvalidArgument));
        assert_eq!(store.command(fan(0, 69)), Err(Error::InvalidArgument));
        assert_eq!(store.flash.mutations, writes);
        store.command(fan(0, 90)).unwrap();
        store.command(fan(1, 70)).unwrap();

        // A rollback reads exactly the v1 duties, including the original SETTINGS
        // reply layout. A write by old firmware intentionally replaces the extension.
        let mut old = Store::open(store.flash.clone(), Settings::FANS);
        assert_eq!(old.settings(), Settings::Fans([90, 70]));
        let mut request = [0; 16];
        request[..2].copy_from_slice(&[
            pdcan_protocol::diag::VERSION,
            pdcan_protocol::diag::SETTINGS,
        ]);
        assert_eq!(old.readback(&request), store.readback(&request));
        old.command(fan(0, 60)).unwrap();
        let migrated = FanStore::open(old.flash, Settings::FANS);
        assert_eq!(migrated.calibration(first), None);
        assert_eq!(migrated.settings(), Settings::Fans([60, 70]));

        store.set_calibration(first, None).unwrap();
        store.command(fan(0, 35)).unwrap();
        let mut store = FanStore::open(store.flash, Settings::FANS);
        assert_eq!(store.calibration(first), None);
        assert_eq!(store.calibration(second), Some(second_profile));
        assert_eq!(store.settings(), Settings::Fans([35, 70]));
        store.set_calibration(second, None).unwrap();
        assert_eq!(store.settings(), Settings::Fans([35, 70]));
    }

    #[test]
    fn emergency_full_duty_survives_reset_without_erasing_profiles() {
        let first = FanId::new(0).unwrap();
        let mut store = FanStore::open(Flash::default(), Settings::FANS);
        store.set_calibration(first, Some(profile())).unwrap();
        store.command(ControlCommand::EmergencyDisable).unwrap();
        let mut store = FanStore::open(store.flash, Settings::FANS);
        assert!(store.inhibited());
        assert_eq!(
            store.set_calibration(first, None),
            Err(Error::EmergencyLatched)
        );
        store.command(ControlCommand::AcknowledgeEmergency).unwrap();
        let mut store = FanStore::open(store.flash, Settings::FANS);
        assert!(!store.inhibited());
        assert_eq!(store.settings(), Settings::FANS);
        assert_eq!(store.calibration(first), Some(profile()));
        store.command(fan(1, 60)).unwrap();
        assert_eq!(store.settings(), Settings::Fans([100, 60]));
        store.command(fan(0, 72)).unwrap();
        assert_eq!(store.settings(), Settings::Fans([72, 60]));
    }

    #[test]
    fn interrupted_profile_replacement_recovers_matching_duties_and_calibration() {
        let first = FanId::new(0).unwrap();
        let mut baseline = FanStore::open(Flash::default(), Settings::FANS);
        baseline.set_calibration(first, Some(profile())).unwrap();
        let new_profile = FanCalibration {
            max_percent: 85,
            ..profile()
        };
        let mut updated = FanStore::open(baseline.flash.clone(), Settings::FANS);
        updated.set_calibration(first, Some(new_profile)).unwrap();
        for cut in baseline.flash.mutations..=updated.flash.mutations {
            let mut flash = baseline.flash.clone();
            flash.fail_at = Some(cut);
            let mut store = FanStore::open(flash, Settings::FANS);
            let saved = store.set_calibration(first, Some(new_profile)).is_ok();
            assert_eq!(saved, cut == updated.flash.mutations);
            let reboot = FanStore::open(store.flash, Settings::FANS);
            assert!(reboot.healthy());
            let expected = if saved { new_profile } else { profile() };
            assert_eq!(reboot.calibration(first), Some(expected));
            assert_eq!(
                reboot.settings(),
                Settings::Fans([expected.max_percent, 100])
            );
        }
    }

    #[test]
    fn corrupt_active_calibration_and_invalid_new_limits_are_rejected() {
        let first = FanId::new(0).unwrap();
        let mut store = FanStore::open(Flash::default(), Settings::FANS);
        let invalid = FanCalibration {
            min_percent: 101,
            ..profile()
        };
        assert_eq!(
            store.set_calibration(first, Some(invalid)),
            Err(Error::InvalidArgument)
        );
        assert_eq!(store.flash.mutations, 0);
        store.set_calibration(first, Some(profile())).unwrap();
        store.flash.bytes[RECORD_BYTES + 20] ^= 1;
        let mut reboot = FanStore::open(store.flash, Settings::FANS);
        assert!(reboot.inhibited());
        assert_eq!(reboot.set_calibration(first, None), Err(Error::Storage));
    }
    #[test]
    fn independent_duties_survive_reboot_and_retries_do_not_wear_flash() {
        let mut s = Store::open(Flash::default(), Settings::FANS);
        assert!(s.healthy() && !s.inhibited());
        s.command(fan(0, 65)).unwrap();
        s.command(fan(1, 85)).unwrap();
        let count = s.flash.mutations;
        s.command(fan(1, 85)).unwrap();
        assert_eq!(count, s.flash.mutations);
        let mut reboot = Store::open(s.flash, Settings::FANS);
        assert_eq!(reboot.settings(), Settings::Fans([65, 85]));
        reboot.command(ControlCommand::EmergencyDisable).unwrap();
        let mut reboot = Store::open(reboot.flash, Settings::FANS);
        assert!(reboot.inhibited());
        assert_eq!(reboot.command(fan(0, 0)), Err(Error::EmergencyLatched));
        reboot
            .command(ControlCommand::AcknowledgeEmergency)
            .unwrap();
        assert_eq!(
            Store::open(reboot.flash, Settings::FANS).settings(),
            Settings::FANS
        );
    }
    #[test]
    fn interruption_at_each_program_unit_preserves_previous_committed_policy() {
        let mut s = Store::open(Flash::default(), Settings::FANS);
        s.command(fan(0, 70)).unwrap();
        let start = s.flash.mutations;
        for cut in 0..=13 {
            let mut f = s.flash.clone();
            f.fail_at = Some(start + cut);
            let mut s = Store::open(f, Settings::FANS);
            let ok = s.command(fan(0, 80)).is_ok();
            assert_eq!(ok, cut == 13);
            let recovered = Store::open(s.flash, Settings::FANS);
            assert!(recovered.healthy());
            assert_eq!(
                recovered.settings(),
                Settings::Fans([if ok { 80 } else { 70 }, 100])
            );
        }
    }
    #[test]
    fn interrupted_emergency_clear_never_restores_enable() {
        let mut s = Store::open(Flash::default(), Settings::CARRIER);
        s.command(ControlCommand::SetCarrierPolicy(limited()))
            .unwrap();
        s.command(ControlCommand::EmergencyDisable).unwrap();
        for cut in 0..=14 {
            let mut f = s.flash.clone();
            f.fail_at = Some(f.mutations + cut);
            let mut recovered = Store::open(f, Settings::CARRIER);
            assert!(recovered.inhibited());
            let cleared = recovered
                .command(ControlCommand::AcknowledgeEmergency)
                .is_ok();
            assert_eq!(cleared, cut == 14);
            let mut reboot = Store::open(recovered.flash, Settings::CARRIER);
            assert_eq!(reboot.inhibited(), !cleared);
            if cleared {
                assert_eq!(
                    reboot.settings(),
                    Settings::Carrier(CarrierPolicy {
                        enabled: false,
                        ..limited()
                    })
                );
            } else {
                assert_eq!(
                    reboot.command(ControlCommand::SetCarrierPolicy(limited())),
                    Err(Error::EmergencyLatched)
                );
            }
        }
    }
    #[test]
    fn corrupt_wrong_role_and_unreadable_config_inhibit() {
        let mut s = Store::open(Flash::default(), Settings::CARRIER);
        s.command(ControlCommand::SetCarrierPolicy(limited()))
            .unwrap();
        assert!(!Store::open(s.flash.clone(), Settings::FANS).healthy());
        s.flash.bytes[12] ^= 0x80;
        let mut bad = Store::open(s.flash, Settings::CARRIER);
        assert!(bad.inhibited() && !bad.healthy());
        assert_eq!(
            bad.command(ControlCommand::AcknowledgeEmergency),
            Err(Error::Storage)
        );
        let f = Flash {
            fail_read: true,
            ..Flash::default()
        };
        assert!(Store::open(f, Settings::CARRIER).inhibited());
        let mut torn = Flash::default();
        torn.bytes[0] = 0x50;
        assert!(!Store::open(torn, Settings::CARRIER).healthy());
    }
    #[test]
    fn invalid_limits_refused_and_enable_only_preserves_caps() {
        let mut s = Store::open(Flash::default(), Settings::CARRIER);
        let mut p = limited();
        p.pd_limits.as_mut().unwrap().max_power_mw = 100_001;
        assert_eq!(
            s.command(ControlCommand::SetCarrierPolicy(p)),
            Err(Error::InvalidArgument)
        );
        assert_eq!(s.flash.mutations, 0);
        s.command(ControlCommand::SetCarrierPolicy(limited()))
            .unwrap();
        s.command(ControlCommand::SetCarrierPolicy(CarrierPolicy {
            enabled: false,
            pd_limits: None,
        }))
        .unwrap();
        assert_eq!(
            s.settings(),
            Settings::Carrier(CarrierPolicy {
                enabled: false,
                ..limited()
            })
        );
        let mut req = [0; 16];
        req[0] = 1;
        req[1] = pdcan_protocol::diag::SETTINGS;
        let r = s.readback(&req).unwrap();
        assert_eq!(r[17], 0);
        assert_eq!(u32::from_le_bytes(r[18..22].try_into().unwrap()), 9000);
    }
}
