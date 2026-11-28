//! A user-selected inventory for one CAN network. Addresses in observations are hints.
use crate::{
    error::{CliError, CliResult},
    format_uid, parse_uid,
};
use chrono::{DateTime, Utc};
use pdcan_types::NodeUid;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    str::FromStr,
};

pub type Nodes = BTreeMap<String, Device>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Deployment {
    #[schemars(range(min = 1, max = 1))]
    pub schema_version: u8,
    pub interface: String,
    pub nodes: Nodes,
}

impl Default for Deployment {
    fn default() -> Self {
        Self {
            schema_version: 1,
            interface: "can0".into(),
            nodes: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Device {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<Observed>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub onewire: BTreeMap<String, Probe>,
    /// Manual button survey keyed by physical slot. A normal scan preserves it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub slots: BTreeMap<String, Slot>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, tag = "state", rename_all = "snake_case")]
pub enum Slot {
    Unsurveyed,
    Empty {
        observed_unix_s: u64,
    },
    Occupied {
        carrier_uid: String,
        method: PlacementMethod,
        observed_unix_s: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlacementMethod {
    OperatorButton,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Observed {
    pub at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 254))]
    pub node_id: Option<u8>,
    pub role: Role,
    #[schemars(range(min = 1, max = 254))]
    pub hardware_revision: u8,
    pub firmware_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootloader_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_design_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 6))]
    pub slot: Option<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Backplane,
    Carrier,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<DateTime<Utc>>,
}

fn check_alias(alias: &str, seen: &mut BTreeSet<String>) -> CliResult<()> {
    if !alias
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        || !alias
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        || alias.eq_ignore_ascii_case("all")
        || parse_uid(alias).is_ok()
        || (alias.len() == 16 && alias.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(format!("invalid or reserved alias {alias:?}").into());
    }
    if !seen.insert(alias.to_ascii_lowercase()) {
        return Err(format!("duplicate alias {alias:?}").into());
    }
    Ok(())
}

impl Deployment {
    pub fn validate(&self) -> CliResult<()> {
        if self.schema_version != 1 {
            return Err(format!("unsupported deployment version {}", self.schema_version).into());
        }
        if self.interface.is_empty() || self.interface.contains(['/', '\0']) {
            return Err("invalid SocketCAN interface".into());
        }
        let mut aliases = BTreeSet::new();
        let mut assigned = BTreeSet::new();
        let mut observed_slots = BTreeSet::new();
        for (uid, device) in &self.nodes {
            if format_uid(parse_uid(uid)?) != *uid {
                return Err(format!("expected lowercase board UID {uid}").into());
            }
            if let Some(alias) = &device.alias {
                check_alias(alias, &mut aliases)?;
            }
            for (rom, probe) in &device.onewire {
                if rom.len() != 16
                    || !rom
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                {
                    return Err(format!("invalid 1-Wire ROM {rom} on {uid}").into());
                }
                if let Some(alias) = &probe.alias {
                    check_alias(alias, &mut aliases)?;
                }
            }
            if !device.slots.is_empty()
                && device
                    .observed
                    .as_ref()
                    .is_some_and(|o| o.role != Role::Backplane)
            {
                return Err(format!("carrier {uid} cannot contain slots").into());
            }
            for (n, s) in &device.slots {
                if !matches!(n.as_str(), "1" | "2" | "3" | "4" | "5" | "6") {
                    return Err(format!("invalid physical slot {n} on {uid}").into());
                }
                if let Slot::Occupied { carrier_uid, .. } = s
                    && (carrier_uid == uid
                        || !self.nodes.get(carrier_uid).is_some_and(|d| {
                            d.observed.as_ref().is_none_or(|o| o.role == Role::Carrier)
                        })
                        || !assigned.insert(carrier_uid))
                {
                    return Err(format!(
                        "invalid or duplicate carrier {carrier_uid} in slot {n} of {uid}"
                    )
                    .into());
                }
            }
            if let Some(o) = &device.observed {
                if o.node_id.is_some_and(|n| !(1..=254).contains(&n))
                    || !(1..=254).contains(&o.hardware_revision)
                {
                    return Err(
                        format!("invalid observed node ID or hardware revision on {uid}").into(),
                    );
                }
                match (&o.parent_uid, o.slot) {
                    (None, None) => {}
                    (Some(parent), Some(n @ 1..=6))
                        if o.role == Role::Carrier
                            && parent != uid
                            && self.nodes.get(parent).is_some_and(|d| {
                                d.observed
                                    .as_ref()
                                    .is_none_or(|v| v.role == Role::Backplane)
                            })
                            && observed_slots.insert((parent, n)) => {}
                    _ => return Err(format!("invalid or duplicate observed slot on {uid}").into()),
                }
            }
        }
        Ok(())
    }

    /// A probe ROM is stable even when the probe moves to a different parent.
    pub fn probe_rom(&self, target: &str) -> CliResult<String> {
        if target.len() == 16 && target.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(target.to_ascii_lowercase());
        }
        self.nodes
            .values()
            .flat_map(|d| &d.onewire)
            .find(|(_, p)| {
                p.alias
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(target))
            })
            .map(|(rom, _)| rom.clone())
            .ok_or_else(|| format!("unknown 1-Wire probe alias {target:?}").into())
    }

    pub fn uid(&self, target: &str) -> CliResult<NodeUid> {
        if let Some(raw) = target.strip_prefix("uid:") {
            return Ok(parse_uid(raw)?);
        }
        if let Ok(uid) = parse_uid(target) {
            return Ok(uid);
        }
        self.nodes
            .iter()
            .find(|(_, d)| {
                d.alias
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(target))
            })
            .map(|(uid, _)| parse_uid(uid))
            .transpose()?
            .ok_or_else(|| format!("unknown board alias {target:?}").into())
    }
}

#[derive(Clone, Debug)]
pub struct Selected {
    pub path: PathBuf,
    pub source: &'static str,
    pub config: Deployment,
    pub original: Option<String>,
}
pub fn artifact(e: impl std::fmt::Display) -> CliError {
    CliError::Artifact(e.to_string())
}

impl Selected {
    pub fn load(explicit: Option<&Path>, allow_create: bool) -> CliResult<Self> {
        let (path, source) =
            if let Some(p) = explicit {
                (p.to_owned(), "--config")
            } else if let Some(p) = env::var_os("PD_CAN_CONFIG").filter(|p| !p.is_empty()) {
                (p.into(), "PD_CAN_CONFIG")
            } else if let Some(p) = env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
            {
                (p.join("pdcan/config.yaml"), "XDG_CONFIG_HOME")
            } else {
                (
                    PathBuf::from(env::var_os("HOME").ok_or(
                        "cannot determine config directory: set --config or XDG_CONFIG_HOME",
                    )?)
                    .join(".config/pdcan/config.yaml"),
                    "HOME",
                )
            };
        Self::read(path, source, allow_create)
    }

    fn read(path: PathBuf, source: &'static str, allow_create: bool) -> CliResult<Self> {
        let original = match fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && (allow_create || matches!(source, "HOME" | "XDG_CONFIG_HOME")) =>
            {
                None
            }
            Err(e) => return Err(artifact(format!("{}: {e}", path.display()))),
        };
        let config = if let Some(text) = &original {
            // Reject duplicate mapping keys before serde constructs BTreeMaps.
            let value: serde_yaml_ng::Value = serde_yaml_ng::from_str(text)
                .map_err(|e| artifact(format!("{}: {e}", path.display())))?;
            serde_yaml_ng::from_value(value)
                .map_err(|e| artifact(format!("{}: {e}", path.display())))?
        } else {
            Deployment::default()
        };
        config
            .validate()
            .map_err(|e| artifact(format!("{}: {e}", path.display())))?;
        Ok(Self {
            path,
            source,
            config,
            original,
        })
    }

    pub fn save(&self, config: &Deployment) -> CliResult<()> {
        config.validate()?;
        let directory = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(directory).map_err(artifact)?;
        let dir = fs::File::open(directory).map_err(artifact)?;
        dir.lock().map_err(artifact)?;
        let latest = match fs::read_to_string(&self.path) {
            Ok(s) => Some(s),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(artifact(e)),
        };
        if latest != self.original {
            return Err(artifact(
                "Deployment changed during discovery; retry to merge the latest file.",
            ));
        }
        let mut text = generated_yaml(config)?;
        if let Some(original) = &self.original {
            let yaml = yaml_edit::YamlFile::from_str(original).map_err(artifact)?;
            let root = yaml
                .document()
                .and_then(|d| d.as_mapping())
                .ok_or("expected a deployment mapping")?;
            let before = serde_json::to_value(&self.config).map_err(artifact)?;
            let after = serde_json::to_value(config).map_err(artifact)?;
            patch_mapping(&root, &before, &after)?;
            text = yaml.to_string();
        }
        let value: serde_yaml_ng::Value = serde_yaml_ng::from_str(&text).map_err(artifact)?;
        if serde_yaml_ng::from_value::<Deployment>(value).map_err(artifact)? != *config {
            return Err(artifact(
                "YAML round-trip changed configuration; original file retained",
            ));
        }
        let mut tmp = tempfile::NamedTempFile::new_in(directory).map_err(artifact)?;
        tmp.write_all(text.as_bytes()).map_err(artifact)?;
        tmp.as_file().sync_all().map_err(artifact)?;
        tmp.persist(&self.path).map_err(artifact)?;
        dir.sync_all().map_err(artifact)
    }
}

// serde_yaml emits plain identifiers and timestamps which some YAML readers
// resolve as floats, integers or dates. Quote these values in generated YAML.
fn generated_yaml(value: &impl Serialize) -> CliResult<String> {
    use std::fmt::Write as _;
    let mut output = String::new();
    for line in serde_yaml_ng::to_string(value).map_err(artifact)?.lines() {
        let entry = line.trim_start();
        let prefix = &line[..line.len() - entry.len()];
        if let Some((key, remainder)) = entry.split_once(':') {
            let plain_key = key.trim_matches(['\'', '"']);
            let identity = matches!(plain_key.len(), 16 | 24)
                && plain_key.bytes().all(|b| b.is_ascii_hexdigit());
            let key = if identity {
                format!("'{plain_key}'")
            } else {
                key.to_owned()
            };
            let scalar = remainder.trim();
            if DateTime::parse_from_rfc3339(scalar).is_ok() {
                writeln!(output, "{prefix}{key}: '{scalar}'").unwrap();
            } else {
                writeln!(output, "{prefix}{key}:{remainder}").unwrap();
            }
        } else {
            writeln!(output, "{line}").unwrap();
        }
    }
    Ok(output)
}

fn patch_mapping(dst: &yaml_edit::Mapping, before: &Value, after: &Value) -> CliResult<()> {
    let prior = before.as_object().ok_or("expected prior mapping")?;
    let new = after.as_object().ok_or("expected new mapping")?;
    for k in prior.keys().filter(|k| !new.contains_key(*k)) {
        dst.remove(k.as_str());
    }
    for (k, v) in new {
        if prior.get(k) == Some(v) {
            continue;
        }
        // Preserve the original scalar style for lookups. Numeric-looking UIDs
        // and integer physical slot keys can otherwise resolve differently.
        // Work on the actual entry. Two plain UIDs containing "e" may compare
        // equal as YAML floating-point scalars in the editor's keyed lookup.
        let existing = dst
            .iter()
            .find(|(key, _)| key.to_string().trim().trim_matches(['\'', '"']) == k);
        if let Some(old) = prior.get(k).filter(|o| o.is_object() && v.is_object())
            && let Some((_, value)) = &existing
            && let Some(child) = value.as_mapping()
        {
            patch_mapping(child, old, v)?;
            continue;
        }
        let scalar = generated_yaml(&BTreeMap::from([("value", v)]))?;
        let document = yaml_edit::Document::from_str(&scalar).map_err(artifact)?;
        let replacement = document
            .as_mapping()
            .unwrap()
            .get("value")
            .ok_or("missing generated YAML value")?;
        if let Some((key, _)) = existing {
            dst.set(key, replacement);
        } else if matches!(k.len(), 16 | 24) && k.bytes().all(|b| b.is_ascii_hexdigit()) {
            let key = yaml_edit::Document::from_str(&format!("'{k}': null"))
                .map_err(artifact)?
                .as_mapping()
                .unwrap()
                .keys()
                .next()
                .unwrap();
            dst.set(key, replacement);
        } else {
            dst.set(k.as_str(), replacement);
        }
    }
    Ok(())
}

pub fn schema() -> Value {
    let mut schema = serde_json::to_value(schemars::schema_for!(Deployment)).unwrap();
    schema["properties"]["nodes"]["propertyNames"] = json!({"pattern":"^[0-9a-f]{24}$"});
    schema["$defs"]["Device"]["properties"]["onewire"]["propertyNames"] =
        json!({"pattern":"^[0-9a-f]{16}$"});
    schema["$defs"]["Device"]["properties"]["slots"]["propertyNames"] =
        json!({"pattern":"^[1-6]$"});
    schema
}

#[cfg(test)]
mod tests {
    use super::*;
    const UID: &str = "000000000000000000000001";
    const P: &str = "510028000e50425551333020";
    #[test]
    fn merge_preserves_comments_aliases_and_concurrent_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mini.yaml");
        let original = format!(
            "# operator notes\nschema_version: 1\ninterface: can0\nnodes:\n  '{P}':\n    alias: top-left  # physical label\n    onewire:\n      '280102030405069e':\n        alias: intake\n"
        );
        fs::write(&path, &original).unwrap();
        let file = Selected::read(path.clone(), "--config", false).unwrap();
        let mut updated = file.config.clone();
        let obs = Observed {
            at: Utc::now(),
            node_id: Some(32),
            role: Role::Backplane,
            hardware_revision: 1,
            firmware_version: "0.1.4+abcde123".into(),
            bootloader_version: None,
            hardware_design_commit: None,
            parent_uid: None,
            slot: None,
        };
        updated.nodes.get_mut(P).unwrap().observed = Some(obs);
        updated.nodes.entry(UID.into()).or_default().alias = Some("carrier-left".into());
        updated
            .nodes
            .get_mut(P)
            .unwrap()
            .onewire
            .get_mut("280102030405069e")
            .unwrap()
            .last_seen_at = Some(Utc::now());
        file.save(&updated).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        for retained in ["# operator notes", "# physical label", "intake", "top-left"] {
            assert!(text.contains(retained));
        }
        assert_eq!(
            Selected::read(path.clone(), "--config", false)
                .unwrap()
                .config,
            updated
        );
        assert!(file.save(&updated).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), text);
    }
    #[test]
    fn refresh_updates_timestamps_and_adds_volatile_route() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deployment.yaml");
        fs::write(
            &path,
            "interface: rack-rehearsal
nodes:
  510028000e50425551333020:
    alias: bench-backplane
    observed:
      at: '2026-11-28T20:26:27.929985025Z'
      bootloader_version: 0.1.0
      firmware_version: 0.1.0
      hardware_revision: 254
      node_id: 32
      role: backplane
  520002000e50425551333020:
    alias: bench-carrier
    observed:
      at: '2026-11-28T20:26:27.929985025Z'
      bootloader_version: 0.1.0
      firmware_version: 0.1.0
      hardware_revision: 254
      role: carrier
schema_version: 1
",
        )
        .unwrap();
        let file = Selected::read(path, "--config", false).unwrap();
        let mut config = file.config.clone();
        for device in config.nodes.values_mut() {
            device.observed.as_mut().unwrap().at = Utc::now();
        }
        config
            .nodes
            .get_mut("520002000e50425551333020")
            .unwrap()
            .observed
            .as_mut()
            .unwrap()
            .node_id = Some(17);
        file.save(&config).unwrap();
    }
    #[test]
    fn duplicate_keys_and_aliases_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.yaml");
        fs::write(
            &path,
            format!(
                "schema_version: 1\ninterface: can0\nnodes:\n  '{UID}': {{}}\n  '{UID}': {{}}\n"
            ),
        )
        .unwrap();
        assert!(Selected::read(path, "--config", false).is_err());
        let mut c = Deployment::default();
        for id in [UID, P] {
            c.nodes.entry(id.into()).or_default().alias = Some("test".into());
        }
        assert!(c.validate().is_err());
        c.nodes.get_mut(P).unwrap().alias = Some("all".into());
        assert!(c.validate().is_err());
        c.nodes.get_mut(P).unwrap().alias = Some("other".into());
        assert!(c.validate().is_ok());
        assert_eq!(format_uid(c.uid("OTHER").unwrap()), P);
        assert_eq!(format_uid(c.uid(&format!("uid:{UID}")).unwrap()), UID);
    }
}
