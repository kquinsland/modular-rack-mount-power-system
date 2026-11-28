# /// script
# requires-python = ">=3.11"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Rev A attended bench closeout. See scripts/README.md for wiring by case."""

import argparse
import csv
from contextlib import ExitStack, closing
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import select
import signal
import socket
import struct
import subprocess
import sys
import time

import minimalmodbus
import numpy as np
import vxi11

from capture_backplane_startup import POINTS, configure, read_channel
from capture_c10_ripple import check_errors
from capture_rd6006_c10 import disable, preflight, powered_readback, terminate
from characterize_carrier_can import link
from check_mod1_irq import diagnostic_exchange
from qualify_bw600_pulse import contract_ok, powered_bench, require, stop_capture

clock = time.monotonic


def pdcan(*words, timeout=4):
    return subprocess.check_output(
        [
            "pdcan",
            "-i",
            os.getenv("CAN_INTERFACE", "can0"),
            "--timeout-ms",
            "350",
            "--retries",
            "0",
            *map(str, words),
        ],
        text=True,
        timeout=timeout,
    ).strip()


def diag(*words):
    return json.loads(pdcan("diag", *words))


def duty(a, b):
    reply = diag("fan-duty", a, b)
    require(
        (reply["j9_percent"], reply["j11_percent"]) == (a, b),
        "Fan duty readback mismatch",
    )


def wait_scope(sc, state, seconds=10):
    until = clock() + seconds
    while sc.ask(":TRIG:STAT?").strip() != state:
        require(clock() < until, f"Scope did not reach {state}")
        time.sleep(0.05)


def force_record(sc, threshold):
    # Trigger outside the signal range. Force immediately before the commanded event.
    sc.write(
        f":RUN;:TRIG:EDGE:SOUR CHAN1;:TRIG:EDGE:SLOP POS;:TRIG:EDGE:LEV {threshold}"
    )
    sc.write(":TRIG:SWE NORM;:SING")
    wait_scope(sc, "WAIT", 20)
    sc.write(":TFOR")
    return clock()


def waveform(sc, folder, name, labels, points=POINTS):
    wait_scope(sc, "STOP", 20)
    records = [read_channel(sc, channel, points) for channel in range(1, len(labels) + 1)]
    axis = records[0][0]
    require(all(other == axis for other, _ in records), "Scope channels have different time axes")
    values = [np.asarray(samples) for _, samples in records]
    dt, origin, ref = axis
    times = (np.arange(points) - ref) * dt + origin
    np.savez_compressed(
        folder / f"{name}.npz", time_s=times, **dict(zip(labels, values))
    )
    return (times, *values)


def fan_loss(args, folder, log, stack):
    require(sys.stdin.isatty(), "Use an attended terminal to record blade observations")
    sc = stack.enter_context(closing(vxi11.Instrument(os.environ["SCOPE_IP"])))
    sc.timeout = 8
    require("DS1104Z" in sc.ask("*IDN?"), "Unexpected scope")
    configure(sc)
    sc.write(":CHAN1:SCAL 1;:CHAN2:SCAL 1;:CHAN1:OFFS -1.5;:CHAN2:OFFS -1.5")
    sc.write(":TIM:SCAL 0.2;:TIM:OFFS 0")
    check_errors(sc)
    ps = minimalmodbus.Instrument(os.environ["RD6006_PORT"], 1)
    stack.enter_context(closing(ps.serial))
    ps.serial.baudrate, ps.serial.timeout = 115200, 0.5
    log("supply_settings", **preflight(ps))
    stack.callback(disable, ps)
    ps.write_register(18, 1, functioncode=6)
    time.sleep(2)
    powered_readback(ps)
    log(
        "backplane",
        firmware=pdcan("firmware", "status", 2),
        tach=diag("backplane-fan-tach"),
    )
    stack.callback(duty, 100, 100)
    for fan in ("J11", "J9") if args.fan == "both" else (args.fan,):
        for n, pct in enumerate(
            (100, 98, 90, 80, 0, 100) if fan == "J11" else (100, 89, 85, 80, 0, 100)
        ):
            setting = (pct, 100) if fan == "J9" else (100, pct)
            print(f"{fan} at {pct}%. Watch the blades.", flush=True)
            duty(*setting)
            samples = []
            for sample_index in range(14 if pct in (0, 100) else 7):
                if sample_index == 7:
                    duty(*setting)
                time.sleep(1)
                samples.append(diag("backplane-fan-tach"))
                log(
                    "tach",
                    fan=fan,
                    duty=pct,
                    supply=powered_readback(ps),
                    **samples[-1],
                )
            renewed = clock()
            duty(*setting)  # renew the override while capturing and asking the operator
            # The other fan is held at 100% and supplies a steady trigger even
            # when the selected fan has stopped. Only frequency matters here.
            source = "CHAN2" if fan == "J9" else "CHAN1"
            sc.write(f":RUN;:TRIG:EDGE:SOUR {source};:TRIG:EDGE:SLOP POS;:TRIG:EDGE:LEV 1.5")
            sc.write(":TRIG:SWE NORM;:SING")
            wait_scope(sc, "STOP", 8)
            concurrent = diag("backplane-fan-tach")
            times, a, b = waveform(sc, folder, f"{fan}-{n}-{pct}", ("J9_V", "J11_V"))
            sig = a if fan == "J9" else b
            rises = int(np.count_nonzero((sig[:-1] < 1.5) & (sig[1:] >= 1.5)))
            print(
                "Describe blade motion now (spinning / stopped / twitching), then Enter:",
                flush=True,
            )
            deadline = clock() + 120
            while True:
                require(clock() - renewed < 29, "Fan override expired during observation")
                duty(*setting)
                renewed = clock()
                remaining = deadline - renewed
                require(remaining > 0, "No blade observation within two minutes")
                readable, _, _ = select.select([sys.stdin], [], [], min(5, remaining))
                if readable:
                    break
            note = sys.stdin.readline().strip()
            require(note, "Missing blade observation")
            require(clock() - renewed < 29, "Fan override expired during observation")
            log(
                "observation",
                fan=fan,
                duty=pct,
                blades=note,
                can=concurrent,
                scope_rising_edges=rises,
                scope_Hz=rises / (times[-1] - times[0]),
            )
            require(
                len({s["sequence"] for s in samples}) >= 5, "Stale CAN tach windows"
            )
            if pct == 100:
                can_hz = concurrent[fan.lower() + "_Hz"]
                scope_hz = rises / (times[-1] - times[0])
                require(
                    can_hz is not None and can_hz >= 45 and abs(scope_hz - can_hz) <= 5,
                    "Full-speed feedback did not recover on both scope and CAN",
                )
    return "observations recorded; compare blade motion and scope/CAN edge rates"


def load_reading(bench, folder):
    _, _, ps, load, _, _, _, proc = bench
    # A busy RD6006 occasionally misses a poll. Retry only the read, and
    # still abort on an actual protection trip or persistent loss of telemetry.
    for attempt in range(3):
        try:
            regs = ps.read_registers(10, 9)
            break
        except minimalmodbus.NoResponseError:
            if attempt == 2:
                raise
            time.sleep(0.05)
    adc = folder / "km003c.csv"
    require(
        proc.poll() is None and time.time() - adc.stat().st_mtime < 1, "Lost KM003C ADC"
    )
    with adc.open("rb") as f:
        f.seek(max(0, f.seek(0, 2) - 2048))
        fields = f.read().split(b"\n")[-2].split(b",")
    volts, amps = int(fields[3]) / 1e6, int(fields[4]) / 1e6
    load.poll()
    require(
        regs[6:9] == [0, 0, 1] and 2280 <= regs[0] <= 2500, f"RD6006 left CV: {regs}"
    )
    require(
        -0.1 <= amps <= 5.05 and volts <= 21, f"Unexpected VBUS {volts} V, {amps} A"
    )
    return dict(
        rd_V=regs[0] / 100,
        rd_A=regs[1] / 1000,
        km_V=volts,
        km_A=amps,
        bw_mA=load.fields.get(102),
        bw_on=load.fields.get(104),
    )


def qualify_load(bench, folder, log, ma, minimum_contract_ma=5000):
    _, _, _, load, preset, write, pd, _ = bench
    write(83, 5100 if ma > 500 else 1000)
    write(9, 5000 if ma > 500 else 850)
    preset(ma)
    require(
        contract_ok(pd.read_text(), minimum_contract_ma),
        "Missing required 20 V contract before loading",
    )
    load.switch(True)
    start = clock()
    good = 0
    while clock() - start < 10:
        row = load_reading(bench, folder)
        log("load_settling", **row)
        good = good + 1 if under_load(row, ma) else 0
        if good >= 3:
            return
        time.sleep(0.3)
    raise RuntimeError("Sink and KM003C did not confirm the requested load")


def under_load(row, ma):
    return (
        row["bw_on"] == 1
        and row["bw_mA"] is not None
        and abs(row["bw_mA"] - ma) < 70
        and 19 <= row["km_V"] <= 21
        and abs(row["km_A"] * 1000 - ma) < 120
    )


def check_backplane_probes(sc, log, rail_point, *, grounded=False):
    offset = 0 if grounded else -10
    low, high = (-0.3, 0.3) if grounded else (11.4, 12.6)
    sc.write(f":CHAN1:SCAL 2;:CHAN1:OFFS {offset};:CHAN2:SCAL 1;:CHAN2:OFFS -1.5")
    sc.write(":TIM:SCAL 0.005;:TIM:OFFS 0;:TRIG:SWE AUTO;:RUN")
    check_errors(sc)
    for _ in range(12):
        time.sleep(0.25)
        vin = float(sc.ask(":MEAS:ITEM? VAVG,CHAN1"))
        pgood = float(sc.ask(":MEAS:ITEM? VAVG,CHAN2"))
        log("probe_check", rail_point=rail_point, rail_V=vin, pgood_V=pgood)
        if low <= vin <= high and 2 <= pgood <= 3.6:
            break
    else:
        raise RuntimeError(f"Check probe levels: {rail_point} {vin:g} V, PGOOD {pgood:g} V")


def loaded_pgood(bench, folder, log, *, fast=False, ground_control=False, c8=False, rail_trigger=False,
                 load_ma=4950, fans_off=False):
    _, sc, _, load, _, _, pd, _ = bench
    point = "C10 ground" if ground_control else "C10"
    check_backplane_probes(sc, log, point, grounded=ground_control)
    points = POINTS
    if c8:
        for setting in ("DISP ON", "PROB 10", "COUP DC", "INV OFF", "BWL OFF", "UNIT VOLT", "SCAL 2", "OFFS -20"):
            sc.write(f":CHAN3:{setting}")
            time.sleep(0.1)
        sc.write(":ACQ:MDEP 30000")
        time.sleep(0.5)
        check_errors(sc)
        points = int(float(sc.ask(":ACQ:MDEP?")))
        require(points == 30000, "Unexpected three-channel record length")
        time.sleep(0.5)
        input_v = float(sc.ask(":MEAS:ITEM? VAVG,CHAN3"))
        log("input_probe_check", c8_V=input_v)
        require(22.8 <= input_v <= 25, f"Check CH3 at backplane C8: {input_v:g} V")
    duty(100, 100)
    sec_per_div = 0.000005 if fast else 0.0001
    offset = 0 if ground_control else -8
    sc.write(f":CHAN1:OFFS {offset};:TIM:SCAL {sec_per_div};:TIM:OFFS 0")
    min_fast_rate = 250e6 if c8 else 400e6
    required_rate = min_fast_rate if fast else 40e6
    # The Rigol can report the previous acquisition's rate while the timebase settles.
    for _ in range(20):
        sample_rate = float(sc.ask(":ACQ:SRAT?"))
        if sample_rate >= required_rate:
            break
        time.sleep(0.15)
    channel, level = (1, 11.4) if rail_trigger else (2, 2)
    sc.write(f":TRIG:EDGE:SOUR CHAN{channel};:TRIG:EDGE:SLOP NEG;:TRIG:EDGE:LEV {level};:TRIG:SWE NORM")
    check_errors(sc)
    log("scope_setup", seconds_per_div=sec_per_div, sample_rate_Hz=sample_rate,
        trigger_channel=channel, falling_threshold_V=level, bw_setpoint_mA=load_ma,
        fan_duty_percent=0 if fans_off else 100)
    require(sample_rate >= required_rate, f"Unexpected scope sample rate: {sample_rate:g} Sa/s")
    try:
        if fans_off:
            duty(0, 0)
            time.sleep(16)  # allow coast-down before applying the USB load
            duty(0, 0)
        qualify_load(bench, folder, log, load_ma)
        if fans_off:
            duty(0, 0)  # override lasts 30 s; the observation lasts at most 20 s
            before = diag("backplane-fan-tach")
            log("tach_before_arm", **before)
            require(before["j9_edges"] == before["j11_edges"] == 0, "Fan tach active before capture")
        sc.write(":SING")
        started = clock()
        forced = False
        while True:
            row = load_reading(bench, folder)
            require(under_load(row, load_ma), "Lost the steady USB load")
            state = sc.ask(":TRIG:STAT?").strip()
            elapsed = clock() - started
            log("pgood_watch", elapsed_s=elapsed, trigger_state=state, **row)
            if state == "STOP":
                break
            if elapsed >= 20:
                log("no_trigger", elapsed_s=elapsed)
                if c8:
                    sc.write(":TFOR")
                    wait_scope(sc, "STOP", 3)
                    forced = True
                    break
                return "No PGOOD edge captured within the 20 s observation"
            time.sleep(0.2)
        require(contract_ok(pd.read_text()), "Lost the 20 V / 5 A contract")
        if fans_off:
            time.sleep(1.1)  # let the completed tach window include the end of the observation
            after = diag("backplane-fan-tach")
            log("tach_after_capture", **after)
            require(after["sequence"] != before["sequence"] and after["j9_edges"] == after["j11_edges"] == 0,
                    "Missing fresh zero-tach confirmation after capture")
    finally:
        # End acquisition before unloading so teardown cannot produce the event.
        try:
            sc.write(":STOP")
        finally:
            try:
                load.switch(False)
            finally:
                if fans_off:
                    duty(100, 100)
    ch1_key = "ground_pickup_V" if ground_control else "C10_V"
    labels = (ch1_key, "PGOOD_V", "C8_V") if c8 else (ch1_key, "PGOOD_V")
    name = "steady-snapshot" if forced else ("c10-edge" if rail_trigger else "pgood-edge")
    t, rail, pg, *extra = waveform(sc, folder, name, labels, points)
    near = np.abs(t) < 2e-6
    require(np.any(near), "Missing samples at the trigger")
    if c8:
        input_rail = extra[0]
        log("input_at_edge", median_c8_V=float(np.median(input_rail)),
            min_c8_within_2us_V=float(min(input_rail[near])), max_c8_within_2us_V=float(max(input_rail[near])))
    if ground_control:
        log("ground_control_edge", sample_rate_Hz=sample_rate,
            ch1_median_V=float(np.median(rail)), min_ch1_within_2us_V=float(min(rail[near])),
            max_ch1_within_2us_V=float(max(rail[near])), min_pgood_within_2us_V=float(min(pg[near])))
        return "Saved the PGOOD-triggered grounded-probe control"
    log(name.replace("-", "_"), sample_rate_Hz=sample_rate, min_c10_V=float(min(rail)),
        min_pgood_V=float(min(pg)), min_c10_within_2us_V=float(min(rail[near])),
        min_pgood_within_2us_V=float(min(pg[near])),
        min_c10_at_s=float(t[np.argmin(rail)]))
    return f"Saved {name} waveform"


def mated_fans(bench, folder, log, *, steady_control=False):
    _, sc, _, load, _, _, pd, _ = bench
    check_backplane_probes(sc, log, "TP4")
    sc.write(":TIM:SCAL 0.5;:TIM:OFFS 0")
    try:
        duty(0, 0)
        # Allow the slower fan to coast to rest before applying the USB load.
        time.sleep(13)
        idle = diag("backplane-fan-tach")
        require(
            idle["j9_edges"] == idle["j11_edges"] == 0, "Fan tach still active at 0%"
        )
        duty(0, 0)
        qualify_load(bench, folder, log, 4950)
        log(
            "before_step",
            tach=diag("backplane-fan-tach"),
            **load_reading(bench, folder),
        )
        origin = force_record(sc, 16)
        requested = 0 if steady_control else 100
        duty(requested, requested)
        ack = clock() - origin
        for _ in range(6):
            row = load_reading(bench, folder)
            log(
                "loaded_step",
                tach=diag("backplane-fan-tach"),
                carrier=diag("ina-sample"),
                backplane=diag("backplane-ina-sample"),
                **row,
            )
            require(under_load(row, 4950), "USB load interrupted")
            time.sleep(0.6)
        name = "fan-steady" if steady_control else "fan-start"
        times, rail, pg = waveform(sc, folder, name, ("TP4_V", "PGOOD_V"))
        tach = diag("backplane-fan-tach")
        log(
            "fan_step_result",
            commanded_percent=requested,
            min_12v=float(min(rail)),
            max_12v=float(max(rail)),
            min_pgood=float(min(pg)),
            ack_s=ack,
            tach=tach,
        )
        require(times[0] < 0 and times[-1] > ack + 0.25, "Fan step outside capture")
        if steady_control:
            require(tach["j9_edges"] == tach["j11_edges"] == 0
                    and contract_ok(pd.read_text()), "Control lost zero tach or the contract")
        require(
            min(rail) >= 11.4 and max(rail) <= 12.6 and min(pg) >= 2,
            "Rail or PGOOD excursion",
        )
        if steady_control:
            return "steady-load control passed the 12 V and PGOOD limits"
        require(
            min(tach["j9_edges"], tach["j11_edges"]) > 0
            and contract_ok(pd.read_text()),
            "Missing recovered fan tach or contract",
        )
    finally:
        try:
            load.switch(False)
        finally:
            duty(100, 100)
    return "loaded fan start passed the 12 V ±5% and PGOOD ≥2 V bench checks"


def loaded_rollback(args, bench, folder, log, manifest, stack):
    _, sc, _, load, _, write, _, _ = bench

    def status():
        return pdcan("firmware", "status", 1)

    baseline = "running=" + args.baseline + " "
    candidate = "running=" + manifest["version"] + " "
    can = stack.enter_context(
        socket.socket(socket.AF_CAN, socket.SOCK_RAW, socket.CAN_RAW)
    )
    can.setsockopt(socket.SOL_CAN_RAW, socket.CAN_RAW_FD_FRAMES, 1)
    can.setsockopt(
        socket.SOL_CAN_RAW, socket.CAN_RAW_FILTER, struct.pack("=II", 0x676, 0x7FF)
    )
    can.bind((bench[0],))

    def reset_witness():
        _, _, frame = diagnostic_exchange(can, 131, 0, 48)
        require(
            frame[45:47] == bytes([1, 1]),
            "Install baseline with reset-cause witness before this run",
        )
        return frame[47]

    before = status()
    require(
        baseline in before and "state=Idle " in before and "staged=None" in before,
        "Expected an idle, confirmed baseline with no staged update",
    )
    initial_flag = reset_witness()
    log("firmware", baseline=before, trial=manifest, initial_iwdg_flag=initial_flag)
    require(initial_flag == 0, "Expected a clear IWDG flag on the cold baseline")
    sc.write(":TRIG:SWE AUTO;:RUN")
    qualify_load(bench, folder, log, 500, minimum_contract_ma=600)
    for _ in range(6):
        vin = float(sc.ask(":MEAS:ITEM? VAVG,CHAN1"))
        vbus = float(sc.ask(":MEAS:ITEM? VAVG,CHAN2"))
        log("scope_preflight", tp20_V=vin, vbus_V=vbus)
        if 22 < vin < 26 and 19 < vbus < 21:
            break
        time.sleep(0.25)
    else:
        raise RuntimeError(f"Scope preflight: CH1 TP20 {vin:g} V, CH2 USB VBUS {vbus:g} V")
    with (folder / "stage.log").open("x") as output:
        proc = subprocess.Popen(
            ["pdcan", "-i", bench[0], "firmware", "stage", "1", args.bundle],
            stdout=output,
            stderr=subprocess.STDOUT,
        )
        try:
            deadline = clock() + 90
            while proc.poll() is None:
                row = load_reading(bench, folder)
                log("stage_sample", **row)
                require(under_load(row, 500), "USB load interrupted during staging")
                require(clock() < deadline, "Staging timed out")
                time.sleep(0.2)
            require(proc.returncode == 0, "Staging failed; see stage.log")
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
    require(
        "state=Staged " in status() and under_load(load_reading(bench, folder), 500),
        "Missing staged image or load before activation",
    )
    # Keep a short pre-trigger baseline and cover both bootloader flash swaps.
    sc.write(":TIM:SCAL 2;:TIM:OFFS 8")
    trigger = force_record(sc, 28)
    log("activate", result=pdcan("firmware", "activate", 1, "--allow-interruption"))
    seen_trial = False
    baseline_count = 0
    by = clock() + 25
    while clock() < by and baseline_count < 3:
        try:
            reply = status()
        except subprocess.CalledProcessError:
            reply = "no CAN reply"
        log(
            "activation_observation",
            after_trigger_s=clock() - trigger,
            status=reply,
            **load_reading(bench, folder),
        )
        seen_trial |= candidate in reply
        baseline_count = (
            baseline_count + 1
            if seen_trial and baseline in reply and "state=Idle " in reply
            else 0
        )
        time.sleep(0.15)
    rollback_seen_s = clock() - trigger
    times, vin, out = waveform(sc, folder, "activation", ("TP20_V", "VBUS_V"))
    log(
        "rollback",
        trial_seen=seen_trial,
        baseline_count=baseline_count,
        window_s=[times[0], times[-1]],
        min_tp20_V=min(vin),
        min_vbus_V=min(out),
    )
    require(
        seen_trial and baseline_count == 3, "Trial-to-baseline rollback unconfirmed"
    )
    require(
        times[-1] >= rollback_seen_s - 0.2,
        "Scope missed the rollback; keep as partial evidence",
    )
    watchdog = reset_witness()
    log("reset_cause", iwdg_flag=watchdog)
    require(watchdog == 1, "Hardware IWDG reset flag missing")
    require(not diag("status")["pd_enable"], "Port did not return to fault-off")
    load.switch(False)
    write(18, 0)
    time.sleep(5)
    with (folder / "km003c.csv").open("rb") as samples:
        samples.seek(max(0, samples.seek(0, 2) - 2048))
        require(
            int(samples.read().split(b"\n")[-2].split(b",")[3]) < 1_000_000,
            "USB VBUS did not discharge",
        )
    try:
        status()
    except subprocess.CalledProcessError:
        pass
    else:
        raise RuntimeError("Carrier still answers CAN with supply off")
    write(18, 1)
    time.sleep(3)
    require(
        baseline in status() and not diag("status")["pd_enable"], "Cold recovery failed"
    )
    offset = bench[6].stat().st_size
    diag("on")
    for _ in range(40):
        if contract_ok(bench[6].read_bytes()[offset:].decode(), 600):
            break
        time.sleep(0.2)
    else:
        raise RuntimeError("No fresh 20 V contract after explicit ON")
    return "IWDG reset and loaded rollback observed; baseline recovered after cold boot and explicit ON"


def stage_before_watchdog(iface, bundle, log):
    before = pdcan("firmware", "status", 1)
    require("running=0.1.65003 " in before and "state=Idle " in before, before)
    started = clock()
    result = subprocess.check_output(
        ["pdcan", "-i", iface, "firmware", "stage", "1", bundle], text=True, timeout=90
    ).strip()
    staged = pdcan("firmware", "status", 1)
    require("state=Staged " in staged and "patch: 16 }" in staged, staged)
    log("staged_without_activation", status=staged, elapsed_s=clock()-started, reply=result)


def running_watchdog(args, bench, folder, log, stack):
    iface, sc, _, load, _, _, pd, _ = bench
    version = "0.1.65003" if args.staged_baseline else "0.1.65002"
    running = f"running={version} "
    sock = stack.enter_context(socket.socket(socket.AF_CAN, socket.SOCK_RAW, socket.CAN_RAW))
    sock.setsockopt(socket.SOL_CAN_RAW, socket.CAN_RAW_FD_FRAMES, 1)
    sock.setsockopt(socket.SOL_CAN_RAW, socket.CAN_RAW_FILTER, struct.pack("=II", 0x676, 0x7FF))
    sock.bind((iface,))

    def witness():
        _, _, frame = diagnostic_exchange(sock, 131, 0, 48)
        require(frame[45:47] == bytes([1, 1]), "Missing hardware reset-cause witness")
        return int.from_bytes(frame[20:28], "little") / 1e6, frame[47]

    initial = pdcan("firmware", "status", 1)
    expected_state = "state=Staged " if args.staged_baseline else "state=Idle "
    require(running in initial and expected_state in initial, "Unexpected confirmed firmware")
    uptime, flag = witness()
    require(flag == 0, "Expected cold boot with clear IWDG flag")
    log("confirmed", status=initial, uptime_s=uptime)
    sc.write(":TRIG:SWE AUTO;:RUN")
    qualify_load(bench, folder, log, 500, minimum_contract_ma=600)
    vin, vbus = (float(sc.ask(f":MEAS:ITEM? VAVG,CHAN{ch}")) for ch in (1, 2))
    require(22 < vin < 26 and 19 < vbus < 21, f"Check CH1 TP20 / CH2 VBUS: {vin}, {vbus}")
    sc.write(":TIM:SCAL 0.5;:TIM:OFFS 0;:TRIG:EDGE:SOUR CHAN1;:TRIG:EDGE:SLOP NEG;:TRIG:EDGE:LEV 18")
    sc.write(":TRIG:SWE NORM;:SING")
    wait_scope(sc, "WAIT")

    last_live = None
    deadline = clock() + 42
    while clock() < deadline:
        sample = load_reading(bench, folder)
        try:
            uptime, flag = witness()
        except TimeoutError:
            log("carrier_silent", **sample)
            continue
        log("carrier", uptime_s=uptime, iwdg=flag, **sample)
        if flag:
            require(last_live is not None and uptime < last_live[1], "Missing MCU uptime restart")
            log("recovered_can", response_gap_s=clock()-last_live[0], uptime_s=uptime)
            break
        require(under_load(sample, 500), "Load disappeared before last live watchdog witness")
        last_live = (clock(), uptime)
        time.sleep(0.18)
    else:
        raise RuntimeError("IWDG reset not witnessed")
    recovered = pdcan("firmware", "status", 1)
    log("after_reset", status=recovered)
    require(running in recovered and "state=Idle " in recovered and "staged=None" in recovered, recovered)
    require(not diag("status")["pd_enable"], "Carrier restarted MOD1 after IWDG")
    if args.staged_baseline:
        attempt = subprocess.run(
            ["pdcan", "-i", iface, "firmware", "activate", "1", "--allow-interruption"],
            capture_output=True, text=True, timeout=4,
        )
        log("activate_after_reset", exit_code=attempt.returncode, message=attempt.stderr.strip())
        require(attempt.returncode != 0 and "no staged image" in attempt.stderr,
                "Expected an explicit refusal to activate the lost staging session")

    # No enable command during this observation. Keep the bench supply at 24 V.
    off = []
    for _ in range(22):
        row = load_reading(bench, folder)
        log("after_fault", **row)
        off.append(row["km_V"])
        time.sleep(0.35)
    require(max(off[-12:]) < 1 and not diag("status")["pd_enable"], "VBUS failed to stay off")
    t, vin, out = waveform(sc, folder, "watchdog", ("TP20_V", "VBUS_V"))
    dt = float(t[1]-t[0])
    result = {}
    for label, signal, high, low in (("tp20", vin, 22, 3), ("vbus", out, 19, 1)):
        require(len(signal) > 100 and np.median(signal[:100]) > high and
                np.max(signal[-100:]) < low, f"{label}: missing high-to-off transition")
        drops = np.flatnonzero(signal < low)
        result[label + "_off_at_s"] = float(t[drops[0]])
        result[label + "_initial_V"] = float(np.median(signal[:100]))
        result[label + "_final_V"] = float(np.median(signal[-100:]))
    log("scope", step_s=dt, **result)

    load.switch(False)
    start = pd.stat().st_size
    diag("on")
    until = clock() + 10
    while not contract_ok(pd.read_bytes()[start:].decode(), 600):
        require(clock() < until, "Missing fresh contract after deliberate enable")
        time.sleep(0.2)
    qualify_load(bench, folder, log, 500, minimum_contract_ma=600)
    log("explicit_recovery", status=pdcan("firmware", "status", 1), **load_reading(bench, folder))
    load.switch(False)
    diag("off")
    require(not diag("status")["pd_enable"], "Explicit OFF failed")
    return f"{version} IWDG witnessed on CAN; TP20 and VBUS fell, stayed off, and explicit ON restored load"


def first_return_current(rows):
    """Measure sustained current on the first VBUS return after a witnessed discharge."""
    first = next((i for i, (_, v, _) in enumerate(rows) if v >= 4.5), None)
    require(
        first is not None and first > 0 and rows[0][1] < 1,
        "Missing discharge or first return",
    )
    consecutive = 0
    for i, (stamp, v, a) in enumerate(rows[1:], 1):
        require(0 < stamp - rows[i - 1][0] <= 40000, "Gap in KM003C return evidence")
        if i < first:
            continue
        if v < 3:
            break
        consecutive = consecutive + 1 if v >= 4.5 and 0.42 <= a <= 0.65 else 0
        if consecutive == 3:
            return (rows[i - 2][0] - rows[first][0]) / 1000
    return None


def fixture_retention(bench, folder, log):
    _, _, _, load, _, _, pd, _ = bench
    adc = folder / "km003c.csv"
    qualify_load(bench, folder, log, 500, minimum_contract_ma=600)
    log("before_interruption", bw_cutoff_centivolts=load.fields[112], **load_reading(bench, folder))
    require(not diag("off")["pd_enable"], "MOD1 did not acknowledge OFF")
    time.sleep(3)
    low = load_reading(bench, folder)
    log("interrupted", **low)
    require(low["km_V"] < 1, "VBUS still energized")
    # Anchor on a complete discharged ADC sample before ON. Never send a load
    # switch command during the return. The USB meter keeps sampling across it.
    with adc.open("rb") as stream:
        anchor = int(stream.read().split(b"\n")[-2].split(b",")[1])
    offset = pd.stat().st_size
    require(diag("on")["pd_enable"], "MOD1 did not acknowledge ON")
    until = clock() + 15
    while clock() < until:
        row = load_reading(bench, folder)
        log("return_observation", **row)
        require(row["km_A"] < 0.7, "Unexpected current during 0.50 A fixture check")
        time.sleep(0.2)
    require(
        19 <= row["km_V"] <= 21 and contract_ok(pd.read_bytes()[offset:].decode(), 600),
        "Missing fresh 20 V contract after ON",
    )
    complete = adc.read_bytes().split(b"\n")[:-1]
    rows = [
        (int(r["elapsed_us"]), int(r["vbus_uv"]) / 1e6, int(r["ibus_ua"]) / 1e6)
        for r in csv.DictReader(line.decode() for line in complete)
        if int(r["elapsed_us"]) >= anchor
    ]
    delay = first_return_current(rows)
    log(
        "fixture_result",
        first_return_load_delay_ms=delay,
        final_bw_on=row["bw_on"],
        final_bw_mA=row["bw_mA"],
        final_km_A=row["km_A"],
    )
    if delay is None and row["bw_on"] == 0 and row["km_A"] < 0.1:
        return "BW600 latched off; persistent overload remains untested"
    require(
        delay is not None and under_load(row, 500), "Inconclusive fixture retention"
    )
    return f"0.50 A resumed on first VBUS return after {delay:g} ms; review timing before overload"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    cases = parser.add_subparsers(dest="case", required=True)
    fans = cases.add_parser(
        "fan-loss", help="backplane only; CH1 J9 tach, CH2 J11 tach"
    )
    fans.add_argument("--fan", choices=("J9", "J11", "both"), default="both")
    pgood = cases.add_parser("loaded-pgood", help="mated steady load; CH1 across C10, CH2 R10 pad 2")
    pgood.add_argument("--fast", action="store_true", help="use 5 us/div to resolve narrow PGOOD triggers")
    probes = pgood.add_mutually_exclusive_group()
    probes.add_argument("--ground-control", action="store_true", help="CH1 tip and return on the same C10 ground point; CH2 still on PGOOD")
    probes.add_argument("--c8", action="store_true", help="also capture the 24 V input at backplane C8 on CH3")
    pgood.add_argument("--rail-trigger", action="store_true", help="with --c8, trigger on C10 falling through 11.4 V")
    pgood.add_argument("--load-ma", type=int, choices=(500, 4950), default=4950,
                       help="BW600 steady current setpoint, retaining the 20 V / 5 A contract")
    pgood.add_argument("--fans-off", action="store_true", help="verify zero tach on both fans for the 500 mA C10 trigger comparison")
    loaded_fans = cases.add_parser("loaded-fans", help="mated system; CH1 TP4, CH2 R10 pad 2")
    loaded_fans.add_argument("--steady-control", action="store_true",
                             help="hold both fans at zero through the scope acquisition")
    retention = cases.add_parser(
        "fixture-retention", help="0.50 A fixed-trigger test across one MOD1 OFF/ON"
    )
    retention.add_argument("--cutoff-centivolts", type=int, default=300,
                           help="expected front-panel discharge cutoff (DP112); readback only")
    trial = cases.add_parser(
        "loaded-rollback", help="mated system; CH1 TP20, CH2 USB VBUS"
    )
    trial.add_argument("--baseline", required=True, help="installed confirmed version")
    trial.add_argument(
        "--bundle",
        type=Path,
        required=True,
        help="known non-confirming trial with bounded reset",
    )
    trial.add_argument(
        "--sha256", required=True, help="expected SHA-256 of the entire test bundle"
    )
    wdg = cases.add_parser("loaded-watchdog", help="confirmed IWDG fault image; CH1 TP20, CH2 VBUS")
    wdg.add_argument("--staged-baseline", type=Path, help="65003 only: stage the original 0.1.16 without activating it")
    wdg.add_argument("--cutoff-centivolts", type=int, default=70)
    args = parser.parse_args()
    if args.case == "loaded-watchdog" and args.staged_baseline:
        require(hashlib.sha256(args.staged_baseline.read_bytes()).hexdigest() ==
                "cc5fa6c2460595f269cb076ed6a95bb236b4cb1854ad982628c1943b8d8904c3",
                "Expected the original policy-9v bundle")
    if args.case == "loaded-pgood" and args.rail_trigger and not args.c8:
        parser.error("--rail-trigger requires --c8")
    if args.case == "loaded-pgood" and args.fans_off and not (args.rail_trigger and args.load_ma == 500):
        parser.error("--fans-off requires --rail-trigger and --load-ma 500")
    manifest = None
    if args.case == "loaded-rollback":
        require(
            hashlib.sha256(args.bundle.read_bytes()).hexdigest() == args.sha256.lower(),
            "Trial bundle hash mismatch",
        )
        manifest = dict(
            line.split("=", 1)
            for line in pdcan("firmware", "inspect", args.bundle).splitlines()
        )
        require(
            manifest["role"] == "Carrier"
            and manifest["carrier_profile"] == "Some(Sw3538)"
            and manifest["version"] == "0.1.65001"
            and manifest["version"] != args.baseline,
            "Trial must be a distinct carrier image",
        )
    signal.signal(signal.SIGTERM, terminate)
    iface = os.getenv("CAN_INTERFACE", "can0")
    link(iface)
    folder = Path(
        os.getenv("BENCH_CAPTURE_DIR", "~/bench-captures")
    ).expanduser() / datetime.now(timezone.utc).strftime(
        f"{args.case}-%Y%m%dT%H%M%S.%fZ"
    )
    folder.mkdir(parents=True)
    print(folder, flush=True)
    with (folder / "events.jsonl").open("x", buffering=1) as events:

        def log(event, **data):
            print(
                json.dumps(dict(monotonic_s=clock(), event=event, **data)), file=events
            )

        try:
            with ExitStack() as stack:
                raw = stack.enter_context((folder / "can.jsonl").open("x"))
                monitor = subprocess.Popen(
                    ["pdcan", "-i", iface, "monitor", "--format", "jsonl"], stdout=raw
                )
                stack.callback(stop_capture, monitor)
                time.sleep(0.15)
                require(monitor.poll() is None, "CAN monitor failed to start")
                if args.case == "fan-loss":
                    result = fan_loss(args, folder, log, stack)
                else:
                    bench = stack.enter_context(
                        powered_bench(
                            folder,
                            os.getenv("KM003C_BIN", "km003c"),
                            initial_load_ma=50,
                            before_enable=(lambda iface: stage_before_watchdog(iface, args.staged_baseline, log))
                            if args.case == "loaded-watchdog" and args.staged_baseline else None,
                            cutoff_centivolts=getattr(args, "cutoff_centivolts", 300),
                            supply_timeout_s=0.7 if args.case.startswith("loaded-") else 0.15,
                            minimum_contract_ma=600
                            if args.case in ("fixture-retention", "loaded-rollback", "loaded-watchdog")
                            else 5000,
                        )
                    )
                    log(
                        "installed_firmware",
                        carrier=pdcan("firmware", "status", 1),
                        backplane=pdcan("firmware", "status", 2),
                    )
                    if args.case == "fixture-retention":
                        result = fixture_retention(bench, folder, log)
                    elif args.case == "loaded-watchdog":
                        result = running_watchdog(args, bench, folder, log, stack)
                    elif args.case == "loaded-pgood":
                        result = loaded_pgood(bench, folder, log, fast=args.fast, ground_control=args.ground_control,
                                              c8=args.c8, rail_trigger=args.rail_trigger, load_ma=args.load_ma,
                                              fans_off=args.fans_off)
                    elif args.case == "loaded-fans":
                        result = mated_fans(bench, folder, log, steady_control=args.steady_control)
                    else:
                        result = loaded_rollback(
                            args, bench, folder, log, manifest, stack
                        )
                require(
                    monitor.poll() is None and raw.tell() > 0, "Missing CAN evidence"
                )
            log("complete", result=result)
            print(result)
        except BaseException as exc:
            log("incomplete", reason=repr(exc))
            raise


if __name__ == "__main__":
    main()
