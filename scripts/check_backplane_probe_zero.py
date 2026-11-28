# /// script
# requires-python = ">=3.10"
# dependencies = ["python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Record grounded probes, then compare TP3 and TP4 against a handheld DMM."""

import argparse
import csv
import json
import math
import os
from datetime import datetime, timezone
from pathlib import Path
from statistics import mean

import vxi11

from capture_backplane_startup import configure, read_channel


def prompt_volts(label):
    while True:
        try:
            volts = float(input(f"Enter the DMM reading in volts for {label}: "))
            if math.isfinite(volts):
                return volts
        except ValueError:
            pass
        print("Enter a finite number such as 3.3560.")


def snapshot(scope, folder, stage):
    scope.write(":STOP")
    scope.ask("*OPC?")
    axis, ch1 = read_channel(scope, 1)
    axis2, ch2 = read_channel(scope, 2)
    if axis != axis2:
        raise ValueError("Channel time axes differ")
    dx, origin, reference = axis
    with (folder / f"{stage}.csv").open("x", newline="") as output:
        writer = csv.writer(output)
        writer.writerow(["time_s", "CH1_V", "CH2_V"])
        for i, (a, b) in enumerate(zip(ch1, ch2)):
            writer.writerow([f"{(i-reference)*dx+origin:.12g}", f"{a:.8g}", f"{b:.8g}"])
    result = {}
    for name, samples in [("CH1", ch1), ("CH2", ch2)]:
        result[name] = {"mean_V": mean(samples), "min_V": min(samples), "max_V": max(samples)}
        print(f"{stage} {name} mean {mean(samples):.3f} V, range {min(samples):.3f} to {max(samples):.3f} V")
    return result


def run(scope, dest):
    identity = scope.ask("*IDN?").strip()
    if identity.split(",")[1:2] not in (["DS1054Z"], ["DS1104Z"]):
        raise ValueError(f"Unexpected scope: {identity}")
    stamp = datetime.now(timezone.utc)
    folder = dest / stamp.strftime("probe-check-%Y%m%dT%H%M%S.%fZ")
    folder.mkdir(parents=True)
    print(f"Saving each stage in {folder}")
    report = {"scope": identity, "started_utc": stamp.isoformat()}
    summary = folder / "summary.json"
    configure(scope)
    scope.write(":TRIG:SWE AUTO;:TIM:OFFS 0")
    error = scope.ask(":SYST:ERR?")
    if int(error.split(",")[0]):
        raise RuntimeError(f"Scope rejected AUTO setup: {error}")
    print("Supply OFF. Confirm TP3 and TP4 discharged with DMM. Set both probes to 10x.")
    input("Clip both grounds and touch both tips to TP5/GND. Press Enter when steady. ")
    report["ground"] = snapshot(scope, folder, "ground")
    summary.write_text(json.dumps(report, indent=2) + "\n")
    # One approximate ADC count on the selected 1 and 5 V/div ranges.
    for channel, limit in [("CH1", 0.05), ("CH2", 0.25)]:
        if abs(report["ground"][channel]["mean_V"]) > limit:
            print(f"Stop with power off: {channel} grounded mean exceeds ±{limit} V.")
            return

    print("Power OFF. Move CH1 to TP3 and CH2 to TP4. Keep both grounds on TP5.")
    for stage, channel, nominal in [("TP3", "CH1", 3.3), ("TP4", "CH2", 12.0)]:
        scope.write(":RUN")
        input(f"With power OFF, connect DMM from {stage} to TP5. Press Enter when connected. ")
        print("Enable the unloaded 24 V / 100 mA supply. If voltage is abnormal, switch off immediately.")
        response = input("When steady, note the DMM value and press Enter to freeze. If already switched off, type OFF: ")
        if response.strip():
            scope.write(":STOP")
            report[stage] = {"stopped_by_operator": True, "dmm_V": prompt_volts(stage)}
            summary.write_text(json.dumps(report, indent=2) + "\n")
            return
        scope.write(":STOP")
        print("Frozen. Switch the supply OFF now.")
        result = snapshot(scope, folder, stage)
        measured = prompt_volts(stage)
        delta = result[channel]["mean_V"] - measured
        result.update(dmm_V=measured, scope_minus_dmm_V=delta)
        report[stage] = result
        summary.write_text(json.dumps(report, indent=2) + "\n")
        print(f"{stage} scope minus DMM: {delta:+.3f} V")
        if abs(measured - nominal) > 0.05 * nominal or abs(delta) > 0.05 * nominal:
            print("Stop with power off. Reading or scope/DMM difference exceeds the 5% comparison window.")
            return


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
        run(scope, args.out)
    finally:
        scope.close()


if __name__ == "__main__":
    main()
