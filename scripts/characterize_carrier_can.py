# /// script
# requires-python = ">=3.10"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Characterize one node-1 carrier-diag on an isolated 500k/2M SocketCAN bus.

Run under mise with the RD6006 connected and Tag-Connect removed. Power mode
also requires the KM003C in hwmon mode and the BW600 UART. Captures are JSONL.
"""
import argparse
import json
import math
import os
from pathlib import Path
import secrets
import signal
import socket
import statistics
import struct
import subprocess
import time
from contextlib import ExitStack, closing
from datetime import datetime, timezone

import minimalmodbus
import serial

from bw600_uart import BW600
from capture_carrier_r32 import configure_supply
from capture_rd6006_c10 import disable, terminate

# Linux SocketCAN timestamps: https://docs.kernel.org/networking/can.html
# SO_TIMESTAMPNS_OLD on this 64-bit Linux bench host.
TIMESTAMPNS = getattr(socket, "SO_TIMESTAMPNS", 35)


def link(interface):
    info, = json.loads(subprocess.check_output(
        ["ip", "-details", "-statistics", "-json", "link", "show", "dev", interface]))
    can = info["linkinfo"]["info_data"]
    if ("UP" not in info["flags"] or info["mtu"] != 72 or
            can["bittiming"]["bitrate"] != 500000 or can["data_bittiming"]["bitrate"] != 2000000):
        raise RuntimeError("Bring up the CAN FD interface at 500000/2000000.")
    return info


def exchange(interface, command, record):
    """Correlate the CLI response with two timestamped FD+BRS frames."""
    production = command == "firmware-status"
    args = ["firmware", "status", "1"] if production else ["diag", command]
    token = secrets.randbits(64)
    cookie = token.to_bytes(8, "little")
    # Protocol header: priority 5, firmware class 6, node 1, target/requester 15.
    base = (5 << 26) | (6 << 22) | (1 << 14) | (15 << 10) | (15 << 6)
    ids = ((socket.CAN_EFF_FLAG | base | 5, 8), (socket.CAN_EFF_FLAG | base | 7, 64)) if production else ((0x675, 16), (0x676, 16))
    frames = {}
    with socket.socket(socket.PF_CAN, socket.SOCK_RAW, socket.CAN_RAW) as bus:
        bus.setsockopt(socket.SOL_CAN_RAW, socket.CAN_RAW_FD_FRAMES, 1)
        bus.setsockopt(socket.SOL_SOCKET, TIMESTAMPNS, 1)
        bus.bind((interface,))
        run = subprocess.run(["pdcan", "-i", interface, "--timeout-ms", "500", "--retries", "0",
                              "--request-id", str(token), *args], capture_output=True, text=True, timeout=4)
        bus.setblocking(False)
        while True:
            try:
                data, ancillary, _, _ = bus.recvmsg(72, 128)
            except BlockingIOError:
                break
            ident, length, flags = struct.unpack_from("=IBB", data)
            key = ident, length
            payload = data[8:8+length]
            offset = 0 if production else 2
            if len(data) != 72 or key not in ids or not flags & 1 or payload[offset:offset+8] != cookie:
                continue
            for level, kind, value in ancillary:
                if level == socket.SOL_SOCKET and kind == TIMESTAMPNS:
                    sec, ns = struct.unpack("@ll", value)
                    frames[key] = sec * 10**9 + ns
                    record("frame", command=command, can_id=hex(ident & socket.CAN_EFF_MASK),
                           extended=production, flags=flags, payload=payload.hex(), kernel_ns=frames[key])
    record("command", command=command, result=run.returncode, stdout=run.stdout.strip(), stderr=run.stderr.strip())
    if run.returncode == 5:
        raise TimeoutError(run.stderr.strip())
    run.check_returncode()
    if any(key not in frames for key in ids):
        raise RuntimeError("Missing correlated FD+BRS request or reply in kernel capture.")
    tx, rx = (frames[key] for key in ids)
    return tx, rx, run.stdout


def power_cycles(args, record, meter):
    def threshold(command, low, high):
        tx, rx, output = exchange(args.interface, command, record)
        if json.loads(output)["pd_enable"] != (command != "off"):
            raise RuntimeError(f"Unexpected PD_ENABLE after {command}")
        deadline = time.monotonic() + 15
        first = None
        while time.monotonic() < deadline:
            mv = int(meter.read_text())
            now = time.time_ns()
            record("voltage", command=command, mv=mv, observed_ns=now)
            if low <= mv <= high:
                if first is None:
                    first = now
                if now - first >= 300_000_000:
                    record("transition", command=command, ack_ms=(rx-tx)/1e6,
                           first_observed_ms=(first-tx)/1e6)
                    return
            else:
                first = None
            time.sleep(.05)
        raise TimeoutError(f"{command} failed to settle within {low}..{high} mV")
    if json.loads(exchange(args.interface, "status", record)[2])["pd_enable"] or int(meter.read_text()) > 800:
        raise RuntimeError("Expected disabled port and discharged VBUS at cold boot.")
    for cycle in range(args.cycles):
        record("cycle", number=cycle+1)
        try:
            threshold("on", 19000, 21000)
            try:
                threshold("five-volts", 4750, 5500)
            finally:
                threshold("restore", 19000, 21000)
        finally:
            threshold("off", 0, 800)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("test", choices=["frames", "latency", "power"])
    parser.add_argument("--interface", default="can0")
    parser.add_argument("--count", type=int, default=100)
    parser.add_argument("--cycles", type=int, default=3)
    parser.add_argument("--out", type=Path, default=Path(os.environ.get("BENCH_CAPTURE_DIR", Path.home() / "bench-captures")).expanduser())
    args = parser.parse_args()
    if min(args.count, args.cycles) < 1:
        parser.error("count and cycles must be positive")
    before = link(args.interface)
    folder = args.out / datetime.now(timezone.utc).strftime(f"carrier-{args.test}-%Y%m%dT%H%M%S.%fZ")
    folder.mkdir(parents=True)
    print(folder, flush=True)
    signal.signal(signal.SIGTERM, terminate)
    with ExitStack() as stack:
        log = stack.enter_context((folder/"events.jsonl").open("x", buffering=1))
        def record(event, **fields):
            print(json.dumps(dict(event=event, time_ns=time.time_ns(), **fields)), file=log)
        record("link_before", link=before)
        if args.test == "power":
            meters = [p.parent/"in0_input" for p in Path("/sys/class/hwmon").glob("*/name")
                      if p.read_text().strip() == "powerz"]
            if len(meters) != 1:
                raise RuntimeError("Expected one KM003C hwmon device")
            port = stack.enter_context(serial.Serial(os.environ["BW600_PORT"], 115200, timeout=0, write_timeout=1))
            load = BW600(port, stack.enter_context((folder/"bw600.bin").open("wb")))
            load.switch(False)
        ps = minimalmodbus.Instrument(os.environ["RD6006_PORT"], 1)
        stack.enter_context(closing(ps.serial))
        ps.serial.baudrate = 115200
        ps.serial.timeout = 1
        configure_supply(ps)
        try:
            ps.write_register(18, 1, functioncode=6)
            time.sleep(2)
            regs = ps.read_registers(10, 9)
            if regs[6:9] != [0, 0, 1] or not 2280 <= regs[0] <= 2500:
                raise RuntimeError(f"Supply startup failed: {regs}")
            if args.test == "power":
                power_cycles(args, record, meters[0])
            else:
                samples = []
                count = args.count if args.test == "latency" else 1
                for _ in range(count):
                    try:
                        tx, rx, _ = exchange(args.interface, "firmware-status", record)
                    except TimeoutError:
                        continue
                    samples.append((rx-tx)/1e6)
                summary = {"sent":count, "missed":count-len(samples)}
                if samples:
                    summary.update(median_ms=statistics.median(samples), max_ms=max(samples),
                                   p95_ms=sorted(samples)[math.ceil(.95*len(samples))-1])
                print(json.dumps(summary))
                record("summary", **summary)
                if len(samples) != count:
                    raise RuntimeError("Missing production status replies; inspect events.jsonl")
        finally:
            try:
                disable(ps)
            finally:
                after = link(args.interface)
                record("link_after", link=after)
        for field in ("bus_off", "bus_error", "error_passive", "error_warning", "restarts"):
            old = before.get("info_xstats", before["linkinfo"].get("info_xstats", {}))
            new = after.get("info_xstats", after["linkinfo"].get("info_xstats", {}))
            if new.get(field, 0) > old.get(field, 0):
                raise RuntimeError(f"CAN counter increased: {field}")
        counters = after["linkinfo"]["info_data"].get("berr_counter", {})
        if any(counters.values()):
            raise RuntimeError(f"Nonzero final CAN controller error counters: {counters}")
        record("passed")


if __name__ == "__main__":
    main()
