# /// script
# requires-python = ">=3.10"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Capture PD_ENABLE, BUCK_PGOOD or the switched PD input on a carrier cold start."""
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

from capture_backplane_startup import configure, read_channel
from capture_carrier_r32 import configure_supply
from capture_rd6006_c10 import disable, terminate


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--buck-pgood", action="store_true",
                        help="CH1 on C8 pad 1 (+3V3), CH2 on TP27 (BUCK_PGOOD)")
    modes.add_argument("--pd-vin", action="store_true",
                       help="CH1 on TP19 (24 V input), CH2 on TP20 (PD_VIN_SW)")
    modes.add_argument("--enable-pulse", action="store_true",
                       help="CH1 on TP22 (PD_ENABLE), CH2 on TP20 (PD_VIN_SW)")
    modes.add_argument("--pd-pgood", action="store_true",
                       help="CH1 on TP23 (PD_PGOOD), CH2 on TP20 (PD_VIN_SW)")
    args = parser.parse_args()
    pulse = args.enable_pulse or args.pd_pgood
    reference, signal_name, prefix = "TP19", "TP22", "carrier-cold-boot"
    if args.buck_pgood:
        reference, signal_name, prefix = "C8_1", "TP27", "carrier-buck-pgood"
    elif args.pd_vin:
        signal_name, prefix = "TP20", "carrier-pd-vin"
    elif args.enable_pulse:
        reference, signal_name, prefix = "TP22", "TP20", "carrier-enable-pulse"
    elif args.pd_pgood:
        reference, signal_name, prefix = "TP23", "TP20", "carrier-pd-pgood"
    signal.signal(signal.SIGTERM, terminate)
    psu = minimalmodbus.Instrument(os.environ["RD6006_PORT"], 1)
    with closing(psu.serial), closing(vxi11.Instrument(os.environ["SCOPE_IP"])) as scope:
        psu.serial.baudrate = 115200
        psu.serial.timeout = 1
        supply = configure_supply(psu)
        scope.timeout = 15
        identity = scope.ask("*IDN?")
        configure(scope, j8=not (args.buck_pgood or pulse))
        if pulse:
            # Cover both edges of the 250 ms command, plus output discharge.
            scope.write(":TIM:SCAL 0.1;:TIM:OFFS 0.4")
        scope.write(":CHAN2:SCAL 5;:CHAN2:OFFS -10" if args.pd_vin or pulse else ":CHAN2:SCAL 1;:CHAN2:OFFS -1")
        if args.pd_pgood:
            scope.write(":TRIG:EDGE:SOUR CHAN2;:TRIG:EDGE:LEV 12")
        scope.write(":TRIG:SWE NORM")
        scope.write(":SING")
        try:
            deadline = time.monotonic() + 5
            while scope.ask(":TRIG:STAT?") != "WAIT":
                if time.monotonic() >= deadline:
                    raise TimeoutError("Scope did not arm")
                time.sleep(0.1)
            try:
                psu.write_register(18, 1, functioncode=6)
                deadline = time.monotonic() + 4
                while scope.ask(":TRIG:STAT?") != "STOP":
                    if time.monotonic() >= deadline:
                        raise TimeoutError("No rising edge captured")
                    time.sleep(0.1)
                time.sleep(0.5)
                v, i, _, _, _, _, prot, cc, enabled = psu.read_registers(10, 9)
                supply.update(output_V=v/100, output_mA=i, protection=prot,
                              regulation_raw=cc, output_enabled=enabled)
            finally:
                disable(psu)
        finally:
            scope.write(":STOP")
        axis, vin = read_channel(scope, 1)
        other_axis, enable = read_channel(scope, 2)
        if axis != other_axis:
            raise ValueError("Channel time axes differ")
    dt, origin, ref = axis
    t = origin + (np.arange(len(vin)) - ref) * dt
    folder = Path(os.environ.get("BENCH_CAPTURE_DIR", Path.home() / "bench-captures")).expanduser() / datetime.now(timezone.utc).strftime(
        f"{prefix}-%Y%m%dT%H%M%S.%fZ")
    folder.mkdir(parents=True)
    np.savez_compressed(folder / "waveforms.npz", time_s=t, **{f"{reference}_V": vin, f"{signal_name}_V": enable})
    report = dict(scope=identity, supply=supply, sample_interval_s=dt,
                  window_s=[t[0], t[-1]], **{f"{reference}_initial_V": float(np.median(vin[:1000])),
                  f"{reference}_final_V": float(np.median(vin[-1000:])), f"{signal_name}_min_V": min(enable),
                  f"{signal_name}_max_V": max(enable), f"{signal_name}_peak_time_s": t[np.argmax(enable)],
                  f"{signal_name}_final_V": float(np.median(enable[-1000:]))})
    (folder / "summary.json").write_text(json.dumps(report, indent=2) + "\n")
    print(folder, json.dumps(report, indent=2), sep="\n")


if __name__ == "__main__":
    main()
