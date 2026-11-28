# /// script
# requires-python = ">=3.10"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Capture J8 and one local VIN or PGOOD signal on a single RD6006-controlled start."""

import argparse
import json
import os
import signal
import socket
import time
from datetime import datetime, timezone
from pathlib import Path

import minimalmodbus
import numpy as np

from capture_backplane_startup import configure
from capture_c10_ripple import check_errors
from capture_rd6006_c10 import disable, preflight, terminate


CONTACTS = {
    "C1": "CH2 tip on C1 pad 1, ground spring on C1 pad 2",
    "C7": "CH2 tip on C7 pad 1, ground spring on C7 pad 2",
    "PGOOD": "CH2 tip on R10 pad 2, ground on board GND (R10 pad 1 is +3.3 V)",
}


class Scope:
    """Line replies and IEEE binary blocks on the DS1000Z SCPI socket."""

    def __init__(self, connection):
        self.connection = connection
        self.reader = connection.makefile("rb")

    def write(self, command):
        self.connection.sendall(command.encode("ascii") + b"\n")

    def ask(self, command):
        self.write(command)
        return self.reader.readline().decode("ascii").strip()

    def waveform_block(self, size):
        self.write(":WAV:DATA?")
        prefix = self.reader.read(2)
        if len(prefix) != 2 or prefix[:1] != b"#" or not prefix[1:].isdigit():
            raise ValueError("Missing Rigol waveform block header")
        if int(self.reader.read(int(prefix[1:]))) != size:
            raise ValueError("Unexpected waveform block length")
        data = self.reader.read(size)
        if len(data) != size or self.reader.readline(2) not in (b"\n", b"\r\n"):
            raise ValueError("Incomplete Rigol waveform block")
        return data


def configure_check(scope, target):
    configure(scope, j8=True)
    if target == "PGOOD":
        scope.write(":CHAN2:SCAL 1;:CHAN2:OFFS -1")
        points = 60_000
        timebase, offset = 0.01, 0.03
    else:
        scope.write(":CHAN2:SCAL 5;:CHAN2:OFFS -10")
        points = 12_000_000
        timebase, offset = 0.005, 0.025
    scope.write(f":TIM:SCAL {timebase};:TIM:OFFS {offset};:ACQ:MDEP {points}")
    check_errors(scope)
    if int(float(scope.ask(":ACQ:MDEP?"))) != points:
        raise RuntimeError("Scope did not accept the requested memory depth.")
    return points


def read_record(scope, channel, points):
    scope.write(f":WAV:SOUR CHAN{channel};:WAV:MODE RAW;:WAV:FORM BYTE")
    fmt, _, count, _, dt, origin, ref, gain, zero, yref = map(float, scope.ask(":WAV:PRE?").split(","))
    if fmt != 0 or count != points or dt <= 0:
        raise RuntimeError(f"Unexpected CH{channel} waveform preamble.")
    data = np.empty(points, dtype=np.uint8)
    for first in range(0, points, 250_000):
        end = min(first + 250_000, points)
        scope.write(f":WAV:STAR {first+1};:WAV:STOP {end}")
        block = scope.waveform_block(end - first)
        data[first:end] = np.frombuffer(block, dtype=np.uint8)
    volts = (data.astype(np.float32) - zero - yref) * gain
    return (origin - ref*dt, dt), volts


def acquire(scope, psu, target, dest):
    ident = scope.ask("*IDN?").strip()
    if ident.split(",")[1:2] not in (["DS1054Z"], ["DS1104Z"]):
        raise RuntimeError(f"Unexpected scope: {ident}")
    preflight(psu)
    points = configure_check(scope, target)
    print(f"CH1 on J8 pin 2, ground on J8 pin 1. {CONTACTS[target]}. Both probes 10x.")
    input("With the rails discharged and probes secured, press Enter for one powered start. ")
    supply = preflight(psu)
    scope.write(":SING")
    try:
        deadline = time.monotonic() + 5
        while scope.ask(":TRIG:STAT?").strip() != "WAIT":
            if time.monotonic() >= deadline:
                raise RuntimeError("Scope did not arm on J8. Check discharge and ground connections.")
            time.sleep(0.05)
        try:
            psu.write_register(18, 1, functioncode=6)
            deadline = time.monotonic() + 2
            while scope.ask(":TRIG:STAT?").strip() != "STOP":
                if time.monotonic() >= deadline:
                    raise TimeoutError("J8 startup did not trigger and complete.")
                time.sleep(0.03)
            # Preserve the trace even if startup stalled or the supply tripped.
            regs = psu.read_registers(10, 9)
            supply["after_capture"] = dict(output_V=regs[0]/100, output_mA=regs[1],
                                           protection_raw=regs[6], regulation_raw=regs[7], output_raw=regs[8])
        finally:
            disable(psu)
    finally:
        scope.write(":STOP")

    records = {}
    axes = []
    for ch, label in [(1, "J8"), (2, target)]:
        print(f"Reading {points:,} samples from {label} ...", flush=True)
        axis, records[label] = read_record(scope, ch, points)
        axes.append(axis)
    check_errors(scope)
    if axes[0] != axes[1]:
        raise RuntimeError("Waveform time axes differ.")
    t0, dt = axes[0]
    stamp = datetime.now(timezone.utc)
    folder = dest / f"power-{target.lower()}-{stamp:%Y%m%dT%H%M%S.%fZ}"
    folder.mkdir(parents=True)
    np.savez_compressed(folder / "waveforms.npz", time_start_s=t0, sample_interval_s=dt, **records)
    summary = {"scope": ident, "target": target, "trigger": "J8 rising at 2 V", "rd6006": supply,
               "points_per_channel": points, "time_start_s": t0, "sample_interval_s": dt,
               "sample_rate_Sa_s": 1/dt, "time_end_s": t0 + (points-1)*dt}
    for label, values in records.items():
        idx = int(np.argmax(values))
        summary[label] = {"min_V": float(values.min()), "peak_V": float(values[idx]),
                          "peak_time_s": t0+idx*dt, "final_10pct_mean_V": float(values[-points//10:].mean(dtype=np.float64))}
    if target == "PGOOD":
        # Last low sample is more informative than a high glitch during power-up.
        low = np.flatnonzero(records[target] < 2.0)
        summary["PGOOD"]["held_above_2V_from_s"] = (
            None if len(low) and low[-1] == points-1 else t0 + (int(low[-1])+1 if len(low) else 0)*dt)
    report = json.dumps(summary, indent=2)
    (folder / "summary.json").write_text(report + "\n")
    print(report, f"Saved {folder}", sep="\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", type=str.upper, choices=CONTACTS)
    parser.add_argument("--host", default=os.getenv("SCOPE_IP"))
    parser.add_argument("--port", default=os.getenv("RD6006_PORT"), help="serial device (default RD6006_PORT)")
    parser.add_argument("--out", type=Path, default=Path(os.environ.get("BENCH_CAPTURE_DIR", Path.home() / "bench-captures")).expanduser())
    args = parser.parse_args()
    if not args.port:
        parser.error("Set RD6006_PORT in mise.local.toml or pass --port.")
    if not args.host:
        parser.error("Set SCOPE_IP or pass --host")
    signal.signal(signal.SIGTERM, terminate)
    psu = minimalmodbus.Instrument(args.port, 1)
    psu.serial.baudrate = 115200
    psu.serial.timeout = 0.5
    try:
        with socket.create_connection((args.host, 5555), timeout=5) as connection:
            scope = Scope(connection)
            try:
                acquire(scope, psu, args.target, args.out)
            finally:
                scope.reader.close()
    finally:
        psu.serial.close()


if __name__ == "__main__":
    main()
