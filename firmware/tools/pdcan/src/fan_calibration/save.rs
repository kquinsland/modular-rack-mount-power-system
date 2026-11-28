use super::{Exchange, FANS, record};
use crate::{
    error::{CliError, CliResult},
    fan_policy::{decihertz, set_args},
};
use pdcan_types::FanCalibration;
use serde_json::{Value, json};
use std::fs::File;

const USAGE: &str = "save MIN MAX no-boost|boost|boost=SECONDS [PULSES_PER_REV]";

fn build(result: &Value, args: &[&str]) -> CliResult<FanCalibration> {
    let [min, max, boost, optional @ ..] = args else {
        return Err(format!("Use '{USAGE}'.").into());
    };
    let pulses_per_rev = match optional {
        [] => 2,
        [ppr] => ppr
            .parse()
            .map_err(|_| "pulses per revolution must be 1–32")?,
        _ => return Err(format!("Use '{USAGE}'.").into()),
    };
    let boost_seconds = match *boost {
        "no-boost" => 0,
        "boost" => {
            let duration = result["longest_time_to_stable_feedback_s"]
                .as_f64()
                .ok_or("missing startup timing")?
                .ceil();
            if !(1.0..=60.).contains(&duration) {
                return Err("measured startup time is outside 1–60 s; provide an explicit boost=SECONDS or no-boost".into());
            }
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "rounded up and bounded above"
            )]
            {
                duration as u8
            }
        }
        word => word
            .strip_prefix("boost=")
            .and_then(|s| s.parse::<u8>().ok())
            .filter(|s| (1..=60).contains(s))
            .ok_or("choose no-boost, boost, or boost=1..60")?,
    };
    let measured_percent = |key: &str| {
        result[key]
            .as_u64()
            .and_then(|v| u8::try_from(v).ok())
            .ok_or("missing calibration duty")
    };
    let hz = result["full_speed_Hz"]
        .as_f64()
        .ok_or("missing full-speed tach measurement")?;
    Ok(FanCalibration {
        min_percent: min.parse().map_err(|_| "invalid minimum duty")?,
        max_percent: max.parse().map_err(|_| "invalid maximum duty")?,
        running_floor_percent: measured_percent("tach_running_floor_percent")?,
        start_percent: measured_percent("start_duty_percent")?,
        full_speed_decihz: decihertz(&hz.to_string())?,
        boost_seconds,
        pulses_per_rev,
    })
}

pub(super) fn console(
    selected: usize,
    result: Option<&Value>,
    args: std::str::SplitWhitespace<'_>,
    exchange: &mut Exchange<'_>,
    log: &mut File,
) -> CliResult<()> {
    let fan = FANS[selected].label;
    let Some(result) = result else {
        eprintln!("{fan} has no completed calibration. Run '{fan} auto' before saving.");
        return Ok(());
    };
    let args: Vec<_> = args.collect();
    let cmd = build(result, &args).and_then(|p| set_args(u8::try_from(selected).unwrap(), p));
    let cmd = match cmd {
        Ok(cmd) => cmd,
        Err(err) => {
            eprintln!(
                "{fan}: {err}\nRunning floor {}%, start {}%. Use '{USAGE}'.",
                result["tach_running_floor_percent"], result["start_duty_percent"]
            );
            return Ok(());
        }
    };
    let ack = match exchange(&cmd) {
        Ok(ack) => ack,
        Err(err) => {
            record(
                log,
                json!({"event":"policy_save_error","fan":fan,"error":err.to_string()}),
            )?;
            if matches!(err, CliError::NodeRejected(_)) {
                eprintln!("{fan}: {err}");
                return Ok(());
            }
            return Err(err);
        }
    };
    record(
        log,
        json!({"event":"policy_saved","fan":fan,"pulses_per_rev_assumed":args.len()==3,"readback":ack}),
    )?;
    eprintln!("Saved {fan}. {ack}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn result() -> Value {
        json!({"full_speed_Hz":59.95, "longest_time_to_stable_feedback_s":12.3, "tach_running_floor_percent":80,"start_duty_percent":90})
    }
    #[test]
    fn saves_only_feasible_explicit_limits_and_authorized_boost() {
        let result = result();
        let p = build(&result, &["80", "85", "boost"]).unwrap();
        assert!(p.valid());
        assert_eq!(
            (p.boost_seconds, p.full_speed_decihz, p.pulses_per_rev),
            (13, 600, 2)
        );
        assert!(!build(&result, &["80", "85", "no-boost"]).unwrap().valid());
        assert!(
            build(&result, &["90", "100", "no-boost", "4"])
                .unwrap()
                .valid()
        );
        assert!(build(&result, &["80", "85", "boost=5"]).unwrap().valid());
        assert!(build(&result, &["80", "85", "boost=0"]).is_err());
        assert!(build(&result, &[]).is_err());
    }
}
