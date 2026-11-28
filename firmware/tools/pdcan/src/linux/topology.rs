//! Operator-declared rack placement; the CAN side only discovers nodes and listens.
use super::{discover, open, parse_options, protocol_frame, read_until};
use crate::{
    cli::NetworkArgs,
    deployment::{Deployment, PlacementMethod, Slot},
    error::{CliError, CliResult},
    format_uid, parse_uid,
};
use pdcan_types::{HardwareRevision, NodeRole};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, BufRead, Write},
    path::Path,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const SLOTS: u8 = 6;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscoverySnapshot {
    observed_unix_s: u64,
    carrier_uids: Vec<String>,
    backplane_uids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    schema_version: u8,
    last_scan: DiscoverySnapshot,
    // Keyed by immutable backplane UID and the physical, one-based slot.
    backplanes: BTreeMap<String, BTreeMap<u8, Slot>>,
}

impl Default for Inventory {
    fn default() -> Self {
        Self {
            schema_version: 1,
            last_scan: DiscoverySnapshot::default(),
            backplanes: BTreeMap::new(),
        }
    }
}

impl Inventory {
    fn validate(&self) -> CliResult<()> {
        if self.schema_version != 1 {
            return Err("unsupported inventory schema version".into());
        }
        let mut carriers = BTreeSet::new();
        for (parent, slots) in &self.backplanes {
            canonical_uid(parent)?;
            if !slots.keys().copied().eq(1..=SLOTS) {
                return Err(format!("expected physical slots 1–6 on {parent}").into());
            }
            for slot in slots.values() {
                if let Slot::Occupied { carrier_uid, .. } = slot {
                    canonical_uid(carrier_uid)?;
                    if self.backplanes.contains_key(carrier_uid) || !carriers.insert(carrier_uid) {
                        return Err(
                            format!("duplicate hardware UID in inventory: {carrier_uid}").into(),
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn location(&self, uid: &str) -> Option<(String, u8)> {
        self.backplanes.iter().find_map(|(p, slots)| {
            slots.iter().find_map(|(&n, s)| {
                matches!(s, Slot::Occupied {carrier_uid,..} if carrier_uid == uid)
                    .then(|| (p.clone(), n))
            })
        })
    }

    fn place(&mut self, parent: &str, slot: u8, carrier: &str, time: u64) {
        if let Some((old, n)) = self.location(carrier) {
            // Moving a UID reveals nothing about what now occupies its previous slot.
            self.backplanes
                .get_mut(&old)
                .unwrap()
                .insert(n, Slot::Unsurveyed);
        }
        self.backplanes.get_mut(parent).unwrap().insert(
            slot,
            Slot::Occupied {
                carrier_uid: carrier.to_owned(),
                method: PlacementMethod::OperatorButton,
                observed_unix_s: time,
            },
        );
    }
}

fn canonical_uid(s: &str) -> CliResult<()> {
    if format_uid(parse_uid(s)?) != s {
        return Err(format!("expected lowercase hardware UID: {s}").into());
    }
    Ok(())
}

fn artifact(e: impl std::fmt::Display) -> CliError {
    CliError::Artifact(e.to_string())
}

fn existing(path: &Path) -> CliResult<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(artifact(format!("{}: {e}", path.display()))),
    }
}

fn save(path: &Path, original: Option<&[u8]>, inv: &Inventory) -> CliResult<()> {
    inv.validate()?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir_file = fs::File::open(dir).map_err(artifact)?;
    dir_file.lock().map_err(artifact)?;
    if existing(path)?.as_deref() != original {
        return Err(artifact(
            "Inventory changed during survey. Original file preserved.",
        ));
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(artifact)?;
    // Some YAML readers interpret a digit-only UID, or one containing 'e',
    // as a number. Quote plain UID scalars in keys, sequences and fields.
    let yaml = serde_yaml_ng::to_string(inv).map_err(artifact)?;
    for line in yaml.lines() {
        let token = line
            .split_ascii_whitespace()
            .last()
            .unwrap_or("")
            .trim_end_matches(':');
        if token.len() == 24 && token.bytes().all(|c| c.is_ascii_hexdigit()) {
            writeln!(tmp, "{}", line.replacen(token, &format!("'{token}'"), 1))
                .map_err(artifact)?;
        } else {
            writeln!(tmp, "{line}").map_err(artifact)?;
        }
    }
    tmp.flush().map_err(artifact)?;
    tmp.as_file().sync_all().map_err(artifact)?;
    tmp.persist(path).map_err(artifact)?;
    dir_file.sync_all().map_err(artifact)
}

fn keyboard() -> Receiver<io::Result<String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

fn line(input: &Receiver<io::Result<String>>) -> CliResult<String> {
    input
        .recv()
        .map_err(|_| artifact("Input closed before save."))?
        .map_err(artifact)
}

fn confirm(input: &Receiver<io::Result<String>>, prompt: &str) -> CliResult<bool> {
    eprintln!("{prompt} [y/N]");
    Ok(matches!(
        line(input)?.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn describe(slot: &Slot) -> &str {
    match slot {
        Slot::Unsurveyed => "unsurveyed",
        Slot::Empty { .. } => "empty",
        Slot::Occupied { carrier_uid, .. } => carrier_uid,
    }
}

fn survey(
    opts: &super::Options,
    inventory: &mut Inventory,
    selected: &[String],
    carriers: &BTreeMap<String, Option<u8>>,
    input: &Receiver<io::Result<String>>,
) -> CliResult<()> {
    'survey: for parent in selected {
        inventory
            .backplanes
            .entry(parent.clone())
            .or_insert_with(|| (1..=SLOTS).map(|n| (n, Slot::Unsurveyed)).collect());
        let mut history = Vec::new();
        let mut n = 1;
        'slot: while n <= SLOTS {
            // New socket for every prompt. Frames queued during confirmations and previous slots cannot place a carrier here.
            let socket = open(opts)?;
            eprintln!(
                "Backplane {parent} · slot {n} [{}]",
                describe(&inventory.backplanes[parent][&n])
            );
            let before = inventory.clone();
            loop {
                match input.try_recv() {
                    Ok(key) => match key.map_err(artifact)?.trim().to_ascii_lowercase().as_str() {
                        "s" | "skip" => break,
                        "e" | "empty" => {
                            inventory.backplanes.get_mut(parent).unwrap().insert(
                                n,
                                Slot::Empty {
                                    observed_unix_s: now(),
                                },
                            );
                            break;
                        }
                        "finish" => break 'survey,
                        "quit" | "q" => return Err("Survey cancelled before saving.".into()),
                        "undo" => {
                            if let Some(previous) = history.pop() {
                                *inventory = previous;
                                n -= 1;
                            } else {
                                eprintln!("At the first slot of this backplane.");
                            }
                            continue 'slot;
                        }
                        _ => {
                            eprintln!("Use e, s, undo, finish, quit, or press a carrier button.");
                            continue;
                        }
                    },
                    Err(TryRecvError::Disconnected) => {
                        return Err("Input closed before save.".into());
                    }
                    Err(TryRecvError::Empty) => {}
                }
                let Some(frame) = read_until(
                    &socket,
                    Instant::now() + Duration::from_millis(80),
                    &opts.interface,
                )?
                else {
                    continue;
                };
                let Some((id, data)) = protocol_frame(&frame) else {
                    continue;
                };
                let Ok((node, uid)) = pdcan_protocol::decode_button_press(id, data) else {
                    continue;
                };
                let uid = format_uid(uid);
                if carriers.get(&uid) != Some(&node) {
                    eprintln!("Ignoring button from {uid} whose address did not match this scan.");
                    continue;
                }
                if let Some((p, i)) = inventory.location(&uid) {
                    eprintln!("Carrier {uid} was previously recorded on {p} in slot {i}.");
                }
                if let Slot::Occupied { carrier_uid, .. } = &inventory.backplanes[parent][&n]
                    && carrier_uid != &uid
                {
                    eprintln!("This would replace carrier {carrier_uid} in slot {n}.");
                }
                if confirm(input, &format!("Record {uid} in slot {n} on {parent}?"))? {
                    inventory.place(parent, n, &uid, now());
                    break;
                }
                eprintln!("Waiting for a new button press or keyboard command.");
                continue 'slot;
            }
            history.push(before);
            n += 1;
        }
    }
    Ok(())
}

impl Inventory {
    fn from_deployment(cfg: &Deployment) -> Self {
        let backplanes = cfg
            .nodes
            .iter()
            .filter(|(_, node)| !node.slots.is_empty())
            .map(|(uid, node)| {
                let slots = (1..=SLOTS)
                    .map(|n| {
                        (
                            n,
                            node.slots
                                .get(&n.to_string())
                                .cloned()
                                .unwrap_or(Slot::Unsurveyed),
                        )
                    })
                    .collect();
                (uid.clone(), slots)
            })
            .collect();
        Self {
            backplanes,
            ..Self::default()
        }
    }
    fn merge_into(self, cfg: &mut Deployment) {
        for id in self
            .last_scan
            .carrier_uids
            .iter()
            .chain(&self.last_scan.backplane_uids)
        {
            cfg.nodes.entry(id.clone()).or_default();
        }
        for (parent, slots) in self.backplanes {
            for slot in slots.values() {
                if let Slot::Occupied { carrier_uid, .. } = slot {
                    cfg.nodes.entry(carrier_uid.clone()).or_default();
                }
            }
            cfg.nodes.entry(parent).or_default().slots =
                slots.into_iter().map(|(n, s)| (n.to_string(), s)).collect();
        }
    }
}

pub(crate) fn import(network: &NetworkArgs, path: &Path) -> CliResult<()> {
    let selected = network.selected();
    let mut cfg = selected.config.clone();
    let inv: Inventory =
        serde_yaml_ng::from_slice(&fs::read(path).map_err(artifact)?).map_err(artifact)?;
    inv.validate()?;
    if inv
        .backplanes
        .keys()
        .any(|uid| cfg.nodes.get(uid).is_some_and(|n| !n.slots.is_empty()))
    {
        return Err("deployment already contains a slot survey for an imported backplane".into());
    }
    inv.merge_into(&mut cfg);
    selected.save(&cfg)
}

pub(crate) fn build(network: &NetworkArgs, output: Option<&Path>) -> CliResult<()> {
    let selected = network.selected();
    let path = output.unwrap_or(&selected.path);
    let original = if output.is_some() {
        existing(path)?
    } else {
        None
    };
    let mut cfg = selected.config.clone();
    if output.is_none() && selected.original.is_some() && network.interface != cfg.interface {
        return Err("deployment interface differs from survey interface".into());
    }
    cfg.interface.clone_from(&network.interface);
    let mut inventory = match (output, &original) {
        (Some(_), Some(bytes)) => serde_yaml_ng::from_slice(bytes).map_err(artifact)?,
        (Some(_), None) => Inventory::default(),
        (None, _) => Inventory::from_deployment(&cfg),
    };
    inventory.validate()?;
    let mut args = Vec::new();
    network.append_to(&mut args);
    let (opts, _) = parse_options(&args)?;
    let nodes = discover(&opts, None)?;
    let mut parents = Vec::new();
    let mut carriers = BTreeMap::new();
    let at = chrono::Utc::now();
    for (uid, info) in nodes {
        let uid = format_uid(uid);
        let device = cfg.nodes.entry(uid.clone()).or_default();
        let mut obs = super::inventory::BusScan::observed(&info, at, None);
        if let Some(previous) = &device.observed {
            obs.parent_uid.clone_from(&previous.parent_uid);
            obs.slot = previous.slot;
        }
        device.observed = Some(obs);
        let desc = info.node_info.descriptor;
        eprintln!(
            "Discovered {:?} {uid}, node {:?}",
            desc.role,
            info.node_id.map(pdcan_types::NodeId::get)
        );
        match desc.role {
            NodeRole::Backplane if desc.hardware_revision == HardwareRevision::REV_A => {
                parents.push(uid);
            }
            NodeRole::Carrier => {
                carriers.insert(uid, info.node_id.map(pdcan_types::NodeId::get));
            }
            NodeRole::Backplane => eprintln!("No slot layout for this hardware revision."),
        }
    }
    if parents.is_empty() {
        return Err("No supported Rev A backplane discovered.".into());
    }
    inventory.last_scan = DiscoverySnapshot {
        observed_unix_s: now(),
        carrier_uids: carriers.keys().cloned().collect(),
        backplane_uids: parents.clone(),
    };
    let input = keyboard();
    let mut surveyed = parents.clone();
    if parents.len() > 1 {
        eprintln!("Enter the backplane UID to survey, or 'all' for the listed order.");
        let choice = line(&input)?.trim().to_ascii_lowercase();
        if choice != "all" {
            if !parents.contains(&choice) {
                return Err("Unknown backplane UID.".into());
            }
            surveyed = vec![choice];
        }
    }
    eprintln!(
        "Press the carrier button, or type e (empty), s (skip), undo, finish, or quit. A skip keeps the previous observation."
    );
    survey(&opts, &mut inventory, &surveyed, &carriers, &input)?;
    summarize(&inventory, &carriers);
    if !confirm(&input, &format!("Save inventory to {}?", path.display()))? {
        eprintln!("Survey discarded.");
        return Ok(());
    }
    if output.is_some() {
        save(path, original.as_deref(), &inventory)?;
    } else {
        inventory.clone().merge_into(&mut cfg);
        selected.save(&cfg)?;
    }
    if network.json {
        println!("{}", serde_json::to_string(&inventory).map_err(artifact)?);
    }
    eprintln!("Saved {}", path.display());
    Ok(())
}

fn summarize(inventory: &Inventory, carriers: &BTreeMap<String, Option<u8>>) {
    for (p, slots) in &inventory.backplanes {
        eprintln!("Backplane {p}");
        for (slot, record) in slots {
            eprintln!("  slot {slot}: {}", describe(record));
        }
    }
    for carrier in carriers
        .keys()
        .filter(|uid| inventory.location(uid).is_none())
    {
        eprintln!("Discovered and unplaced: {carrier}");
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    const P: &str = "510028000e50425551333020";
    const C: &str = "520002000e50425551333020";

    #[test]
    fn moving_a_uid_removes_old_claim_and_preserves_other_observations() {
        let mut inv = Inventory::default();
        let mut slots: BTreeMap<_, _> = (1..=6).map(|i| (i, Slot::Unsurveyed)).collect();
        slots.insert(
            1,
            Slot::Empty {
                observed_unix_s: 10,
            },
        );
        inv.backplanes.insert(P.into(), slots);
        inv.place(P, 6, C, 20);
        inv.place(P, 2, C, 30);
        assert_eq!(inv.location(C), Some((P.into(), 2)));
        assert_eq!(inv.backplanes[P][&6], Slot::Unsurveyed);
        assert_eq!(
            inv.backplanes[P][&1],
            Slot::Empty {
                observed_unix_s: 10
            }
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rack.yaml");
        save(&path, None, &inv).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert!(
            std::str::from_utf8(&bytes)
                .unwrap()
                .contains(&format!("'{C}'"))
        );
        assert_eq!(serde_yaml_ng::from_slice::<Inventory>(&bytes).unwrap(), inv);
        assert!(save(&path, None, &Inventory::default()).is_err());
        assert_eq!(fs::read(path).unwrap(), bytes);
        let duplicate = inv.backplanes[P][&2].clone();
        inv.backplanes.get_mut(P).unwrap().insert(3, duplicate);
        assert!(inv.validate().is_err());
    }
}
