# /// script
# requires-python = ">=3.11"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Capture the first Rev A source offer after restoring a saved 9 V policy without host commands."""

import argparse
import csv
import json
import os
import re
import signal
import socket
import statistics
import struct
import subprocess
import time
from contextlib import ExitStack, closing
from datetime import datetime, timezone
from pathlib import Path

import minimalmodbus
import serial
import vxi11

from bw600_uart import BW600
from capture_backplane_startup import configure
from capture_rd6006_c10 import disable, terminate
from check_mod1_irq import diagnostic_exchange
from check_reva_bench import diag, pdcan, wait_scope, waveform
from qualify_bw600_pulse import contract_ok, require, stop_capture


def set_policy(enabled, mv, ma, mw):
    # The carrier waits up to 600 ms for MOD1 before replying to an enable.
    return subprocess.check_output(
        [
            "pdcan",
            "-i",
            os.getenv("CAN_INTERFACE", "can0"),
            "--timeout-ms",
            "1800",
            "--retries",
            "0",
            "set-policy",
            "1",
            "--enabled" if enabled else "--disabled",
            "--max-voltage-mv",
            str(mv),
            "--max-current-ma",
            str(ma),
            "--max-power-mw",
            str(mw),
        ],
        text=True,
        timeout=4,
    ).strip()


def limits(config):
    return tuple(
        config[k] for k in ("max_voltage_mv", "max_current_ma", "max_power_mw")
    )


def first_offer(text):
    # Use raw PDOs because this KM003C CLI rounds currents in its human-readable lines.
    if "** CONNECT **" not in text:
        return None
    attached = text.split("** CONNECT **", 1)[1].split("** DISCONNECT", 1)[0]
    first = re.search(r"^.*? SOP0: (.*)$", attached, re.M)
    if (
        not first
        or "Data(SourceCapabilities)" not in first[1]
        or "(ID=0," not in first[1]
    ):
        return None
    raw = re.search(
        r"RAW\[(\d+)\]:\s*([0-9A-Fa-f\s]+)\Z", attached[: first.start()].rstrip()
    )
    if not raw:
        return None
    payload = bytes.fromhex(raw[2])
    if (
        len(payload) < 6
        or len(payload) != int(raw[1])
        or len(payload) != 2 + 4 * ((payload[1] >> 4) & 7)
    ):
        return None
    result = []
    for i in range(2, len(payload), 4):
        pdo = int.from_bytes(payload[i : i + 4], "little")
        result.append(
            [(pdo >> 10 & 1023) * 50, (pdo & 1023) * 10]
            if pdo >> 30 == 0
            else ["other", hex(pdo)]
        )
    return result


WANTED = (9000, 2500, 18000)
EXPECTED_OFFER = [[5000, 2500], [9000, 2000]]
STAGES = (
    "idle",
    "initial PGOOD",
    "INA identity",
    "INA configuration",
    "INA measurement",
    "MOD1 bank sync",
    "MOD1 identity",
    "apply PDO plan",
    "verify PDO plan",
    "service IRQ",
    "read live policy",
    "send capabilities",
    "final PGOOD",
)
CAUSES = (
    "none",
    "startup check failed",
    "PGOOD lost while waiting for MOD1",
    "MOD1 startup timeout",
    "PGOOD lost after enable",
    "sustained supervision failure",
)


def read_trace():
    with socket.socket(socket.AF_CAN, socket.SOCK_RAW, socket.CAN_RAW) as bus:
        bus.setsockopt(socket.SOL_CAN_RAW, socket.CAN_RAW_FD_FRAMES, 1)
        bus.setsockopt(
            socket.SOL_CAN_RAW, socket.CAN_RAW_FILTER, struct.pack("=II", 0x676, 0x7FF)
        )
        bus.bind((os.getenv("CAN_INTERFACE", "can0"),))
        _, _, data = diagnostic_exchange(bus, 33, 0, 32)
    require(data[10] == 0 and data[12] == 1, "Unsupported startup trace schema")
    return dict(
        origin=("none", "cold", "host")[data[13]],
        stage=STAGES[data[14]],
        cause=CAUSES[data[15]],
        command_result=data[16],
        pd_enable=bool(data[11]),
        pgood_at_read=bool(data[17]),
        elapsed_ms=int.from_bytes(data[18:22], "little"),
    )


def measure_phase(sc, load, check_power, log, folder, action, phase, trace):
    """Start both recorders before the single stimulus. Read CAN only after the acquisition."""
    pdlog, adc = folder / "pd.log", folder / "km003c.csv"
    with ExitStack() as capture_stack:
        stream = capture_stack.enter_context(pdlog.open("x"))
        capture = subprocess.Popen(
            [
                os.getenv("KM003C_BIN", "km003c"),
                "pd",
                "capture",
                "--no-reset",
                "--duration",
                "45",
                "--adc",
                "--rate",
                "50",
                "--every",
                "50",
                "--adc-output",
                str(adc),
                "--raw",
            ],
            stdout=stream,
            stderr=subprocess.STDOUT,
        )
        capture_stack.callback(stop_capture, capture)
        for _ in range(50):
            if (
                adc.exists()
                and len(adc.read_bytes().splitlines()) > 2
                and "Capturing for" in pdlog.read_text()
            ):
                break
            require(capture.poll() is None, "KM003C exited before capture; see pd.log")
            time.sleep(0.15)
        else:
            raise RuntimeError("KM003C failed to arm")
        with adc.open() as f:
            idle = list(csv.DictReader(f))
        require(abs(int(idle[-2]["vbus_uv"])) < 500_000, "VBUS not discharged")
        sc.write(":TRIG:SWE NORM;:SING")
        wait_scope(sc, "WAIT", 15)
        # WAIT can appear while the Rigol is still filling the 1 s pretrigger record.
        time.sleep(1.5)
        require(
            sc.ask(":TRIG:STAT?").strip() == "WAIT", "Scope triggered before stimulus"
        )
        log("armed", phase=phase, vbus_before_uv=idle[-2]["vbus_uv"])
        action_error = None
        try:
            action()
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as exc:
            # Preserve the first offer even when the host enable command fails.
            action_error = str(exc)
            log("command_failed", phase=phase, error=action_error)
        for _ in range(18):
            time.sleep(0.35)
            load.poll()
            require(
                load.fields.get(104) == 0 and capture.poll() is None,
                "Load/capture state changed",
            )
            check_power()
    scope_state = sc.ask(":TRIG:STAT?").strip()
    if scope_state == "WAIT":
        sc.write(":TFOR")
    _, vin, vbus = waveform(sc, folder, phase, ("TP20_V", "VBUS_V"))
    observation = read_trace() if trace else None
    after = diag("carrier-settings")
    gpio = diag("status")
    return evaluate(
        folder,
        scope_state,
        vin,
        vbus,
        after,
        gpio,
        observation,
        action_error,
        expected_origin="host" if phase == "host-enable" else "cold",
    )


def evaluate(
    folder,
    scope_state,
    vin,
    vbus,
    after,
    gpio,
    observation,
    action_error,
    *,
    expected_origin="cold",
):
    with (folder / "km003c.csv").open() as f:
        rows = list(csv.DictReader(f))
    require(len(rows) >= 100, "Incomplete KM003C ADC capture")
    last_v = [int(row["vbus_uv"]) / 1e6 for row in rows[-100:]]
    voltages = [int(row["vbus_uv"]) / 1e6 for row in rows]
    reached = next((i for i, v in enumerate(voltages) if v >= 8.55), None)
    held_9v = reached is not None and all(8.55 <= v <= 9.45 for v in voltages[reached:])
    missing = max(int(row["missing_samples"]) for row in rows)
    text = (folder / "pd.log").read_text()
    evidence = dict(
        first_offer_mV_mA=first_offer(text),
        accepted_9v=contract_ok(text, 1, target_mv=9000),
        final_vbus_median_V=statistics.median(last_v),
        final_vbus_range_V=[min(last_v), max(last_v)],
        held_9v=held_9v,
        missing_samples=missing,
        scope_state=scope_state,
        scope_tp20_range_V=[min(vin), max(vin)],
        scope_vbus_range_V=[min(vbus), max(vbus)],
        after=after,
        gpio=gpio,
        trace=observation,
        command_error=action_error,
    )
    evidence["pass"] = (
        action_error is None
        and scope_state == "STOP"
        and evidence["first_offer_mV_mA"] == EXPECTED_OFFER
        and evidence["accepted_9v"]
        and held_9v
        and not missing
        and min(last_v) >= 8.55
        and max(last_v) <= 9.45
        and after["enabled"]
        and not after["emergency_latched"]
        and limits(after) == WANTED
        and gpio["pd_enable"]
        and (
            observation is None
            or observation["origin"] == expected_origin
            and observation["cause"] == "none"
            and observation["stage"] == "final PGOOD"
            and observation["command_result"] == 0
        )
    )
    return evidence


def run(mode, cycles):
    folder = Path(os.environ["BENCH_CAPTURE_DIR"]) / datetime.now(
        timezone.utc
    ).strftime("persisted-pdo-%Y%m%dT%H%M%S.%fZ")
    folder.mkdir(parents=True)
    print(folder, flush=True)
    with ExitStack() as stack:
        events = stack.enter_context((folder / "events.jsonl").open("x", buffering=1))

        def log(event, **data):
            print(
                json.dumps(dict(event=event, monotonic=time.monotonic(), **data)),
                file=events,
            )

        sc = stack.enter_context(closing(vxi11.Instrument(os.environ["SCOPE_IP"])))
        sc.timeout = 8
        require("DS1104Z" in sc.ask("*IDN?"), "Unexpected scope")
        configure(sc, j8=True)
        sc.write(
            ":CHAN1:OFFS -12;:CHAN2:SCAL 5;:CHAN2:OFFS -10;:TIM:SCAL 0.5;:TIM:OFFS 2"
        )
        sc.write(
            ":TRIG:EDGE:SOUR CHAN1;:TRIG:EDGE:SLOP POS;:TRIG:EDGE:LEV 8;:TRIG:SWE AUTO"
        )
        ps = minimalmodbus.Instrument(os.environ["RD6006_PORT"], 1)
        stack.enter_context(closing(ps.serial))
        ps.serial.baudrate, ps.serial.timeout = 115200, 0.7
        r = ps.read_registers(0, 19)
        ovp, ocp = ps.read_registers(82, 2)
        require(
            60060 <= r[0] <= 60064
            and r[8] == 2400
            and ovp == 2500
            and 180 <= r[9] <= 350
            and r[9] <= ocp <= 500
            and r[18] == r[16] == 0,
            "Expected RD6006 off with protected 24 V bench settings",
        )
        load = BW600(
            stack.enter_context(
                serial.Serial(
                    os.environ["BW600_PORT"], 115200, timeout=0, write_timeout=0.4
                )
            ),
            stack.enter_context((folder / "bw600.bin").open("xb")),
        )
        load.switch(False)
        stack.callback(disable, ps)

        def check_power():
            # RD6006 voltage, current and regulation displays update asynchronously.
            # Qualify a transient regulation flag only at nominal voltage and below limit.
            for attempt in range(6):
                v, ma, _, _, _, _, fault, cc, enabled = ps.read_registers(10, 9)
                log(
                    "supply_sample",
                    voltage_cV=v,
                    current_mA=ma,
                    protection=fault,
                    regulation=cc,
                    output=enabled,
                )
                require(
                    enabled == 1 and fault == 0 and 2280 <= v <= 2500 and ma < r[9],
                    "RD6006 operating envelope",
                )
                if cc == 0:
                    return
                require(cc == 1 and attempt < 5, "RD6006 did not settle in CV")
                time.sleep(0.12)

        def on():
            ps.write_register(18, 1, functioncode=6)
            time.sleep(1.5)
            check_power()

        on()
        baseline = diag("carrier-settings")
        firmware = pdcan("firmware", "status", 1)
        log("initial", settings=baseline, firmware=firmware)
        require(
            not baseline["emergency_latched"]
            and not baseline["enabled"]
            and not diag("status")["pd_enable"],
            "Expected healthy disabled carrier",
        )
        traced = mode == "trace" or (
            mode == "compare" and any(v in firmware.split() for v in ("running=0.1.20", "running=0.1.22", "running=0.1.24", "running=0.1.26", "running=0.1.28"))
        )
        if traced:
            # Verify the read-only opcode before changing flash settings.
            if any(v in firmware.split() for v in ("running=0.1.19", "running=0.1.21", "running=0.1.23", "running=0.1.25", "running=0.1.27")):
                reason = (
                    "This stable build has no startup trace. Run 'compare' on this image, "
                    "then install the matching startup-trace image before running 'trace'."
                )
                log("trace_unavailable", reason=reason)
                print(reason, flush=True)
                return False
            try:
                observation = read_trace()
            except TimeoutError:
                reason = f"No startup-trace reply from carrier ({firmware}). Check the installed image and CAN link."
                log("trace_unavailable", reason=reason)
                print(reason, flush=True)
                return False
            log("trace_preflight", observation=observation)

        def restore():
            if ps.read_register(18) == 0:
                require(
                    ps.read_register(16) == 0,
                    "Supply tripped; check before restoring settings",
                )
                on()
            set_policy(False, *limits(baseline))
            cfg = diag("carrier-settings")
            require(
                not cfg["enabled"]
                and limits(cfg) == limits(baseline)
                and not diag("status")["pd_enable"],
                "Initial carrier settings did not restore",
            )
            log("restored", settings=cfg)

        stack.callback(restore)
        runs = {}
        summary = dict(mode=mode, baseline=baseline, runs=runs, passed=False)

        def save():
            (folder / "result.json").write_text(json.dumps(summary, indent=2) + "\n")

        def measure(name, action, before=None):
            dest = folder / name
            dest.mkdir()
            evidence = measure_phase(
                sc, load, check_power, log, dest, action, name, traced
            )
            if before is not None:
                evidence["before"] = before
                evidence["pass"] &= evidence["after"] == before
            runs[name] = evidence
            (dest / "result.json").write_text(json.dumps(evidence, indent=2) + "\n")
            save()
            print(name, json.dumps(evidence), flush=True)
            return evidence

        if mode == "compare":
            host = measure("host-enable", lambda: set_policy(True, *WANTED))
            cfg = host["after"]
        else:
            try:
                set_policy(True, *WANTED)
            except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as exc:
                summary["preparation_error"] = str(exc)
                summary["after_preparation"] = diag("carrier-settings")
                if traced:
                    summary["host_enable_trace"] = read_trace()
                save()
                print(json.dumps(summary), flush=True)
                return False
            cfg = diag("carrier-settings")
        if not cfg["enabled"] or limits(cfg) != WANTED or cfg["emergency_latched"]:
            summary["cold_skipped"] = (
                "Carrier did not save the requested enabled policy"
            )
            save()
            print(summary["cold_skipped"], flush=True)
            return False
        log("prepared", settings=cfg)
        for cycle in range(1, cycles + 1):
            disable(ps)
            time.sleep(7)
            require(ps.read_register(10) < 50, "RD6006 rail still powered")
            name = f"cold-{cycle}"
            evidence = measure(name, on, cfg)
            if evidence["after"] != cfg:
                break
        summary["passed"] = name == f"cold-{cycles}" and all(
            v["pass"] for v in runs.values()
        )
        save()
        return summary["passed"]


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, terminate)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "mode",
        choices=("cold", "compare", "trace"),
        nargs="?",
        default="cold",
        help="compare captures host enable and cold boot; trace reads instrumented firmware after cold boot",
    )
    parser.add_argument(
        "--cycles",
        type=int,
        choices=range(1, 4),
        default=1,
        help="number of physical cold boots (1–3)",
    )
    args = parser.parse_args()
    raise SystemExit(0 if run(args.mode, args.cycles) else 1)
