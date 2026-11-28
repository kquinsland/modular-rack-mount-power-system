# /// script
# requires-python = ">=3.10"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Compare PC6 ONLINE2 and IRQ against KM003C packets on the unloaded carrier.
Run interactively with carrier-irq-test 0.1.11 installed. Start with the sink
attached and the supply output off. Keep KM003C attached to MOD1 throughout.
Register reference: docs/data-sheets/iSmartWare/sw3538.registry.pdf §§2.11, 2.19–20.
"""

import argparse
import json
import os
import re
import secrets
import select
import signal
import socket
import struct
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

from check_mod1_port_recovery import packet_evidence
from qualify_bw600_pulse import contract_ok, powered_bench, require, terminate

FRAME = struct.Struct("=IBB2x64s")
OFFER = re.compile(r"^\[([\d.]+)s\] SOP0: Data\(SourceCapabilities\)", re.M)


def first_extra_offer(text):
    """Find the first source offer with any PDO outside the selected 5 V-only plan."""
    lines = text.splitlines()
    for i, line in enumerate(lines):
        offer = OFFER.match(line)
        if not offer:
            continue
        start = i - 1
        while start >= 0 and re.fullmatch(r"\s+(?:[0-9A-Fa-f]{2}\s*)+", lines[start]):
            start -= 1
        raw = (
            re.search(r"RAW\[\d+\]: ([0-9a-fA-F ]+)$", lines[start])
            if start >= 0
            else None
        )
        require(raw, "Missing raw SourceCapabilities packet")
        packet = bytes.fromhex(" ".join([raw[1], *lines[start + 1 : i]]))
        payload = packet[2:]
        require(
            len(payload) >= 4 and len(payload) == 4 * ((packet[1] >> 4) & 7),
            "Incomplete SourceCapabilities payload",
        )
        for offset in range(0, len(payload), 4):
            pdo = int.from_bytes(payload[offset : offset + 4], "little")
            if pdo >> 30 or (pdo >> 10) & 1023 != 100 or pdo & 1023 > 300:
                return float(offer[1])
    return None


def compare_times(pin, offer, aligned):
    if not aligned or offer is None or pin is None:
        return "unresolved"
    if pin[1] < offer[0]:
        return "PC6 assertion observed first"
    if offer[1] < pin[0]:
        return "out-of-policy offer observed first"
    return "unresolved"


def diagnostic_exchange(can, opcode, count, length):
    req = (
        bytes([1, opcode])
        + secrets.token_bytes(8)
        + struct.pack("<I", count)
        + bytes(2)
    )
    start = time.monotonic()
    end = start + 2
    can.send(FRAME.pack(0x675, len(req), 1, req))
    while time.monotonic() < end:
        can.settimeout(max(0.001, end - time.monotonic()))
        frame = can.recv(FRAME.size)
        if len(frame) != FRAME.size:
            continue
        ident, n, flags, data = FRAME.unpack(frame)
        if ident == 0x676 and flags & 1 and n == length and data[:10] == req[:10]:
            return start, time.monotonic(), data
    raise TimeoutError("Missing IRQ diagnostic response")

class Recorder:
    def __init__(self, bench, folder, log, can):
        self.iface, _, self.ps, self.load, _, _, self.pd, self.proc = bench
        self.adc = folder / "km003c.csv"
        self.log, self.can = log, can
        self.seq = 0
        self.phase = "initial"
        self.service = False
        self.last_health = 0
        self.falling = []

    def event(self, kind, **fields):
        print(
            json.dumps(
                dict(time_s=time.monotonic(), phase=self.phase, kind=kind, **fields)
            ),
            file=self.log,
            flush=True,
        )

    def call(self, *args):
        start = time.monotonic()
        result = subprocess.check_output(
            ["pdcan", "-i", self.iface, "--retries", "0", *map(str, args)],
            text=True,
            timeout=4,
        ).strip()
        self.event("command", args=args, start_s=start, result=result)
        return result

    def reg(self, op, reg, *args):
        return json.loads(
            self.call("diag", "reg", op, "--node", 1, "--addr", "0x3c", hex(reg), *args)
        )["bytes"]

    def bits(self, reg, mask, value):
        _, written, readback = self.reg("update", reg, "--mask", mask, "--value", value)
        require(written == readback, "Register readback mismatch")

    def exchange(self, opcode, count, length):
        return diagnostic_exchange(self.can, opcode, count, length)

    def poll(self):
        while True:
            lo, hi, data = self.exchange(131, self.seq, 48)
            require(
                int.from_bytes(data[10:14], "little") == self.seq, "Sequence mismatch"
            )
            total, now_us = struct.unpack_from("<IQ", data, 16)
            if self.seq == total:
                break
            require(
                self.seq < total and data[28] == 1, "Observer reset or ring overrun"
            )
            age = (now_us - int.from_bytes(data[30:38], "little")) / 1e6
            self.event(
                "pin",
                seq=self.seq,
                high=bool(data[29]),
                initial=self.seq == 0,
                host_lo=lo - age,
                host_hi=hi - age,
                mcu_us=round(now_us - age * 1e6),
            )
            if self.seq and not data[29]:
                self.falling.append((lo - age, hi - age))
            self.seq += 1
        if self.service and not data[38]:
            pending = self.reg("read", 0x20)[0] & 7
            self.event("pending_before_clear", mask=pending, last_pin_seq=self.seq - 1)
            if pending:
                # W1C, never read/modify/write. Only acknowledge the observed sources.
                self.reg("write", 0x20, pending)
        if hi - self.last_health > 0.5:
            self.last_health = hi
            require(
                self.proc.poll() is None
                and time.time() - self.adc.stat().st_mtime < 1.2,
                "KM003C stopped or ADC stale",
            )
            self.load.poll()
            require(self.load.fields.get(104) == 0, "BW600 load enabled")
            regs = self.ps.read_registers(10, 9)
            self.event(
                "sample",
                pc6_high=bool(data[38]),
                rd6006_mV=regs[0] * 10,
                rd6006_mA=regs[1],
                protection_mode_output=regs[6:9],
                pd_bytes=self.pd.stat().st_size,
            )
            # The RD6006 can retain the startup CC indication for one sample
            # at nominal voltage and idle current. Verify it clears promptly.
            if regs[6:9] == [0, 1, 1] and 2350 <= regs[0] <= 2450 and regs[1] < 50:
                time.sleep(0.25)
                regs = self.ps.read_registers(10, 9)
                self.event("supply_recheck", rd6006_mV=regs[0]*10, rd6006_mA=regs[1],
                           protection_mode_output=regs[6:9])
            require(
                regs[6:9] == [0, 0, 1] and 2280 <= regs[0] <= 2500,
                "Supply left 24 V CV",
            )

    def wait(self, seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            self.poll()
            time.sleep(0.025)

    def physical(self, attached):
        offset = self.pd.stat().st_size
        action = "Reconnect" if attached else "Disconnect"
        print(
            f"{action} the trigger downstream of KM003C, then press Enter.", flush=True
        )
        deadline = time.monotonic() + 240
        marker = "** CONNECT" if attached else "** DISCONNECT"
        while marker not in self.pd.read_bytes()[offset:].decode():
            self.poll()
            if select.select([sys.stdin], [], [], 0.025)[0]:
                require(sys.stdin.readline(), "Operator input closed")
                break
            require(time.monotonic() < deadline, "Operator step timed out")
        self.wait(5)
        trace = self.pd.read_bytes()[offset:].decode()
        # The analyzer can miss the initial offer while the connector settles.
        # Preserve the original attach evidence before requesting a fresh witness.
        if attached and "** CONNECT" in trace and not contract_ok(trace):
            self.event("incomplete_attach_contract", pd_offset=offset)
            fresh = self.pd.stat().st_size
            self.reg("write", 0xA7, 10)
            self.wait(5)
            trace = self.pd.read_bytes()[fresh:].decode()
        require(
            contract_ok(trace) if attached else "** DISCONNECT" in trace,
            f"Missing PD evidence for {action}",
        )
        v = int(self.adc.read_bytes().splitlines()[-2].split(b",")[3]) / 1e6
        require(19 < v < 21 if attached else v < 1, f"Unexpected VBUS {v} V")
        self.event("physical_confirmed", attached=attached, pd_offset=offset, vbus_V=v)

    def anchor(self):
        # A commanded re-advertisement with a stable sink bounds one source
        # packet timestamp between sending the command and seeing it in the log.
        self.wait(1)
        offset = self.pd.stat().st_size
        start = time.monotonic()
        self.reg("write", 0xA7, 10)
        deadline = start + 3
        while time.monotonic() < deadline:
            text = self.pd.read_bytes()[offset:].decode()
            match = OFFER.search(text)
            if match:
                anchor = (
                    start - float(match[1]) - 0.001,
                    time.monotonic() - float(match[1]) + 0.001,
                )
                self.event(
                    "pd_clock_anchor",
                    offset=offset,
                    interval=anchor,
                    wire_s=float(match[1]),
                )
                self.wait(3)
                return anchor
            self.poll()
        raise RuntimeError("Missing commanded SourceCapabilities timing anchor")

    def trial(self, irq, start_detached=False):
        mode = "IRQ" if irq else "ONLINE2"
        self.phase = mode + " setup"
        require(
            self.reg("read", 0x11)[0] & 0x80 == 0
            and self.reg("read", 0x28)[0] & 7 == 0,
            "Unexpected power-on mode or interrupt mask",
        )
        pending = self.reg("read", 0x20)[0] & 7
        self.event("initial_pending", mask=pending)
        if irq:
            if pending:
                self.reg("write", 0x20, pending)
            self.bits(0x11, 0x80, 0x80)
            self.bits(0x28, 7, 7)
            self.service = True
        self.wait(1)
        for attached in ((True,) if start_detached else (False, True)):
            self.phase = mode + (" attach" if attached else " detach")
            self.physical(attached)
        for five in (True, False, True):
            self.phase = mode + (" select 5V" if five else " restore 20V")
            offset = self.pd.stat().st_size
            self.bits(0x124, 8, 0 if five else 8)
            self.reg("write", 0xA7, 10)
            self.wait(5)
            text = self.pd.read_bytes()[offset:].decode()
            require(
                packet_evidence(text)["fixed_5v_contract"]
                if five
                else contract_ok(text),
                "Missing negotiated target PDO",
            )
        self.phase = mode + " re-advertise same policy"
        before = self.anchor()
        self.phase = mode + " module restart"
        offset = self.pd.stat().st_size
        self.service = (
            False  # MODE and mask may reset. Don't clear post-reset evidence.
        )
        lo, hi, data = self.exchange(128, 0, 16)
        require(data[10:12] == bytes([0, 1]), "Module restart pulse failed")
        self.event("restart_command", start_s=lo, reply_s=hi, pd_offset=offset)
        self.wait(6)
        restart_end = time.monotonic()
        restart_text = self.pd.read_bytes()[offset:].decode()
        offers = packet_evidence(restart_text)["offers"]
        self.event(
            "post_reset",
            regs={hex(r): self.reg("read", r)[0] for r in (0x11, 0x20, 0x28, 0x124)},
            offers=offers,
        )
        # Restore the tested, bounded profile before generating the second anchor.
        self.phase = mode + " controlled restore"
        self.call("diag", "off")
        self.wait(2)
        pos = self.pd.stat().st_size
        self.call("diag", "on")
        self.wait(5)
        require(
            contract_ok(self.pd.read_bytes()[pos:].decode()), "Baseline did not return"
        )
        self.phase = mode + " clock check"
        after = self.anchor()
        first_bad = first_extra_offer(restart_text)
        window = (
            None
            if first_bad is None
            else (
                first_bad + min(before[0], after[0]),
                first_bad + max(before[1], after[1]),
            )
        )
        aligned = max(before[0], after[0]) <= min(before[1], after[1])
        falling = next(
            (x for x in self.falling if x[0] >= lo and x[1] <= restart_end), None
        )
        self.event(
            "timing",
            baseline="5V only",
            first_out_of_policy_wire_s=first_bad,
            anchors_overlap=aligned,
            offer_host_window=window,
            first_falling_window=falling,
            observation=compare_times(falling, window, aligned),
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--km003c", default=os.getenv("KM003C_BIN", "km003c"))
    parser.add_argument("--resume-irq-detached", action="store_true", help="Resume after a recorded IRQ detach, with trigger disconnected")
    args = parser.parse_args()
    require(sys.stdin.isatty(), "Interactive sink detach/attach required")
    folder = Path(os.getenv("BENCH_CAPTURE_DIR", "~/bench-captures")).expanduser() / (
        "mod1-irq-" + datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S.%fZ")
    )
    folder.mkdir(parents=True)
    print(folder, flush=True)
    signal.signal(signal.SIGTERM, terminate)
    with (
        powered_bench(folder, args.km003c, duration=900, initial_load_ma=50, start_detached=args.resume_irq_detached) as bench,
        (folder / "events.jsonl").open("x", buffering=1) as log,
        socket.socket(socket.AF_CAN, socket.SOCK_RAW, socket.CAN_RAW) as can,
    ):
        can.setsockopt(socket.SOL_CAN_RAW, socket.CAN_RAW_FD_FRAMES, 1)
        can.setsockopt(
            socket.SOL_CAN_RAW, socket.CAN_RAW_FILTER, struct.pack("=II", 0x676, 0x7FF)
        )
        can.bind((bench[0],))
        # Allow startup inrush on repeated module restarts. powered_bench restores
        # the saved supply limits on exit; the electronic load remains off.
        write = bench[5]
        write(83, 500)
        write(9, 350)
        r = Recorder(bench, folder, log, can)
        require(
            "running=0.1.11 " in r.call("firmware", "status", 1),
            "Expected IRQ-test build 0.1.11",
        )
        for irq in ((True,) if args.resume_irq_detached else (False, True)):
            r.trial(irq, start_detached=args.resume_irq_detached)
        r.call("diag", "off")


if __name__ == "__main__":
    main()
