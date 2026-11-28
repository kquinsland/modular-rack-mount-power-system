# /// script
# requires-python = ">=3.11"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "PyYAML>=6,<7", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Rev A carrier qualification. verify-kit is offline. All other modes control the bench."""

import argparse
from contextlib import ExitStack, closing
from datetime import datetime, timezone
import fcntl
import json
import os
from pathlib import Path
import signal
import subprocess
import time

import numpy as np
import serial
import vxi11

from bw600_uart import BW600
from capture_backplane_startup import configure
from capture_rd6006_c10 import powered_readback, terminate
from check_can_goodput import check_link, snapshot
from check_reva_bench import wait_scope, waveform
from check_reva_commissioning import (
    BP,
    CARRIER,
    Run,
    energize,
    open_supply,
    power_guard,
    require,
    supply_settings,
)
from compare_carrier_telemetry import set_current
from prepare_carrier_qualification import CURRENT, TRIALS, verify

ALIAS = "bench-carrier"
BACKPLANE = "bench-backplane"
LOADER = "bootloader-carrier-warm-rev-a.elf"
IWDG = 1 << 29


def inventory(r):
    rows = [json.loads(s) for s in r.pd("scan").stdout.splitlines()]
    require(
        len(rows) == 2 and {s["uid"] for s in rows} == {CARRIER, BP},
        f"Unexpected bus inventory: {rows}",
    )
    return {s["uid"]: s for s in rows}


def settings(r, board=ALIAS):
    role = "carrier" if board == ALIAS else "backplane"
    result = json.loads(r.pd("diag", "--node", board, role + "-settings").stdout)
    result.pop("generation")  # Writes advance the journal even when policy is restored.
    return result


def pd_enabled(r):
    return json.loads(r.pd("diag", "--node", ALIAS, "status").stdout)["pd_enable"]


def policy(r, enabled):
    r.pd(
        "--timeout-ms",
        "1800",
        "set-policy",
        ALIAS,
        "--enabled" if enabled else "--disabled",
    )


def update_status(r, state, version):
    status = r.pd("firmware", "status", ALIAS).stdout.split()
    required = {f"state={state}", f"running={version}", "error=None"}
    if state == "Idle":
        required.add("staged=None")
    require(required <= set(status), f"Unexpected receiver state: {status}")


def stage(r, path, running):
    r.pd("firmware", "stage", ALIAS, path, timeout=150)
    update_status(r, "Staged", running)


def activate(r, target=ALIAS):
    # A reset can beat its ACK. Send once and judge the outcome by UID and running image.
    try:
        p = r.pd(
            "--retries",
            "0",
            "firmware",
            "activate",
            target,
            "--allow-interruption",
            expected=(0, 5),
        )
        r.log("activation_ack", received=p.returncode == 0)
    except subprocess.TimeoutExpired:
        r.log("activation_ack", received=False)


def rejoin(r, version, loader, base, address):
    deadline = time.monotonic() + 35
    while True:
        # Discovery may miss the carrier while flash is being copied.
        rows_list = [
            json.loads(s) for s in r.pd("scan", expected=(0, 5)).stdout.splitlines()
        ]
        require(
            len({s["uid"] for s in rows_list}) == len(rows_list)
            and all(s["uid"] in {BP, CARRIER} for s in rows_list),
            "Unexpected or duplicate physical UID",
        )
        rows = {s["uid"]: s for s in rows_list}
        if CARRIER in rows and BP in rows and rows[CARRIER]["node"] is None:
            c = rows[CARRIER]
            if c["firmware_version"].split("+")[0] == version:
                require(
                    c["bootloader_version"] == loader and rows[BP]["node"] == base,
                    f"Unexpected loader identity or changed backplane route: {rows}",
                )
                break
        require(
            time.monotonic() < deadline,
            f"Carrier did not return unassigned on {version}: {rows}",
        )
        time.sleep(0.3)
    r.assign(address)
    update_status(r, "Idle", version)


def baseline_version(r):
    return r.manifest["release"].split("+")[0]


def ota(r, kit, base):
    stable = baseline_version(r)
    image = kit / "swap.pdcan"
    stage(r, image, stable)
    r.pd("clear-node", CARRIER)
    r.pair(None)
    r.assign(18)
    old = r.pd("--retries", "0", "firmware", "status", 17, expected=5)
    require(
        "timed out waiting for firmware status" in old.stderr,
        "Old route failed for an unrelated reason",
    )
    update_status(r, "Idle", stable)
    reject = r.pd("firmware", "activate", ALIAS, "--allow-interruption", expected=7)
    require(
        "no staged image (Idle)" in reject.stderr,
        "Unexpected reason for activation rejection",
    )
    stage(r, image, stable)
    activate(r)
    rejoin(r, TRIALS["swap"], r.manifest["loader"], base, 17)
    stage(r, r.kit / "carrier-rev-a.pdcan", TRIALS["swap"])
    activate(r)
    rejoin(r, stable, r.manifest["loader"], base, 18)
    r.pair(18, version=r.manifest["release"])


def configure_load(stack, r):
    port = stack.enter_context(
        serial.Serial(os.environ["BW600_PORT"], 115200, timeout=0, write_timeout=0.5)
    )
    load = BW600(port, stack.enter_context((r.folder / "bw600.bin").open("wb")))
    load.switch(False)
    stack.callback(load.switch, False)
    # Request a fresh Tuya status report without changing the operator's load mode.
    port.write(bytes.fromhex("55 aa 00 08 00 00 07"))
    deadline = time.monotonic() + 6
    while not {108, 109, 112} <= load.fields.keys():
        load.poll()
        require(time.monotonic() < deadline, f"Missing BW600 settings: {load.fields}")
        time.sleep(0.04)
    require(load.fields[108] == 0, "Set BW600 to CC mode")
    cutoff = load.fields[112]
    stack.callback(set_current, load, load.fields[109] * 10, cutoff_centivolts=cutoff)
    set_current(load, 150, cutoff_centivolts=cutoff)
    return load


def configure_scope(stack):
    sc = stack.enter_context(closing(vxi11.Instrument(os.environ["SCOPE_IP"])))
    sc.timeout = 8
    require("DS1104Z" in sc.ask("*IDN?"), "Unexpected scope")
    configure(sc, j8=True)
    sc.write(
        ":CHAN1:OFFS -12;:CHAN2:OFFS -10;:TIM:SCAL 0.1;:TIM:OFFS 0;:TRIG:SWE AUTO;:RUN"
    )
    return sc


def start_load(load, sc):
    # With low-voltage cutoff enabled the BW600 may terminate a run during negotiation.
    deadline = time.monotonic() + 16
    load.poll()
    load.fields.pop(101, None)
    while True:
        load.poll()
        if 1900 < load.fields.get(101, 0) < 2100 and (
            sc is None or 19 < float(sc.ask(":MEAS:ITEM? VAVG,CHAN2")) < 21
        ):
            break
        require(
            time.monotonic() < deadline,
            f"No measured 20 V before applying load: BW600 {load.fields}",
        )
        time.sleep(0.15)
    load.switch(True)


def loaded(r, ps, load, sc):
    load.poll()
    good = 0
    deadline = time.monotonic() + 15
    while good < 2:
        for dp, value in load.poll():
            if dp == 102:
                good = (
                    good + 1
                    if 130 <= value <= 170 and 1900 <= load.fields.get(101, 0) <= 2100
                    else 0
                )
        require(
            time.monotonic() < deadline,
            f"No sustained 20 V / 150 mA reading: {load.fields}",
        )
        time.sleep(0.05)
    if sc is None:
        r.log("loaded", load=load.fields, source=powered_readback(ps))
        return
    volts = [float(sc.ask(f":MEAS:ITEM? VAVG,CHAN{ch}")) for ch in (1, 2)]
    r.log("loaded", volts=volts, load=load.fields, source=powered_readback(ps))
    require(
        22 < volts[0] < 26 and 19 < volts[1] < 21,
        f"Check CH1 TP20 and CH2 VBUS: {volts}",
    )


def verify_unloaded(r, load):
    # Discard reports queued during the scope acquisition. Require a new current
    # reading before sending any manual OFF command that could explain the drop.
    load.poll()
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        for dp, value in load.poll():
            if dp == 102 and value <= 20:
                r.log("load_after_trip", current_ma=value, fields=load.fields)
                return
        time.sleep(0.05)
    raise RuntimeError(
        f"BW600 did not report fresh low current after the drop: {load.fields}"
    )


def arm(sc, seconds_div):
    sc.write(
        f":TIM:SCAL {seconds_div};:TIM:OFFS 0;:TRIG:EDGE:SOUR CHAN2;:TRIG:EDGE:SLOP NEG;:TRIG:EDGE:LEV 10"
    )
    sc.write(":TRIG:SWE NORM;:SING")
    wait_scope(sc, "WAIT", 20)


def check_drop(r, sc, phase):
    _, *rails = waveform(sc, r.folder, phase, ("TP20_V", "VBUS_V"))
    ends = []
    for samples in rails:
        n = len(samples) // 20
        ends.append((float(np.median(samples[:n])), float(np.median(samples[-n:]))))
    r.log("rail_endpoints", tp20=ends[0], vbus=ends[1])
    require(
        ends[0][0] > 21
        and ends[1][0] > 18
        and abs(ends[0][1]) < 3
        and abs(ends[1][1]) < 1,
        f"Did not capture both powered rails settling off: {ends}",
    )


def emergency(r, ps, load, sc, original):
    policy(r, True)
    start_load(load, sc)
    loaded(r, ps, load, sc)
    r.pd("clear-node", CARRIER)
    r.pair(None)
    loaded(r, ps, load, sc)
    if sc is not None:
        arm(sc, 0.5)
    r.pd("emergency-disable", "all")
    if sc is not None:
        check_drop(r, sc, "emergency")
    verify_unloaded(r, load)
    r.log("source_after_trip", **powered_readback(ps))
    r.assign(18)
    for board in (BACKPLANE, ALIAS):
        require(
            settings(r, board)["emergency_latched"], f"Broadcast did not latch {board}"
        )
    require(not pd_enabled(r), "Carrier re-enabled after assignment")
    denied = r.pd("set-policy", ALIAS, "--enabled", expected=7)
    require("EmergencyLatched" in denied.stderr, "Wrong reason for inhibited enable")
    load.switch(False)
    for board in (ALIAS, BACKPLANE):
        r.pd("acknowledge-resolved", board)
    for fan in ("fan1", "fan2"):
        key = fan + "_percent"
        if settings(r, BACKPLANE)[key] != original[BACKPLANE][key]:
            r.pd("set-fan", BACKPLANE, fan, "--duty", original[BACKPLANE][key])
    require(not pd_enabled(r), "Acknowledgement unexpectedly energized the port")


def swd(r, action, *args, timeout=20):
    return r.command(
        [
            "probe-rs",
            action,
            "--chip",
            "STM32C092GC",
            "--protocol",
            "swd",
            "--speed",
            "1000",
            "--non-interactive",
            *args,
        ],
        timeout=timeout,
    )


def memory(r, address, size, label):
    path = r.folder / f"{label}-{time.monotonic_ns()}.bin"
    require(address % 4 == size % 4 == 0, "Expected aligned SWD words")
    swd(
        r,
        "read",
        "--format",
        "binary",
        "--output",
        path,
        "b32",
        hex(address),
        size // 4,
    )
    data = path.read_bytes()
    require(len(data) == size, "Truncated SWD read")
    return data


def install_loader(r, elf):
    require(
        memory(r, 0x1FFF7550, 12, "uid").hex() == CARRIER,
        "J-Link is not on the expected carrier",
    )
    require(
        memory(r, 0x08004000, 8, "boot-state")
        in (b"\xff" * 8, b"\xd0" * 8, b"\xc0" * 8),
        "Boot journal still active; allow the current swap or revert to finish",
    )
    swd(r, "download", "--verify", elf, timeout=120)
    swd(r, "reset")


def checkpoint(data, count):
    return data == b"\xf0" * 8 + b"\xff" * 8 + bytes(count * 8) + b"\xff" * 8


def witness_reset(r, phase):
    count = 16 if phase == "swap" else 126
    deadline = time.monotonic() + 22
    while time.monotonic() < deadline:
        if checkpoint(memory(r, 0x08004000, (count + 3) * 8, "journal"), count):
            before = int.from_bytes(memory(r, 0x40021060, 4, "reset-before"), "little")
            require(
                not before & IWDG, "Previous watchdog cause still set at checkpoint"
            )
            break
        time.sleep(0.1)
    else:
        raise RuntimeError(f"Missed {phase} journal checkpoint {count}")
    deadline = time.monotonic() + 14
    while time.monotonic() < deadline:
        after = int.from_bytes(memory(r, 0x40021060, 4, "reset-after"), "little")
        if after & IWDG:
            r.log(
                "watchdog_witness",
                phase=phase,
                committed=count,
                before=before,
                after=after,
            )
            return
        time.sleep(0.25)
    raise RuntimeError("No fresh hardware watchdog reset witnessed")


def watchdog(r, ps, load, sc, kit, phase, base):
    stable = baseline_version(r)
    install_loader(r, kit / (phase + ".elf"))
    rejoin(r, stable, None, base, 17)
    policy(r, True)
    start_load(load, sc)
    loaded(r, ps, load, sc)
    stage(r, kit / (phase + ".pdcan"), stable)
    r.pair(17)
    arm(sc, 2)
    activate(r, 17)  # Verified route; preserve the short SWD observation window.
    witness_reset(r, phase)
    expected = TRIALS["swap"] if phase == "swap" else stable
    rejoin(r, expected, None, base, 18)
    check_drop(r, sc, phase)
    verify_unloaded(r, load)
    require(
        not pd_enabled(r) and settings(r)["enabled"],
        "Persisted enable or fault-off state unexpected",
    )
    r.log("source_after_reset", **powered_readback(ps))
    load.switch(False)
    policy(r, True)
    sc.write(":TIM:SCAL 0.1;:TIM:OFFS 0;:TRIG:SWE AUTO;:RUN")
    start_load(load, sc)
    loaded(r, ps, load, sc)
    load.switch(False)
    policy(r, False)
    install_loader(r, r.kit / LOADER)
    rejoin(r, expected, r.manifest["loader"], base, 17)
    if expected != stable:
        stage(r, r.kit / "carrier-rev-a.pdcan", expected)
        activate(r)
        rejoin(r, stable, r.manifest["loader"], base, 18)
    r.pair(18 if expected != stable else 17, version=r.manifest["release"])


def restore(r):
    # Explicit recovery after an interrupted phase. A pending journal must finish first.
    rows = inventory(r)
    base = rows[BP]["node"]
    version = rows[CARRIER]["firmware_version"].split("+")[0]
    require(
        version in (baseline_version(r), TRIALS["swap"]),
        "Unexpected running image; inspect before recovery",
    )
    if rows[CARRIER]["node"] is not None:
        r.pd("clear-node", CARRIER)
    r.pair(None, save=True)
    r.aliases()
    r.assign(17)
    policy(r, False)
    install_loader(r, r.kit / LOADER)
    rejoin(r, version, r.manifest["loader"], base, 17)
    if version != baseline_version(r):
        stage(r, r.kit / "carrier-rev-a.pdcan", version)
        activate(r)
        rejoin(r, baseline_version(r), r.manifest["loader"], base, 18)
    rows = inventory(r)
    r.pair(rows[CARRIER]["node"], version=r.manifest["release"])
    require(
        not settings(r)["enabled"] and not pd_enabled(r),
        "Restore did not leave the port disabled",
    )


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "mode",
        choices=[
            "verify-kit",
            "ota",
            "unassigned-emergency",
            "emergency-telemetry",
            "watchdog-swap",
            "watchdog-revert",
            "restore",
        ],
    )
    ap.add_argument("--kit", type=Path, default=CURRENT)
    ap.add_argument("--interface", default=os.getenv("CAN_INTERFACE", "can0"))
    args = ap.parse_args()
    kit = args.kit.resolve(strict=True)
    baseline = verify(kit)
    if args.mode == "verify-kit":
        print(f"Verified fixtures in {kit}\nVerified recovery kit in {baseline}")
        return
    root = Path(os.getenv("BENCH_CAPTURE_DIR", "~/bench-captures")).expanduser()
    folder = root / datetime.now(timezone.utc).strftime(
        f"carrier-{args.mode}-%Y%m%dT%H%M%S.%fZ"
    )
    folder.mkdir(parents=True)
    print(folder, flush=True)
    r = Run(folder, args.interface, baseline)
    r.log(
        "fixtures",
        kit=str(kit),
        manifest=json.loads((kit / "qualification.json").read_text()),
    )
    signal.signal(signal.SIGTERM, terminate)
    try:
        with ExitStack() as stack:
            lock = stack.enter_context((root / ".carrier-qualification.lock").open("a"))
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            check_link(snapshot(args.interface), 2_000_000)
            ps = open_supply(stack)
            limits = supply_settings(ps)
            loaded_test = args.mode not in ("ota", "restore")
            if loaded_test:
                load = configure_load(stack, r)
                sc = (
                    None
                    if args.mode == "emergency-telemetry"
                    else configure_scope(stack)
                )
            power_guard(stack, ps, limits)
            if loaded_test:
                stack.callback(load.switch, False)
            energize(r, ps)
            if args.mode == "restore":
                restore(r)
            else:
                base = r.pair(None, save=True, version=r.manifest["release"])
                r.aliases()
                r.assign(17)
                original = {board: settings(r, board) for board in (ALIAS, BACKPLANE)}
                require(
                    not any(v["emergency_latched"] for v in original.values())
                    and not original[ALIAS]["enabled"]
                    and not pd_enabled(r),
                    f"Start with an unlatched, disabled bench pair: {original}",
                )
                update_status(r, "Idle", baseline_version(r))
                if args.mode == "ota":
                    ota(r, kit, base)
                else:
                    require(
                        original[ALIAS]["max_voltage_mv"] == 20000,
                        "Test requires saved 20 V limits",
                    )
                    if args.mode in ("unassigned-emergency", "emergency-telemetry"):
                        try:
                            emergency(r, ps, load, sc, original)
                        except BaseException:
                            # Keep any safety latch set. Cancel our persisted enable before
                            # cutting the bench supply so the next cold boot stays unloaded.
                            load.switch(False)
                            if inventory(r)[CARRIER]["node"] is None:
                                r.assign(18)
                            policy(r, False)
                            require(not settings(r)["enabled"], "Saved enable remains set")
                            raise
                    else:
                        try:
                            watchdog(
                                r,
                                ps,
                                load,
                                sc,
                                kit,
                                args.mode.removeprefix("watchdog-"),
                                base,
                            )
                        except Exception:
                            # A failed evidence check can leave a fixture and persisted ON policy.
                            # First shed the load. Resume only at a terminal journal state.
                            load.switch(False)
                            try:
                                time.sleep(10)
                                restore(r)
                            except Exception as recovery_error:
                                r.log(
                                    "recovery_incomplete", reason=repr(recovery_error)
                                )
                                print(
                                    "Inspect capture before re-energizing; carrier may retain enabled policy or fixture loader.",
                                    flush=True,
                                )
                            raise
                require(
                    all(settings(r, board) == cfg for board, cfg in original.items()),
                    "Settings differ from preflight; inspect the event log",
                )
    except BaseException as exc:
        r.log("failed", reason=repr(exc))
        raise
    r.log("passed", phase=args.mode)
    print(f"PASS {args.mode}: RD6006 output OFF, verified.")


if __name__ == "__main__":
    main()
