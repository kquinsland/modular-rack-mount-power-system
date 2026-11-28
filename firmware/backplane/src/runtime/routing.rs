//! Backplane commissioning runs independently of fan and power supervision.
use super::to_fd;
use embassy_stm32::can::Can;
use embassy_time::{Duration, Instant, with_timeout};
use pdcan_core::allocation::{Allocator, Pool};
use pdcan_drivers::slot_gpio::SlotSelectors;
use pdcan_protocol::{
    CommandResult, CommissioningHeader, CommissioningMessage, ExtendedId, NodeInfo, WireFrame,
    allocation::{decode_claim, encode_claim, encode_fault},
    commissioning_opcode, decode_commissioning, encode_commissioning,
    slots::{BackplaneSurvey, SlotMessage},
};
use pdcan_types::{NodeId, NodeUid, RequestId, RequesterId, allocation::FaultReport};

pub(super) struct Routing<'d> {
    uid: NodeUid,
    allocator: Allocator,
    survey: BackplaneSurvey,
    selectors: Option<SlotSelectors<'d>>,
    recall_nonce: u64,
    recall_until: u64,
    recalling: bool,
    // Keep UID recovery retransmissions from restarting a successful claim.
    last_clear: Option<(RequesterId, RequestId)>,
}

impl<'d> Routing<'d> {
    pub(super) fn new(
        uid: NodeUid,
        hint: Option<u8>,
        selectors: Option<SlotSelectors<'d>>,
    ) -> Self {
        let now = Instant::now();
        let preferred = hint
            .and_then(|n| NodeId::new(n).ok())
            .filter(|&n| Pool::Backplane.contains(n));
        Self {
            uid,
            allocator: Allocator::new(uid, Pool::Backplane, preferred, now.as_millis()),
            survey: BackplaneSurvey::new(uid),
            selectors,
            recall_nonce: now.as_ticks()
                ^ u64::from_le_bytes(uid.as_bytes()[..8].try_into().unwrap()),
            recall_until: now.as_millis() + 550,
            recalling: preferred.is_none(),
            last_clear: None,
        }
    }

    pub(super) const fn node(&self) -> Option<NodeId> {
        self.allocator.node_id()
    }

    fn select(&mut self) {
        if let Some(lines) = self.selectors.as_mut() {
            lines.apply(&self.survey);
        }
    }

    pub(super) async fn poll(&mut self, bus: &mut Can<'_>) {
        let now = Instant::now().as_millis();
        if self.recalling && now < self.recall_until {
            let message = SlotMessage::Recall {
                parent: self.uid,
                nonce: self.recall_nonce,
            };
            if pdcan_drivers::fdcan::transmit_confirmed(bus, &to_fd(message.encode())).await {
                self.recalling = false;
            }
        }
        if let Some(claim) = self.allocator.poll(now) {
            let frame = encode_claim(claim).expect("valid allocator claim");
            if pdcan_drivers::fdcan::transmit_confirmed(bus, &to_fd(frame)).await {
                self.allocator
                    .transmitted(claim, Instant::now().as_millis());
            } else {
                self.allocator
                    .transmit_failed(claim, Instant::now().as_millis());
            }
        }
        if self.selectors.is_some() {
            if let Some(base) = self.node() {
                let message = self.survey.poll(base, now);
                self.select();
                if let Some(message) = message
                    && !pdcan_drivers::fdcan::transmit_confirmed(bus, &to_fd(message.encode()))
                        .await
                {
                    self.survey.cancel();
                    self.select();
                }
            } else {
                self.survey.cancel();
                self.select();
            }
        }
    }

    async fn send(bus: &mut Can<'_>, frame: WireFrame) {
        let _ = with_timeout(Duration::from_millis(20), bus.write_fd(&to_fd(frame))).await;
    }

    pub(super) async fn receive(
        &mut self,
        bus: &mut Can<'_>,
        id: ExtendedId,
        data: &[u8],
        info: NodeInfo,
    ) -> bool {
        if CommissioningHeader::decode(id).is_err() {
            return false;
        }
        let now = Instant::now().as_millis();
        if let Ok(claim) = decode_claim(id, data) {
            self.allocator.observe(claim, now);
        } else if let Some(msg) = SlotMessage::decode(id, data) {
            self.survey.receive(msg, now);
            self.select();
            if let SlotMessage::RecallReply { binding, nonce } = msg
                && binding.parent == self.uid
                && nonce == self.recall_nonce
                && now <= self.recall_until
            {
                self.allocator.hint(binding.base, now);
            }
        } else if let Ok((header, msg)) = decode_commissioning(id, data) {
            match msg {
                CommissioningMessage::Discover { nonce } => {
                    if let Some(reply) = pdcan_protocol::answer_discovery_at(
                        id,
                        data,
                        self.uid.to_bytes(),
                        info,
                        self.node(),
                        self.allocator.state(),
                    ) {
                        Self::send(bus, reply).await;
                    }
                    if let Some(reason) = self.allocator.fault() {
                        let report = FaultReport {
                            uid: self.uid,
                            node_id: self.allocator.candidate(),
                            reason,
                            nonce,
                        };
                        if let Ok(reply) = encode_fault(header.requester, report) {
                            Self::send(bus, reply).await;
                        }
                    }
                    if let Some(base) = self.node() {
                        for (offset, slot) in (1u8..).zip(self.survey.slots()) {
                            if let Some(reason) = slot.fault() {
                                let report = FaultReport {
                                    uid: self.uid,
                                    node_id: NodeId::new(base.get() + offset)
                                        .expect("claimed block contains all six slots"),
                                    reason,
                                    nonce,
                                };
                                if let Ok(reply) = encode_fault(header.requester, report) {
                                    Self::send(bus, reply).await;
                                }
                            }
                        }
                    }
                }
                CommissioningMessage::ClearNode { request_id, uid } if uid == self.uid => {
                    if self.last_clear != Some((header.requester, request_id)) {
                        self.allocator = Allocator::new(self.uid, Pool::Backplane, None, now);
                        self.survey.cancel();
                        self.select();
                        self.recall_nonce = self.recall_nonce.wrapping_add(1);
                        self.recalling = true;
                        self.recall_until = now + 550;
                        self.last_clear = Some((header.requester, request_id));
                    }
                    self.result(
                        bus,
                        header.requester,
                        request_id,
                        commissioning_opcode::CLEAR_NODE,
                        CommandResult::Ok,
                    )
                    .await;
                }
                CommissioningMessage::AssignNode {
                    request_id, uid, ..
                }
                | CommissioningMessage::Identify {
                    request_id, uid, ..
                } if uid == self.uid => {
                    self.result(
                        bus,
                        header.requester,
                        request_id,
                        header.opcode,
                        CommandResult::Unsupported,
                    )
                    .await;
                }
                _ => {}
            }
        }
        true
    }

    async fn result(
        &self,
        bus: &mut Can<'_>,
        requester: RequesterId,
        request_id: RequestId,
        request_opcode: u8,
        result: CommandResult,
    ) {
        if let Ok(reply) = encode_commissioning(
            requester,
            CommissioningMessage::Result {
                request_id,
                uid: self.uid,
                request_opcode,
                result,
                node_id: self.node(),
                state: self.allocator.state(),
            },
        ) {
            Self::send(bus, reply).await;
        }
    }
}
