//! Automatic tach qualification using the one-second windows in backplane diagnostic 0.1.6.
use super::{Exchange, FANS, drive, record};
use crate::error::CliError;
use serde_json::{Value, json};
use std::{fs::File, time::Duration};

#[derive(Debug)]
pub(super) enum Error {
    Cancel,
    Quit,
    Failed(String),
    Io(CliError),
}
impl From<CliError> for Error {
    fn from(e: CliError) -> Self {
        Self::Io(e)
    }
}
type Result<T> = std::result::Result<T, Error>;

struct Plateau {
    hz: f64,
    range_hz: [f64; 2],
    elapsed_s: f64,
}

pub(super) struct Bench<'a, 'b> {
    pub selected: usize,
    pub duty: [u8; 2],
    pub exchange: &'a mut Exchange<'b>,
    pub log: &'a mut File,
    pub now: &'a dyn Fn() -> Duration,
    pub poll: &'a mut dyn FnMut(Duration) -> Result<Option<String>>,
    pub renewed: Duration,
}

fn stable_rate(hz: &[f64]) -> Option<f64> {
    let tail: &[f64; 5] = hz.last_chunk()?;
    let mut sorted = *tail;
    sorted.sort_by(f64::total_cmp);
    let median = sorted[2];
    let trend = (tail[3] + tail[4] - tail[0] - tail[1]).abs() / 2.;
    (sorted[0] >= 3.
        && sorted[4] - sorted[0] <= (0.08 * median).max(2.)
        && trend <= (0.04 * median).max(1.1))
    .then_some(median)
}

impl Bench<'_, '_> {
    fn message(&mut self, event: &str, text: &str) -> Result<()> {
        eprintln!("{}  {text}", FANS[self.selected].label);
        record(
            self.log,
            json!({"header":FANS[self.selected].connector,"fan":FANS[self.selected].label,"event":event,"message":text}),
        )?;
        Ok(())
    }

    fn set(&mut self, pct: u8) -> Result<()> {
        self.duty[self.selected] = pct;
        drive(self.exchange, self.duty)?;
        self.renewed = (self.now)();
        record(
            self.log,
            json!({"event":"auto_duty","header":FANS[self.selected].connector,"fan":FANS[self.selected].label,"duty":self.duty}),
        )?;
        Ok(())
    }

    // Process cancel/EOF/signals and refresh BOTH commanded duties during every wait.
    fn wait(&mut self, duration: Duration, expected_reply: Option<&str>) -> Result<bool> {
        let end = (self.now)() + duration;
        while (self.now)() < end {
            let age = (self.now)().saturating_sub(self.renewed);
            if age >= Duration::from_secs(25) {
                return Err(Error::Failed("duty override continuity lost".into()));
            }
            if age >= Duration::from_secs(8) {
                drive(self.exchange, self.duty)?;
                self.renewed = (self.now)();
            }
            let timeout = end
                .saturating_sub((self.now)())
                .min(Duration::from_millis(200));
            if let Some(line) = (self.poll)(timeout)? {
                match line.trim().to_ascii_lowercase().as_str() {
                    "help" => eprintln!("{}", super::HELP),
                    "save" => {
                        eprintln!("Wait for a completed calibration, then use save at the prompt.");
                    }
                    "abort" | "cancel" => return Err(Error::Cancel),
                    "q" | "quit" | "exit" => return Err(Error::Quit),
                    reply if Some(reply) == expected_reply => return Ok(true),
                    "" => (),
                    _ if let Some(reply) = expected_reply => eprintln!(
                        "Waiting for '{reply}'. Enter 'abort' to return to manual control."
                    ),
                    _ => eprintln!(
                        "Auto is running. Enter 'abort' for manual control or 'quit' to exit."
                    ),
                }
            }
        }
        Ok(false)
    }

    // Discard the first two seconds after changing duty. The query returns the last
    // completed window, which can straddle the preceding setpoint.
    fn measure(&mut self, pct: u8, min_secs: u32) -> Result<Option<Plateau>> {
        self.set(pct)?;
        let start = (self.now)();
        self.wait(Duration::from_secs(2), None)?;
        let mut rates = Vec::new();
        let mut seq = None;
        let mut fresh = (self.now)();
        loop {
            let tach = (self.exchange)(&["backplane-fan-tach".into()])?;
            let field = |name: &str| {
                tach[name]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| Error::Failed(format!("missing tach field {name}")))
            };
            let sequence = u16::try_from(field("sequence")?)
                .map_err(|_| Error::Failed("invalid tach sequence".into()))?;
            if Some(sequence) != seq {
                if seq.is_some_and(|old: u16| old.wrapping_add(1) != sequence) {
                    rates.clear();
                }
                let window = field("window_us")?;
                let gap = field("max_gap_us")?;
                if !(900_000..=1_100_000).contains(&window) || gap > 5_000 {
                    return Err(Error::Failed(format!(
                        "unusable MCU sampling window: {window} us, largest gap {gap} us"
                    )));
                }
                let count = field(["fan1_edges", "fan2_edges"][self.selected])?;
                rates.push(f64::from(count) * 1e6 / f64::from(window));
                seq = Some(sequence);
                fresh = (self.now)();
                record(
                    self.log,
                    json!({"event":"auto_tach","header":FANS[self.selected].connector,"fan":FANS[self.selected].label,"duty":self.duty,"tach":tach}),
                )?;
            }
            if (self.now)().saturating_sub(fresh) > Duration::from_secs(4) {
                return Err(Error::Failed(
                    "backplane tach sequence stopped advancing".into(),
                ));
            }
            let seconds = ((self.now)().saturating_sub(start)).as_secs_f64();
            let stable = stable_rate(&rates);
            if seconds >= f64::from(min_secs)
                && (stable.is_some() || seconds >= f64::from(min_secs.max(15)) + 3.)
            {
                if rates.len() < 5 {
                    return Err(Error::Failed(
                        "too few consecutive fresh tach windows".into(),
                    ));
                }
                let ina = (self.exchange)(&["backplane-ina-sample".into()])?;
                let last = *rates.last().unwrap();
                let verdict = stable.map_or_else(
                    || format!("unreliable tach (last {last:.1} Hz)"),
                    |v| format!("stable {v:.1} Hz"),
                );
                eprintln!(
                    "  {pct}%  {verdict} after {seconds:.1} s, backplane {} mA",
                    ina["current_mA"]
                );
                record(
                    self.log,
                    json!({"event":"auto_step","header":FANS[self.selected].connector,"fan":FANS[self.selected].label,"duty":self.duty,"stable_Hz":stable,"elapsed_s":seconds,"ina":ina}),
                )?;
                return Ok(stable.map(|hz| {
                    let mut last = *rates.last_chunk::<5>().expect("five stable windows");
                    last.sort_by(f64::total_cmp);
                    Plateau {
                        hz,
                        range_hz: [last[0], last[4]],
                        elapsed_s: seconds,
                    }
                }));
            }
            self.wait(Duration::from_millis(650), None)?;
        }
    }

    fn reference(&mut self, original: f64) -> Result<()> {
        let hz = self
            .measure(100, 10)?
            .ok_or_else(|| Error::Failed("full-speed tach did not recover".into()))?
            .hz;
        if (hz - original).abs() > (original * 0.1).max(2.) {
            return Err(Error::Failed(format!(
                "full-speed recovery {hz:.1} Hz differs from reference {original:.1} Hz"
            )));
        }
        Ok(())
    }

    fn observe_coast(&mut self) -> Result<Duration> {
        self.message("auto_prompt", "Holding at full speed. Can you watch the blades now? Type 'ready' to begin timing spin-down, then 'stopped' when the blades stop.")?;
        while !self.wait(Duration::from_secs(1), Some("ready"))? {}
        self.set(0)?;
        let start = self.renewed;
        self.message(
            "auto_prompt",
            "Coasting now. Type 'stopped' once the blades are fully stationary.",
        )?;
        while !self.wait(Duration::from_secs(1), Some("stopped"))? {}
        Ok((self.now)().saturating_sub(start))
    }

    fn starts(&mut self, pct: u8, rest: Duration) -> Result<Option<f64>> {
        let mut slowest: f64 = 0.;
        for attempt in 1..=3 {
            eprintln!(
                "  Start trial {attempt} of 3 at {pct}%: coasting at 0% for {:.1} s",
                rest.as_secs_f64()
            );
            self.set(0)?;
            self.wait(rest, None)?;
            let Some(step) = self.measure(pct, 7)? else {
                return Ok(None);
            };
            slowest = slowest.max(step.elapsed_s);
        }
        Ok(Some(slowest))
    }

    fn fine_sweep(&mut self, coarse_low: u8, reference: f64) -> Result<Vec<u8>> {
        let mut floors = Vec::new();
        for trial in 1..=3 {
            self.reference(reference)?;
            let anchor = (coarse_low + 10).min(100);
            let top = if anchor < 100 && self.measure(anchor, 7)?.is_none() {
                self.reference(reference)?;
                100
            } else {
                anchor
            };
            let mut last_good = top;
            for pct in (0..top).rev() {
                if self.measure(pct, 7)?.is_none() {
                    break;
                }
                if pct == 0 {
                    return Err(Error::Failed(
                        "tach stayed reliable with supply duty at 0%".into(),
                    ));
                }
                last_good = pct;
            }
            floors.push(last_good);
            self.message(
                "auto_finding",
                &format!(
                    "Fine descent {trial} of 3: last reliable {last_good}%, first unreliable {}%.",
                    last_good - 1
                ),
            )?;
        }
        Ok(floors)
    }

    pub(super) fn run(&mut self, coast: Option<u64>) -> Result<Value> {
        self.message(
            "auto_phase",
            "Phase 1 of 4 · Full-speed reference: holding 100% for at least 30 s.",
        )?;
        let baseline = self
            .measure(100, 30)?
            .ok_or_else(|| Error::Failed("no stable full-speed tach reference".into()))?;
        let reference = baseline.hz;
        self.message(
            "auto_phase",
            &format!("Phase 2 of 4 · Full speed {reference:.1} Hz (settled range {:.1}–{:.1} Hz). Descending in 5-point steps.", baseline.range_hz[0],baseline.range_hz[1]),
        )?;
        let mut coarse_low = None;
        for pct in (0..=95).rev().step_by(5) {
            let good = self.measure(pct, 7)?.is_some();
            if !good {
                coarse_low = Some(pct);
                break;
            }
        }
        let low = coarse_low.ok_or_else(|| {
            Error::Failed(
                "tach stayed reliable down to 0%; verify fan drive and tach wiring".into(),
            )
        })?;
        self.message("auto_phase",&format!("Phase 3 of 4 · Coarse bracket {}–{}%. Rechecking full speed and refining in 1-point steps on three descents.",low,low+5))?;
        let floors = self.fine_sweep(low, reference)?;
        let floor = *floors.iter().max().unwrap();
        self.message(
            "auto_phase",
            &format!(
                "Phase 4 of 4 · Running floors {floors:?}%. Qualifying direct starts from rest."
            ),
        )?;
        self.reference(reference)?;
        let coast_time = if let Some(seconds) = coast {
            Duration::from_secs(seconds)
        } else {
            self.observe_coast()?
        };
        let rest = coast_time + Duration::from_secs(2).max(coast_time / 4);
        self.message(
            "auto_finding",
            &format!(
                "Coast time {:.1} s; using {:.1} s at 0% before every start.",
                coast_time.as_secs_f64(),
                rest.as_secs_f64()
            ),
        )?;
        let mut high = 100;
        let mut qualified = self.starts(high, rest)?.ok_or_else(|| {
            Error::Failed("100% did not produce reliable tach on all three direct starts".into())
        })?;
        let mut failed = 0;
        let mut pct = floor.clamp(1, 99);
        while high - failed > 1 {
            let finding = if let Some(seconds) = self.starts(pct, rest)? {
                high = pct;
                qualified = seconds;
                format!("{pct}% passed 3 of 3 starts from rest.")
            } else {
                failed = pct;
                format!("{pct}% failed the start check.")
            };
            self.message("auto_finding", &finding)?;
            pct = failed + (high - failed) / 2;
        }
        let header = FANS[self.selected].label;
        let seconds = coast_time.as_secs_f64();
        let wait = rest.as_secs_f64();
        let coast_arg = coast_time.as_secs() + u64::from(coast_time.subsec_nanos() > 0);
        let reusable = (coast_arg <= 3600).then_some(coast_arg.max(1));
        let repeat = reusable.map_or_else(
            || "This exceeds the 3600 s limit for unattended calibration.".to_owned(),
            |arg| format!("To skip timing the blades next time, enter '{header} auto {arg}'."),
        );
        let source = if coast.is_some() {
            "supplied"
        } else {
            "observed"
        };
        let result = json!({"full_speed_Hz":reference,"estimated_full_speed_RPM":reference*30.0,"assumed_pulses_per_rev":2, "full_speed_range_Hz":baseline.range_hz,"coarse_unreliable_percent":low,
          "running_floor_trials_percent":floors,"tach_running_floor_percent":floor,
          "start_duty_percent":high,"longest_time_to_stable_feedback_s":qualified,
          "spin_down_s":seconds,"spin_down_source":source,"repeat_auto_seconds":reusable,
          "coast_wait_s":wait,"start_trials_required":3});
        self.message("auto_finding", &format!(
            "Calibration complete. At 100% duty, tach measured {reference:.1} Hz.\n  \
             Running range for reliable tach feedback is {floor}–100% duty. The three downward duty sweeps reached {}%, {}%, and {}%.\n  \
             From rest, {high}% was the lowest duty to pass 3 of 3 starts. The slowest took {qualified:.1} s to confirm stable tach.\n  \
             Spin-down took {seconds:.1} s ({source}). Each start trial waited {wait:.1} s at 0%, including margin. {repeat}",
            floors[0], floors[1], floors[2],
        ))?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn stability_requires_a_plateau_not_twitches_or_coasting() {
        assert_eq!(stable_rate(&[57., 56., 57., 56., 57.]), Some(57.));
        assert_eq!(stable_rate(&[1., 0., 1., 0., 1.]), None);
        assert_eq!(stable_rate(&[50., 49., 48., 47., 46.]), None);
        assert_eq!(stable_rate(&[8., 8., 8., 8.]), None);
    }

    // Simulated wall clock and the same diagnostic replies used by the installed
    // firmware. This motor needs 90% to start, then runs down to 83%.
    #[test]
    fn four_phases_distinguish_start_and_running_and_hold_other_fan() {
        let ms = Cell::new(0u64);
        let now = || Duration::from_millis(ms.get());
        let spinning = Cell::new(false);
        let last_command = Cell::new(0);
        let mut previous = 0;
        let mut starts = Vec::new();
        let mut exchange = |args: &[String]| -> super::super::CliResult<Value> {
            let t = ms.get();
            match args[0].as_str() {
                "fan-duty" => {
                    assert!(t - last_command.replace(t) < 30_000, "override expired");
                    let p = args[2].parse::<u8>().unwrap();
                    assert_eq!(args[1], "42");
                    if previous == 0 && p > 0 {
                        starts.push((p, t));
                    }
                    spinning.set(p >= 90 || (spinning.get() && p >= 83));
                    previous = p;
                    Ok(json!({"fan1_percent":42,"fan2_percent":p}))
                }
                "backplane-fan-tach" => Ok(json!({"sequence":(t/1000)%65536,"window_us":1_000_000,
                    "max_gap_us":650,"fan1_edges":12,"fan2_edges":if spinning.get(){57}else{0}})),
                "backplane-ina-sample" => Ok(json!({"current_mA":36})),
                _ => panic!("unexpected command"),
            }
        };
        let mut log = temp_log("four-phases");
        let mut bench = Bench {
            selected: 1,
            duty: [42, 100],
            exchange: &mut exchange,
            log: &mut log,
            now: &now,
            renewed: Duration::ZERO,
            poll: &mut |d| {
                ms.set(ms.get() + u64::try_from(d.as_millis()).unwrap());
                Ok(None)
            },
        };
        let result = bench.run(Some(8)).unwrap();
        assert_eq!(result["running_floor_trials_percent"], json!([83, 83, 83]));
        assert_eq!(result["coarse_unreliable_percent"], 80);
        assert_eq!(result["start_duty_percent"], 90);
        assert!(starts.iter().filter(|(p, _)| *p == 90).count() >= 3);
        assert_eq!(result["spin_down_s"], 8.);
        assert_eq!(result["repeat_auto_seconds"], 8);
        assert_eq!(result["spin_down_source"], "supplied");
        assert_eq!(result["coast_wait_s"], 10.);
    }

    #[test]
    fn operator_wait_holds_full_speed_and_is_excluded_from_coast_time() {
        let ms = Cell::new(0u64);
        let mut commands = Vec::new();
        let mut log = temp_log("coast-ready");
        let mut bench = Bench {
            selected: 0,
            duty: [100, 42],
            log: &mut log,
            renewed: Duration::ZERO,
            now: &|| Duration::from_millis(ms.get()),
            exchange: &mut |args| {
                let pct = args[1].parse::<u8>().unwrap();
                assert_eq!(args[2], "42");
                commands.push((ms.get(), pct));
                Ok(json!({"fan1_percent":pct, "fan2_percent":42}))
            },
            poll: &mut |duration| {
                ms.set(ms.get() + u64::try_from(duration.as_millis()).unwrap());
                assert!(ms.get() <= 48_000, "missed operator input");
                Ok(match ms.get() {
                    4_000 | 48_000 => Some("stopped".into()),
                    40_000 => Some("ready".into()),
                    _ => None,
                })
            },
        };
        assert_eq!(bench.observe_coast().unwrap(), Duration::from_secs(8));
        assert_eq!(
            commands,
            [
                (8_000, 100),
                (16_000, 100),
                (24_000, 100),
                (32_000, 100),
                (40_000, 0)
            ]
        );
    }

    fn temp_log(label: &str) -> File {
        let p = std::env::temp_dir().join(format!("pdcan-{label}-{}", std::process::id()));
        let log = File::create(&p).unwrap();
        std::fs::remove_file(p).unwrap();
        log
    }

    #[test]
    fn frozen_tach_cannot_qualify_even_with_plausible_counts() {
        let ms = Cell::new(0u64);
        let mut log = temp_log("stale");
        let mut bench = Bench {
            selected: 0,
            duty: [100, 10],
            log: &mut log,
            renewed: Duration::ZERO,
            now: &|| Duration::from_millis(ms.get()),
            poll: &mut |d| {
                ms.set(ms.get() + u64::try_from(d.as_millis()).unwrap());
                Ok(None)
            },
            exchange: &mut |args| {
                Ok(if args[0] == "fan-duty" {
                    json!({"fan1_percent":100,"fan2_percent":10})
                } else {
                    json!({"sequence":13,"window_us":1_000_000,"max_gap_us":511,"fan1_edges":57})
                })
            },
        };
        assert!(
            matches!(bench.run(Some(8)),Err(Error::Failed(reason)) if reason.contains("advancing"))
        );
    }
}
