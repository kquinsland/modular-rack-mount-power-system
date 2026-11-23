# /// script
# requires-python = ">=3.10"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Capture one burst of the carrier LED diagnostic PWM on Rigol CH2."""
import argparse
import json
import os
import signal
import time
from contextlib import closing
from datetime import datetime, timezone
from pathlib import Path

import minimalmodbus
import numpy as np
import vxi11

from capture_backplane_startup import read_channel
from capture_c10_ripple import configure
from capture_rd6006_c10 import disable, powered_readback, terminate


def measure(volts, dt):
    # Discard partial pulses at both ends and exclude the transitions from levels.
    edges = np.flatnonzero(np.diff((volts >= 0.8).astype(int))) + 1
    starts, widths, highs, lows = [], [], [], []
    for a, b in zip(edges, edges[1:]):
        width = (b - a) * dt
        if width < 0.0001:
            continue
        trim = (b - a) // 4
        level = float(np.median(volts[a + trim:b - trim]))
        if volts[a] >= 0.8:
            starts.append(a)
            highs.append(level)
            widths.append(width)
        else:
            lows.append(level)
    periods = np.diff(starts) * dt
    return dict(complete_high_pulses=len(highs),
                high_V=float(np.median(highs)) if highs else None,
                low_V=float(np.median(lows)) if lows else None,
                high_ms=1000 * float(np.median(widths)) if widths else None,
                frequency_Hz=1 / float(np.median(periods)) if len(periods) else None)


def capture_burst(scope, psu):
    scope.write(":SING")
    deadline = time.monotonic() + 5
    while scope.ask(":TRIG:STAT?").strip() != "WAIT":
        if time.monotonic() >= deadline:
            raise RuntimeError("CH2 did not reach WAIT before power-on.")
        time.sleep(0.1)
    try:
        psu.write_register(18, 1, functioncode=6)
        time.sleep(0.6)
        startup = powered_readback(psu)
        deadline = time.monotonic() + 20
        while scope.ask(":TRIG:STAT?").strip() != "STOP":
            if time.monotonic() >= deadline:
                raise TimeoutError("No qualifying CH2 pulse in 20 s. Check probe contact.")
            time.sleep(0.1)
        return {"startup": startup, "at_capture": powered_readback(psu)}
    finally:
        disable(psu)


def configure_supply(psu):
    regs = psu.read_registers(0, 19)
    if not 60060 <= regs[0] <= 60064:
        raise RuntimeError(f"Unexpected RD6006 model register {regs[0]}")
    if regs[18]:
        disable(psu)
    if regs[16]:
        raise RuntimeError(f"Clear RD6006 protection code {regs[16]} before capture.")
    # RD6006 units are centivolts for voltage and milliamps for current.
    for addr, wanted in ((8, 2400), (9, 100), (82, 2500), (83, 150)):
        if psu.read_register(addr) != wanted:
            psu.write_register(addr, wanted, functioncode=6)
    if psu.read_registers(8, 2) != [2400, 100] or psu.read_registers(82, 2) != [2500, 150]:
        raise RuntimeError("RD6006 setpoint/protection readback mismatch.")
    return {"voltage_set_V": 24, "current_limit_mA": 100, "ovp_V": 25, "ocp_mA": 150}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pad", choices=["1", "2"])
    parser.add_argument("--port", default=os.getenv("RD6006_PORT"), help="serial device (default RD6006_PORT)")
    parser.add_argument("--host", default=os.getenv("SCOPE_IP"))
    parser.add_argument("--out", type=Path, default=Path(os.environ.get("BENCH_CAPTURE_DIR", Path.home() / "bench-captures")).expanduser())
    args = parser.parse_args()
    if not args.port:
        parser.error("Set RD6006_PORT in mise.local.toml or pass --port.")
    if not args.host:
        parser.error("Set SCOPE_IP or pass --host.")
    signal.signal(signal.SIGTERM, terminate)
    psu = minimalmodbus.Instrument(args.port, 1)
    with closing(psu.serial):
        psu.serial.baudrate = 115200
        psu.serial.timeout = 1.0
        supply = configure_supply(psu)
        with closing(vxi11.Instrument(args.host)) as scope:
            scope.timeout = 10
            identity = configure(scope, scale=1, offset=-1, timebase=0.002)
            for command in (":TRIG:MODE PULS", ":TRIG:PULS:SOUR CHAN2", ":TRIG:PULS:WHEN PGR",
                            ":TRIG:PULS:WIDT 0.0001", ":TRIG:PULS:LEV 0.8", ":TRIG:SWE NORM"):
                scope.write(command)
        with closing(vxi11.Instrument(args.host)) as scope:
            scope.timeout = 10
            if scope.ask(":TRIG:PULS:SOUR?").strip() != "CHAN2":
                raise RuntimeError("Rigol did not select CH2 for pulse triggering.")
            print(f"Place CH2 (10×) on R32 pad {args.pad}, ground at TP5. Arming in 5 s.", flush=True)
            time.sleep(5)
            try:
                supply.update(capture_burst(scope, psu))
            finally:
                scope.write(":STOP")
            (dt, x0, ref), samples = read_channel(scope, 2, points=120_000)
            volts = np.asarray(samples)
            origin = x0 - ref * dt
    result = measure(volts, dt)
    stamp = datetime.now(timezone.utc)
    folder = args.out / f"carrier-r32-pad{args.pad}-{stamp:%Y%m%dT%H%M%S.%fZ}"
    folder.mkdir(parents=True)
    np.savetxt(folder / "ch2.csv.gz", np.column_stack((origin + np.arange(len(volts))*dt, volts)),
               delimiter=",", header="time_s,voltage_V", comments="")
    report = dict(scope=identity, supply=supply, pad=args.pad, sample_interval_s=dt, **result)
    (folder / "summary.json").write_text(json.dumps(report, indent=2) + "\n")
    print(folder, json.dumps(result, indent=2), sep="\n")


if __name__ == "__main__":
    main()
