# /// script
# requires-python = ">=3.10"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Steady-state comparison on the isolated 24 V carrier bench, at a 20 V PD contract."""
import argparse
import csv
import json
import os
import signal
import subprocess
import time
from contextlib import ExitStack, closing
from datetime import datetime, timezone
from pathlib import Path
from statistics import median

import minimalmodbus
import serial

from bench_events import publish, publish_power
from bw600_uart import BW600
from capture_carrier_r32 import configure_supply
from capture_rd6006_c10 import disable, terminate
from characterize_carrier_can import link


STEPS_MA = (50, 250, 500, 750, 1000, 1250, 1500, 1750, 2000, 2500, 3000, 3500, 4000, 4500, 4970)


def diag(interface, command):
    reply = subprocess.run(["pdcan", "-i", interface, "--timeout-ms", "750", "--retries", "0",
                            "diag", command], capture_output=True, text=True, timeout=3)
    if reply.returncode:
        raise RuntimeError(f"{command}: {reply.stderr.strip()}")
    return json.loads(reply.stdout)


def set_current(load, ma, *, cutoff_centivolts=300):
    # See BW600 Tuya data points in bw600_uart.py. Only write while load is off.
    load.switch(False)
    units = ma // 10
    command = bytes.fromhex("55 aa 00 06 00 08 6d 02 00 04") + units.to_bytes(4, "big")
    load.fields.pop(109, None)
    load.port.write(command + bytes([sum(command) & 255]))
    load.wait_for({104: 0, 108: 0, 109: units, 112: cutoff_centivolts})
    publish("bw600", "set_current", setpoint_A=units / 100)


def sample(psu, load, meter, interface, target, source_v, *, dual_ina=False):
    # Each BW600 point must have been received since this acquisition began.
    # These are sequential observations, not simultaneous ADC conversions.
    load.poll()
    load.fields.clear()
    start = time.monotonic()
    while not {101, 102, 103, 104, 114} <= load.fields.keys():
        load.poll()
        if time.monotonic() - start > 4:
            raise TimeoutError("Missing fresh BW600 telemetry")
        time.sleep(.02)
    if load.fields[104] != int(target > 0):
        raise RuntimeError("BW600 load state changed")
    try:
        regs = psu.read_registers(10, 9)
    except (minimalmodbus.NoResponseError, minimalmodbus.InvalidResponseError):
        regs = psu.read_registers(10, 9)
    publish_power("rd6006", regs[0] / 100, regs[1] / 1000)
    if regs[6:9] != [0, 0, 1] or abs(regs[0] - source_v * 100) > 100:
        raise RuntimeError(f"RD6006 left constant-voltage mode: {regs}")
    aggregate = diag(interface, "backplane-ina-sample") if dual_ina else None
    ina = diag(interface, "ina-sample")
    module = diag(interface, "module-sample")
    km_v = int((meter/"in0_input").read_text())
    km_i = int((meter/"curr1_input").read_text())
    publish_power("km003c", km_v / 1000, km_i / 1000)
    row = dict(sample_start_s=start, sample_end_s=time.monotonic(), target_mA=target,
               rd_mV=regs[0]*10, rd_mA=regs[1], km_mV=km_v, km_mA=km_i,
               bw_mV=load.fields[101]*10, bw_mA=load.fields[102], bw_mW=load.fields[103]*10,
               bw_heatsink_C=load.fields[114]/10)
    for prefix, result in (("ina", ina), ("mod", module)):
        row.update({f"{prefix}_{k}":v for k,v in result.items() if k not in ("operation","pd_enable")})
    if aggregate is not None:
        row.update({f"backplane_ina_{k}":v for k,v in aggregate.items() if k != "operation"})
        row["backplane_minus_carrier_mA"] = aggregate["current_mA"] - ina["current_mA"]
    row["rd_mW"] = row["rd_mV"] * row["rd_mA"] / 1000
    row["km_mW"] = km_v * km_i / 1000
    row["mod_port1_mW"] = module["output_uV"] * module["port1_uA"] / 1e9
    row["source_minus_branch_mW"] = row["rd_mW"] - ina["power_mW"]
    row["branch_minus_usb_mW"] = ina["power_mW"] - row["km_mW"]
    row["km_minus_sink_mW"] = row["km_mW"] - row["bw_mW"]
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--interface", default="can0")
    parser.add_argument("--max-ma", type=int, choices=STEPS_MA, default=50)
    parser.add_argument("--start-ma", type=int, choices=STEPS_MA, default=50)
    parser.add_argument("--samples", type=int, default=10)
    parser.add_argument("--ambient-c", type=float, default=19)
    parser.add_argument("--hold-2a-seconds", type=int, default=0)
    parser.add_argument("--hold-final-seconds", type=int, default=0)
    parser.add_argument("--dual-ina", action="store_true", help="Also poll the upstream backplane INA on a mated bench")
    parser.add_argument("--fixture", default="MOD1 heatsink, high-current source leads")
    parser.add_argument("--source-v", type=int, choices=(24, 25), default=24)
    args = parser.parse_args()
    if args.start_ma > args.max_ma:
        parser.error("Starting current exceeds maximum")
    if args.samples < 3:
        parser.error("Use at least three samples per plateau")
    link(args.interface)
    meter, = [p.parent for p in Path("/sys/class/hwmon").glob("*/name") if p.read_text().strip()=="powerz"]
    folder = Path(os.environ.get("BENCH_CAPTURE_DIR", Path.home() / "bench-captures")).expanduser()/datetime.now(timezone.utc).strftime("carrier-telemetry-%Y%m%dT%H%M%S.%fZ")
    folder.mkdir(parents=True)
    print(folder, flush=True)
    (folder/"setup.json").write_text(json.dumps(dict(vars(args), source_V=args.source_v, contract_V=20,
        shunt_mohm=6, fixture=args.fixture), indent=2))
    signal.signal(signal.SIGTERM, terminate)
    with ExitStack() as stack:
        port = stack.enter_context(serial.Serial(os.environ["BW600_PORT"],115200,timeout=0,write_timeout=1))
        load = BW600(port,stack.enter_context((folder/"bw.bin").open("wb")))
        ps = minimalmodbus.Instrument(os.environ["RD6006_PORT"],1)
        stack.enter_context(closing(ps.serial))
        ps.serial.baudrate=115200
        ps.serial.timeout=1
        configure_supply(ps)
        load.switch(False)
        # Re-select CC to dismiss a latched end-of-test report.
        port.write(bytes.fromhex("55 aa 00 06 00 05 6c 04 00 01 00 7b"))
        load.fields.clear()
        load.wait_for({104:0,108:0,112:300})
        stream = stack.enter_context((folder/"samples.csv").open("w", newline="", buffering=1))
        summary = stack.enter_context((folder/"plateaus.jsonl").open("w", buffering=1))
        writer = None
        try:
            # Start at the previously validated 100 mA source limit. Raise only
            # after the preceding load step has passed, before enabling the next.
            if args.source_v != 24:
                for register, value in ((82, (args.source_v + 1) * 100), (8, args.source_v * 100)):
                    ps.write_register(register, value, functioncode=6)
                    if ps.read_register(register) != value:
                        raise RuntimeError("Supply voltage setting readback mismatch")
            ps.write_register(18,1,functioncode=6)
            time.sleep(2)
            if diag(args.interface,"status")["pd_enable"]:
                raise RuntimeError("Expected disabled PD port on boot")
            diag(args.interface,"on")
            time.sleep(4)
            if args.max_ma > 3000:
                profile = diag(args.interface, "pdo-100w")
                if not profile["emarker_policy"] or profile["automatic_fixed_current"] or profile["manual_20v_mA"] != 5000:
                    raise RuntimeError(f"Unexpected high-power profile: {profile}")
                time.sleep(4)
            for target in [0, *[i for i in STEPS_MA if args.start_ma <= i <= args.max_ma], 0]:
                if target:
                    set_current(load,target)
                    limit=max(100, target+50)
                    for reg,value in ((83,limit+50),(9,limit)):
                        ps.write_register(reg,value,functioncode=6)
                        if ps.read_register(reg)!=value:
                            raise RuntimeError("Supply limit readback mismatch")
                    if not 19000 <= int((meter/"in0_input").read_text()) <= 21000:
                        raise RuntimeError("20 V contract unavailable")
                    load.switch(True)
                else:
                    load.switch(False)
                time.sleep(3)
                rows=[]
                hold_until = time.monotonic() + (args.hold_2a_seconds if target == 2000 else 0)
                if target == args.max_ma:
                    hold_until = max(hold_until, time.monotonic() + args.hold_final_seconds)
                while len(rows) < args.samples or time.monotonic() < hold_until:
                    row=sample(ps,load,meter,args.interface,target,args.source_v,dual_ina=args.dual_ina)
                    if writer is None:
                        writer=csv.DictWriter(stream,fieldnames=row.keys())
                        writer.writeheader()
                    writer.writerow(row)
                    if not 19000<=row["km_mV"]<=21000 or row["km_mA"]>target+max(80,target*.12):
                        raise RuntimeError("Unexpected USB voltage/current; inspect last sample")
                    if args.max_ma > 3000 and (row["km_mA"] > 5000 or row["bw_heatsink_C"] >= 70 or row["ina_die_centiC"] >= 7000):
                        raise RuntimeError("Bench current or temperature stop threshold reached")
                    rows.append(row)
                result={k:median(r[k] for r in rows) for k in rows[0] if not k.startswith("sample_")}
                print(json.dumps({"median":result, "min":{k:min(r[k] for r in rows) for k in result},
                                  "max":{k:max(r[k] for r in rows) for k in result}}),file=summary)
                print(f"{target} mA step: BW600 {result['bw_mA']} mA, KM003C {result['km_mA']} mA",flush=True)
                if abs(result["bw_mA"]-target)>max(10,target*.05) or abs(result["km_mA"]-target)>max(35,target*.1):
                    raise RuntimeError("Load did not settle at requested current")
        finally:
            try:
                load.switch(False)
            finally:
                disable(ps)
            set_current(load,50)
            configure_supply(ps)


if __name__ == "__main__":
    main()
