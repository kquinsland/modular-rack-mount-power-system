# /// script
# requires-python = ">=3.10"
# dependencies = ["python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Capture one unloaded backplane startup on a Rigol DS1054Z or DS1104Z."""

import argparse
import csv
import json
import os
import time
from datetime import datetime, timezone
from pathlib import Path
from statistics import mean

import vxi11


POINTS = 60_000  # One RAW BYTE transfer per channel.


def configure(scope, transient=False, *, j8=False):
    scope.write("*CLS")
    scope.write(":RUN")
    scope.write(":CHAN3:DISP OFF;:CHAN4:DISP OFF")
    channels = [(1, 5, -10), (2, 5, -5)] if j8 else [(1, 1, -1), (2, 5, -5)]
    for ch, scale, vertical_offset in channels:
        for setting in ["DISP ON", "PROB 10", "COUP DC", "INV OFF", "BWL OFF",
                        "UNIT VOLT", f"SCAL {scale}", f"OFFS {vertical_offset}"]:
            scope.write(f":CHAN{ch}:{setting}")
    scale, offset, trigger_v = (5e-6, 0, 3.8) if transient else (0.005, 0.015, 1.0)
    if j8:
        scale, offset, trigger_v = 0.020, 0.060, 2.0
    scope.write(f":TIM:MODE MAIN;:TIM:SCAL {scale};:TIM:OFFS {offset}")
    scope.write(f":ACQ:TYPE NORM;:ACQ:MDEP {POINTS}")
    scope.write(":TRIG:MODE EDGE;:TRIG:COUP DC;:TRIG:EDGE:SOUR CHAN1")
    scope.write(f":TRIG:EDGE:SLOP POS;:TRIG:EDGE:LEV {trigger_v}")
    error = scope.ask(":SYST:ERR?")
    if int(error.split(",")[0]):
        raise RuntimeError(f"Scope rejected the setup: {error}")


def read_channel(scope, channel, points=POINTS):
    scope.write(f":WAV:SOUR CHAN{channel};:WAV:MODE RAW;:WAV:FORM BYTE")
    scope.write(f":WAV:STAR 1;:WAV:STOP {points}")
    fmt, _, n, _, dx, x0, xr, dy, y0, yr = map(float, scope.ask(":WAV:PRE?").split(","))
    block = scope.ask_raw(b":WAV:DATA?")
    if block[:1] != b"#" or block[1:2] not in b"123456789" or len(block) < 3:
        raise ValueError(f"CH{channel}: missing waveform block header")
    start = 2 + int(block[1:2])
    size = int(block[2:start])
    data = block[start:start + size]
    if fmt != 0 or n != points or len(data) != size or size != points or dx <= 0:
        raise ValueError(f"CH{channel}: incomplete or unexpected RAW BYTE record")
    volts = [(sample - y0 - yr) * dy for sample in data]
    return (dx, x0, xr), volts


def capture(scope, dest, transient=False, *, j8_limit_ma=None):
    identity = scope.ask("*IDN?").strip()
    fields = [field.strip().upper() for field in identity.split(",")]
    if len(fields) < 2 or fields[1] not in {"DS1054Z", "DS1104Z"}:
        raise ValueError(f"Expected DS1054Z or DS1104Z, found {identity}")
    j8 = j8_limit_ma is not None
    configure(scope, transient, j8=j8)
    rate = float(scope.ask(":ACQ:SRAT?"))
    level = float(scope.ask(":TRIG:EDGE:LEV?"))
    print(f"Scope reports {rate / 1e6:g} MSa/s, CH1 rising at {level:g} V.", flush=True)
    if transient and rate < 499e6:
        scope.write(":STOP")
        raise RuntimeError("Scope did not accept the 500 MSa/s transient setup.")
    scope.write(":SING")
    try:
        deadline = time.monotonic() + 8
        while scope.ask(":TRIG:STAT?").strip() != "WAIT":
            if time.monotonic() > deadline:
                raise RuntimeError("Scope did not reach WAIT. Check trigger crossings and probe grounds with power off.")
            time.sleep(0.1)
        print("Armed. Enable the 24 V supply now.", flush=True)
        deadline = time.monotonic() + 180
        while scope.ask(":TRIG:STAT?").strip() != "STOP":
            if time.monotonic() > deadline:
                raise TimeoutError(f"No completed capture at the {level:g} V threshold within 180 seconds.")
            time.sleep(0.1)
    finally:
        scope.write(":STOP")

    if j8:
        print("Capture frozen. If the supply is in CC, switch it off now.", flush=True)
    axis, ch1 = read_channel(scope, 1)
    other_axis, tp4 = read_channel(scope, 2)
    if axis != other_axis:
        raise ValueError("CH1 and CH2 time axes differ")
    dx, x0, xr = axis
    stamp = datetime.now(timezone.utc)
    mode = "transient" if transient else "startup"
    ch1_label = "J8" if j8 else "TP3"
    prefix = mode
    if j8:
        mode = "j8-startup"
        prefix = f"{mode}-{j8_limit_ma}mA"
    folder = dest / f"{prefix}-{stamp:%Y%m%dT%H%M%S.%fZ}"
    folder.mkdir(parents=True)
    with (folder / "waveforms.csv").open("x", newline="") as output:
        writer = csv.writer(output)
        writer.writerow(["time_s", f"{ch1_label}_V", "TP4_V"])
        for i, (v1, v12) in enumerate(zip(ch1, tp4)):
            writer.writerow([f"{(i - xr) * dx + x0:.12g}", f"{v1:.8g}", f"{v12:.8g}"])
    summary = {"scope": identity, "read_at_utc": stamp.isoformat(), "sample_interval_s": dx,
               "points_per_channel": len(ch1), "sample_rate_Sa_s": 1 / dx,
               "mode": mode, "trigger": f"CH1 rising at {level:g} V"}
    if j8:
        summary["operator_set_current_limit_mA"] = j8_limit_ma
    for name, values in [(ch1_label, ch1), ("TP4", tp4)]:
        summary[name] = {"sampled_peak_V": max(values), "min_V": min(values),
                         "final_10pct_mean_V": mean(values[-len(values) // 10:])}
    report = json.dumps(summary, indent=2)
    (folder / "summary.json").write_text(report + "\n")
    print(report, f"Saved {folder}", sep="\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default=os.getenv("SCOPE_IP"), help="scope LAN address (default SCOPE_IP)")
    parser.add_argument("--out", type=Path, default=Path(os.environ.get("BENCH_CAPTURE_DIR", Path.cwd())).expanduser(), help="parent directory for captures")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--j8-limit-ma", type=int, choices=(100, 200),
                       help="capture J8 and TP4 at 20 ms/div, labeling the manually set PSU limit in mA")
    modes.add_argument("--transient", action="store_true",
                        help="capture at high resolution around TP3 rising through 3.8 V at 500 MSa/s")
    args = parser.parse_args()
    if not args.host:
        parser.error("Set SCOPE_IP or pass --host")
    scope = vxi11.Instrument(args.host)
    scope.timeout = 10
    try:
        capture(scope, args.out, args.transient, j8_limit_ma=args.j8_limit_ma)
    finally:
        scope.close()


if __name__ == "__main__":
    main()
