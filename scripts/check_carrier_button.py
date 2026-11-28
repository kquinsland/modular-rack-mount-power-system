# /// script
# requires-python = ">=3.11"
# dependencies = ["minimalmodbus>=2.1,<3", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Capture three TP29 ground/release cycles with CH1 on TP29, CH2 on TP20 and a temporary OTA image."""

import argparse
import hashlib
import json
import os
import select
import signal
import subprocess
import time
from contextlib import ExitStack, closing
from datetime import datetime, timezone
from pathlib import Path

import minimalmodbus
import vxi11

from capture_rd6006_c10 import disable, powered_readback, terminate
from check_can_goodput import FRAME, bus, check_link, snapshot

BUNDLE = (
    Path(__file__).resolve().parents[1] / "firmware/target/button-trial/button.pdcan"
)


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def sample(sock):
    if not select.select([sock], [], [], 2)[0]:
        raise TimeoutError("Missing PC15 telemetry")
    while True:
        ident, size, flags, data = FRAME.unpack(sock.recv(FRAME.size))
        require(
            ident == 0x5B8
            and size == 20
            and flags & 1
            and data[:2] == b"B1"
            and data[2] in (0, 1)
            and data[3] == 0,
            "Unexpected PC15 frame or PD enable high",
        )
        if not select.select([sock], [], [], 0)[0]:
            return bool(data[2]), int.from_bytes(data[4:8], "little"), data[8:20].hex()


def observe(sc, sock, log):
    # Require steady DC and GPIO agreement. Frame counters and the UID detect a reset or another node.
    uid, last_seq = None, -1
    stable_since = None
    phase = 0
    deadline = time.monotonic() + 210
    while time.monotonic() < deadline:
        start = time.monotonic()
        volts = float(sc.ask(":MEAS:ITEM? VAVG,CHAN1"))
        pressed, seq, source = sample(sock)
        now = time.monotonic()
        require(
            seq > last_seq and uid in (None, source),
            "Button trial restarted or source changed",
        )
        uid, last_seq = source, seq
        log(
            "sample",
            start_s=start,
            end_s=now,
            tp29_ch1_V=volts,
            pressed=pressed,
            seq=seq,
            uid=uid,
            pd_enable=False,
        )
        expected = bool(phase % 2)
        if expected == pressed and (
            -0.25 <= volts <= 0.35 if expected else 2.9 <= volts <= 3.6
        ):
            if stable_since is None:
                stable_since = now
            if now - stable_since >= 1:
                log("level", phase=phase, pressed=pressed, tp29_ch1_V=volts)
                print(
                    f"Phase {phase}: {'pressed' if pressed else 'released'}, {volts:.3f} V, UID {uid}",
                    flush=True,
                )
                phase += 1
                stable_since = None
                if phase == 7:
                    return
        else:
            stable_since = None
        time.sleep(0.1)
    raise TimeoutError(f"Timed out waiting for stable phase {phase}")


def main():
    iface = os.getenv("CAN_INTERFACE", "can0")
    check_link(
        snapshot(iface),
        2_000_000,
        allowed_states=("ERROR-ACTIVE", "ERROR-WARNING", "ERROR-PASSIVE"),
    )
    folder = Path(
        os.getenv("BENCH_CAPTURE_DIR", "~/bench-captures")
    ).expanduser() / datetime.now(timezone.utc).strftime(
        "carrier-button-%Y%m%dT%H%M%S.%fZ"
    )
    folder.mkdir(parents=True)
    print(folder, flush=True)
    with ExitStack() as stack:
        events = stack.enter_context((folder / "events.jsonl").open("x", buffering=1))

        def log(event, **values):
            print(
                json.dumps(dict(event=event, time_s=time.time(), **values)), file=events
            )

        def pdcan(*args):
            cmd = ["pdcan", "-i", iface, *map(str, args)]
            result = subprocess.run(cmd, capture_output=True, text=True, timeout=90)
            log("pdcan", args=cmd, out=result.stdout, err=result.stderr)
            result.check_returncode()
            return result.stdout.strip()

        manifest = pdcan("firmware", "inspect", BUNDLE).splitlines()
        require(
            "role=Carrier" in manifest and "version=0.3.1" in manifest,
            "Unexpected trial bundle",
        )
        log("bundle", sha256=hashlib.sha256(BUNDLE.read_bytes()).hexdigest())
        sc = stack.enter_context(closing(vxi11.Instrument(os.environ["SCOPE_IP"])))
        sc.timeout = 5
        scope_id = sc.ask("*IDN?").strip()
        require(
            "DS1104Z" in scope_id and float(sc.ask(":CHAN1:PROB?")) == 10,
            "Expected Rigol and 10x CH1",
        )
        for command in (
            ":CHAN1:DISP ON",
            ":CHAN1:COUP DC",
            ":CHAN1:SCAL 1",
            ":CHAN1:OFFS -1.5",
            ":TIM:SCAL 0.005",
            ":TIM:OFFS 0",
            ":TRIG:MODE EDGE",
            ":TRIG:EDGE:SOUR CHAN1",
            ":TRIG:SWE AUTO",
            ":RUN",
        ):
            sc.write(command)
        sc.write(":CHAN2:DISP ON;:CHAN2:COUP DC;:CHAN2:SCAL 5;:CHAN2:OFFS -10")
        log("scope", identity=scope_id, CH1="TP29", CH2="TP20")
        ps = minimalmodbus.Instrument(os.environ["RD6006_PORT"], 1)
        stack.enter_context(closing(ps.serial))
        ps.serial.baudrate, ps.serial.timeout = 115200, 0.7
        regs = ps.read_registers(0, 19)
        ovp, ocp = ps.read_registers(82, 2)
        require(
            60060 <= regs[0] <= 60064
            and regs[8] == 2400
            and ovp == 2500
            and regs[16] == regs[18] == 0,
            "Expected 24 V RD6006, output off, protection clear",
        )

        def write(register, value):
            ps.write_register(register, value, functioncode=6)
            require(
                ps.read_register(register) == value,
                f"RD6006 register {register} mismatch",
            )

        stack.callback(write, 83, ocp)
        stack.callback(write, 9, regs[9])
        stack.callback(disable, ps)
        write(83, 500)
        write(9, 350)
        write(18, 1)
        time.sleep(3)
        log("powered", **powered_readback(ps))
        baseline = pdcan("firmware", "status", 1)
        require(
            "state=Idle " in baseline
            and "staged=None " in baseline
            and "error=None" in baseline,
            baseline,
        )
        require(
            json.loads(pdcan("diag", "status"))["pd_enable"] is False,
            "MOD1 already enabled",
        )
        stable = 0
        for _ in range(12):
            measurements = {
                key: float(sc.ask(f":MEAS:ITEM? {key},CHAN1"))
                for key in ("VMIN", "VMAX", "VAVG")
            }
            log("initial_voltage", **measurements)
            stable = stable + 1 if 2.9 <= measurements["VAVG"] <= 3.6 else 0
            if stable >= 3:
                break
            time.sleep(0.2)
        require(stable >= 3, f"Open TP29 on CH1: {measurements}")
        sock = bus(stack, iface, 0x5B8)
        pdcan("firmware", "stage", 1, BUNDLE)
        try:
            pdcan("firmware", "activate", 1, "--allow-interruption")
            require(select.select([sock], [], [], 20)[0], "Trial failed to announce")
            observe(sc, sock, log)
        finally:
            disable(ps)
            time.sleep(15)
            write(18, 1)
            time.sleep(10)
            log("restored_power", **powered_readback(ps))
            restored = pdcan("firmware", "status", 1)
            require(
                restored == baseline
                and json.loads(pdcan("diag", "status"))["pd_enable"] is False,
                f"Rollback mismatch: {restored}",
            )
            print(f"Restored {restored}", flush=True)
        log("passed")


if __name__ == "__main__":
    argparse.ArgumentParser(description=__doc__).parse_args()
    signal.signal(signal.SIGTERM, terminate)
    main()
