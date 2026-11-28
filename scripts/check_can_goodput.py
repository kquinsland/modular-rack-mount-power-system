# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Measure end-to-end FD+BRS goodput on a preconfigured, isolated SocketCAN bus.

pair: two physical gs_usb adapters, one receiver and one transmitter, then reverse.
node: stop-and-wait read-only firmware status, as in characterize_carrier_can.py.
Linux ABI: https://docs.kernel.org/networking/can.html
"""

import argparse
import errno
import hashlib
import json
import math
import os
import secrets
import select
import socket
import struct
import subprocess
import time
from contextlib import ExitStack, suppress
from datetime import datetime, timezone
from pathlib import Path

FRAME = struct.Struct("=IBB2x64s")
TEST_ID = 0x5B0
clock = time.monotonic


def snapshot(name):
    (row,) = json.loads(
        subprocess.check_output(["ip", "-j", "-d", "-s", "link", "show", "dev", name])
    )
    device = (Path("/sys/class/net") / name / "device").resolve()
    row["usb_serial"] = (device.parent / "serial").read_text().strip()
    return row


def check_link(row, rate, nominal=500000, *, allowed_states=("ERROR-ACTIVE",)):
    can = row["linkinfo"]["info_data"]
    nominal_observed = can.get("bittiming", {}).get("bitrate")
    data_observed = can.get("data_bittiming", {}).get("bitrate")
    driver = can.get("bittiming_const", {}).get("name")
    modes = set(can.get("ctrlmode", []))
    if (
        "UP" not in row["flags"]
        or row["mtu"] != 72
        or nominal_observed != nominal
        or data_observed != rate
        or can["state"] not in allowed_states
        or driver != "gs_usb"
        or "FD" not in modes
        or modes & {"LOOPBACK", "LISTEN-ONLY", "PRESUME-ACK"}
    ):
        raise ValueError(
            f"{row['ifname']} requires gs_usb FD at {nominal}/{rate} in normal mode, "
            f"state {' or '.join(allowed_states)}. Observed {driver} {nominal_observed}/{data_observed}, "
            f"state={can['state']}, counters={can.get('berr_counter')}, "
            f"flags={row['flags']}, mtu={row['mtu']}, modes={sorted(modes)}"
        )


def errors(row):
    link = row["linkinfo"]
    result = {
        k: link["info_xstats"][k]
        for k in ("bus_error", "error_warning", "error_passive", "bus_off", "restarts")
    }
    for direction in ("rx", "tx"):
        for k in ("errors", "dropped"):
            result[f"{direction}_{k}"] = row["stats64"][direction][k]
    return result


def bus(stack, interface, rxid):
    sock = stack.enter_context(
        socket.socket(socket.AF_CAN, socket.SOCK_RAW, socket.CAN_RAW)
    )
    sock.setsockopt(socket.SOL_CAN_RAW, socket.CAN_RAW_FD_FRAMES, 1)
    receive_filter = b""
    if rxid is not None:
        id_mask = (
            socket.CAN_EFF_MASK if rxid & socket.CAN_EFF_FLAG else socket.CAN_SFF_MASK
        )
        # CAN_ERR_FLAG in a filter mask selects the error-frame receive list.
        mask = id_mask | socket.CAN_EFF_FLAG | socket.CAN_RTR_FLAG
        receive_filter = struct.pack("=II", rxid, mask)
    sock.setsockopt(socket.SOL_CAN_RAW, socket.CAN_RAW_FILTER, receive_filter)
    sock.bind((interface,))
    sock.setblocking(False)
    return sock


def packet(seed, seq):
    header = struct.pack("<QI", seed, seq)
    return header + hashlib.blake2b(header, digest_size=52).digest()


def receive(sock, timeout):
    if not select.select([sock], [], [], timeout)[0]:
        raise TimeoutError("No physical peer reply within deadline")
    data = sock.recv(FRAME.size)
    if len(data) != FRAME.size:
        raise ValueError("Expected CAN FD frame")
    canid, length, flags, payload = FRAME.unpack(data)
    if length != 64 or not flags & 1:
        raise ValueError(
            f"Expected 64 bytes with BRS; got DLC length {length}, flags {flags}"
        )
    return canid, payload


def stream(tx, rx, count, window, progress):
    seed = secrets.randbits(64)
    sent = got = backpressure = 0
    start = clock()
    last_progress = start
    while got < count:
        while sent < min(count, got + window):
            try:
                tx.send(FRAME.pack(TEST_ID, 64, 1, packet(seed, sent)))
            except OSError as exc:
                if exc.errno not in (errno.ENOBUFS, errno.EAGAIN):
                    raise
                backpressure += 1
                if sent == got:
                    time.sleep(0.001)
                break
            sent += 1
        progress.update(queued=sent, verified=got, tx_backpressure=backpressure)
        if clock() - last_progress > 1:
            raise TimeoutError("No verified RX progress for one second")
        if got < sent:
            ident, payload = receive(rx, 1)
            if ident != TEST_ID or payload != packet(seed, got):
                raise ValueError(
                    f"Frame {got} missing, reordered, duplicated, or corrupted"
                )
            got += 1
            last_progress = clock()
    elapsed = last_progress - start
    progress.update(
        verified=got,
        seconds=elapsed,
        frames_s=got / elapsed,
        payload_Mbit_s=got * 64 * 8 / elapsed / 1e6,
    )
    if select.select([rx], [], [], 0.1)[0]:
        raise ValueError("Unexpected extra test frame")


def node_status(stack, name, node, count, progress):
    # Production extended identifiers and little-endian request token.
    base = (
        socket.CAN_EFF_FLAG
        | (5 << 26)
        | (6 << 22)
        | (node << 14)
        | (15 << 10)
        | (15 << 6)
    )
    sock = bus(stack, name, base | 7)
    times = []
    seed = secrets.randbits(63)
    start = clock()
    for n in range(count):
        cookie = struct.pack("<Q", seed + n)
        sent = clock()
        sock.send(FRAME.pack(base | 5, len(cookie), 1, cookie))
        ident, payload = receive(sock, 1)
        if ident != base | 7 or payload[:8] != cookie:
            raise ValueError(f"Unexpected reply to firmware status {n}")
        times.append((clock() - sent) * 1000)
        progress["verified"] = n + 1
    elapsed = clock() - start
    times.sort()
    progress.update(
        seconds=elapsed,
        requests_s=count / elapsed,
        reply_payload_Mbit_s=count * 512 / elapsed / 1e6,
        p50_ms=times[(count - 1) // 2],
        p95_ms=times[math.ceil(count * 0.95) - 1],
        max_ms=times[-1],
    )


def trial_echo(stack, interface, node, count, progress):
    req = {1: 0x5B2, 2: 0x5B4}[node]
    sock = bus(stack, interface, req + 1)
    seed = secrets.randbits(64)
    progress.update(node=node, seed=seed, verified=0)
    started = clock()
    for n in range(count):
        payload = packet(seed, n)
        sock.send(FRAME.pack(req, 64, 1, payload))
        try:
            ident, result = receive(sock, 1)
        except TimeoutError as exc:
            raise TimeoutError(
                f"Node {node} timed out on request {n + 1} after {n} verified echoes"
            ) from exc
        if ident != req + 1 or result != payload:
            raise ValueError(f"Node {node} echo mismatch at {n}")
        progress["verified"] = n + 1
    duration = clock() - started
    progress.update(
        node=node,
        seconds=duration,
        round_trips_s=count / duration,
        bidirectional_payload_Mbit_s=count * 1024 / duration / 1e6,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="mode", required=True)
    pair = modes.add_parser("pair")
    pair.add_argument("interfaces", nargs=2)
    pair.add_argument(
        "--data-rate", type=int, choices=(2000000, 4000000, 5000000), required=True
    )
    pair.add_argument("--window", type=int, default=8)
    node = modes.add_parser("node")
    node.add_argument("interfaces", nargs=1)
    node.add_argument("--node", type=int, choices=(1, 2), default=1)
    node.set_defaults(data_rate=2000000, window=1)
    trial = modes.add_parser(
        "trial", help="64-byte echo from an OTA bitrate trial image"
    )
    trial.add_argument("interfaces", nargs=1)
    trial.add_argument("--node", type=int, choices=(1, 2), required=True)
    trial.add_argument(
        "--data-rate", type=int, choices=(2000000, 4000000, 8000000), required=True
    )
    trial.add_argument(
        "--nominal", type=int, choices=(500000, 1000000), default=1000000
    )
    trial.set_defaults(window=1)
    for sub, default in ((pair, 10000), (node, 1000), (trial, 10000)):
        sub.add_argument("--count", type=int, default=default)
    args = parser.parse_args()
    names = args.interfaces
    if (
        len(set(names)) != len(names)
        or not 1 <= args.count <= 1000000
        or not 1 <= args.window <= 64
    ):
        parser.error("Use distinct interfaces, count 1–1000000 and window 1–64")
    folder = Path(
        os.getenv("BENCH_CAPTURE_DIR", "~/bench-captures")
    ).expanduser() / datetime.now(timezone.utc).strftime(
        "can-goodput-%Y%m%dT%H%M%S.%fZ"
    )
    folder.mkdir(parents=True)
    print(folder, flush=True)
    report = {"settings": vars(args), "runs": [], "passed": False}
    try:
        before = {name: snapshot(name) for name in names}
        report["before"] = before
        for row in before.values():
            check_link(row, args.data_rate, getattr(args, "nominal", 500000))
        if len({row["usb_serial"] for row in before.values()}) != len(names):
            raise ValueError("Need two different USB adapters")
        for sender in names:
            progress = {"sender": sender}
            report["runs"].append(progress)
            with ExitStack() as stack:
                if args.mode == "pair":
                    peer = next(name for name in names if name != sender)
                    progress["receiver"] = peer
                    stream(
                        bus(stack, sender, None),
                        bus(stack, peer, TEST_ID),
                        args.count,
                        args.window,
                        progress,
                    )
                elif args.mode == "trial":
                    trial_echo(stack, sender, args.node, args.count, progress)
                else:
                    node_status(stack, sender, args.node, args.count, progress)
            print(json.dumps(progress), flush=True)
        after = {name: snapshot(name) for name in names}
        report["after"] = after
        for name, row in after.items():
            check_link(row, args.data_rate, getattr(args, "nominal", 500000))
            if errors(row) != errors(before[name]) or any(
                row["linkinfo"]["info_data"]["berr_counter"].values()
            ):
                raise ValueError(
                    f"{name} CAN or interface error counters changed or remain nonzero"
                )
        report["passed"] = True
    except BaseException as exc:
        report["error"] = str(exc)
        if "after" not in report:
            report["after"] = {}
            for name in names:
                with suppress(OSError, subprocess.SubprocessError, ValueError):
                    report["after"][name] = snapshot(name)
        raise
    finally:
        (folder / "summary.json").write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()
