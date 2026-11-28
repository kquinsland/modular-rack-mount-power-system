//! Targeted bench I2C commands, independent of the firmware's board control API.
use crate::{
    cli::NetworkArgs,
    error::{CliError, CliResult},
};
use clap::{Args, Subcommand};
use clap_schema::{CommandSchema, schema_handler};
use pdcan_protocol::diag_bus as w;

fn number(s: &str) -> Result<u16, String> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u16::from_str_radix(hex, 16)
    } else {
        s.parse()
    }
    .map_err(|_| format!("invalid unsigned decimal or hexadecimal number: {s}"))
}
fn byte(s: &str) -> Result<u8, String> {
    u8::try_from(number(s)?).map_err(|_| format!("out of byte range: {s}"))
}
fn address(s: &str) -> Result<u8, String> {
    let v = byte(s)?;
    if (8..=0x77).contains(&v) {
        Ok(v)
    } else {
        Err("expected a 7-bit address from 0x08 through 0x77".into())
    }
}

#[derive(Debug, Subcommand, CommandSchema)]
pub(super) enum BusCommands {
    /// Direct I2C transfers and address discovery.
    I2c(I2cArgs),
    /// Register operations on an addressed I2C peripheral.
    Reg(RegArgs),
}
impl BusCommands {
    pub(super) fn run(self, n: &NetworkArgs) -> CliResult<()> {
        match self {
            Self::I2c(a) => a.go(n),
            Self::Reg(a) => a.go(n),
        }
    }
}
#[derive(Debug, Args, CommandSchema)]
pub(super) struct I2cArgs {
    #[command(subcommand)]
    op: I2cOp,
}
#[derive(Debug, Subcommand, CommandSchema)]
enum I2cOp {
    /// Probe non-reserved addresses using an address-only write.
    Scan(Scan),
    /// Write, read, or write followed by repeated START and read.
    Transfer(Transfer),
}
impl I2cArgs {
    fn go(self, n: &NetworkArgs) -> CliResult<()> {
        match self.op {
            I2cOp::Scan(x) => x.run(n),
            I2cOp::Transfer(x) => x.run(n),
        }
    }
}
#[derive(Debug, Args, CommandSchema)]
pub(super) struct RegArgs {
    #[command(subcommand)]
    op: RegOp,
}
#[derive(Debug, Subcommand, CommandSchema)]
enum RegOp {
    /// Read consecutive bytes from a register.
    Read(Read),
    /// Write bytes starting at a register.
    Write(Write),
    /// Read, mask, write and read back one byte.
    Update(Update),
}
impl RegArgs {
    fn go(self, n: &NetworkArgs) -> CliResult<()> {
        match self.op {
            RegOp::Read(x) => x.run(n),
            RegOp::Write(x) => x.run(n),
            RegOp::Update(x) => x.run(n),
        }
    }
}

#[derive(Debug, Args)]
struct Node {
    /// Diagnostic node: 1 carrier, 2 backplane.
    #[arg(long,value_parser=clap::value_parser!(u8).range(1..=2))]
    node: u8,
}
#[derive(Debug, Args)]
struct Device {
    #[command(flatten)]
    node: Node,
    /// Unshifted 7-bit peripheral address, e.g. 0x40.
    #[arg(long,value_parser=address)]
    addr: u8,
}
#[derive(Debug, Args)]
struct RegisterAddress {
    #[command(flatten)]
    device: Device,
    /// Register index in decimal or hex.
    #[arg(value_parser=number)]
    register: u16,
    /// Generic register pointer width in bytes (big-endian). Carrier 0x3c uses logical banked addresses.
    #[arg(long,value_parser=clap::value_parser!(u8).range(1..=2))]
    reg_width: Option<u8>,
}
#[derive(Debug, Args)]
struct Scan {
    #[command(flatten)]
    node: Node,
    #[arg(long,default_value="0x08",value_parser=address)]
    first: u8,
    #[arg(long,default_value="0x77",value_parser=address)]
    last: u8,
}
#[derive(Debug, Args)]
struct Transfer {
    #[command(flatten)]
    device: Device,
    #[arg(long,num_args=1..=32,value_parser=byte)]
    write: Vec<u8>,
    #[arg(long,value_parser=clap::value_parser!(u8).range(1..=32))]
    read: Option<u8>,
}
#[derive(Debug, Args)]
struct Read {
    #[command(flatten)]
    reg: RegisterAddress,
    #[arg(long,default_value_t=1,value_parser=clap::value_parser!(u8).range(1..=32))]
    count: u8,
}
#[derive(Debug, Args)]
struct Write {
    #[command(flatten)]
    reg: RegisterAddress,
    #[arg(required=true,num_args=1..=32,value_parser=byte)]
    bytes: Vec<u8>,
}
#[derive(Debug, Args)]
struct Update {
    #[command(flatten)]
    reg: RegisterAddress,
    #[arg(long,value_parser=byte)]
    mask: u8,
    #[arg(long,value_parser=byte)]
    value: u8,
}

fn frame(node: u8, addr: u8, op: u8) -> w::Frame {
    let mut f = [0; 64];
    f[0] = pdcan_protocol::diag::VERSION;
    f[1] = op;
    f[10] = node;
    f[12] = addr;
    f
}
impl RegisterAddress {
    fn request(&self, op: u8) -> w::Frame {
        let mut f = frame(self.device.node.node, self.device.addr, op);
        f[13] = self.reg_width.unwrap_or(
            if self.device.node.node == 1 && self.device.addr == w::SW_ADDRESS {
                2
            } else {
                1
            },
        );
        f[14..16].copy_from_slice(&self.register.to_be_bytes());
        f
    }
}
#[schema_handler(run)]
impl Scan {
    fn run(self, n: &NetworkArgs) -> CliResult<()> {
        if self.first > self.last {
            return Err("first scan address exceeds last".into());
        }
        let list = (self.first..=self.last)
            .map(|addr| frame(self.node.node, addr, w::PROBE))
            .collect();
        run(n, list)
    }
}
#[schema_handler(run)]
impl Transfer {
    fn run(self, n: &NetworkArgs) -> CliResult<()> {
        if self.write.is_empty() && self.read.is_none() {
            return Err("supply --write or --read".into());
        }
        let mut f = frame(self.device.node.node, self.device.addr, w::TRANSFER);
        f[16] = u8::try_from(self.write.len()).map_err(|_| "too many I2C bytes")?;
        f[17] = self.read.unwrap_or(0);
        f[19..19 + self.write.len()].copy_from_slice(&self.write);
        run(n, vec![f])
    }
}
#[schema_handler(run)]
impl Read {
    fn run(self, n: &NetworkArgs) -> CliResult<()> {
        let mut f = self.reg.request(w::READ);
        f[17] = self.count;
        run(n, vec![f])
    }
}
#[schema_handler(run)]
impl Write {
    fn run(self, n: &NetworkArgs) -> CliResult<()> {
        let mut f = self.reg.request(w::WRITE);
        f[16] = u8::try_from(self.bytes.len()).map_err(|_| "too many I2C bytes")?;
        f[19..19 + self.bytes.len()].copy_from_slice(&self.bytes);
        run(n, vec![f])
    }
}
#[schema_handler(run)]
impl Update {
    fn run(self, n: &NetworkArgs) -> CliResult<()> {
        let mut f = self.reg.request(w::UPDATE);
        f[16] = 2;
        f[19] = self.mask;
        f[20] = self.value;
        run(n, vec![f])
    }
}

#[cfg(not(target_os = "linux"))]
fn run(_: &NetworkArgs, _: Vec<w::Frame>) -> CliResult<()> {
    Err(CliError::Transport(
        "I2C diagnostics require Linux SocketCAN".into(),
    ))
}

#[cfg(target_os = "linux")]
fn rejection_reason(code: u8) -> &'static str {
    match code {
        w::NACK => "I2C NACK",
        w::BUS_ERROR => "I2C bus error or timeout",
        w::INVALID => "unsupported register, selector access, or invalid operation",
        w::UNKNOWN_RESULT => "prior result unavailable; operation was not repeated",
        w::CONFLICT => "request ID reused with different contents",
        w::POWER_OFF => "MOD1 input is off",
        w::BANK_UNKNOWN => "SW3538 bank state unknown; cycle module power",
        _ => "unknown response code",
    }
}

#[cfg(target_os = "linux")]
fn identify_requests(network: &NetworkArgs, requests: &mut [w::Frame]) -> CliResult<()> {
    let token = match &network.request_id {
        Some(s) => crate::parse_u64(s)?,
        None => crate::generated_request_id().0,
    };
    for (idx, f) in requests.iter_mut().enumerate() {
        f[2..10].copy_from_slice(&token.wrapping_add(idx as u64).to_le_bytes());
        f[11] = network.requester;
        if !w::valid(f) {
            return Err("invalid register width or I2C transfer length".into());
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn run(n: &NetworkArgs, mut requests: Vec<w::Frame>) -> CliResult<()> {
    use pdcan_protocol::diag::{
        BACKPLANE_REQUEST_ID, BACKPLANE_RESPONSE_ID, REQUEST_ID, RESPONSE_ID,
    };
    use serde_json::json;
    use socketcan::{CanAnyFrame, CanFdFrame, CanFdSocket, EmbeddedFrame as _, Socket, StandardId};
    use std::time::{Duration, Instant};
    identify_requests(n, &mut requests)?;
    let sock = CanFdSocket::open(&n.interface).map_err(|e| CliError::Transport(e.to_string()))?;
    let node = requests[0][10];
    let scan = requests[0][1] == w::PROBE;
    let (tx, rx) = if node == 1 {
        (REQUEST_ID, RESPONSE_ID)
    } else {
        (BACKPLANE_REQUEST_ID, BACKPLANE_RESPONSE_ID)
    };
    let rx = StandardId::new(rx).unwrap();
    let tx = StandardId::new(tx).unwrap();
    let mut found = Vec::new();
    for mut f in requests {
        let mut response = None;
        'retry: for attempt in 0..=n.retries {
            f[18] = u8::from(attempt != 0);
            let mut pkt = CanFdFrame::new(tx, &f).unwrap();
            pkt.set_brs(true);
            sock.write_frame(&pkt)
                .map_err(|e| CliError::Transport(e.to_string()))?;
            let deadline = Instant::now() + Duration::from_millis(n.timeout_ms);
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                match sock.read_frame_timeout(left) {
                    Ok(CanAnyFrame::Fd(p))
                        if p.id() == rx.into()
                            && p.is_brs()
                            && p.data().len() == 64
                            && p.data()[..18] == f[..18] =>
                    {
                        response = Some(<w::Frame>::try_from(p.data()).unwrap());
                        break 'retry;
                    }
                    Ok(_) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                        ) =>
                    {
                        break;
                    }
                    Err(e) => return Err(CliError::Transport(e.to_string())),
                }
            }
        }
        let addr = f[12];
        let r = response.ok_or_else(|| {
            CliError::Timeout(format!(
                "node {node} address {addr:#04x}: no diagnostic reply; outcome unknown"
            ))
        })?;
        if scan && r[18] == w::NACK {
            continue;
        }
        if r[18] != 0 {
            let reason = rejection_reason(r[18]);
            return Err(CliError::NodeRejected(format!(
                "node {node} address {addr:#04x}: {reason}"
            )));
        }
        let len = usize::from(r[19]);
        let expected = if f[1] == w::UPDATE {
            3
        } else {
            usize::from(f[17])
        };
        if len != expected {
            return Err(CliError::Codec("invalid I2C response length".into()));
        }
        if scan {
            found.push(addr);
            continue;
        }
        let mut value = json!({"node":node,"address":addr,"bytes":&r[20..20+len]});
        if f[1] == w::UPDATE {
            value["previous"] = r[20].into();
            value["written"] = r[21].into();
            value["readback"] = r[22].into();
        }
        println!("{value}");
    }
    if scan {
        println!("{}", json!({"node":node,"addresses":found}));
    }
    Ok(())
}
