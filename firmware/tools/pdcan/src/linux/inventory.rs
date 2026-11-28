//! Live evidence is scoped to a discovery nonce and a single `SocketCAN` interface.
use super::{
    Options, codec, discover, open, parse_options, print_discovery, protocol_frame, read_until,
    write_frame,
};
use crate::{
    cli::NetworkArgs,
    deployment::{Deployment, Observed, Role},
    error::CliResult,
    format_uid, generated_request_id, parse_node,
};
use chrono::{DateTime, Utc};
use pdcan_protocol::{
    CommissioningMessage, DiscoveryInfo, decode_commissioning, decode_temperature,
    encode_commissioning,
    slots::{Binding, SlotMessage},
};
use pdcan_types::{
    CommissioningState, FirmwareVersion, NodeId, NodeRole, NodeUid, TemperatureSource,
    allocation::FaultReport,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    time::{Duration, Instant},
};

type Discovered = BTreeMap<NodeUid, DiscoveryInfo>;
fn options(n: &NetworkArgs) -> CliResult<Options> {
    let mut args = Vec::new();
    n.append_to(&mut args);
    Ok(parse_options(&args)?.0)
}

pub(super) fn verify_route(found: &Discovered, uid: NodeUid) -> CliResult<NodeId> {
    let info = found
        .get(&uid)
        .ok_or_else(|| format!("board {} did not reply on this bus", format_uid(uid)))?;
    let node = info
        .node_id
        .filter(|_| info.state == CommissioningState::Commissioned)
        .ok_or_else(|| {
            format!(
                "board {} has no settled route ({:?})",
                format_uid(uid),
                info.state
            )
        })?;
    if found
        .values()
        .any(|other| other.uid != uid && other.node_id == Some(node))
    {
        return Err(format!(
            "multiple boards claim address {}; refusing to target it",
            node.get()
        )
        .into());
    }
    Ok(node)
}

fn choose(found: &Discovered, uid: Option<NodeUid>, role: Option<NodeRole>) -> CliResult<u8> {
    let mut candidates = found.values().filter(|n| {
        uid.is_none_or(|u| u == n.uid) && role.is_none_or(|r| n.node_info.descriptor.role == r)
    });
    let target = candidates.next().ok_or("no matching board discovered")?;
    if candidates.next().is_some() {
        return Err("multiple matching boards; select a unique UID or alias with --node".into());
    }
    Ok(verify_route(found, target.uid)?.get())
}

pub(crate) fn resolve(
    n: &NetworkArgs,
    uid: Option<NodeUid>,
    role: Option<NodeRole>,
) -> CliResult<u8> {
    let found = discover(&options(n)?, None)?;
    choose(&found, uid, role)
}

pub(crate) fn diagnostic_target(
    n: &NetworkArgs,
    target: Option<&str>,
    role: Option<NodeRole>,
) -> CliResult<u8> {
    let Some(target) = target else {
        if role.is_none() {
            return Err(
                "I2C and register diagnostics require --node UID, ALIAS, or ADDRESS".into(),
            );
        }
        return resolve(n, None, role);
    };
    if target.len() != 24 && target.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(parse_node(target)?.get());
    }
    resolve(n, Some(n.selected().config.uid(target)?), role)
}

#[derive(Default)]
pub(super) struct BusScan {
    nodes: Discovered,
    sensors: BTreeMap<u8, BTreeSet<u64>>,
    faults: BTreeMap<(NodeUid, NodeId), FaultReport>,
    bindings: BTreeMap<NodeUid, Binding>,
}

impl BusScan {
    pub(super) fn observed(
        info: &DiscoveryInfo,
        at: DateTime<Utc>,
        binding: Option<&Binding>,
    ) -> Observed {
        let n = info.node_info;
        Observed {
            at,
            node_id: info.node_id.map(NodeId::get),
            role: match n.descriptor.role {
                NodeRole::Backplane => Role::Backplane,
                NodeRole::Carrier => Role::Carrier,
            },
            hardware_revision: n.descriptor.hardware_revision.get(),
            firmware_version: n.firmware.with_build(n.firmware_build).to_string(),
            bootloader_version: (n.bootloader != FirmwareVersion::ZERO)
                .then(|| n.bootloader.with_build(n.bootloader_build).to_string()),
            hardware_design_commit: n.hardware_design.map(|c| c.to_string()),
            parent_uid: binding.map(|b| format_uid(b.parent)),
            slot: binding.map(|b| b.slot),
        }
    }

    fn merge(&self, cfg: &mut Deployment, at: DateTime<Utc>) -> CliResult<()> {
        // A positive new occupant supersedes stale physical observations in that slot.
        for binding in self.bindings.values() {
            for (id, old) in &mut cfg.nodes {
                if id != &format_uid(binding.carrier)
                    && let Some(o) = old.observed.as_mut()
                    && o.parent_uid.as_deref() == Some(&format_uid(binding.parent))
                    && o.slot == Some(binding.slot)
                {
                    o.parent_uid = None;
                    o.slot = None;
                }
            }
        }
        for (uid, info) in &self.nodes {
            if info.node_id.is_some_and(|id| {
                self.nodes
                    .values()
                    .any(|other| other.uid != *uid && other.node_id == Some(id))
            }) {
                return Err(
                    "conflicting node IDs during saved scan; inspect with doctor --live".into(),
                );
            }
            let node = cfg.nodes.entry(format_uid(*uid)).or_default();
            let binding = self.bindings.get(uid);
            node.observed = Some(Self::observed(info, at, binding));
            if let Some(samples) = info.node_id.and_then(|id| self.sensors.get(&id.get())) {
                for &rom in samples {
                    let key = rom.to_le_bytes().iter().fold(String::new(), |mut key, b| {
                        write!(key, "{b:02x}").unwrap();
                        key
                    });
                    node.onewire.entry(key).or_default().last_seen_at = Some(at);
                }
            }
        }
        Ok(())
    }
}

/// Capture the discovery replies and (for saved inventory) any passive temperature broadcasts.
/// A missed ROM remains in the inventory. Only a correlated recall can supply a physical slot.
fn survey(n: &NetworkArgs, observation: Option<Duration>) -> CliResult<BusScan> {
    let opts = options(n)?;
    let socket = open(&opts)?;
    let nonce = generated_request_id().0;
    let request = encode_commissioning(opts.requester, CommissioningMessage::Discover { nonce })
        .map_err(codec)?;
    let mut result = BusScan::default();
    let mut parents = BTreeSet::new();
    for attempt in 0..=opts.retries {
        write_frame(&socket, request, &opts.interface)?;
        let window = if attempt == opts.retries {
            opts.timeout + observation.unwrap_or_default()
        } else {
            opts.timeout
        };
        let deadline = Instant::now() + window;
        while let Some(frame) = read_until(&socket, deadline, &opts.interface)? {
            let Some((id, data)) = protocol_frame(&frame) else {
                continue;
            };
            if let Ok((header, CommissioningMessage::DiscoveryResponse { nonce: reply, info })) =
                decode_commissioning(id, data)
                && reply == nonce
                && header.requester == opts.requester
            {
                if observation.is_some()
                    && info.node_info.descriptor.role == NodeRole::Backplane
                    && parents.insert(info.uid)
                {
                    write_frame(
                        &socket,
                        SlotMessage::Recall {
                            parent: info.uid,
                            nonce,
                        }
                        .encode(),
                        &opts.interface,
                    )?;
                }
                if result
                    .nodes
                    .insert(info.uid, info)
                    .is_some_and(|old| old.node_id != info.node_id)
                {
                    return Err(format!(
                        "{} changed address during discovery; retry after commissioning settles",
                        format_uid(info.uid)
                    )
                    .into());
                }
            } else if let Ok((requester, fault)) =
                pdcan_protocol::allocation::decode_fault(id, data)
                && fault.nonce == nonce
                && requester == opts.requester
            {
                result.faults.insert((fault.uid, fault.node_id), fault);
            } else if let Some(SlotMessage::RecallReply {
                binding,
                nonce: reply,
            }) = SlotMessage::decode(id, data)
                && reply == nonce
                && parents.contains(&binding.parent)
            {
                if result
                    .bindings
                    .insert(binding.carrier, binding)
                    .is_some_and(|previous| previous != binding)
                {
                    return Err(format!(
                        "inconsistent slot reports from {}",
                        format_uid(binding.carrier)
                    )
                    .into());
                }
            } else if let Ok(t) = decode_temperature(id, data)
                && t.reading.sensor.source == TemperatureSource::OneWire
            {
                result
                    .sensors
                    .entry(t.node)
                    .or_default()
                    .insert(t.reading.sensor.identifier);
            }
        }
    }
    // Discard uncorroborated placements (e.g. while a parent changes blocks).
    result.bindings.retain(|uid, b| {
        result.nodes.get(uid).is_some_and(|i| {
            i.node_info.descriptor.role == NodeRole::Carrier
                && i.node_id == Some(b.node())
                && i.state == CommissioningState::Commissioned
        }) && result.nodes.get(&b.parent).is_some_and(|p| {
            p.node_id == Some(b.base) && p.state == CommissioningState::Commissioned
        })
    });
    Ok(result)
}

pub(crate) fn save_scan(n: &NetworkArgs, observe_ms: u64) -> CliResult<()> {
    let result = survey(n, Some(Duration::from_millis(observe_ms)))?;
    if result.nodes.is_empty() {
        return Err(crate::CliError::Timeout(
            "no nodes replied; deployment file preserved".into(),
        ));
    }
    let selected = n.selected();
    let mut config = selected.config.clone();
    if selected.original.is_some() && config.interface != n.interface {
        return Err(format!(
            "{} is configured for {}, refusing to merge a scan of {}",
            selected.path.display(),
            config.interface,
            n.interface
        )
        .into());
    }
    config.interface.clone_from(&n.interface);
    result.merge(&mut config, Utc::now())?;
    for node in result.nodes.values() {
        print_discovery(node, n.json);
    }
    selected.save(&config)?;
    eprintln!(
        "Saved {} observed boards to {}",
        result.nodes.len(),
        selected.path.display()
    );
    Ok(())
}

pub(crate) fn doctor(n: &NetworkArgs) -> CliResult<Value> {
    let result = survey(n, None)?;
    let observations=result.nodes.values().map(|i|json!({"uid":format_uid(i.uid),"node_id":i.node_id.map(NodeId::get),"state":format!("{:?}",i.state)})).collect::<Vec<_>>();
    let mut addresses: BTreeMap<u8, Vec<String>> = BTreeMap::new();
    for n in result.nodes.values() {
        if let Some(id) = n.node_id {
            addresses
                .entry(id.get())
                .or_default()
                .push(format_uid(n.uid));
        }
    }
    addresses.retain(|_, uids| uids.len() > 1);
    let faults=result.faults.values().map(|f|json!({"uid":format_uid(f.uid),"disputed_node_id":f.node_id.get(),"reason":format!("{:?}",f.reason)})).collect::<Vec<_>>();
    let mut missing = Vec::new();
    let mut changed = Vec::new();
    for (uid, d) in &n.selected().config.nodes {
        let Some(found) = result.nodes.get(&crate::parse_uid(uid)?) else {
            missing.push(uid);
            continue;
        };
        let live = found.node_id.map(NodeId::get);
        if let Some(o) = &d.observed
            && o.node_id != live
        {
            changed.push(json!({"uid":uid,"last_seen":o.node_id,"live":live}));
        }
    }
    Ok(
        json!({"nodes":observations,"missing":missing,"address_changes":changed,"address_conflicts":addresses,"faults":faults}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdcan_sim::{SimulatedNode, SimulatedProfile};
    use pdcan_types::RequesterId;

    fn discovery(uid: NodeUid, id: Option<u8>) -> DiscoveryInfo {
        let mut node = SimulatedNode::new(
            SimulatedProfile::Backplane,
            uid,
            id.map(|n| NodeId::new(n).unwrap()),
        );
        let req = encode_commissioning(
            RequesterId::new(1).unwrap(),
            CommissioningMessage::Discover { nonce: 7 },
        )
        .unwrap();
        let reply = node.handle_frame(req.id(), req.payload())[0];
        let (_, CommissioningMessage::DiscoveryResponse { info, .. }) =
            decode_commissioning(reply.id(), reply.payload()).unwrap()
        else {
            unreachable!()
        };
        info
    }

    #[test]
    fn live_resolution_requires_one_commissioned_owner() {
        let a = crate::parse_uid("000000000000000000000001").unwrap();
        let b = crate::parse_uid("000000000000000000000002").unwrap();
        let mut found = BTreeMap::from([(a, discovery(a, Some(35)))]);
        assert_eq!(choose(&found, Some(a), None).unwrap(), 35);
        found.insert(b, discovery(b, Some(35)));
        assert!(choose(&found, Some(a), None).is_err());
        found.insert(a, discovery(a, None));
        assert!(choose(&found, Some(a), None).is_err());
        found.remove(&a);
        assert!(choose(&found, Some(a), None).is_err());
        assert_eq!(choose(&found, None, Some(NodeRole::Backplane)).unwrap(), 35);
    }

    #[test]
    fn rom_merges_into_its_live_parent_and_missed_samples_preserve_labels() {
        let uid = crate::parse_uid("000000000000000000000001").unwrap();
        let mut scan = BusScan::default();
        scan.nodes.insert(uid, discovery(uid, Some(32)));
        let rom = [0x28, 1, 2, 3, 4, 5, 6, 0x9e];
        scan.sensors
            .entry(32)
            .or_default()
            .insert(u64::from_le_bytes(rom));
        let mut cfg = Deployment::default();
        let at = Utc::now();
        scan.merge(&mut cfg, at).unwrap();
        let key = "280102030405069e";
        let probe = cfg
            .nodes
            .get_mut(&format_uid(uid))
            .unwrap()
            .onewire
            .get_mut(key)
            .unwrap();
        probe.alias = Some("intake".into());
        scan.sensors.clear();
        scan.merge(&mut cfg, Utc::now()).unwrap();
        assert_eq!(cfg.probe_rom("INTAKE").unwrap(), key);
        assert_eq!(
            cfg.nodes[&format_uid(uid)].onewire[key].last_seen_at,
            Some(at)
        );
    }
}
