# /// script
# requires-python = ">=3.11"
# dependencies = ["minimalmodbus>=2.1,<3"]
# ///
"""Test one mated Rev A pair on the Elite, with RD6006 initially off and no USB load."""

import argparse
from contextlib import ExitStack, closing
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import select
import signal
import struct
import subprocess
import sys
import time

import minimalmodbus

from check_can_goodput import FRAME, bus, check_link, node_status, snapshot

ROOT = Path(__file__).resolve().parents[1]
BUNDLES = ROOT / "firmware/target/bench-can-rate"
BOARDS = {1: "carrier", 2: "backplane"}
RECOVERABLE = ("ERROR-ACTIVE", "ERROR-WARNING", "ERROR-PASSIVE")


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def settle_baseline(interface, log):
    # A successful transmission reduces TEC. Exercise read-only firmware status
    # with the peers powered before taking the benchmark's starting counters.
    for sent in range(0, 257, 32):
        row = snapshot(interface)
        can = row["linkinfo"]["info_data"]
        log("baseline_health", probes=sent, link=row)
        check_link(row, 2_000_000, allowed_states=RECOVERABLE)
        if can["state"] == "ERROR-ACTIVE" and not any(can["berr_counter"].values()):
            return
        if sent == 256:
            raise RuntimeError(
                f"Baseline did not recover after {sent} verified replies: "
                f"{can['state']}, counters={can['berr_counter']}"
            )
        with ExitStack() as sockets:
            node_status(sockets, interface, 1, 32, {})


def await_trials(interface, nominal, data, log):
    with ExitStack() as sockets:
        waiting = {bus(sockets, interface, 0x5B5 + n): n for n in BOARDS}
        start = time.monotonic()
        while waiting:
            remaining = 40 - (time.monotonic() - start)
            if remaining <= 0:
                log(
                    "ready_timeout",
                    missing=list(waiting.values()),
                    link=snapshot(interface),
                )
                raise TimeoutError(
                    f"No timing announcement from nodes {list(waiting.values())}"
                )
            for sock in select.select(list(waiting), [], [], remaining)[0]:
                ident, length, flags, payload = FRAME.unpack(sock.recv(FRAME.size))
                n = waiting[sock]
                require(
                    ident == 0x5B5 + n
                    and length == 8
                    and flags & 1
                    and struct.unpack_from("<II", payload) == (nominal, data),
                    f"Unexpected timing announcement from node {n}",
                )
                log(
                    "ready",
                    node=n,
                    nominal=nominal,
                    data=data,
                    elapsed_s=time.monotonic() - start,
                )
                print(f"Node {n} ready at {nominal}/{data}", flush=True)
                del waiting[sock]


def run(baseline_only, control_trial, rates, match_arbitration):
    interface = os.getenv("CAN_INTERFACE", "can0")
    info = snapshot(interface)
    require(info["usb_serial"] == "206B3499454650152", "Expected the Elite")
    root = Path(os.getenv("BENCH_CAPTURE_DIR", "~/bench-captures")).expanduser()
    folder = root / datetime.now(timezone.utc).strftime(
        "board-rate-sweep-%Y%m%dT%H%M%S.%fZ"
    )
    folder.mkdir(parents=True)
    print(folder, flush=True)

    with ExitStack() as stack:
        events = stack.enter_context((folder / "events.jsonl").open("x", buffering=1))

        def log(event, **data):
            print(
                json.dumps(dict(event=event, time_s=time.time(), **data)), file=events
            )

        log("preflight", link=info)
        switch_rates = not (baseline_only or control_trial)
        preflight_states = (*RECOVERABLE, "BUS-OFF") if switch_rates else RECOVERABLE
        check_link(info, 2_000_000, allowed_states=preflight_states)

        def command(*args, timeout=45):
            p = subprocess.run(
                list(map(str, args)), capture_output=True, text=True, timeout=timeout
            )
            log(
                "command",
                args=list(map(str, args)),
                code=p.returncode,
                out=p.stdout,
                err=p.stderr,
            )
            if p.returncode:
                raise RuntimeError(f"{args}: {p.stdout} {p.stderr}")
            return p.stdout.strip()

        def status(n):
            out = command("pdcan", "-i", interface, "firmware", "status", n)
            require(
                "state=Idle " in out and "staged=None " in out and "error=None" in out,
                out,
            )
            return re.search(r"running=([\d.]+)", out)[1]

        def configure(nominal, data):
            # Isolate the nominal sample point in the 1M trial. Keep the data
            # sample point at the value used in the original sweep.
            if nominal == 1_000_000 and match_arbitration:
                nominal_point, data_point = "0.875", "0.750"
            elif nominal == 500_000:
                initial = info["linkinfo"]["info_data"]
                nominal_point = initial["bittiming"]["sample_point"]
                data_point = initial["data_bittiming"]["sample_point"]
            else:
                nominal_point, data_point = "0.750", "0.750"
            command("sudo", "-n", "ip", "link", "set", "dev", interface, "down")
            command(
                "sudo",
                "-n",
                "ip",
                "link",
                "set",
                "dev",
                interface,
                "up",
                "type",
                "can",
                "bitrate",
                nominal,
                "sample-point",
                nominal_point,
                "dbitrate",
                data,
                "dsample-point",
                data_point,
                "fd",
                "on",
            )
            actual = snapshot(interface)
            log("link_configured", link=actual)
            check_link(actual, data, nominal)
            timing = actual["linkinfo"]["info_data"]
            require(
                float(timing["bittiming"]["sample_point"]) == float(nominal_point)
                and float(timing["data_bittiming"]["sample_point"])
                == float(data_point),
                f"Unexpected sample points for {nominal}/{data}: {timing}",
            )

        def measure(mode, n, count, rate, nominal=500000):
            opts = (
                ["--data-rate", rate, "--nominal", nominal] if mode == "trial" else []
            )
            result = command(
                sys.executable,
                ROOT / "scripts/check_can_goodput.py",
                mode,
                interface,
                "--node",
                n,
                "--count",
                count,
                *opts,
                timeout=140,
            )
            print(result, flush=True)

        if not baseline_only:
            subprocess.run(["sha256sum", "-c", "SHA256SUMS"], cwd=BUNDLES, check=True)
        if switch_rates:
            subprocess.run(["sudo", "-v"], check=True)
        ps = minimalmodbus.Instrument(os.environ["RD6006_PORT"], 1)
        stack.enter_context(closing(ps.serial))
        ps.serial.baudrate, ps.serial.timeout = 115200, 0.6

        def write(reg, val):
            ps.write_register(reg, val, functioncode=6)
            require(ps.read_register(reg) == val, f"RD6006 {reg} readback")

        def off():
            for attempt in range(3):
                try:
                    write(18, 0)
                    print("RD6006 output OFF, verified.", flush=True)
                    return
                except (OSError, minimalmodbus.ModbusException, RuntimeError):
                    if attempt == 2:
                        raise

        def on():
            write(18, 1)
            time.sleep(3)
            r = ps.read_registers(10, 9)
            log(
                "power",
                volts=r[0] / 100,
                mA=r[1],
                protection=r[6],
                regulation=r[7],
                enabled=r[8],
            )
            require(
                2280 <= r[0] <= 2500
                and r[6] == 0
                and r[8] == 1
                and (r[7] == 0 or (r[7] == 1 and r[1] <= 1)),
                f"Unexpected supply state {r}",
            )

        regs = ps.read_registers(0, 19)
        ovp, ocp = ps.read_registers(82, 2)
        require(
            60060 <= regs[0] <= 60064
            and regs[8] == 2400
            and ovp == 2500
            and not (regs[16] or regs[18]),
            "Expected RD6006 off, 24 V setting, 25 V OVP and no protection trip",
        )
        if switch_rates and info["linkinfo"]["info_data"]["state"] == "BUS-OFF":
            print(
                f"Restarting {interface} at 500000/2000000 before power-up.", flush=True
            )
            configure(500000, 2000000)
        stack.callback(write, 83, ocp)
        stack.callback(write, 9, regs[9])
        stack.callback(off)
        write(83, 500)
        write(9, 350)
        on()
        baseline = {n: status(n) for n in BOARDS}
        require(
            not json.loads(command("pdcan", "-i", interface, "diag", "status"))[
                "pd_enable"
            ],
            "Expected MOD1 off",
        )
        print("Confirmed baseline", baseline, flush=True)
        settle_baseline(interface, log)
        for n in BOARDS:
            measure("node", n, 1000, 2000000)
        if baseline_only:
            return
        for rate in (0,) if control_trial else rates:
            nominal = 1000000 if rate else 500000
            data = (rate or 2) * 1000000
            version = f"0.2.{rate}"
            for n, board in BOARDS.items():
                bundle = BUNDLES / f"{board}-{rate}.pdcan"
                manifest = command("pdcan", "firmware", "inspect", bundle).splitlines()
                require(
                    f"version={version}" in manifest
                    and f"role={board.capitalize()}" in manifest,
                    f"Wrong image for node {n}",
                )
                command(
                    "pdcan", "-i", interface, "firmware", "stage", n, bundle, timeout=90
                )
                staged = command("pdcan", "-i", interface, "firmware", "status", n)
                require(
                    "state=Staged " in staged
                    and f"running={baseline[n]} " in staged
                    and f"major: 0, minor: 2, patch: {rate} }}" in staged,
                    staged,
                )
            activated = time.monotonic()
            try:
                for n in BOARDS:
                    command(
                        "pdcan",
                        "-i",
                        interface,
                        "firmware",
                        "activate",
                        n,
                        "--allow-interruption",
                    )
                if rate:
                    configure(nominal, data)
                await_trials(interface, nominal, data, log)
                for n in BOARDS:
                    measure("trial", n, 10000, data, nominal)
            finally:
                primary = sys.exc_info()[1]
                if primary is not None:
                    log("trial_error", error=str(primary))
                # Allow a just-acknowledged swap to finish before power cycling.
                time.sleep(max(0, 16 - (time.monotonic() - activated)))
                off()
                if rate:
                    configure(500000, 2000000)
                time.sleep(15)
                on()
                # The rollback flash swap takes longer than on()'s rail check.
                time.sleep(5)
                restored = {}
                deadline = time.monotonic() + 25
                while len(restored) < len(BOARDS) and time.monotonic() < deadline:
                    for n in BOARDS.keys() - restored.keys():
                        try:
                            restored[n] = status(n)
                        except RuntimeError as exc:
                            log("rollback_status_pending", node=n, error=str(exc))
                    if len(restored) < len(BOARDS):
                        time.sleep(1)
                log("rollback_status", observed=restored, expected=baseline)
                if restored != baseline and primary is not None:
                    primary.add_note(
                        f"Rollback check also failed: {restored}, expected {baseline}"
                    )
                    raise primary
                require(
                    restored == baseline, f"Unexpected rollback versions {restored}"
                )
                require(
                    not json.loads(command("pdcan", "-i", interface, "diag", "status"))[
                        "pd_enable"
                    ],
                    "Unexpected MOD1 enable after rollback",
                )
                log("baseline_restored", versions=restored)
                print("Confirmed rollback", restored, flush=True)
        log("completed")


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    modes = p.add_mutually_exclusive_group()
    modes.add_argument("--baseline-only", action="store_true")
    modes.add_argument(
        "--control-trial",
        action="store_true",
        help="Test the OTA echo images at the normal 500k/2M settings",
    )
    modes.add_argument(
        "--rates",
        nargs="+",
        type=int,
        choices=(2, 4, 8),
        default=(2, 4, 8),
        help="Data rates to test at 1 Mbit/s arbitration, in order (default: 2 4 8)",
    )
    p.add_argument(
        "--match-arbitration",
        action="store_true",
        help="Use the trial STM32 nominal sample point (87.5%%) on the Elite; keep the data sample point at 75%%",
    )
    args = p.parse_args()
    if args.match_arbitration and (args.baseline_only or args.control_trial):
        p.error("--match-arbitration applies only to 1 Mbit/s arbitration trials")

    def terminate(*_):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, terminate)
    run(args.baseline_only, args.control_trial, args.rates, args.match_arbitration)
