# /// script
# requires-python = ">=3.10"
# dependencies = ["python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Capture unloaded C10 ripple using one 10x probe on CH2 of the bench Rigol."""

import argparse
import csv
import json
import os
import time
from datetime import datetime, timezone
from pathlib import Path
from statistics import pstdev

import vxi11

from capture_backplane_startup import read_channel


def check_errors(scope):
    error = scope.ask(":SYST:ERR?")
    if int(error.split(",")[0]):
        raise RuntimeError(f"Rigol rejected the setup: {error}")


def configure(scope, *, scale=5, offset=-5, timebase=0.00005, edge_level=None):
    identity = scope.ask("*IDN?").strip()
    if identity.split(",")[1:2] not in (["DS1054Z"], ["DS1104Z"]):
        raise ValueError(f"Unexpected scope: {identity}")
    scope.write("*CLS")
    scope.write(":RUN")
    scope.write(":CHAN2:DISP ON;:CHAN1:DISP OFF;:CHAN3:DISP OFF;:CHAN4:DISP OFF")
    scope.write(":CHAN2:PROB 10;:CHAN2:UNIT VOLT;:CHAN2:COUP DC;:CHAN2:INV OFF")
    scope.write(f":CHAN2:SCAL {scale};:CHAN2:OFFS {offset};:CHAN2:BWL 20M")
    scope.write(f":TIM:MODE MAIN;:TIM:SCAL {timebase};:TIM:OFFS 0")
    scope.write(":ACQ:TYPE NORM;:ACQ:MDEP 120000")
    scope.write(":TRIG:MODE EDGE;:TRIG:EDGE:SOUR CHAN2;:TRIG:SWE AUTO")
    if edge_level is not None:
        scope.write(f":TRIG:COUP DC;:TRIG:EDGE:SLOP POS;:TRIG:EDGE:LEV {edge_level};:TRIG:SWE NORM")
    check_errors(scope)
    return identity


def capture(scope, dest):
    identity = configure(scope)
    print("Ready. CH2 tip on C10 pad 1, spring on pad 2. Enable the unloaded supply.", flush=True)
    deadline = time.monotonic() + 180
    consecutive = 0
    while consecutive < 3:
        time.sleep(0.4)
        dc = float(scope.ask(":MEAS:ITEM? VAVG,CHAN2"))
        consecutive = consecutive + 1 if 11.4 <= dc <= 12.6 else 0
        if time.monotonic() > deadline:
            raise TimeoutError(f"C10 did not settle inside 11.4–12.6 V. Last scope mean: {dc:g} V")
    print(f"C10 DC check: {dc:.2f} V. Hold the probe steady for the ripple capture.", flush=True)
    scope.write(":CHAN2:COUP AC;:CHAN2:OFFS 0;:TRIG:EDGE:LEV 0")
    # Widen the range if the trace approaches either edge of the eight-division display.
    for scale in (0.02, 0.05, 0.1, 0.2, 0.5, 1.0):
        scope.write(f":CHAN2:SCAL {scale}")
        scope.write(":RUN")
        time.sleep(1.0)
        scope.write(":STOP")
        scope.ask("*OPC?")
        if scope.ask(":CHAN2:COUP?").strip() != "AC" or scope.ask(":CHAN2:BWL?").strip() != "20M":
            raise RuntimeError("Scope did not confirm AC coupling and the 20 MHz bandwidth limit")
        scale_used = float(scope.ask(":CHAN2:SCAL?"))
        axis, samples = read_channel(scope, 2, points=120_000)
        check_errors(scope)
        if max(abs(min(samples)), abs(max(samples))) < 3.8 * scale_used:
            break
    else:
        raise ValueError("Ripple reached the screen edge even at 1 V/div. Inspect the stopped trace.")
    print("Capture frozen. You can switch the supply off.", flush=True)
    save_record(dest, identity, dc, scale_used, axis, samples)


def save_record(dest, identity, dc, scale_used, axis, samples, *, ground=False, supply=None, capacitor="C10"):
    dx, origin, reference = axis
    name = f"{capacitor.lower()}-{'ground' if ground else 'ripple'}"
    folder = dest / f"{name}-{datetime.now(timezone.utc):%Y%m%dT%H%M%S.%fZ}"
    folder.mkdir(parents=True)
    with (folder / "waveforms.csv").open("x", newline="") as output:
        writer = csv.writer(output)
        writer.writerow(["time_s", f"{capacitor}_GND_AC_V" if ground else f"{capacitor}_AC_V"])
        for i, value in enumerate(samples):
            writer.writerow([f"{(i-reference)*dx+origin:.12g}", f"{value:.8g}"])
    summary = {"scope": identity, "channel": f"CH2 grounded at {capacitor} pad 2" if ground else f"CH2 across {capacitor}", "dc_before_capture_V": dc,
               "coupling": "AC", "bandwidth_limit_Hz": 20_000_000, "scale_V_div": scale_used,
               "points": len(samples), "sample_interval_s": dx, "sample_rate_Sa_s": 1 / dx,
               "window_s": len(samples)*dx, "min_V": min(samples), "max_V": max(samples),
               "peak_to_peak_mV": 1000*(max(samples)-min(samples)), "ac_rms_mV": 1000*pstdev(samples)}
    if supply is not None:
        summary["rd6006"] = supply
        summary["near_screen_edge"] = max(abs(min(samples)), abs(max(samples))) >= 3.8 * scale_used
    report = json.dumps(summary, indent=2)
    (folder / "summary.json").write_text(report + "\n")
    print(report, f"Saved {folder}", sep="\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default=os.getenv("SCOPE_IP"))
    parser.add_argument("--out", type=Path, default=Path(os.environ.get("BENCH_CAPTURE_DIR", Path.home() / "bench-captures")).expanduser())
    args = parser.parse_args()
    if not args.host:
        parser.error("Set SCOPE_IP or pass --host")
    scope = vxi11.Instrument(args.host)
    scope.timeout = 10
    try:
        capture(scope, args.out)
    finally:
        scope.close()


if __name__ == "__main__":
    main()
