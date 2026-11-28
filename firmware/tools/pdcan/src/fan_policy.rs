//! Per-channel calibration policy for the Rev A backplane diagnostic endpoint.
use crate::{
    cli::{NetworkArgs, parse_fan},
    error::{CliError, CliResult},
};
use clap::{Args, Subcommand};
use clap_schema::{CommandSchema, schema_handler};
use pdcan_types::FanCalibration;

#[derive(Debug, Args, CommandSchema)]
pub(super) struct FanPolicyArgs {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand, CommandSchema)]
enum Action {
    /// Read saved calibration, target duty, applied duty and tach feedback status.
    Show(Channel),
    /// Persist measured calibration and explicit operating limits for one fan.
    Set(SetArgs),
    /// Remove the selected fan's calibration limits.
    Clear(Channel),
}

#[derive(Debug, Args)]
struct Channel {
    /// FAN1 or FAN2.
    #[arg(value_parser = parse_fan)]
    fan: u8,
}

#[derive(Debug, Args)]
struct SetArgs {
    #[command(flatten)]
    channel: Channel,
    /// Lowest permitted ordinary operating duty, percent.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
    min: u8,
    /// Highest permitted ordinary operating duty, percent.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
    max: u8,
    /// Lowest measured duty with sustained reliable tach feedback, percent.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
    running_floor: u8,
    /// Lowest measured duty giving repeatable starts from rest, percent.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=100))]
    start: u8,
    /// Full-speed tach frequency in Hz (stored to the nearest 0.1 Hz).
    #[arg(long, value_parser = decihertz)]
    full_speed_hz: u16,
    /// Permit startup at the measured starting duty for this many seconds, even above the maximum.
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=60))]
    boost_seconds: u8,
    /// Tach pulses per revolution used for the RPM estimate.
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u8).range(1..=32))]
    pulses_per_rev: u8,
}

pub(crate) fn decihertz(text: &str) -> Result<u16, String> {
    let value: f64 = text
        .parse()
        .map_err(|_| "invalid full-speed tach frequency")?;
    let scaled = (value * 10.).round();
    if !(1.0..=f64::from(u16::MAX)).contains(&scaled) {
        return Err("full-speed tach frequency must round to 0.1–6553.5 Hz".into());
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded and range-checked above"
    )]
    Ok(scaled as u16)
}

pub(crate) fn set_args(fan: u8, policy: FanCalibration) -> CliResult<Vec<String>> {
    if !policy.valid() {
        return Err("require running floor ≤ minimum ≤ maximum; without an authorized boost the minimum must also reach the starting duty. Check tach and boost parameters.".into());
    }
    let mut args = vec!["fan-policy-set".into(), fan.to_string()];
    args.extend(policy.encode().map(|v| v.to_string()));
    Ok(args)
}

#[schema_handler(run)]
impl Channel {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        network.execute(vec![
            "diag".into(),
            "fan-policy-show".into(),
            self.fan.to_string(),
        ])
    }
}

#[schema_handler(run)]
impl SetArgs {
    fn run(self, network: &NetworkArgs) -> CliResult<()> {
        let mut args = vec!["diag".into()];
        args.extend(set_args(
            self.channel.fan,
            FanCalibration {
                min_percent: self.min,
                max_percent: self.max,
                running_floor_percent: self.running_floor,
                start_percent: self.start,
                full_speed_decihz: self.full_speed_hz,
                boost_seconds: self.boost_seconds,
                pulses_per_rev: self.pulses_per_rev,
            },
        )?);
        network.execute(args)
    }
}

impl FanPolicyArgs {
    pub(super) fn run(self, network: &NetworkArgs) -> CliResult<()> {
        match self.action {
            Action::Show(channel) => channel.run(network),
            Action::Set(args) => args.run(network),
            Action::Clear(channel) => network.execute(vec![
                "diag".into(),
                "fan-policy-clear".into(),
                channel.fan.to_string(),
            ]),
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn request(name: &str, fields: &[String], nonce: u64) -> CliResult<Vec<u8>> {
    use pdcan_protocol::diag::{FAN_POLICY, VERSION};
    let (fan, fields) = fields.split_first().ok_or("missing fan")?;
    let mut bytes = vec![0; 24];
    bytes[..2].copy_from_slice(&[VERSION, FAN_POLICY]);
    bytes[2..10].copy_from_slice(&nonce.to_le_bytes());
    bytes[11] = parse_fan(fan)?;
    match name {
        "fan-policy-show" if fields.is_empty() => (),
        "fan-policy-clear" if fields.is_empty() => bytes[10] = 2,
        "fan-policy-set" if fields.len() == 8 => {
            bytes[10] = 1;
            for (dest, value) in bytes[12..20].iter_mut().zip(fields) {
                *dest = value.parse().map_err(|_| "invalid calibration byte")?;
            }
            FanCalibration::decode(bytes[12..20].try_into().unwrap())
                .ok_or("invalid calibration policy")?;
        }
        _ => return Err("invalid fan policy operation".into()),
    }
    Ok(bytes)
}

#[cfg(target_os = "linux")]
pub(crate) fn response(data: &[u8]) -> CliResult<serde_json::Value> {
    use serde_json::{Value, json};
    let bytes: &[u8; 24] = data
        .try_into()
        .map_err(|_| CliError::Codec("invalid fan policy reply length".into()))?;
    if bytes[10] != 0 {
        let code = bytes[10];
        let reason = pdcan_protocol::CommandResult::try_from(code)
            .map_or_else(|_| format!("unknown code {code}"), |r| format!("{r:?}"));
        return Err(CliError::NodeRejected(format!(
            "fan policy rejected: {reason}"
        )));
    }
    if bytes[11] > 1 || bytes[12] > 1 || bytes[13] > 100 || bytes[22] > 100 || bytes[23] > 1 {
        return Err(CliError::Codec("invalid fan policy readback".into()));
    }
    let policy = if bytes[12] == 1 {
        let p = FanCalibration::decode(bytes[14..22].try_into().unwrap())
            .ok_or_else(|| CliError::Codec("invalid saved fan calibration".into()))?;
        let hz = f64::from(p.full_speed_decihz) / 10.;
        json!({"min_percent": p.min_percent,"max_percent":p.max_percent,
               "running_floor_percent":p.running_floor_percent,"start_percent":p.start_percent,
               "boost_seconds":p.boost_seconds,"full_speed_Hz":hz,"pulses_per_rev":p.pulses_per_rev,
               "estimated_full_speed_RPM": hz * 60. / f64::from(p.pulses_per_rev), "supply_pwm_Hz":50})
    } else {
        Value::Null
    };
    Ok(
        json!({"fan":pdcan_types::hardware::backplane_rev_a::FANS[usize::from(bytes[11])].label,
              "policy":policy,"target_percent":bytes[13],"applied_percent":bytes[22],
              "tach_feedback_fault":bytes[23]!=0}),
    )
}

/// The mutation reply carries the selected channel's settings read back from the store.
#[cfg(target_os = "linux")]
pub(crate) fn checked_response(bytes: &[u8], request: &[u8]) -> CliResult<serde_json::Value> {
    let fields = response(bytes)?;
    let mismatch = match request[10] {
        1 => bytes[12] != 1 || bytes[14..22] != request[12..20],
        2 => bytes[12] != 0,
        _ => false,
    };
    if mismatch {
        return Err(CliError::Codec(
            "saved fan policy differs from requested policy; inspect with fan-policy show".into(),
        ));
    }
    Ok(fields)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use pdcan_protocol::{CommandResult, fan_policy};
    use pdcan_types::FanId;

    #[test]
    fn policy_commands_match_firmware_wire_decoder_and_check_stored_profile() {
        let p = FanCalibration {
            min_percent: 85,
            max_percent: 88,
            running_floor_percent: 80,
            start_percent: 95,
            boost_seconds: 5,
            pulses_per_rev: 2,
            full_speed_decihz: 601,
        };
        let args = set_args(1, p).unwrap();
        let req: fan_policy::Frame = request(&args[0], &args[1..], 223)
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(
            fan_policy::decode(&req),
            Ok((FanId::new(1).unwrap(), fan_policy::Action::Save(p)))
        );
        assert_eq!(&req[2..10], &223_u64.to_le_bytes());
        let mut ack = [0; 24];
        ack[..10].copy_from_slice(&req[..10]);
        ack[11..14].copy_from_slice(&[1, 1, 85]);
        ack[14..22].copy_from_slice(&p.encode());
        ack[22..].copy_from_slice(&[95, 0]);
        let value = checked_response(&ack, &req).unwrap();
        assert_eq!(value["fan"], "FAN2");
        assert_eq!(value["policy"]["estimated_full_speed_RPM"], 1803.0);
        assert_eq!(value["target_percent"], 85);
        assert_eq!(value["applied_percent"], 95);
        ack[14] = 84;
        assert!(matches!(
            checked_response(&ack, &req),
            Err(CliError::Codec(_))
        ));
        ack[10] = CommandResult::EmergencyLatched as u8;
        assert!(matches!(
            checked_response(&ack, &req),
            Err(CliError::NodeRejected(_))
        ));
    }

    #[test]
    fn show_and_clear_are_distinct_and_clear_requires_absent_readback() {
        let fan = ["0".to_owned()];
        let req: fan_policy::Frame = request("fan-policy-show", &fan, 1)
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(
            fan_policy::decode(&req).unwrap().1,
            fan_policy::Action::Read
        );
        let clear: fan_policy::Frame = request("fan-policy-clear", &fan, 2)
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(
            fan_policy::decode(&clear).unwrap().1,
            fan_policy::Action::Clear
        );
        let mut ack = [0; 24];
        assert!(checked_response(&ack, &clear).unwrap()["policy"].is_null());
        ack[12] = 1;
        assert!(checked_response(&ack, &clear).is_err());
    }
}
