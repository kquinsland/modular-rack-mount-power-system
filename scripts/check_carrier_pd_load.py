# /// script
# requires-python = ">=3.10"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Measure a 50 mA BW600 load step on a 20 V USB-PD contract."""
import argparse
import csv
import json
import os
import signal
import time
from contextlib import closing
from datetime import datetime, timezone
from pathlib import Path
from statistics import median

import minimalmodbus
import serial

# BW600 command references are in bw600_uart.py. KM003C VBUS and signed IBUS:
# https://www.kernel.org/doc/html/latest/hwmon/powerz.html
from bw600_uart import BW600
from capture_carrier_r32 import configure_supply
from capture_rd6006_c10 import disable, terminate


def exercise(samples, switch):
    # These are bench screening limits, not a USB-PD compliance test.
    phase = "startup"
    start = 0
    stable = []
    baseline = None
    loaded = []
    for t, mv, ma, supply_mv, cc in samples:
        if t - start > (15 if phase == "startup" else 30):
            raise RuntimeError(f"Timed out during {phase}.")
        valid_voltage = 19000 <= mv <= 21000
        if phase != "startup" and (not valid_voltage or cc or supply_mv < 22800):
            raise RuntimeError(f"{phase}: VBUS={mv} mV, input={supply_mv} mV, RD6006 CC={cc}")
        if phase == "startup":
            if not (valid_voltage and 0 <= ma <= 30 and not cc and supply_mv >= 22800):
                stable.clear()
                continue
            stable.append((t, ma))
            if t - stable[0][0] >= 1:
                baseline = median(i for _, i in stable)
                print(f"20 V stable, baseline {baseline:g} mA. Enabling BW600.", flush=True)
                switch(True)
                phase, start = "wait for load", t
        elif phase == "wait for load":
            if ma - baseline > 60:
                raise RuntimeError(f"Current step exceeded 60 mA: {ma - baseline:g} mA.")
            if ma - baseline >= 40:
                phase, start = "hold", t
                loaded.append((mv, ma))
        elif phase == "hold":
            if not 40 <= ma - baseline <= 60:
                raise RuntimeError(f"50 mA step did not hold: measured {ma - baseline:g} mA.")
            loaded.append((mv, ma))
            if t - start >= 5:
                print("Five-second hold complete. Disabling BW600.", flush=True)
                switch(False)
                phase, start = "recovery", t
                stable.clear()
        elif phase == "recovery":
            if ma - baseline > 60:
                raise RuntimeError(f"Unexpected recovery current: {ma} mA.")
            if abs(ma - baseline) > 5:
                stable.clear()
                continue
            stable.append((t, ma))
            if t - stable[0][0] >= 1:
                return dict(baseline_mA=baseline, loaded_step_mA=median(i for _, i in loaded)-baseline,
                            loaded_min_mV=min(v for v, _ in loaded), loaded_max_mV=max(v for v, _ in loaded),
                            recovered_mA=median(i for _, i in stable))
    raise RuntimeError(f"Sampling ended during {phase}.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=Path(os.environ.get("BENCH_CAPTURE_DIR", Path.home() / "bench-captures")).expanduser())
    args = parser.parse_args()
    if not all(os.getenv(key) for key in ("RD6006_PORT", "BW600_PORT")):
        parser.error("Set RD6006_PORT and BW600_PORT in mise.local.toml.")
    meters = [p.parent for p in Path("/sys/class/hwmon").glob("*/name")
              if p.read_text().strip() == "powerz"]
    if len(meters) != 1:
        parser.error("Expected one KM003C bound to the Linux powerz driver.")
    meter = meters[0]
    signal.signal(signal.SIGTERM, terminate)
    folder = args.out / datetime.now(timezone.utc).strftime("carrier-pd-load-%Y%m%dT%H%M%S.%fZ")
    folder.mkdir(parents=True)
    print(f"Recording to {folder}", flush=True)
    report = {"status": "incomplete", "target_step_mA": 50}
    try:
        psu = minimalmodbus.Instrument(os.environ["RD6006_PORT"], 1)
        with closing(psu.serial), serial.Serial(os.environ["BW600_PORT"], 115200, timeout=0, write_timeout=1) as bw, \
                (folder/"samples.csv").open("w", newline="") as stream, (folder/"bw600.bin").open("wb") as raw:
            psu.serial.baudrate = 115200
            psu.serial.timeout = 1
            report["supply"] = configure_supply(psu)
            load = BW600(bw, raw)
            writer = csv.writer(stream)
            writer.writerow(["elapsed_s", "VBUS_mV", "IBUS_mA", "RD6006_mV", "RD6006_mA",
                             "protection", "regulation", "output", "bw600_bytes_total"])
            def samples():
                start = time.monotonic()
                while True:
                    r = psu.read_registers(10, 9)
                    mv = int((meter/"in0_input").read_text())
                    ma = int((meter/"curr1_input").read_text())
                    load.poll()
                    t = time.monotonic() - start
                    writer.writerow([round(t, 4), mv, ma, r[0]*10, r[1], *r[6:9], raw.tell()])
                    if r[6] or not r[8]:
                        raise RuntimeError(f"RD6006 protection={r[6]}, output={r[8]}")
                    yield t, mv, ma, r[0]*10, r[7]
                    time.sleep(.1)
            try:
                bw.reset_input_buffer()
                load.switch(False)
                load.wait_for({104: 0, 108: 0, 109: 5})
                psu.write_register(18, 1, functioncode=6)
                report.update(exercise(samples(), load.switch))
            finally:
                try:
                    disable(psu)
                finally:
                    load.switch(False)
            report["status"] = "passed"
    except (Exception, KeyboardInterrupt) as exc:
        report.update(status="aborted", reason=str(exc) or type(exc).__name__)
        raise
    finally:
        (folder/"summary.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
