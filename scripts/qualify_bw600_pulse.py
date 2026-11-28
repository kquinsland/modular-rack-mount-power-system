# /// script
# requires-python = ">=3.10"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Time three 4.90 A BW600 pulses. CH1 = TP20, CH2 = protected VBUS, both 10x.
Start with the RD6006 output OFF and the BW600 off. KM003C records PD on the
trigger branch. Set KM003C_BIN if the bench's km003c CLI is outside PATH.
UART times are host receipt times. They bound what this logger can resolve.
"""

import argparse
import csv
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import time
from contextlib import ExitStack, closing, contextmanager
from datetime import datetime, timezone
from statistics import median

import minimalmodbus
import serial
import vxi11

# Command framing and BW600 data-point references: see bw600_uart.py.
# KM003C interface reference: https://github.com/ChargerLAB/POWER-Z
from bench_events import publish_power
from bw600_uart import BW600
from capture_backplane_startup import configure, read_channel
from capture_rd6006_c10 import disable, terminate
from characterize_carrier_can import link
from compare_carrier_telemetry import diag, set_current

TARGET = 4900
ON_TIMEOUT = 8.0
OFF_TIMEOUT = 3.0
clock = time.monotonic


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def contract_ok(text, minimum_ma=5000, *, target_mv=20000):
    """Decode the raw fixed PDO and RDO. The CLI's human display rounds amps."""
    offers = {}
    pending = accepted = ready = False
    previous = ""
    for line in text.splitlines():
        if any(
            word in line
            for word in ("** DISCONNECT", "** CONNECT", "HardReset", "Hard Reset")
        ):
            offers.clear()
            pending = accepted = ready = False
        elif "SOP0:" in line:
            match = re.search(r"RAW\[\d+\]: ([\da-fA-F ]+)$", previous.strip())
            data = bytes.fromhex(match[1])[2:] if match else b""
            if "Data(SourceCapabilities)" in line:
                offers.clear()
                for pos in range(0, len(data) - 3, 4):
                    word = int.from_bytes(data[pos : pos + 4], "little")
                    if word >> 30 == 0:
                        offers[pos // 4 + 1] = (
                            (word >> 10 & 1023) * 50,
                            (word & 1023) * 10,
                        )
                pending = accepted = ready = False
            elif "Data(Request)" in line:
                word = int.from_bytes(data, "little")
                mv, offered_ma = offers.get(word >> 28, (0, 0))
                requested_ma = (word >> 10 & 1023) * 10
                pending = (
                    len(data) == 4 and mv == target_mv
                    and minimum_ma <= requested_ma <= offered_ma <= 5000
                )
                accepted = ready = False
            elif "Control(Accept)" in line:
                accepted = pending
            elif "Control(PsRdy)" in line:
                ready = pending and accepted
            elif any(
                kind in line
                for kind in ("Control(Reject)", "Control(SoftReset)", "Control(Wait)")
            ):
                pending = accepted = ready = False
        previous = line
    return ready


def stop_capture(proc):
    if proc.poll() is None:
        proc.send_signal(signal.SIGINT)
        try:
            proc.wait(timeout=4)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def pulse(load, record, guard):
    """No blocking scope or acknowledgement waits between ON and OFF."""
    load.poll()  # drain reports from before the pulse
    current = []
    stable = []
    switched_on = False
    start = clock()
    record(start, "command_on", 1)
    try:
        load.request_switch(True)
        while True:
            reports = load.poll()
            t = clock()
            for dp, value in reports:
                record(t, dp, value)
                if dp == 104:
                    require(
                        value == 1 or not switched_on, "Load switched off during pulse"
                    )
                    switched_on = value == 1
                if dp == 102:
                    current.append((t, value))
                    require(value <= 5000, "BW600 reported over 5 A")
                    if abs(value - TARGET) <= 50:
                        # Multiple reports drained in one poll do not establish cadence.
                        if not stable or t != stable[-1]:
                            stable.append(t)
                    else:
                        stable.clear()
            require(t - start < ON_TIMEOUT, "BW600 did not settle before the 8 s limit")
            if switched_on and len(stable) >= 2:
                break
            guard()
            time.sleep(0.005)
    finally:
        off = clock()
        load.request_switch(False)
        record(off, "command_off", 0)

    off_ack = zero = None
    while clock() - off < OFF_TIMEOUT:
        reports = load.poll()
        t = clock()
        for dp, value in reports:
            record(t, dp, value)
            if dp == 104 and value == 0 and off_ack is None:
                off_ack = t
            if dp == 102 and value <= 50 and zero is None:
                zero = t
        if zero is not None and off_ack is not None:
            break
        time.sleep(0.005)
    require(zero is not None and off_ack is not None, "BW600 unload unconfirmed")
    gaps = [b[0] - a[0] for a, b in zip(current, current[1:]) if b[0] > a[0]]
    return dict(
        on_to_first_settled_report_s=stable[-2] - start,
        commanded_on_s=off - start,
        current_report_gaps_s=gaps,
        median_gap_s=median(gaps),
        peak_reported_mA=max(v for _, v in current),
        off_ack_s=off_ack - off,
        off_to_low_current_report_s=zero - off,
    )


def scope_arm(scope):
    scope.write(":RUN")
    scope.write(":TRIG:SWE AUTO")
    for _ in range(12):
        time.sleep(0.35)
        v = [float(scope.ask(f":MEAS:ITEM? VAVG,CHAN{i}")) for i in (1, 2)]
        if 22 < v[0] < 26 and 19 < v[1] < 21:
            break
    else:
        raise RuntimeError(f"Check probe grounds, attenuation and rails: {v}")
    scope.write(":TRIG:SWE NORM")
    scope.write(":SING")
    for _ in range(15):
        time.sleep(0.1)
        if scope.ask(":TRIG:STAT?").strip() == "WAIT":
            return
    raise RuntimeError("Scope did not arm")


def scope_save(scope, path):
    state = scope.ask(":TRIG:STAT?").strip()
    if state == "WAIT":
        scope.write(":TFOR")  # explicitly labelled recovery snapshot
    for _ in range(20):
        time.sleep(0.05)
        if scope.ask(":TRIG:STAT?").strip() == "STOP":
            break
    else:
        raise RuntimeError("Scope acquisition did not freeze")
    axis, vin = read_channel(scope, 1)
    other, vbus = read_channel(scope, 2)
    require(axis == other, "Scope channel axes differ")
    dx, x0, xr = axis
    with path.open("x", newline="") as f:
        writer = csv.writer(f)
        writer.writerow(["trigger_relative_s", "tp20_V", "protected_vbus_V"])
        writer.writerows(
            ((i - xr) * dx + x0, a, b) for i, (a, b) in enumerate(zip(vin, vbus))
        )
    return "forced after unload" if state == "WAIT" else "edge acquisition"


@contextmanager
def powered_bench(d, km_bin, *, duration=240, initial_load_ma=TARGET, start_detached=False, minimum_contract_ma=5000, supply_timeout_s=0.15, cutoff_centivolts=300, before_enable=None, contract_mv=20000):
    interface = os.getenv("CAN_INTERFACE", "can0")
    link(interface)
    with ExitStack() as stack:
        sc = stack.enter_context(closing(vxi11.Instrument(os.environ["SCOPE_IP"])))
        sc.timeout = 8
        require("DS1104Z" in sc.ask("*IDN?"), "Unexpected scope")
        configure(sc, j8=True)
        sc.write(":CHAN1:OFFS -12;:CHAN2:OFFS -10;:TIM:SCAL 0.02;:TIM:OFFS 0")
        sc.write(":TRIG:EDGE:SOUR CHAN2;:TRIG:EDGE:SLOP NEG;:TRIG:EDGE:LEV 19")
        ps = minimalmodbus.Instrument(os.environ["RD6006_PORT"], 1)
        stack.enter_context(closing(ps.serial))
        ps.serial.baudrate = 115200
        ps.serial.timeout = supply_timeout_s

        def write(reg, value):
            try:
                ps.write_register(reg, value, functioncode=6)
            except minimalmodbus.NoResponseError:
                # The register may already have changed despite a missing ACK.
                pass
            for attempt in range(3):
                try:
                    observed = ps.read_register(reg)
                    break
                except minimalmodbus.NoResponseError:
                    if attempt == 2:
                        raise
            require(observed == value, f"RD6006 register {reg} expected {value}, read {observed}")

        saved = ps.read_registers(8, 2)
        protection = ps.read_registers(82, 2)
        require(
            saved[0] == 2400
            and protection[0] == 2500
            and ps.read_register(18) == 0
            and ps.read_register(16) == 0,
            "Expected 24 V setting, 25 V OVP, output off, no fault",
        )
        port = stack.enter_context(
            serial.Serial(
                os.environ["BW600_PORT"], 115200, timeout=0, write_timeout=0.2
            )
        )
        load = BW600(port, stack.enter_context((d / "bw600.bin").open("xb")))

        def preset(ma):
            load.switch(False)
            port.write(bytes.fromhex("55 aa 00 06 00 05 6c 04 00 01 00 7b"))
            set_current(load, ma, cutoff_centivolts=cutoff_centivolts)

        stack.callback(preset, 50)
        preset(initial_load_ma)
        pd = d / "pd.log"
        log = stack.enter_context(pd.open("x"))
        proc = subprocess.Popen(
            [
                km_bin,
                "pd",
                "capture",
                "--no-reset",
                "--duration",
                str(duration),
                "--adc",
                "--rate",
                "50",
                "--every",
                "50",
                "--adc-output",
                str(d / "km003c.csv"),
                "--raw",
            ],
            stdout=log,
            stderr=subprocess.STDOUT,
        )
        stack.callback(stop_capture, proc)
        for _ in range(50):
            if "Capturing for" in pd.read_text():
                break
            require(proc.poll() is None, "KM003C capture exited")
            time.sleep(0.1)
        else:
            raise RuntimeError("KM003C capture did not start")
        # ExitStack attempts every cleanup even if an earlier operation fails.
        stack.callback(write, 83, protection[1])
        stack.callback(write, 9, saved[1])
        stack.callback(disable, ps)
        stack.callback(load.request_switch, False)
        write(9, 200)
        write(18, 1)
        time.sleep(2)
        require(not diag(interface, "status")["pd_enable"], "Expected MOD1 off at boot")
        if before_enable is not None:
            before_enable(interface)
        diag(interface, "on")
        time.sleep(2)
        profile = diag(interface, "pdo-settings")
        require(
            profile["emarker_policy"] and (contract_mv, profile["manual_20v_mA"]) in ((20000, 5000), (9000, 0)),
            f"Unexpected carrier profile for {contract_mv} mV: {profile}",
        )
        if start_detached:
            adc = d / "km003c.csv"
            require(initial_load_ma == 50 and time.time()-adc.stat().st_mtime < 1
                    and int(adc.read_bytes().splitlines()[-2].split(b",")[3]) < 1_000_000,
                    "Expected detached trigger and discharged VBUS")
        else:
            for _ in range(40):
                if contract_ok(pd.read_text(), minimum_contract_ma, target_mv=contract_mv):
                    break
                time.sleep(0.2)
            else:
                raise RuntimeError(f"Missing accepted {contract_mv} mV contract for at least {minimum_contract_ma} mA")
        yield interface, sc, ps, load, preset, write, pd, proc


def run(d, km_bin, summary):
    with powered_bench(d, km_bin) as (interface, sc, ps, load, preset, write, pd, proc), ExitStack() as stack:
        write(83, 5100)
        write(9, 5000)
        events = stack.enter_context(
            (d / "uart.csv").open("x", newline="", buffering=1)
        )
        writer = csv.writer(events)
        writer.writerow(["pulse", "host_monotonic_s", "command_or_dp", "value"])
        for number in range(1, 4):
            preset(TARGET)
            scope_arm(sc)
            last = 0

            def guard():
                nonlocal last
                if clock() - last < 0.2:
                    return
                last = clock()
                regs = ps.read_registers(10, 9)
                publish_power("rd6006", regs[0] / 100, regs[1] / 1000)
                writer.writerow(
                    [
                        number,
                        clock(),
                        "RD6006_cV_mA_prot_CC_on",
                        json.dumps([*regs[:2], *regs[6:9]]),
                    ]
                )
                require(
                    regs[6:9] == [0, 0, 1] and 2280 <= regs[0] <= 2500,
                    "RD6006 input or CV lost",
                )
                require(
                    proc.poll() is None and contract_ok(pd.read_text()),
                    "Lost KM003C or contract",
                )
                # Read the latest complete ADC row; reject stale measurements.
                adc = d / "km003c.csv"
                require(time.time() - adc.stat().st_mtime < 1, "KM003C samples stale")
                with adc.open("rb") as f:
                    f.seek(max(0, f.seek(0, 2) - 1024))
                    fields = f.read().split(b"\n")[-2].split(b",")
                mv, ma = int(fields[3]) / 1000, int(fields[4]) / 1000
                publish_power("km003c", mv / 1000, ma / 1000, adc_us=int(fields[1]))
                writer.writerow([number, clock(), "KM003C_mV_mA", json.dumps([mv, ma])])
                require(
                    19000 <= mv <= 21000 and ma <= 5000,
                    f"KM003C out of range: {mv} mV, {ma} mA",
                )

            guard()

            def record(t, code, value):
                writer.writerow([number, t, code, value])

            try:
                result = pulse(load, record, guard)
            except BaseException:
                # Cut upstream power before any slow waveform transfer.
                disable(ps)
                if sc.ask(":TRIG:STAT?").strip() == "STOP":
                    scope_save(sc, d / f"aborted-{number}.csv")
                raise
            result["scope_trigger"] = scope_save(sc, d / f"scope-{number}.csv")
            summary["pulses"].append(result)
            print(f"Pulse {number}: {result}", flush=True)
            require(
                result["scope_trigger"] == "forced after unload",
                "VBUS triggered the 19 V scope capture",
            )
            time.sleep(2)
        diag(interface, "off")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--km003c",
        default=os.getenv("KM003C_BIN", "km003c"),
        help="KM003C capture CLI path",
    )
    args = parser.parse_args()
    signal.signal(signal.SIGTERM, terminate)
    d = Path(
        os.getenv("BENCH_CAPTURE_DIR", Path.home() / "bench-captures")
    ).expanduser() / datetime.now(timezone.utc).strftime(
        "bw600-pulse-%Y%m%dT%H%M%S.%fZ"
    )
    d.mkdir(parents=True)
    print(d, flush=True)
    summary = dict(target_mA=TARGET, status="incomplete", pulses=[])
    try:
        run(d, args.km003c, summary)
        times = [p["commanded_on_s"] for p in summary["pulses"]]
        summary.update(
            status="passed",
            shortest_observed_s=min(times),
            longest_required_s=max(times),
        )
    except BaseException as err:
        summary["error"] = repr(err)
        raise
    finally:
        (d / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")


if __name__ == "__main__":
    main()
