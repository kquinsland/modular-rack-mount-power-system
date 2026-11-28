//! Operator-observed calibration on a backplane running the bench diagnostic.
mod automatic;
mod save;
use crate::error::{CliError, CliResult};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use pdcan_types::hardware::backplane_rev_a::FANS;
const HELP: &str =
    "FAN1 (J9) / FAN2 (J11) selects a fan. Enter a duty (0–100), + or - for 1%, or +5 / -5.
You can also type 'fan1 85' or 'fan2 -5'. The other fan keeps its setting.
mark <observation> records what you see, e.g. 'mark first motion' or 'mark stalled'.
fan1 auto or fan2 auto resets that fan's result and runs four calibration phases.
Optional: 'fan1 auto 12' supplies a measured full-speed coast time in seconds.
result shows the selected fan's latest automatic result.
save MIN MAX no-boost|boost|boost=SECONDS [PULSES_PER_REV] stores the selected fan's completed calibration.
Boost permits a brief startup at its measured start duty, even above MAX. Default tach assumption is 2 pulses/rev.
read shows tach and backplane input current. quit resumes saved settings on both fans. help repeats these instructions.";

fn io_error(e: &io::Error) -> CliError {
    CliError::Artifact(e.to_string())
}

fn timestamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn record(log: &mut File, mut event: Value) -> CliResult<()> {
    event["unix_ms"] = json!(timestamp());
    writeln!(log, "{event}")
        .and_then(|()| log.flush())
        .map_err(|e| io_error(&e))
}

fn fan_index(text: &str) -> Option<usize> {
    FANS.iter().position(|fan| {
        fan.label.eq_ignore_ascii_case(text) || fan.connector.eq_ignore_ascii_case(text)
    })
}

fn percent(text: &str, current: u8) -> Option<u8> {
    let val = match text {
        "+" => i16::from(current) + 1,
        "-" => i16::from(current) - 1,
        _ if text.starts_with(['+', '-']) => {
            i16::from(current).checked_add(text.parse::<i16>().ok()?)?
        }
        _ => text.parse::<i16>().ok()?,
    };
    (0..=100).contains(&val).then(|| u8::try_from(val).unwrap())
}

type Exchange<'a> = dyn FnMut(&[String]) -> CliResult<Value> + 'a;

fn drive(exchange: &mut Exchange<'_>, duty: [u8; 2]) -> CliResult<()> {
    let ack = exchange(&["fan-duty".into(), duty[0].to_string(), duty[1].to_string()])?;
    if ack["fan1_percent"] != duty[0] || ack["fan2_percent"] != duty[1] {
        return Err(CliError::Codec(format!("unexpected fan-duty reply {ack}")));
    }
    Ok(())
}

fn prompt(index: usize, duty: [u8; 2]) -> CliResult<()> {
    eprint!(
        "{} [FAN1 {}%  FAN2 {}%]> ",
        FANS[index].label, duty[0], duty[1]
    );
    io::stderr().flush().map_err(|e| io_error(&e))
}

fn run_auto(
    selected: usize,
    duty: [u8; 2],
    coast: Option<u64>,
    log: &mut File,
    exchange: &mut Exchange<'_>,
    input: &mpsc::Receiver<io::Result<String>>,
    stop: &AtomicBool,
) -> CliResult<std::ops::ControlFlow<(), Option<Value>>> {
    record(
        log,
        json!({"event":"auto_reset","header":FANS[selected].connector,"fan":FANS[selected].label}),
    )?;
    eprintln!(
        "Cleared {} calibration result. Enter 'abort' to return to the prompt.",
        FANS[selected].label
    );
    let origin = Instant::now();
    let outcome = automatic::Bench {
        selected,
        duty,
        exchange,
        log,
        now: &|| origin.elapsed(),
        renewed: Duration::ZERO,
        poll: &mut |timeout| {
            if stop.load(Ordering::Relaxed) {
                return Err(automatic::Error::Quit);
            }
            match input.recv_timeout(timeout) {
                Ok(line) => Ok(Some(line.map_err(|e| io_error(&e))?)),
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(automatic::Error::Quit),
            }
        },
    }
    .run(coast);
    match outcome {
        Ok(value) => {
            record(
                log,
                json!({"event":"auto_result","header":FANS[selected].connector,"fan":FANS[selected].label,"result":value}),
            )?;
            return Ok(std::ops::ControlFlow::Continue(Some(value)));
        }
        Err(error) => {
            let message = match &error {
                automatic::Error::Failed(reason) => reason.as_str(),
                automatic::Error::Cancel | automatic::Error::Quit => {
                    "cancelled by operator or end of input"
                }
                automatic::Error::Io(e) => &e.to_string(),
            };
            eprintln!("{} auto ended: {message}", FANS[selected].label);
            record(
                log,
                json!({"event":"auto_error","header":FANS[selected].connector,"fan":FANS[selected].label,"message":message}),
            )?;
            match error {
                automatic::Error::Quit => return Ok(std::ops::ControlFlow::Break(())),
                automatic::Error::Io(e) => return Err(e),
                _ => (),
            }
        }
    }
    Ok(std::ops::ControlFlow::Continue(None))
}

fn record_observation(
    log: &mut File,
    exchange: &mut Exchange<'_>,
    selected: usize,
    duty: [u8; 2],
    changed: Instant,
    first: &str,
    rest: &str,
) -> CliResult<()> {
    let elapsed = changed.elapsed().as_secs_f64();
    let mut event = json!({"event":first,"header":FANS[selected].connector,"fan":FANS[selected].label,"duty":duty,"seconds_since_change":elapsed,"note":rest});
    // Save the operator's mark even if a subsequent CAN read fails.
    record(log, event.clone())?;
    let tach = exchange(&["backplane-fan-tach".into()])?;
    let ina = exchange(&["backplane-ina-sample".into()])?;
    eprintln!(
        "FAN1 {:.1} Hz   FAN2 {:.1} Hz   backplane {} mA   {:.1} s at this duty{}",
        tach["fan1_Hz"].as_f64().unwrap_or_default(),
        tach["fan2_Hz"].as_f64().unwrap_or_default(),
        ina["current_mA"],
        elapsed,
        if elapsed < 2.0 {
            " (tach window may include previous duty)"
        } else {
            ""
        }
    );
    event["event"] = "sample".into();
    event["tach"] = tach;
    event["ina"] = ina;
    record(log, event)
}

fn coast_time(mut words: std::str::SplitWhitespace<'_>) -> Result<Option<u64>, ()> {
    match (words.next(), words.next()) {
        (None, None) => Ok(None),
        (Some(arg), None) => arg
            .parse()
            .ok()
            .filter(|v| (1..=3600).contains(v))
            .map(Some)
            .ok_or(()),
        _ => Err(()),
    }
}

fn keyboard() -> mpsc::Receiver<io::Result<String>> {
    let (sender, input) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    input
}

fn session(log: &mut File, exchange: &mut Exchange<'_>, stop: &AtomicBool) -> CliResult<()> {
    let input = keyboard();
    let mut results: [Option<Value>; 2] = [None, None];
    let mut selected = 0;
    let mut duty = [100, 100];
    drive(exchange, duty)?;
    let mut renewed = Instant::now();
    let mut changed = renewed;
    record(log, json!({"event":"duty","duty":duty}))?;
    eprintln!("{HELP}");
    prompt(selected, duty)?;
    while !stop.load(Ordering::Relaxed) {
        if renewed.elapsed() >= Duration::from_secs(25) {
            return Err(CliError::Timeout("fan override continuity lost".into()));
        }
        if renewed.elapsed() >= Duration::from_secs(8) {
            drive(exchange, duty)?;
            renewed = Instant::now();
        }
        let line = match input.recv_timeout(Duration::from_millis(200)) {
            Ok(line) => line.map_err(|e| io_error(&e))?,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let (first, rest) = line
            .trim()
            .split_once(char::is_whitespace)
            .unwrap_or((line.trim(), ""));
        let rest = rest.trim();
        match first {
            "quit" | "q" | "exit" => break,
            "help" => eprintln!("{HELP}"),
            "mark" if rest.is_empty() => eprintln!("Enter a blade observation after 'mark'."),
            "read" | "mark" => {
                record_observation(log, exchange, selected, duty, changed, first, rest)?;
            }
            _ => {
                let header = fan_index(first);
                if let Some(index) = header {
                    selected = index;
                }
                let setting = if header.is_some() { rest } else { line.trim() };
                let mut words = setting.split_whitespace();
                let cmd = words.next();
                if cmd == Some("auto") {
                    let Ok(coast) = coast_time(words) else {
                        eprintln!(
                            "Use 'auto' or 'auto SECONDS' with a measured full-speed coast time of 1–3600 s."
                        );
                        prompt(selected, duty)?;
                        continue;
                    };
                    results[selected] = None;
                    match run_auto(selected, duty, coast, log, exchange, &input, stop)? {
                        std::ops::ControlFlow::Break(()) => break,
                        std::ops::ControlFlow::Continue(result) => results[selected] = result,
                    }
                    drive(exchange, duty)?;
                    renewed = Instant::now();
                    changed = renewed;
                    record(log, json!({"event":"auto_restore_manual","duty":duty}))?;
                    eprintln!(
                        "Restored manual duty: FAN1 {}%, FAN2 {}%.",
                        duty[0], duty[1]
                    );
                } else if cmd == Some("save") {
                    save::console(selected, results[selected].as_ref(), words, exchange, log)?;
                } else if setting == "result" {
                    if let Some(value) = &results[selected] {
                        eprintln!("{} {value}", FANS[selected].label);
                    } else {
                        eprintln!(
                            "{} has no completed automatic result in this session.",
                            FANS[selected].label
                        );
                    }
                } else if !setting.is_empty() {
                    if let Some(value) = percent(setting, duty[selected]) {
                        let mut next = duty;
                        next[selected] = value;
                        drive(exchange, next)?;
                        renewed = Instant::now();
                        if next != duty {
                            changed = renewed;
                        }
                        duty = next;
                        record(
                            log,
                            json!({"event":"duty","header":FANS[selected].connector,"fan":FANS[selected].label,"duty":duty}),
                        )?;
                    } else {
                        eprintln!("Enter a duty or step that stays within 0–100, or 'help'.");
                    }
                }
            }
        }
        prompt(selected, duty)?;
    }
    Ok(())
}

pub fn run(
    interface: &str,
    path: Option<&Path>,
    mut exchange: impl FnMut(&[String]) -> CliResult<Value>,
) -> CliResult<()> {
    let path = path.map_or_else(
        || {
            let dir = std::env::var_os("BENCH_CAPTURE_DIR")
                .map_or_else(|| PathBuf::from("."), PathBuf::from);
            dir.join(format!(
                "fan-calibration-{}-{}.jsonl",
                timestamp(),
                std::process::id()
            ))
        },
        Path::to_path_buf,
    );
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| io_error(&e))?;
    }
    let mut log = File::create_new(&path)
        .map_err(|e| CliError::Artifact(format!("{}: {e}", path.display())))?;
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(sig, Arc::clone(&stop)).map_err(|e| io_error(&e))?;
    }
    eprintln!("Logging to {}", path.display());
    record(
        &mut log,
        json!({"event":"start","interface":interface,"node":2,"channels":FANS.each_ref().map(|f| f.connector),"fan_labels":FANS.each_ref().map(|f| f.label),"supply_pwm_Hz":50}),
    )?;
    let result = session(&mut log, &mut exchange, &stop);
    match exchange(&["fan-release".into()]) {
        Ok(ack) => {
            record(&mut log, json!({"event":"release","readback":ack}))?;
            eprintln!("Resumed backplane fan policy. {ack}");
        }
        Err(err) => {
            eprintln!(
                "Fan override release unconfirmed. On older firmware or loss of CAN, the last manual override expires after 30 seconds."
            );
            result?;
            return Err(err);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn abort_records_only_selected_header_reset_and_no_result() {
        let path =
            std::env::temp_dir().join(format!("pdcan-auto-abort-{}.jsonl", std::process::id()));
        let mut log = File::create(&path).unwrap();
        let (tx, rx) = mpsc::channel();
        tx.send(Ok("abort".into())).unwrap();
        let mut sent = Vec::new();
        let outcome = run_auto(
            1,
            [35, 68],
            None,
            &mut log,
            &mut |cmd| {
                sent.push(cmd.to_vec());
                Ok(json!({"fan1_percent":35,"fan2_percent":100}))
            },
            &rx,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(matches!(outcome, std::ops::ControlFlow::Continue(None)));
        assert_eq!(sent, vec![vec!["fan-duty", "35", "100"]]);
        let text = fs::read_to_string(&path).unwrap();
        fs::remove_file(path).unwrap();
        let events: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.first().unwrap()["event"], "auto_reset");
        assert_eq!(events.last().unwrap()["event"], "auto_error");
        assert!(
            events
                .iter()
                .all(|e| e["header"] == "J11" && e["fan"] == "FAN2" && e["event"] != "auto_result")
        );
    }

    #[test]
    fn fan_selection_accepts_labels_and_rev_a_headers() {
        for (text, expected) in [
            ("Fan1", Some(0)),
            ("J9", Some(0)),
            ("FAN2", Some(1)),
            ("j11", Some(1)),
            ("fan0", None),
        ] {
            assert_eq!(fan_index(text), expected);
        }
    }

    #[test]
    fn steps_are_relative_and_never_wrap() {
        assert_eq!(percent("+", 84), Some(85));
        assert_eq!(percent("-5", 10), Some(5));
        assert_eq!(percent("85", 10), Some(85));
        for (text, current) in [
            ("-1", 0),
            ("+1", 100),
            ("+32767", 99),
            ("101", 0),
            ("abc", 0),
        ] {
            assert_eq!(percent(text, current), None);
        }
    }
}
