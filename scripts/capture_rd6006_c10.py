# /// script
# requires-python = ">=3.10"
# dependencies = ["minimalmodbus>=2.1,<3", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Acquire one powered C4, C10 or local-ground trace at the same fixed vertical range."""

import argparse
import os
import signal
import time
from pathlib import Path

import minimalmodbus
import vxi11

from bench_events import publish_power
from capture_backplane_startup import read_channel
from capture_c10_ripple import check_errors, configure, save_record


def protection_name(code):
    return {0: "clear", 1: "overvoltage (OVP)", 2: "overcurrent (OCP)"}.get(code, f"unknown ({code})")


def preflight(psu):
    regs = psu.read_registers(0, 19)
    if not 60060 <= regs[0] <= 60064:
        raise RuntimeError(f"Expected standard RD6006, got model register {regs[0]}")
    ovp, ocp = psu.read_registers(82, 2)
    if regs[18] or regs[16] or ovp <= regs[8]:
        raise RuntimeError(f"RD6006 output={regs[18]}, protection={protection_name(regs[16])}, "
                           f"setpoint={regs[8]/100:.2f} V, OVP={ovp/100:.2f} V. "
                           "Start with output off, protection clear and OVP above the setpoint.")
    if (regs[8], regs[9], ocp) != (2400, 200, 250):
        raise RuntimeError("Set 24.00 V, 200 mA current limit and 250 mA OCP on the RD6006.")
    return {"serial": regs[1] * 65536 + regs[2], "voltage_set_V": regs[8]/100,
            "current_limit_mA": regs[9], "ovp_V": ovp/100, "ocp_mA": ocp}


def powered_readback(psu):
    observations = []
    for attempt in range(3):
        if attempt:
            time.sleep(0.2)
        regs = psu.read_registers(8, 11)
        voltage, current = regs[2] / 100, regs[3]
        publish_power("rd6006", voltage, current / 1000)
        protection, mode, enabled = regs[8:11]
        reading = {"output_V": voltage, "output_mA": current,
                   "mode": "CC" if mode == 1 else "CV", "regulation_raw": mode}
        if (enabled != 1 or protection or mode not in (0, 1) or not 22.8 <= voltage <= 25.2
                or current >= regs[1]):
            raise RuntimeError(f"Unexpected supply state: {voltage:g} V, {current} mA, "
                               f"protection={protection_name(protection)}, regulation={mode}, output={enabled}")
        observations.append(reading)
        if mode == 0:
            break
        # An unloaded supply can report CC alongside nominal voltage and 0–1 mA.
        # Only tolerate that specific discrepancy; a loaded CC reading aborts.
        if current > 1:
            raise RuntimeError(f"RD6006 reports CC at {voltage:g} V and {current} mA.")
    if mode == 1:
        print(f"RD6006 still reports CC at {voltage:g} V and {current} mA; "
              "saving the reported mode with the waveform.", flush=True)
    return {**reading, "observations": observations}


def disable(psu):
    for _ in range(3):
        try:
            psu.write_register(18, 0, functioncode=6)
            if psu.read_register(18) == 0:
                print("RD6006 output OFF, verified.", flush=True)
                return
        except (OSError, minimalmodbus.ModbusException):
            pass
    raise RuntimeError("Unable to confirm output OFF. Switch the RD6006 off at the front panel.")


def capture(scope, psu, dest, ground, capacitor="C10"):
    preflight(psu)
    identity = configure(scope)
    if capacitor == "C4":
        scope.write(":CHAN2:SCAL 1;:CHAN2:OFFS -1")
        check_errors(scope)
    low, high = (3.135, 3.465) if capacitor == "C4" else (11.4, 12.6)
    if ground:
        low, high = -0.25, 0.25
    contact = (f"tip and spring both on {capacitor} pad 2" if ground else
               f"tip on {capacitor} pad 1, spring on pad 2")
    input(f"CH2 10x, {contact}. Hold steady and press Enter to energize at 24 V: ")
    info = preflight(psu)
    try:
        psu.write_register(18, 1, functioncode=6)
        time.sleep(0.6)
        info["after_start"] = powered_readback(psu)
        for _ in range(3):
            dc = float(scope.ask(":MEAS:ITEM? VAVG,CHAN2"))
            if not low <= dc <= high:
                raise RuntimeError(f"CH2 DC mean {dc:g} V outside {low} to {high} V")
            time.sleep(0.2)
        scope.write(":CHAN2:COUP AC;:CHAN2:OFFS 0;:CHAN2:SCAL 0.1;:TRIG:EDGE:LEV 0")
        check_errors(scope)
        if (scope.ask(":CHAN2:COUP?").strip() != "AC" or scope.ask(":CHAN2:BWL?").strip() != "20M"
                or float(scope.ask(":CHAN2:SCAL?")) != 0.1):
            raise RuntimeError("Scope did not confirm AC coupling, 20 MHz and 100 mV/div")
        time.sleep(1.0)
        info["at_capture"] = powered_readback(psu)
        scope.write(":STOP")
        scope.ask("*OPC?")
    finally:
        disable(psu)
    axis, samples = read_channel(scope, 2, points=120_000)
    check_errors(scope)
    save_record(dest, identity, dc, 0.1, axis, samples, ground=ground, supply=info, capacitor=capacitor)


def terminate(signum, frame):
    raise KeyboardInterrupt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("ground", "ripple"))
    parser.add_argument("--capacitor", choices=("C4", "C10"), default="C10")
    parser.add_argument("--port", default=os.getenv("RD6006_PORT"), help="serial device (default RD6006_PORT)")
    parser.add_argument("--host", default=os.getenv("SCOPE_IP"))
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
    scope = vxi11.Instrument(args.host)
    scope.timeout = 4
    try:
        capture(scope, psu, args.out, args.mode == "ground", args.capacitor)
    finally:
        psu.serial.close()
        scope.close()


if __name__ == "__main__":
    main()
