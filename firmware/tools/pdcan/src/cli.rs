use std::path::PathBuf;

use crate::deployment::Selected;
use clap::{ArgGroup, Args, Parser, Subcommand};
use clap_schema::{CliSchema, CommandSchema, schema_handler};

use super::{
    decode_id_command,
    error::{CliError, CliResult},
    inspect_bundle, run_network,
};

/// Control and inspect Generation-2 PDCAN nodes.
#[derive(Debug, Parser, CliSchema)]
#[command(name = "pdcan", version = option_env!("PDCAN_RELEASE_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")), about)]
pub struct Cli {
    #[command(flatten)]
    pub network: NetworkArgs,

    #[command(subcommand)]
    pub command: Commands,
}

impl Cli {
    pub fn run(mut self, matches: &clap::ArgMatches) -> CliResult<()> {
        if !matches!(
            &self.command,
            Commands::Schema(_)
                | Commands::DecodeId(_)
                | Commands::HardwareMap(HardwareMapArgs { node: None })
                | Commands::Firmware(FirmwareArgs {
                    command: FirmwareCommands::Inspect(_)
                })
                | Commands::Config(ConfigArgs {
                    command: ConfigAction::Schema(_)
                })
        ) {
            let create = matches!(
                &self.command,
                Commands::Scan(ScanArgs { save: true, .. }) | Commands::Topology(_)
            );
            let selected = Selected::load(self.network.config.as_deref(), create)?;
            if matches.value_source("interface") != Some(clap::parser::ValueSource::CommandLine) {
                self.network
                    .interface
                    .clone_from(&selected.config.interface);
            }
            for field in [
                "interface",
                "requester",
                "request_id",
                "timeout_ms",
                "retries",
                "json",
            ] {
                if matches.value_source(field) == Some(clap::parser::ValueSource::CommandLine) {
                    self.network.explicit.insert(field.to_owned());
                }
            }
            self.network.deployment = Some(selected);
        }
        self.command.run(&self.network)
    }
}

/// Options shared by commands that talk to the CAN bus.
#[derive(Clone, Debug, Args)]
pub struct NetworkArgs {
    /// Select one host deployment (overrides `PD_CAN_CONFIG` and the XDG default).
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,
    #[arg(skip)]
    pub(crate) deployment: Option<Selected>,
    #[arg(skip)]
    pub(crate) explicit: std::collections::BTreeSet<String>,
    #[arg(skip)]
    pub(crate) diag_node: Option<u8>,
    /// Linux `SocketCAN` interface.
    #[arg(long, short = 'i', default_value = "can0", global = true)]
    pub interface: String,

    /// PDCAN requester ID (1 through 15).
    #[arg(long, default_value_t = 15, value_parser = clap::value_parser!(u8).range(1..=15), global = true)]
    pub requester: u8,

    /// Explicit 64-bit decimal or 0x-prefixed request ID.
    #[arg(long, global = true)]
    pub request_id: Option<String>,

    /// Per-attempt receive timeout.
    #[arg(long, default_value_t = 500, value_parser = clap::value_parser!(u64).range(1..=60_000), global = true)]
    pub timeout_ms: u64,

    /// Number of retransmissions after the initial attempt.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(0..=10), global = true)]
    pub retries: u8,

    /// Emit stable machine-readable output where supported.
    #[arg(long, global = true)]
    pub json: bool,
}

impl NetworkArgs {
    pub(super) fn append_to(&self, arguments: &mut Vec<String>) {
        if let Some(node) = self.diag_node {
            arguments.extend(["--diag-target".into(), node.to_string()]);
        }
        arguments.extend(["--interface".into(), self.interface.clone()]);
        arguments.extend(["--requester".into(), self.requester.to_string()]);
        arguments.extend(["--timeout-ms".into(), self.timeout_ms.to_string()]);
        arguments.extend(["--retries".into(), self.retries.to_string()]);
        if let Some(request_id) = &self.request_id {
            arguments.extend(["--request-id".into(), request_id.clone()]);
        }
        if self.json {
            arguments.push("--json".into());
        }
    }

    pub(crate) fn selected(&self) -> &Selected {
        self.deployment
            .as_ref()
            .expect("deployment loaded during CLI startup")
    }

    fn uid(&self, target: &str) -> CliResult<String> {
        Ok(crate::format_uid(self.selected().config.uid(target)?))
    }

    fn route(&self, target: &str) -> CliResult<String> {
        if target.bytes().all(|b| b.is_ascii_digit()) && target.len() != 24 {
            return Ok(crate::parse_node(target)?.get().to_string());
        }
        let uid = self.selected().config.uid(target)?;
        #[cfg(target_os = "linux")]
        {
            Ok(crate::linux::inventory::resolve(self, Some(uid), None)?.to_string())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = uid;
            Err("live UID resolution requires Linux SocketCAN".into())
        }
    }
    pub(super) fn execute(&self, mut arguments: Vec<String>) -> CliResult<()> {
        self.append_to(&mut arguments);
        run_network(&arguments)
    }
}

#[derive(Debug, Subcommand, CommandSchema)]
pub enum Commands {
    /// Inspect the selected deployment file and its schema.
    Config(ConfigArgs),
    /// Show effective configuration and where each value came from.
    Doctor(DoctorArgs),
    /// Control one diagnostic carrier on an isolated bench CAN bus.
    Diag(DiagArgs),
    /// Passively monitor CAN traffic as decoded text or raw and decoded JSON Lines.
    Monitor(MonitorArgs),
    /// Decode one 29-bit PDCAN identifier without accessing CAN.
    DecodeId(DecodeIdArgs),
    /// Show known GPIO and connector maps, or look up one node by its discovered hardware identity.
    HardwareMap(HardwareMapArgs),
    /// Discover commissioned and uncommissioned nodes.
    Scan(ScanArgs),
    /// Discover one commissioned node and print its identity.
    Info(InfoArgs),
    /// Survey physical carrier placement and export a host-owned inventory.
    Topology(TopologyArgs),
    /// Wait for a carrier button press and print its hardware UID.
    ListenButton(ListenButtonArgs),
    /// Ask a physical node to display its identify LED pattern.
    Identify(IdentifyArgs),
    /// Assign a temporary CAN node ID to a standalone carrier UID or alias.
    Assign(AssignArgs),
    /// Release the temporary CAN node ID for a UID or alias.
    ClearNode(ClearNodeArgs),
    /// Request live state, board descriptor and versions. Use info or scan for the MCU UID.
    Status(StatusArgs),
    /// Change a carrier's persisted output and optional USB-PD policy.
    SetPolicy(SetPolicyArgs),
    /// Set one backplane fan's persisted duty cycle.
    SetFan(SetFanArgs),
    /// Attach descriptive backplane UID/slot metadata to a carrier.
    Bind(BindArgs),
    /// Clear a carrier's descriptive slot binding.
    ClearBinding(ClearBindingArgs),
    /// Latch a safe emergency response on one node or every node.
    EmergencyDisable(EmergencyArgs),
    /// Clear a node's emergency latch after the cause is resolved.
    AcknowledgeResolved(AcknowledgeArgs),
    /// Inspect, stage, activate, or abort application firmware updates.
    Firmware(FirmwareArgs),
    /// Emit the machine-readable `clap_schema` command contract as JSON.
    Schema(SchemaArgs),
}

impl Commands {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        match self {
            Self::Config(args) => args.run(network),
            Self::Doctor(args) => args.run(network),
            Self::Diag(args) => args.run(network),
            Self::Monitor(args) => args.run(network),
            Self::DecodeId(args) => args.run(network),
            Self::HardwareMap(args) => args.run(network),
            Self::Topology(args) => args.run(network),
            Self::ListenButton(args) => args.run(network),
            Self::Scan(args) => args.run(network),
            Self::Info(args) => args.run(network),
            Self::Identify(args) => args.run(network),
            Self::Assign(args) => args.run(network),
            Self::ClearNode(args) => args.run(network),
            Self::Status(args) => args.run(network),
            Self::SetPolicy(args) => args.run(network),
            Self::SetFan(args) => args.run(network),
            Self::Bind(args) => args.run(network),
            Self::ClearBinding(args) => args.run(network),
            Self::EmergencyDisable(args) => args.run(network),
            Self::AcknowledgeResolved(args) => args.run(network),
            Self::Firmware(args) => args.run(network),
            Self::Schema(args) => args.run(network),
        }
    }
}

#[derive(Debug, Args, CommandSchema)]
pub struct ConfigArgs {
    #[command(subcommand)]
    command: ConfigAction,
}
#[derive(Debug, Subcommand, CommandSchema)]
enum ConfigAction {
    /// Print the JSON Schema for a deployment YAML file.
    Schema(ConfigSchema),
    /// Validate the selected file offline, including unique aliases and slot references.
    Validate(ConfigValidate),
}
impl ConfigArgs {
    fn run(self, n: &NetworkArgs) -> CliResult<()> {
        match self.command {
            ConfigAction::Schema(a) => a.run(n),
            ConfigAction::Validate(a) => a.run(n),
        }
    }
}
#[derive(Debug, Args)]
struct ConfigSchema {}
#[schema_handler(run)]
impl ConfigSchema {
    #[allow(clippy::unused_self)]
    fn run(self, _: &NetworkArgs) -> CliResult<()> {
        println!(
            "{}",
            serde_json::to_string_pretty(&crate::deployment::schema())
                .map_err(crate::deployment::artifact)?
        );
        Ok(())
    }
}
#[derive(Debug, Args)]
struct ConfigValidate {}
#[schema_handler(run)]
impl ConfigValidate {
    #[allow(clippy::unused_self)]
    fn run(self, n: &NetworkArgs) -> CliResult<()> {
        let s = n.selected();
        if s.original.is_none() {
            return Err(format!("deployment file does not exist: {}", s.path.display()).into());
        }
        if n.json {
            println!("{}", serde_json::json!({"valid":true,"path":s.path}));
        } else {
            println!("Valid deployment {}", s.path.display());
        }
        Ok(())
    }
}
#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Compare saved observations with nodes responding on the selected CAN interface.
    #[arg(long)]
    live: bool,
}
#[schema_handler(run)]
impl DoctorArgs {
    fn run(self, n: &NetworkArgs) -> CliResult<()> {
        let s = n.selected();
        let mut report = serde_json::json!({"config":{"path":s.path,"source":s.source,"present":s.original.is_some()},"deployment":s.config,"options":{}});
        for (key, v) in [
            ("interface", serde_json::json!(n.interface)),
            ("requester", n.requester.into()),
            ("request_id", serde_json::json!(n.request_id)),
            ("timeout_ms", n.timeout_ms.into()),
            ("retries", n.retries.into()),
            ("json", n.json.into()),
        ] {
            let source = if n.explicit.contains(key) {
                "command line"
            } else if key == "interface" && s.original.is_some() {
                "deployment file"
            } else {
                "built-in default"
            };
            report["options"][key] = serde_json::json!({"value":v,"source":source});
        }
        if self.live {
            #[cfg(target_os = "linux")]
            {
                report["live"] = crate::linux::inventory::doctor(n)?;
            }
            #[cfg(not(target_os = "linux"))]
            {
                return Err("live doctor requires Linux SocketCAN".into());
            }
        }
        if n.json {
            println!("{report}");
        } else {
            println!(
                "{}",
                serde_yaml_ng::to_string(&report).map_err(crate::deployment::artifact)?
            );
        }
        Ok(())
    }
}

#[derive(Debug, Args)]
pub struct MonitorArgs {
    /// Output format. JSONL includes raw classic and FD frames even when decoding is unavailable.
    #[arg(long, value_parser = ["text", "jsonl"], default_value = "text")]
    format: String,
    /// Show only one 1-Wire probe, selected by alias or family-first hexadecimal ROM.
    #[arg(long)]
    sensor: Option<String>,
    /// Stop after this many displayed frames.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    count: Option<u64>,
}

#[schema_handler(run)]
impl MonitorArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        let mut arguments = vec!["monitor".into(), "--format".into(), self.format];
        if let Some(sensor) = self.sensor {
            arguments.extend([
                "--sensor".into(),
                network.selected().config.probe_rom(&sensor)?,
            ]);
        }
        if let Some(count) = self.count {
            arguments.extend(["--count".into(), count.to_string()]);
        }
        network.execute(arguments)
    }
}

#[derive(Debug, Args)]
pub struct DecodeIdArgs {
    /// Decimal or 0x-prefixed 29-bit identifier.
    id: String,
}

#[schema_handler(run)]
impl DecodeIdArgs {
    fn run(self, _network: &NetworkArgs) -> CliResult<()> {
        decode_id_command(&[self.id])
    }
}

#[derive(Debug, Args)]
pub struct HardwareMapArgs {
    /// Optional live node ID. Omit to list known board variants offline.
    node: Option<String>,
}

#[schema_handler(run)]
impl HardwareMapArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        if let Some(node) = self.node {
            network.execute(vec!["hardware-map".into(), network.route(&node)?])
        } else {
            for board in pdcan_types::hardware::BOARDS {
                crate::print_hardware_map(board, network.json, None);
            }
            Ok(())
        }
    }
}

#[derive(Debug, Args, CommandSchema)]
pub struct TopologyArgs {
    #[command(subcommand)]
    command: TopologyCommand,
}

#[derive(Debug, Subcommand, CommandSchema)]
enum TopologyCommand {
    /// Walk physical slots with carrier button presses, empty declarations and skips.
    Build(TopologyBuild),
    /// Import an existing standalone rack.yaml button survey into the selected deployment.
    Import(TopologyImport),
}

impl TopologyArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        match self.command {
            TopologyCommand::Build(args) => args.run(network),
            TopologyCommand::Import(args) => args.run(network),
        }
    }
}

#[derive(Debug, Args)]
struct TopologyBuild {
    /// YAML inventory to create or resurvey.
    #[arg(long)]
    output: Option<PathBuf>,
}

#[schema_handler(run)]
impl TopologyBuild {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        #[cfg(target_os = "linux")]
        {
            crate::linux::topology::build(network, self.output.as_deref())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (network, self);
            Err("topology discovery requires Linux SocketCAN".into())
        }
    }
}

#[derive(Debug, Args)]
struct TopologyImport {
    inventory: PathBuf,
}
#[schema_handler(run)]
impl TopologyImport {
    fn run(self, n: &NetworkArgs) -> CliResult<()> {
        #[cfg(target_os = "linux")]
        {
            crate::linux::topology::import(n, &self.inventory)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (self, n);
            Err("topology import requires Linux".into())
        }
    }
}

#[derive(Debug, Args)]
pub struct ListenButtonArgs {}
#[schema_handler(run)]
impl ListenButtonArgs {
    #[expect(
        clippy::unused_self,
        reason = "clap-schema requires an instance command handler"
    )]
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec!["listen-button".into()])
    }
}

#[derive(Debug, Args)]
pub struct ScanArgs {
    /// Merge observed boards and 1-Wire probes into the selected deployment.
    #[arg(long)]
    save: bool,
    /// Additional passive sensor/placement observation window for a saved scan, milliseconds.
    #[arg(long, requires="save",value_parser=clap::value_parser!(u64).range(1..=60000))]
    observe_ms: Option<u64>,
}

#[schema_handler(run)]
impl ScanArgs {
    #[allow(clippy::unused_self)]
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        if self.save {
            #[cfg(target_os = "linux")]
            {
                return crate::linux::inventory::save_scan(
                    network,
                    self.observe_ms.unwrap_or(3500),
                );
            }
            #[cfg(not(target_os = "linux"))]
            {
                return Err("discovery requires Linux SocketCAN".into());
            }
        }
        network.execute(vec!["scan".into()])
    }
}

#[derive(Debug, Args)]
pub struct InfoArgs {
    /// Board UID, alias, or node ID.
    node: String,
}

#[schema_handler(run)]
impl InfoArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec!["info".into(), network.route(&self.node)?])
    }
}

#[derive(Debug, Args)]
pub struct IdentifyArgs {
    /// STM32 96-bit UID as exactly 24 hexadecimal digits.
    uid: String,
    /// Identify duration.
    #[arg(long, default_value_t = 10)]
    seconds: u16,
}

#[schema_handler(run)]
impl IdentifyArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec![
            "identify".into(),
            network.uid(&self.uid)?,
            "--seconds".into(),
            self.seconds.to_string(),
        ])
    }
}

#[derive(Debug, Args)]
pub struct AssignArgs {
    /// STM32 96-bit UID as exactly 24 hexadecimal digits.
    uid: String,
    /// Temporary single-node address to claim.
    #[arg(value_parser = clap::value_parser!(u8).range(1..=254))]
    node: u8,
}

#[schema_handler(run)]
impl AssignArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec![
            "assign".into(),
            network.uid(&self.uid)?,
            self.node.to_string(),
        ])
    }
}

#[derive(Debug, Args)]
pub struct ClearNodeArgs {
    /// STM32 96-bit UID as exactly 24 hexadecimal digits.
    uid: String,
}

#[schema_handler(run)]
impl ClearNodeArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec!["clear-node".into(), network.uid(&self.uid)?])
    }
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Commissioned board UID, alias, or node ID.
    node: String,
}

#[schema_handler(run)]
impl StatusArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec!["status".into(), network.route(&self.node)?])
    }
}

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("output_state")
        .required(true)
        .multiple(false)
        .args(["enabled", "disabled"])
))]
pub struct SetPolicyArgs {
    /// Carrier board UID, alias, or node ID.
    node: String,
    /// Persist enabled output policy.
    #[arg(long)]
    enabled: bool,
    /// Persist disabled output policy.
    #[arg(long)]
    disabled: bool,
    /// Maximum negotiated voltage in millivolts.
    #[arg(long, requires_all = ["max_current_ma", "max_power_mw"])]
    max_voltage_mv: Option<u32>,
    /// Maximum negotiated current in milliamps.
    #[arg(long, requires_all = ["max_voltage_mv", "max_power_mw"])]
    max_current_ma: Option<u32>,
    /// Maximum negotiated power in milliwatts.
    #[arg(long, requires_all = ["max_voltage_mv", "max_current_ma"])]
    max_power_mw: Option<u32>,
}

#[schema_handler(run)]
impl SetPolicyArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        let mut arguments = vec![
            "set-policy".into(),
            network.route(&self.node)?,
            if self.enabled {
                "--enabled".into()
            } else {
                "--disabled".into()
            },
        ];
        for (name, value) in [
            ("--max-voltage-mv", self.max_voltage_mv),
            ("--max-current-ma", self.max_current_ma),
            ("--max-power-mw", self.max_power_mw),
        ] {
            if let Some(value) = value {
                arguments.extend([name.into(), value.to_string()]);
            }
        }
        network.execute(arguments)
    }
}

#[derive(Debug, Args)]
pub struct SetFanArgs {
    /// Backplane board UID, alias, or node ID.
    node: String,
    /// FAN1 or FAN2. The corresponding wire IDs 0 and 1 are also accepted.
    #[arg(value_parser = parse_fan)]
    fan: u8,
    /// PWM duty percent for the 3-wire fan supply.
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=100))]
    duty: u8,
}

pub(super) fn parse_fan(text: &str) -> Result<u8, String> {
    let fans = &pdcan_types::hardware::backplane_rev_a::FANS;
    if let Some(index) = fans
        .iter()
        .position(|fan| fan.label.eq_ignore_ascii_case(text))
    {
        return u8::try_from(index).map_err(|_| "invalid fan map index".into());
    }
    text.parse::<u8>()
        .ok()
        .and_then(|n| pdcan_types::FanId::new(n).ok())
        .map(pdcan_types::FanId::get)
        .ok_or_else(|| format!("unknown fan {text:?}; use FAN1 or FAN2 (wire IDs 0 or 1)"))
}

#[schema_handler(run)]
impl SetFanArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec![
            "set-fan".into(),
            network.route(&self.node)?,
            self.fan.to_string(),
            "--duty".into(),
            self.duty.to_string(),
        ])
    }
}

#[derive(Debug, Args)]
pub struct BindArgs {
    /// Carrier board UID, alias, or node ID.
    node: String,
    /// Backplane STM32 UID as exactly 24 hexadecimal digits.
    backplane_uid: String,
    /// Descriptive zero-based slot index (0 through 254).
    slot: u8,
}

#[schema_handler(run)]
impl BindArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec![
            "bind".into(),
            network.route(&self.node)?,
            network.uid(&self.backplane_uid)?,
            self.slot.to_string(),
        ])
    }
}

#[derive(Debug, Args)]
pub struct ClearBindingArgs {
    /// Carrier board UID, alias, or node ID.
    node: String,
}

#[schema_handler(run)]
impl ClearBindingArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec!["clear-binding".into(), network.route(&self.node)?])
    }
}

#[derive(Debug, Args)]
pub struct EmergencyArgs {
    /// Node ID (1 through 254), or "all" for the broadcast emergency command.
    node: String,
}

#[schema_handler(run)]
impl EmergencyArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        let target = if self.node == "all" {
            self.node
        } else {
            network.route(&self.node)?
        };
        network.execute(vec!["emergency-disable".into(), target])
    }
}

#[derive(Debug, Args)]
pub struct AcknowledgeArgs {
    /// board UID, alias, or node ID.
    node: String,
}

#[schema_handler(run)]
impl AcknowledgeArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec![
            "acknowledge-resolved".into(),
            network.route(&self.node)?,
        ])
    }
}

#[derive(Debug, Args, CommandSchema)]
pub struct FirmwareArgs {
    #[command(subcommand)]
    command: FirmwareCommands,
}

impl FirmwareArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        self.command.run(network)
    }
}

#[derive(Debug, Subcommand, CommandSchema)]
enum FirmwareCommands {
    /// Validate and display a local PDCAN firmware bundle.
    Inspect(FirmwareInspectArgs),
    /// Read update state, versions, digest, and update impact from one node.
    Status(FirmwareStatusArgs),
    /// Transfer and verify an image without resetting the node.
    Stage(FirmwareStageArgs),
    /// Activate a previously staged image.
    Activate(FirmwareActivateArgs),
    /// Stage and then activate an image.
    Update(FirmwareUpdateArgs),
    /// Discard the current receiving or staged update.
    Abort(FirmwareAbortArgs),
}

impl FirmwareCommands {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        match self {
            Self::Inspect(args) => args.run(network),
            Self::Status(args) => args.run(network),
            Self::Stage(args) => args.run(network),
            Self::Activate(args) => args.run(network),
            Self::Update(args) => args.run(network),
            Self::Abort(args) => args.run(network),
        }
    }
}

#[derive(Debug, Args)]
struct FirmwareInspectArgs {
    /// Versioned PDCAN firmware bundle.
    bundle: PathBuf,
}

#[schema_handler(run)]
impl FirmwareInspectArgs {
    fn run(self, _network: &NetworkArgs) -> CliResult<()> {
        inspect_bundle(&[self.bundle.to_string_lossy().into_owned()])
    }
}

#[derive(Debug, Args)]
struct FirmwareStatusArgs {
    /// Target board UID, alias, or node ID.
    node: String,
}

#[schema_handler(run)]
impl FirmwareStatusArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec![
            "firmware".into(),
            "status".into(),
            network.route(&self.node)?,
        ])
    }
}

#[derive(Debug, Args)]
struct FirmwareStageArgs {
    /// Target board UID, alias, or node ID.
    node: String,
    /// Versioned PDCAN firmware bundle.
    bundle: PathBuf,
}

#[schema_handler(run)]
impl FirmwareStageArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec![
            "firmware".into(),
            "stage".into(),
            network.route(&self.node)?,
            self.bundle.to_string_lossy().into_owned(),
        ])
    }
}

#[derive(Debug, Args)]
struct FirmwareActivateArgs {
    /// Target board UID, alias, or node ID.
    node: String,
    /// Acknowledge that activation may interrupt the node's declared service.
    #[arg(long)]
    allow_interruption: bool,
}

#[schema_handler(run)]
impl FirmwareActivateArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        let mut arguments = vec![
            "firmware".into(),
            "activate".into(),
            network.route(&self.node)?,
        ];
        if self.allow_interruption {
            arguments.push("--allow-interruption".into());
        }
        network.execute(arguments)
    }
}

#[derive(Debug, Args)]
struct FirmwareUpdateArgs {
    /// Target board UID, alias, or node ID.
    node: String,
    /// Versioned PDCAN firmware bundle.
    bundle: PathBuf,
    /// Acknowledge that activation may interrupt the node's declared service.
    #[arg(long)]
    allow_interruption: bool,
}

#[schema_handler(run)]
impl FirmwareUpdateArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        let mut arguments = vec![
            "firmware".into(),
            "update".into(),
            network.route(&self.node)?,
            self.bundle.to_string_lossy().into_owned(),
        ];
        if self.allow_interruption {
            arguments.push("--allow-interruption".into());
        }
        network.execute(arguments)
    }
}

#[derive(Debug, Args)]
struct FirmwareAbortArgs {
    /// Target board UID, alias, or node ID.
    node: String,
}

#[schema_handler(run)]
impl FirmwareAbortArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec![
            "firmware".into(),
            "abort".into(),
            network.route(&self.node)?,
        ])
    }
}

#[derive(Debug, Args)]
pub struct SchemaArgs {
    /// Optional command path, for example: firmware activate.
    path: Vec<String>,
    /// Recursively include the full schema of every descendant command.
    #[arg(long)]
    full: bool,
}

#[schema_handler(run)]
impl SchemaArgs {
    fn run(self, _network: &NetworkArgs) -> CliResult<()> {
        let contract = Cli::schema()
            .map_err(|error| CliError::Internal(format!("cannot build CLI schema: {error}")))?;
        let request = clap_schema::SchemaRequest::new(self.path).with_full(self.full);
        let document = contract.schema(&request).map_err(|error| {
            CliError::InvalidInput(format!("cannot resolve CLI schema: {error}"))
        })?;
        println!(
            "{}",
            serde_json::to_string_pretty(&document).map_err(|error| {
                CliError::Internal(format!("cannot serialize CLI schema: {error}"))
            })?
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory as _;

    #[test]
    fn clap_enforces_node_fan_and_policy_constraints() {
        assert!(Cli::try_parse_from(["pdcan", "set-fan", "3", "2", "--duty", "50"]).is_err());
        assert!(Cli::try_parse_from(["pdcan", "set-policy", "3"]).is_err());
        assert!(
            Cli::try_parse_from([
                "pdcan",
                "set-policy",
                "3",
                "--enabled",
                "--max-voltage-mv",
                "20000"
            ])
            .is_err()
        );
    }

    #[test]
    fn clap_schema_exposes_interrupt_acknowledgement_and_global_transport() {
        let contract = Cli::schema().unwrap();
        let activate = contract
            .command_for::<FirmwareActivateArgs>()
            .expect("firmware activate is registered");
        assert!(
            activate
                .options
                .iter()
                .any(|option| option.name == "--allow-interruption")
        );
        assert!(
            activate
                .ancestors
                .iter()
                .flat_map(|context| &context.options)
                .any(|option| option.name == "--interface")
        );
    }

    #[test]
    fn clap_tree_contains_no_legacy_port_commands() {
        let mut command = Cli::command();
        command.build();
        let help = command.render_long_help().to_string();
        assert!(help.contains("set-fan"));
        assert!(help.contains("firmware"));
        assert!(!help.contains("NODE.PORT"));
        assert!(!help.contains("backpack"));
    }
}

#[derive(Debug, Args, CommandSchema)]
#[command(
    subcommand_precedence_over_arg = true,
    args_conflicts_with_subcommands = true,
    arg_required_else_help = true
)]
pub struct DiagArgs {
    /// Select a board UID, alias or live node ID (defaults to the unique board of the required role).
    #[arg(long, global = true)]
    node: Option<String>,
    #[command(subcommand)]
    bus: Option<DiagSubcommand>,
    /// Volatile carrier or MOD1 operation. Restore reinstates saved voltage options.
    #[arg(value_parser = ["status", "on", "off", "identity", "module-status", "pdo-settings", "pdo-100w", "pdo-100w-unmarked", "five-volts", "restore", "port-controls", "cc-undrive", "fixed-5v", "typec-only", "port-restore", "typec-limit", "typec-1500", "typec-3000", "usb-c-path", "usb-c-ignore-no-load", "ina-sample", "backplane-ina-sample", "backplane-fan-tach", "module-sample", "carrier-settings", "backplane-settings"])]
    operation: Option<String>,
}

#[derive(Debug, Subcommand, CommandSchema)]
enum DiagSubcommand {
    #[command(flatten)]
    Bus(crate::bus_cli::BusCommands),
    /// Set FAN1 and FAN2 supply duty for 30 seconds on the diagnostic backplane.
    FanDuty(FanDutyArgs),
    /// Inspect, save or clear a calibrated fan operating policy on the backplane.
    FanPolicy(crate::fan_policy::FanPolicyArgs),
    /// End the volatile duty override and resume the saved settings immediately.
    FanRelease(FanReleaseArgs),
    /// Interactively step either fan and log blade observations, tach, and input current.
    FanCalibrate(FanCalibrateArgs),
}

#[derive(Debug, Args)]
struct FanReleaseArgs {}
#[schema_handler(run)]
impl FanReleaseArgs {
    #[expect(
        clippy::unused_self,
        reason = "clap-schema requires an instance command handler"
    )]
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec!["diag".into(), "fan-release".into()])
    }
}

#[derive(Debug, Args)]
struct FanCalibrateArgs {
    /// New JSONL file for this session (defaults to `BENCH_CAPTURE_DIR` or the current directory).
    #[arg(long)]
    log: Option<PathBuf>,
}
#[schema_handler(run)]
impl FanCalibrateArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        #[cfg(target_os = "linux")]
        return crate::linux::calibrate_fans(network, self.log.as_deref());
        #[cfg(not(target_os = "linux"))]
        {
            let _ = network;
            Err(CliError::Transport(
                "fan calibration requires Linux SocketCAN".into(),
            ))
        }
    }
}

#[derive(Debug, Args)]
struct FanDutyArgs {
    #[arg(value_parser = clap::value_parser!(u8).range(0..=100))]
    fan1: u8,
    #[arg(value_parser = clap::value_parser!(u8).range(0..=100))]
    fan2: u8,
}
#[schema_handler(run)]
impl FanDutyArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec![
            "diag".into(),
            "fan-duty".into(),
            self.fan1.to_string(),
            self.fan2.to_string(),
        ])
    }
}
#[schema_handler(run)]
impl DiagArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        #[cfg(target_os = "linux")]
        let network = {
            use pdcan_types::NodeRole::{Backplane, Carrier};
            let role = match &self.bus {
                Some(DiagSubcommand::Bus(_)) => None,
                Some(_) => Some(Backplane),
                None => Some(
                    if self
                        .operation
                        .as_deref()
                        .is_some_and(|s| s.starts_with("backplane-"))
                    {
                        Backplane
                    } else {
                        Carrier
                    },
                ),
            };
            let mut n = network.clone();
            n.diag_node = Some(crate::linux::inventory::diagnostic_target(
                &n,
                self.node.as_deref(),
                role,
            )?);
            n
        };
        #[cfg(target_os = "linux")]
        let network = &network;
        if let Some(bus) = self.bus {
            return match bus {
                DiagSubcommand::Bus(bus) => bus.run(network),
                DiagSubcommand::FanDuty(args) => args.run(network),
                DiagSubcommand::FanRelease(args) => args.run(network),
                DiagSubcommand::FanPolicy(args) => args.run(network),
                DiagSubcommand::FanCalibrate(args) => args.run(network),
            };
        }
        network.execute(vec![
            "diag".into(),
            self.operation.ok_or("missing diagnostic operation")?,
        ])
    }
}
