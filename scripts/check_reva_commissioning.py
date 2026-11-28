# /// script
# requires-python = ">=3.11"
# dependencies = ["minimalmodbus>=2.1,<3", "PyYAML>=6,<7", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Rev A protocol 2 commissioning on the isolated, unloaded carrier/backplane pair.

preflight reads the host link and RD6006 without transmitting on CAN or SWD.
flash-* programs only the UID-matched target. cold includes one attended button press.
warm activates the normal backplane distribution over CAN. See scripts/README.md.
"""

import argparse
from contextlib import ExitStack
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import socket
import struct
import subprocess
import time

import minimalmodbus
import yaml

from capture_rd6006_c10 import disable, powered_readback, terminate
from check_can_goodput import FRAME, check_link, snapshot

ROOT = Path(__file__).resolve().parents[1]
KIT = ROOT / "firmware/target/commissioning-kits/current"
BP = "510028000e50425551333020"
CARRIER = "520002000e50425551333020"


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


class Run:
    hardware_revision = 1

    def __init__(self, folder, interface, kit):
        self.folder = folder
        self.interface = interface
        self.kit = kit.resolve()
        self.manifest = json.loads((self.kit / "kit.json").read_text())
        for file, digest in self.manifest["sha256"].items():
            require(
                hashlib.sha256((self.kit / file).read_bytes()).hexdigest() == digest,
                f"Kit checksum failed for {file}",
            )
        self.config = folder / "deployment.yaml"
        self.config.write_text(
            yaml.safe_dump(dict(schema_version=1, interface=interface, nodes={}))
        )
        self.log("kit", path=str(self.kit), **self.manifest)

    def log(self, event, **fields):
        with (self.folder / "events.jsonl").open("a") as out:
            print(
                json.dumps(
                    dict(
                        event=event, at=datetime.now(timezone.utc).isoformat(), **fields
                    )
                ),
                file=out,
            )

    def command(self, args, *, timeout=15, expected=0):
        cmd = list(map(str, args))
        try:
            p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            self.log("timeout", argv=cmd, seconds=timeout)
            raise
        self.log("command", argv=cmd, rc=p.returncode, stdout=p.stdout, stderr=p.stderr)
        require(
            p.returncode in (expected if isinstance(expected, tuple) else (expected,)),
            f"{cmd}: exit {p.returncode}: {p.stderr.strip() or p.stdout.strip()}",
        )
        return p

    def pd(self, *args, **kwargs):
        return self.command(
            [
                self.kit / "pdcan-linux-x86_64",
                "--config",
                self.config,
                "-i",
                self.interface,
                "--json",
                *args,
            ],
            **kwargs,
        )

    def scan(self, *, save=False):
        cmd = ["scan", "--save", "--observe-ms", "4500"] if save else ["scan"]
        rows = [json.loads(s) for s in self.pd(*cmd).stdout.splitlines()]
        boards = {row["uid"]: row for row in rows}
        require(len(boards) == len(rows), f"Duplicate UID in scan: {rows}")
        return boards

    def pair(self, address, *, save=False, version=None):
        boards = self.scan(save=save)
        rows = boards.values()
        require(boards.keys() == {BP, CARRIER}, f"Unexpected bus inventory: {boards}")
        b, c = boards[BP], boards[CARRIER]
        require(
            b["role"] == "backplane"
            and b["node"] in range(32, 121, 8)
            and c["role"] == "carrier"
            and c["node"] == address
            and all(
                r["protocol"] == "2.0"
                and r["hardware_revision"] == self.hardware_revision
                for r in rows
            ),
            f"Unexpected roles, routes or protocol: {rows}",
        )
        if version:
            require(
                b["firmware_version"] == version
                and c["firmware_version"] == self.manifest["release"]
                and all(
                    r["bootloader_version"] == self.manifest["loader"] for r in rows
                ),
                f"Board build readback differs from kit: {rows}",
            )
        return b["node"]

    def aliases(self, probes=None):
        data = yaml.safe_load(self.config.read_text())
        data["nodes"][BP]["alias"] = "bench-backplane"
        if CARRIER in data["nodes"]:
            data["nodes"][CARRIER]["alias"] = "bench-carrier"
        for rom, alias in (probes or {}).items():
            data["nodes"][BP]["onewire"][rom]["alias"] = alias
        self.config.write_text(yaml.safe_dump(data))
        self.pd("config", "validate")

    def assign(self, address):
        self.pd("assign", CARRIER, address)
        self.pair(address)
        self.pd("status", "bench-carrier")

    def stale(self):
        cached = yaml.safe_load(self.config.read_text())["nodes"][CARRIER]["observed"][
            "node_id"
        ]
        require(cached == 17, "Expected old route 17 in the saved file")
        reply = self.pd("status", "bench-carrier", expected=2)
        require(
            "no settled route" in reply.stderr and CARRIER in reply.stderr,
            "Unrelated alias lookup failure",
        )


def open_supply(stack):
    ps = minimalmodbus.Instrument(os.environ["RD6006_PORT"], 1)
    stack.callback(ps.serial.close)
    ps.serial.baudrate, ps.serial.timeout = 115200, 0.7
    return ps


def supply_settings(ps):
    regs = ps.read_registers(0, 19)
    ovp, ocp = ps.read_registers(82, 2)
    require(
        60060 <= regs[0] <= 60064
        and regs[16] == regs[18] == 0
        and regs[8] == 2400
        and 2400 < ovp <= 2600,
        "Set RD6006 to 24 V, output OFF, clear protection, OVP 24–26 V",
    )
    return regs[9], ocp


def write(ps, register, value):
    ps.write_register(register, value, functioncode=6)
    require(
        ps.read_register(register) == value,
        f"RD6006 register {register} failed readback",
    )


def energize(run, ps):
    write(ps, 18, 1)
    time.sleep(2)
    run.log("powered", **powered_readback(ps))


def power_guard(stack, ps, limits):
    def shutdown():
        disable(ps)
        write(ps, 9, limits[0])
        write(ps, 83, limits[1])

    stack.callback(shutdown)
    write(ps, 83, 1000)
    write(ps, 9, 750)


def flash(run, role):
    uid = BP if role == "backplane" else CARRIER
    args = [
        "--chip",
        "STM32C092GC",
        "--protocol",
        "swd",
        "--speed",
        "100",
        "--non-interactive",
    ]

    def read(address, words):
        f = run.folder / f"swd-{address:08x}.bin"
        run.command(
            [
                "probe-rs",
                "read",
                *args,
                "--format",
                "binary",
                "--output",
                f,
                "b32",
                hex(address),
                words,
            ]
        )
        data = f.read_bytes()
        require(len(data) == words * 4, "Incomplete SWD readback")
        return data

    require(
        read(0x1FFF7550, 3).hex() == uid,
        f"Seated probe is not on expected {role} {uid}",
    )
    state = read(0x08004000, 2)
    # Embassy Boot erases its progress journal before writing the terminal reverted marker.
    require(
        state in (b"\xff" * 8, b"\xd0" * 8, b"\xc0" * 8),
        f"Refusing to replace ACTIVE with boot state {state.hex()}",
    )
    run.command(
        [
            "probe-rs",
            "download",
            *args,
            "--binary-format",
            "hex",
            "--verify",
            run.kit / f"{role}-bootstrap.hex",
        ],
        timeout=180,
    )
    run.command(["probe-rs", "reset", *args])


def witness(stack, interface):
    # Subscribe before power/activation. Only backplane claims and recall are needed.
    s = stack.enter_context(
        socket.socket(socket.AF_CAN, socket.SOCK_RAW, socket.CAN_RAW)
    )
    s.setsockopt(socket.SOL_CAN_RAW, socket.CAN_RAW_FD_FRAMES, 1)
    mask = socket.CAN_EFF_FLAG | socket.CAN_RTR_FLAG | (7 << 26) | (15 << 22) | 0x3FF
    prefix = socket.CAN_EFF_FLAG | (6 << 26) | (14 << 22)
    s.setsockopt(
        socket.SOL_CAN_RAW,
        socket.CAN_RAW_FILTER,
        b"".join(struct.pack("=II", prefix | op, mask) for op in (0, 22)),
    )
    s.bind((interface,))
    s.setblocking(False)
    return s


def claims(run, sock, base, cold):
    seen = []
    while True:
        try:
            frame = sock.recv(FRAME.size)
        except BlockingIOError:
            break
        if len(frame) != FRAME.size:
            continue
        ident, size, flags, data = FRAME.unpack(frame)
        if data[:12].hex() == BP and flags & 1:
            seen.append((ident & 63, data[:size].hex()))
    run.log("claim_frames", base=base, cold=cold, frames=seen)
    recalls = [p for op, p in seen if op == 22 and len(p) == 40]
    attempts = [bytes.fromhex(p) for op, p in seen if op == 0 and len(p) == 32]
    proposals = set()
    confirmed = False
    for p in attempts:
        if p[12] == base:
            if p[13] == 1:
                proposals.add(p[14:])
            elif p[13] == 2 and len(proposals) >= 2:
                confirmed = True
    require(
        bool(recalls) == cold and confirmed,
        f"Missing expected {'cold' if cold else 'warm'} claim evidence; inspect claim_frames",
    )


def check_temperature_probe(run, base):
    data = yaml.safe_load(run.config.read_text())
    roms = sorted(data["nodes"][BP].get("onewire", {}))
    require(
        any(r.startswith("28") for r in roms),
        "No live DS18B20 reported by the backplane",
    )
    run.log("probe_roms", backplane=BP, roms=roms)
    rom = next(r for r in roms if r.startswith("28"))
    run.aliases({rom: "bench-probe"})
    read_probe(run, base, rom, "bench-probe", count=1)


def read_probe(run, base, rom, alias, *, count):
    reply = run.pd("monitor", "--format", "jsonl", "--sensor", alias, "--count", count)
    samples = [json.loads(line)["decoded"] for line in reply.stdout.splitlines()]
    require(
        len(samples) == count
        and all(
            s.get("rom") == rom
            and s.get("node") == base
            and s.get("status") == "Valid"
            and isinstance(s["measurements"].get("temperature_C"), (float, int))
            for s in samples
        )
        and len({s["sequence"] for s in samples}) == count,
        f"Missing fresh, valid samples for {alias} at {rom}: {samples}",
    )
    run.log("probe_samples", rom=rom, alias=alias, samples=samples)


def probe_pair(run, ps):
    def scan_probes():
        boards = run.scan(save=True)
        require(
            BP in boards and boards.keys() <= {BP, CARRIER},
            f"Unexpected bus inventory: {boards}",
        )
        board = boards[BP]
        base = board["node"]
        require(
            board["role"] == "backplane"
            and base in range(32, 121, 8)
            and board["hardware_revision"] == run.hardware_revision
            and board["protocol"] == "2.0"
            and board["firmware_version"] == run.manifest["release"]
            and board["bootloader_version"] == run.manifest["loader"],
            f"Unexpected backplane identity, route or build: {board}",
        )
        saved = yaml.safe_load(run.config.read_text())["nodes"][BP].get("onewire", {})
        sensors = {rom: entry for rom, entry in saved.items() if rom.startswith("28")}
        require(
            len(sensors) == 2, f"Expected two distinct DS18B20 ROMs on J12: {sensors}"
        )
        return base, sensors

    energize(run, ps)
    base, first = scan_probes()
    aliases = {rom: f"bench-probe-{i}" for i, rom in enumerate(sorted(first), 1)}
    run.aliases(aliases)
    for rom, alias in aliases.items():
        read_probe(run, base, rom, alias, count=3)
    disable(ps)
    time.sleep(10)
    energize(run, ps)
    base, second = scan_probes()
    require(
        first.keys() == second.keys()
        and all(
            second[rom].get("alias") == alias
            and second[rom].get("last_seen_at") != first[rom]["last_seen_at"]
            for rom, alias in aliases.items()
        ),
        f"Sensor identity, alias or scan timestamp did not survive a cold restart: {second}",
    )
    for rom, alias in aliases.items():
        read_probe(run, base, rom, alias, count=3)


def cold(run, ps, sock, *, skip_ds18b20=False):
    energize(run, ps)
    base = run.pair(None, version=run.manifest["baseline"])
    claims(run, sock, base, cold=True)
    run.pair(None, save=True)
    if skip_ds18b20:
        run.log(
            "skipped",
            check="ds18b20_identity_and_temperature_alias",
            reason="probe disconnected",
        )
        run.aliases()
    else:
        check_temperature_probe(run, base)
    print(
        "Listening for the carrier button. Briefly bridge TP29 to board GND and release.",
        flush=True,
    )
    reply = json.loads(run.pd("listen-button", timeout=90).stdout)
    require(
        reply == dict(event="button_press", uid=CARRIER, node=None),
        f"Unexpected button event: {reply}",
    )
    run.assign(17)
    run.pair(17, save=True)
    run.pd("config", "validate")
    (run.folder / "before-reset.yaml").write_bytes(run.config.read_bytes())
    disable(ps)
    time.sleep(10)
    # Saved scans also issue SLOT_RECALL. Start a fresh recording after power-off
    # so the cold-boot witness can only come from the backplane.
    with ExitStack() as stack:
        restart = witness(stack, run.interface)
        energize(run, ps)
        base = run.pair(None, version=run.manifest["baseline"])
        claims(run, restart, base, cold=True)
    run.stale()
    run.assign(18)
    check_fan_control(run)
    run.pair(18, save=True)
    run.pd("config", "validate")


def check_fan_control(run):
    try:
        reply = json.loads(
            run.pd("diag", "fan-duty", "--node", "bench-backplane", 95, 100).stdout
        )
        require(
            (reply["fan1_percent"], reply["fan2_percent"]) == (95, 100),
            "Fan override ACK mismatch",
        )
    finally:
        run.pd("diag", "fan-release", "--node", "bench-backplane")


def warm(run, ps, stack):
    initial = witness(stack, run.interface)
    energize(run, ps)
    base = run.pair(None, version=run.manifest["baseline"])
    claims(run, initial, base, cold=True)
    run.pair(None, save=True)
    run.aliases()
    run.assign(17)

    def fw_status():
        return run.pd("firmware", "status", "bench-backplane").stdout

    require("state=Idle " in fw_status(), "Backplane already has an update in progress")
    run.pd(
        "firmware",
        "stage",
        "bench-backplane",
        run.kit / "backplane-rev-a.pdcan",
        timeout=150,
    )
    staged = fw_status()
    require(
        "state=Staged " in staged and "error=None" in staged,
        f"Staging failed: {staged}",
    )
    before = time.monotonic()
    sock = witness(stack, run.interface)
    # An acknowledgement can be lost at reset. Never resend activation here.
    try:
        ack = run.pd(
            "firmware",
            "activate",
            "bench-backplane",
            "--allow-interruption",
            expected=(0, 5),
        )
        run.log("activation_ack", received=ack.returncode == 0)
    except subprocess.TimeoutExpired:
        run.log("activation_ack", received=False)
    # Give Embassy time to swap, confirm its trial, and rejoin without any host discovery requests.
    time.sleep(8)
    deadline = time.monotonic() + 35
    while True:
        try:
            after_base = run.pair(17, version=run.manifest["release"])
            break
        except (RuntimeError, subprocess.TimeoutExpired):
            if time.monotonic() >= deadline:
                raise
            time.sleep(1)
    require(after_base == base, f"Address changed from {base} to {after_base}")
    claims(run, sock, base, cold=False)
    require(
        "state=Idle " in fw_status(),
        "Backplane has not confirmed its updated application",
    )
    status = run.pd("status", "bench-carrier").stdout
    uptime = re.search(r"uptime_seconds: (\d+)", status)
    require(
        uptime and int(uptime[1]) > time.monotonic() - before,
        "Carrier uptime does not rule out a reset during activation",
    )
    run.pair(17, save=True, version=run.manifest["release"])
    run.pd("config", "validate")


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "phase",
        choices=[
            "preflight",
            "flash-backplane",
            "flash-carrier",
            "cold",
            "warm",
            "probes",
        ],
    )
    ap.add_argument("--kit", type=Path, default=KIT)
    ap.add_argument("--interface", default=os.getenv("CAN_INTERFACE", "can0"))
    ap.add_argument(
        "--skip-ds18b20",
        action="store_true",
        help="Cold phase: record the external probe check as skipped when disconnected",
    )
    args = ap.parse_args()
    if args.skip_ds18b20 and args.phase != "cold":
        ap.error("--skip-ds18b20 applies only to cold")
    root = Path(os.getenv("BENCH_CAPTURE_DIR", "~/bench-captures")).expanduser()
    folder = root / datetime.now(timezone.utc).strftime(
        f"commissioning-{args.phase}-%Y%m%dT%H%M%S.%fZ"
    )
    folder.mkdir(parents=True)
    print(folder, flush=True)
    run = Run(folder, args.interface, args.kit)
    try:
        with ExitStack() as stack:
            link = snapshot(args.interface)
            run.log("host_link", link=link)
            check_link(link, 2_000_000)
            ps = open_supply(stack)
            limits = supply_settings(ps)
            run.log("supply_off", saved_limit_ma=limits[0], saved_ocp_ma=limits[1])
            run.pd("config", "validate")
            if args.phase != "preflight":
                power_guard(stack, ps, limits)
                if args.phase.startswith("flash-"):
                    energize(run, ps)
                    flash(run, args.phase.removeprefix("flash-"))
                elif args.phase == "probes":
                    probe_pair(run, ps)
                elif args.phase == "cold":
                    cold(
                        run,
                        ps,
                        witness(stack, args.interface),
                        skip_ds18b20=args.skip_ds18b20,
                    )
                else:
                    warm(run, ps, stack)
    except BaseException as exc:
        run.log("failed", phase=args.phase, error=repr(exc))
        raise
    run.log(
        "passed",
        phase=args.phase,
        skipped=["ds18b20_identity_and_temperature_alias"] if args.skip_ds18b20 else [],
    )
    print(f"{args.phase} passed")


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, terminate)
    main()
