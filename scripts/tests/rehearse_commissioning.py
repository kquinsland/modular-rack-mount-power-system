# /// script
# requires-python = ">=3.11"
# dependencies = ["minimalmodbus>=2.1,<3", "PyYAML>=6,<7", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Rehearse the qualification CLI on a private vcan pair; run after prepare_commissioning."""

from contextlib import ExitStack
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import time
import zlib

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from check_reva_commissioning import BP, CARRIER, KIT, ROOT, FRAME, Run, claims, witness

IFACE = "rack-rehearsal"


class VirtualRack(Run):
    hardware_revision = 0xFE


def button_test(run, stack):
    sender = stack.enter_context(
        socket.socket(socket.AF_CAN, socket.SOCK_RAW, socket.CAN_RAW)
    )
    sender.setsockopt(socket.SOL_CAN_RAW, socket.CAN_RAW_FD_FRAMES, 1)
    sender.bind((IFACE,))
    uid = bytes.fromhex(CARRIER)
    value = zlib.crc32(uid)
    value = (value ^ value >> 16) * 0x85EBCA6B & 0xFFFFFFFF
    value = (value ^ value >> 13) * 0xC2B2AE35 & 0xFFFFFFFF
    token = (value ^ value >> 16) & 0xFFF
    prefix = socket.CAN_EFF_FLAG | 6 << 26 | 14 << 22
    ident = prefix | token << 10 | 8
    with subprocess.Popen(
        [
            run.kit / "pdcan-linux-x86_64",
            "--config",
            run.config,
            "-i",
            IFACE,
            "--json",
            "listen-button",
        ],
        stdout=subprocess.PIPE,
        text=True,
    ) as p:
        try:
            for _ in range(30):
                if p.poll() is not None:
                    break
                time.sleep(0.04)
                sender.send(FRAME.pack(ident, 12, 1, uid))
            out, _ = p.communicate(timeout=1)
            assert p.returncode == 0 and json.loads(out) == dict(
                uid=CARRIER, node=None, event="button_press"
            )
        finally:
            if p.poll() is None:
                p.kill()

    # Rehearse the cold vs. warm decision, including rejection of ordinary cold
    # rediscovery that happens to land on the same address.
    listener = witness(stack, IFACE)

    def trace(cold):
        parent = bytes.fromhex(BP)
        if cold:
            sender.send(FRAME.pack(prefix | 22, 20, 1, parent + bytes(8)))
        for nonce, state in enumerate([1, 1, 2]):
            sender.send(
                FRAME.pack(
                    prefix, 16, 1, parent + struct.pack("<BBH", 32, state, nonce)
                )
            )

    for cold in (True, False):
        trace(cold)
        claims(run, listener, 32, cold)
    trace(True)
    try:
        claims(run, listener, 32, False)
    except RuntimeError as exc:
        assert "claim evidence" in str(exc)
    else:
        raise AssertionError("Cold reclaim accepted as a warm update")


def rehearse():
    subprocess.run(["ip", "link", "add", IFACE, "type", "vcan"], check=True)
    subprocess.run(["ip", "link", "set", IFACE, "up"], check=True)
    with ExitStack() as stack:
        root = Path(os.getenv("BENCH_CAPTURE_DIR", "~/bench-captures")).expanduser()
        folder = root / datetime.now(timezone.utc).strftime(
            "commissioning-vcan-%Y%m%dT%H%M%S.%fZ"
        )
        folder.mkdir(parents=True)
        print(folder, flush=True)
        run = VirtualRack(folder, IFACE, KIT)

        def simulate(role, uid, address):
            proc = subprocess.Popen(
                [
                    ROOT / "firmware/target/debug/pdcan-sim",
                    "--interface",
                    IFACE,
                    "--role",
                    role,
                    "--uid",
                    uid,
                    "--node",
                    address,
                ]
            )

            def stop():
                if proc.poll() is None:
                    proc.terminate()
                proc.wait(timeout=3)

            stack.callback(stop)
            return stop

        simulate("backplane", BP, "32")
        stop_carrier = simulate("carrier", CARRIER, "none")
        time.sleep(0.2)
        run.pair(None, save=True)
        run.aliases()
        button_test(run, stack)
        run.assign(17)
        run.pair(17, save=True)
        stop_carrier()
        simulate("carrier", CARRIER, "none")
        time.sleep(0.2)
        run.pair(None)
        # On the physical pair 17 is vacant after a reset. Here another board
        # can take 17 so a stale address would produce a successful, wrong reply.
        stop_replacement = simulate("carrier", "000000000000000000000003", "17")
        time.sleep(0.2)
        run.pd("status", 17)
        run.stale()
        stop_replacement()
        run.assign(18)
        run.pair(18, save=True)
        run.pd("config", "validate")
        run.log("passed", phase="virtual-can")
        print(
            "Virtual CAN passed: unassigned button, live aliases, reset, stale route rejection, reassignment and claim capture."
        )


if __name__ == "__main__":
    if sys.argv[1:] != ["--inside-private-netns"]:
        fw = ROOT / "firmware"
        subprocess.run(
            [
                "cargo",
                "test",
                "--locked",
                "-p",
                "pdcan-sim",
                "--test",
                "rack_commissioning",
            ],
            cwd=fw,
            check=True,
        )
        subprocess.run(
            ["cargo", "build", "--locked", "-p", "pdcan-sim"], cwd=fw, check=True
        )
        subprocess.run(
            ["unshare", "-Urn", sys.executable, __file__, "--inside-private-netns"],
            check=True,
        )
    else:
        if {name for _, name in socket.if_nameindex()} != {"lo"}:
            raise SystemExit("Rehearsal requires a fresh isolated network namespace")
        rehearse()
