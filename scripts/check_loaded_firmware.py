# /// script
# requires-python = ">=3.11"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Rev A carrier at 9 V/0.5 A. CH1 on TP20, CH2 on MOD1 USB VBUS."""

import argparse
from contextlib import ExitStack
import csv
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import struct
import subprocess
import time

import numpy as np

from capture_rd6006_c10 import terminate
from check_mod1_irq import FRAME
from check_reva_bench import diag, duty, force_record, load_reading, pdcan, waveform
from qualify_bw600_pulse import powered_bench, require, stop_capture

clock = time.monotonic
CANDIDATE = (
    Path(__file__).resolve().parents[1]
    / "firmware/target/bench-closeout/live-policy.pdcan"
)


def status(node):
    return pdcan("firmware", "status", node)


def idle(node, version):
    reply = status(node)
    require(
        f"running={version} " in reply
        and "state=Idle " in reply
        and "staged=None " in reply,
        reply,
    )
    return reply


def stable(row):
    return (
        8.55 < row["km_V"] < 9.45
        and 0.40 < row["km_A"] < 0.65
        and row["bw_on"] == 1
        and abs((row["bw_mA"] or 0) - 500) < 65
    )


def tach():
    return diag("backplane-fan-tach")


def last_meter_us(folder):
    with (folder / "km003c.csv").open("rb") as f:
        f.seek(max(0, f.seek(0, 2) - 2048))
        return int(f.read().split(b"\n")[-2].split(b",")[1])


def start_record(sc):
    sc.write(":TIM:SCAL 2;:TIM:OFFS 8")
    return force_record(sc, 28)


def scope_dips(times, volts):
    """Report individual threshold crossings as well as sustained voltage loss."""
    step = float(times[1] - times[0])
    low = volts < 8.55
    boundaries = np.flatnonzero(np.diff(np.r_[False, low, False]))
    block = max(1, round(0.01 / step))
    complete = len(volts) // block * block
    return dict(
        sample_interval_s=step,
        samples_below_8v55=int(np.count_nonzero(low)),
        longest_consecutive_low_samples=int(
            max(boundaries[1::2] - boundaries[::2], default=0)
        ),
        lowest_10ms_median_V=float(
            np.median(volts[:complete].reshape(-1, block), axis=1).min()
        ),
    )


def interrupted(bench, folder, log):
    iface, sc = bench[:2]
    digest = hashlib.sha256(CANDIDATE.read_bytes()).hexdigest()
    require(
        digest == "4bb29976e727a3f84a21702d78ff19d261c099efb73a87e74984ba1b4ee984e1",
        "Unexpected carrier bundle",
    )
    manifest = dict(
        line.split("=", 1)
        for line in pdcan("firmware", "inspect", CANDIDATE).splitlines()
    )
    total = int(manifest["image_bytes"])
    cmd = ["pdcan", "-i", iface, "firmware", "stage", "1", CANDIDATE]
    trigger = start_record(sc)
    with (
        (folder / "sender.log").open("x") as out,
        subprocess.Popen(cmd, stdout=out, stderr=out) as sender,
    ):
        try:
            deadline = clock() + 15
            while clock() < deadline and sender.poll() is None:
                reply = status(1)
                offset = int(re.search(r"offset=(\d+)", reply)[1])
                if "state=Receiving " in reply and total * 0.4 < offset < total * 0.75:
                    log(
                        "interrupt",
                        reply=reply,
                        image_bytes=total,
                        bundle_sha256=digest,
                    )
                    break
                time.sleep(0.04)
            else:
                raise RuntimeError("Missing target offset during transfer")
        finally:
            if sender.poll() is None:
                sender.kill()
            sender.wait()
    time.sleep(0.3)
    stopped = status(1)
    require(
        "state=Receiving " in stopped
        and 0 < int(re.search(r"offset=(\d+)", stopped)[1]) < total,
        stopped,
    )
    time.sleep(1)
    require(status(1) == stopped, "Incomplete transfer still advancing")
    attempt = subprocess.run(
        ["pdcan", "-i", iface, "firmware", "activate", "1", "--allow-interruption"],
        capture_output=True,
        text=True,
        timeout=5,
    )
    require(
        attempt.returncode == 7 and "no staged image (Receiving)" in attempt.stderr,
        attempt.stderr,
    )
    require(
        diag("status")["pd_enable"] and stable(load_reading(bench, folder)),
        "Lost service",
    )
    log(
        "refused",
        reply=stopped,
        why=attempt.stderr.strip(),
        abort=pdcan("firmware", "abort", 1),
    )
    idle(1, "0.1.16")
    result = subprocess.check_output(cmd, text=True, timeout=45)
    staged = status(1)
    require(
        "state=Staged " in staged
        and "patch: 15 }" in staged
        and f"offset={total} " in staged,
        staged,
    )
    log(
        "restaged",
        response=result.strip(),
        status=staged,
        abort=pdcan("firmware", "abort", 1),
    )
    log("unchanged", status=idle(1, "0.1.16"))
    return trigger


def backplane_watchdog(bench, folder, log):
    iface, sc = bench[:2]
    with socket.socket(socket.AF_CAN, socket.SOCK_RAW, socket.CAN_RAW) as sock:
        sock.setsockopt(socket.SOL_CAN_RAW, socket.CAN_RAW_FD_FRAMES, 1)
        sock.setsockopt(
            socket.SOL_CAN_RAW, socket.CAN_RAW_FILTER, struct.pack("=II", 0x678, 0x7FF)
        )
        sock.bind((iface,))

        def witness():
            tag = bytes([1, 240]) + secrets.token_bytes(8)
            sock.send(FRAME.pack(0x677, 16, 1, tag + bytes(6)))
            end = clock() + 0.14
            while clock() < end:
                sock.settimeout(max(0.001, end - clock()))
                frame = sock.recv(FRAME.size)
                if len(frame) != FRAME.size:
                    continue
                ident, n, flags, data = FRAME.unpack(frame)
                if ident == 0x678 and n == 32 and flags & 1 and data[:10] == tag:
                    us, fan1, fan2, full = struct.unpack_from("<QIII", data, 12)
                    return dict(
                        iwdg=data[10], uptime_s=us / 1e6, ccr=[fan1, fan2], full=full
                    )
            raise TimeoutError("Backplane did not answer")

        initial = witness()
        require(
            initial["iwdg"] == 0
            and initial["ccr"] == [initial["full"]] * 2
            and initial["full"] > 0,
            "Unexpected reset cause or initial PWM",
        )
        base = []
        for _ in range(4):
            sample = tach()
            base.append([sample["j9_Hz"], sample["j11_Hz"]])
            time.sleep(1.05)
        baseline = np.median(base, axis=0)
        require(min(baseline) > 20, "Both fans must produce full-speed feedback")
        log("fan_baseline", tach_Hz=base, **initial)
        duty(0, 0)
        zero_at = clock()
        time.sleep(2)
        require(witness()["ccr"] == [0, 0], "PWM did not go to zero")
        last_seen = clock()
        quiet = 0
        trigger = None
        recovered = None
        while clock() - zero_at < 29:
            try:
                observed = witness()
            except TimeoutError:
                row = load_reading(bench, folder)
                log(
                    "backplane_silent",
                    carrier_enable=diag("status")["pd_enable"],
                    **row,
                )
                require(stable(row), "Lost carrier load during backplane outage")
                continue
            if observed["iwdg"]:
                recovered = clock()
                require(
                    trigger is not None and recovered - trigger < 19.5,
                    "Reset outside scope record",
                )
                require(
                    observed["uptime_s"] < initial["uptime_s"]
                    and observed["ccr"] == [initial["full"]] * 2,
                    "Missing reset/full-speed PWM fallback",
                )
                log(
                    "reset",
                    can_gap_s=recovered - last_seen,
                    since_zero_s=recovered - zero_at,
                    **observed,
                )
                break
            last_seen = clock()
            require(observed["ccr"] == [0, 0], "Fans returned before watchdog")
            sample = tach()
            log("overridden", **sample, **observed)
            if sample["j9_edges"] == sample["j11_edges"] == 0:
                quiet += 1
            if trigger is None and clock() - zero_at > 8:
                trigger = start_record(sc)
            time.sleep(0.35)
        require(
            recovered is not None and quiet > 0,
            "Missing stopped tach or watchdog recovery",
        )
        recent = []
        last_seq = None
        for _ in range(45):
            time.sleep(0.5)
            # First complete counting window follows boot by at least 1 second.
            if clock() - recovered < 1.1:
                continue
            sample = tach()
            if sample["sequence"] == last_seq:
                continue
            last_seq = sample["sequence"]
            rates = np.array([sample["j9_Hz"], sample["j11_Hz"]])
            log("recovering_fans", seconds_from_can=clock() - recovered, **sample)
            if np.all(np.abs(rates / baseline - 1) < 0.10):
                recent.append((clock() - recovered, rates.tolist()))
            else:
                recent.clear()
            if len(recent) == 3:
                break
        require(len(recent) == 3, "Fans failed to regain baseline tach")
        log(
            "fan_recovery",
            first_stable_s=recent[0][0],
            confirmed_s=recent[-1][0],
            windows=recent,
            backplane=idle(2, "0.1.65004"),
            carrier=idle(1, "0.1.16"),
        )
        return trigger


def run(case):
    folder = Path(os.environ["BENCH_CAPTURE_DIR"]) / datetime.now(
        timezone.utc
    ).strftime(case + "-%Y%m%dT%H%M%S.%fZ")
    folder.mkdir()
    print(folder, flush=True)
    with (folder / "events.jsonl").open("x", buffering=1) as events:

        def log(event, **fields):
            print(json.dumps(dict(event=event, t=clock(), **fields)), file=events)

        try:
            with ExitStack() as stack:
                iface = os.getenv("CAN_INTERFACE", "can0")
                monitor = subprocess.Popen(
                    ["pdcan", "-i", iface, "monitor", "--format", "jsonl"],
                    stdout=stack.enter_context((folder / "can.jsonl").open("x")),
                )
                stack.callback(stop_capture, monitor)
                bench = stack.enter_context(
                    powered_bench(
                        folder,
                        os.getenv("KM003C_BIN", "km003c"),
                        initial_load_ma=50,
                        supply_timeout_s=0.7,
                        cutoff_centivolts=70,
                        minimum_contract_ma=2000,
                        contract_mv=9000,
                    )
                )
                _, sc, _, load, preset, write, pd, _ = bench
                log(
                    "boot",
                    carrier=idle(1, "0.1.16"),
                    backplane=idle(
                        2, "0.1.6" if case == "interrupted-stage" else "0.1.65004"
                    ),
                )
                sc.write(
                    ":CHAN2:SCAL 2;:CHAN2:OFFS -5;:TIM:SCAL 0.01;:TIM:OFFS 0;:TRIG:SWE AUTO;:RUN"
                )
                for _ in range(15):
                    time.sleep(0.4)
                    vin, vout = [
                        float(sc.ask(f":MEAS:ITEM? VAVG,CHAN{i}")) for i in (1, 2)
                    ]
                    if 22 < vin < 26 and 8.55 < vout < 9.45:
                        break
                require(
                    22 < vin < 26 and 8.55 < vout < 9.45,
                    f"Scope preflight {vin}, {vout}",
                )
                write(83, 1000)
                write(9, 850)
                preset(500)
                load.switch(True)
                good = 0
                for _ in range(40):
                    row = load_reading(bench, folder)
                    good = good + 1 if stable(row) else 0
                    if good >= 3:
                        break
                    time.sleep(0.25)
                require(good >= 3, "Load failed to settle")
                log("loaded", **row)
                first = last_meter_us(folder)
                pd_start = pd.stat().st_size
                if case == "interrupted-stage":
                    trigger = interrupted(bench, folder, log)
                else:
                    trigger = backplane_watchdog(bench, folder, log)
                last = last_meter_us(folder)
                require(stable(load_reading(bench, folder)), "Load failed after test")
                # The supply stays up until the electrical and protocol records are saved.
                t, vin, out = waveform(sc, folder, "scope", ("TP20_V", "VBUS_V"))
                with (folder / "km003c.csv").open() as f:
                    rows = [
                        r
                        for r in csv.DictReader(f)
                        if first <= int(r["elapsed_us"]) <= last
                    ]
                v = [int(r["vbus_uv"]) / 1e6 for r in rows]
                a = [int(r["ibus_ua"]) / 1e6 for r in rows]
                gaps = np.diff([int(r["elapsed_us"]) for r in rows])
                pd_trace = pd.read_bytes()[pd_start:].decode()
                disconnected = any(
                    x in pd_trace
                    for x in (
                        "** DISCONNECT",
                        "** CONNECT",
                        "HardReset",
                        "Hard Reset",
                        "Data(Request)",
                    )
                )
                log(
                    "continuity",
                    meter_samples=len(rows),
                    km_V=[min(v), max(v)],
                    km_A=[min(a), max(a)],
                    missing=sum(int(r["missing_samples"]) for r in rows),
                    max_gap_us=int(max(gaps)),
                    ch1_V=[float(min(vin)), float(max(vin))],
                    ch2_V=[float(min(out)), float(max(out))],
                    scope_s=[float(t[0]), float(t[-1])],
                    trigger_host_s=trigger,
                    contract_event=disconnected,
                )
                require(
                    not disconnected
                    and not any(int(r["missing_samples"]) for r in rows)
                    and max(gaps) < 50000
                    and min(v) > 8.55
                    and max(v) < 9.45
                    and min(a) > 0.4
                    and max(a) < 0.65,
                    "KM003C continuity or contract check failed",
                )
                dips = scope_dips(t, out)
                log("scope_dips", **dips)
                require(
                    dips["lowest_10ms_median_V"] >= 8.55, "Sustained VBUS dip on scope"
                )
                require(monitor.poll() is None, "CAN monitor exited")
                load.switch(False)
                diag("off")
            log("complete")
        except BaseException as exc:
            log("incomplete", reason=repr(exc))
            raise


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("case", choices=("interrupted-stage", "backplane-watchdog"))
    signal.signal(signal.SIGTERM, terminate)
    run(parser.parse_args().case)
