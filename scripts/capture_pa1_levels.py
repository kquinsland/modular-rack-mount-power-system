# /// script
# requires-python = ">=3.10"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Flash the slow PA1 diagnostic and record LED1 DIN during one powered session."""

import argparse
import csv
import gzip
import json
import os
import signal
import socket
import subprocess
import time
from datetime import datetime, timezone
from pathlib import Path
from statistics import median, quantiles

import minimalmodbus

from capture_backplane_power_checks import Scope, read_record
from capture_c10_ripple import check_errors, configure
from capture_rd6006_c10 import disable, powered_readback, preflight, terminate

FIRMWARE = Path(__file__).resolve().parents[1] / "firmware"
TARGET = "thumbv6m-none-eabi"
IMAGE = FIRMWARE / "target" / TARGET / "release" / "pa1-level-test"
POINTS = 120_000


class DiagnosticScope(Scope):
    def ask(self, command):
        try:
            return super().ask(command)
        except TimeoutError as exc:
            raise TimeoutError(f"Rigol timed out on {command}") from exc

    def waveform_block(self, size):
        try:
            return super().waveform_block(size)
        except TimeoutError as exc:
            raise TimeoutError(f"Rigol timed out on :WAV:DATA? ({size} requested bytes)") from exc


class BenchSupply(minimalmodbus.Instrument):
    def read_registers(self, registeraddress, number_of_registers, functioncode=3):
        for attempt in range(1, 4):
            try:
                return super().read_registers(registeraddress, number_of_registers, functioncode)
            except minimalmodbus.NoResponseError:
                if attempt == 3:
                    raise
                print(f"RD6006 missed read at register {registeraddress}; retrying.", flush=True)
                time.sleep(0.2)


def probe(command, *args, capture=False):
    return subprocess.run(["probe-rs", command, "--chip", "STM32C092GC", "--protocol", "swd",
                    "--speed", "100", *args], check=True, timeout=60, stdout=subprocess.PIPE if capture else None, text=True)


def wait_stopped(scope, timeout):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if scope.ask(":TRIG:STAT?").strip() == "STOP":
            return True
        time.sleep(0.1)
    return False


def acquire(scope, psu, args):
    supply = {"source": args.power}
    if psu is not None:
        supply.update(preflight(psu))
    print("Configuring Rigol CH2 over TCP.", flush=True)
    identity = configure(scope, scale=1, offset=-1, timebase=0.2, edge_level=0.8)
    args.out.mkdir(parents=True, exist_ok=True)
    contact, column = {
        "din": ("LED1 pin 1", "LED1_DIN_V"),
        "pa1": ("U1 pin 7 (PA1)", "U1_PA1_V"),
        "vdd": ("C18 pad 1 (+3.3 V), spring on C18 pad 2", "U1_VDD_V"),
    }[args.point]
    action = "RD6006 power starts" if psu is not None else "Flash starts using existing target power"
    print(f"Attach SWD. CH2 10x tip on {contact}, ground on board GND. "
          f"{action} in {args.delay} seconds. Ctrl-C cancels.", flush=True)
    time.sleep(args.delay)
    if psu is not None:
        preflight(psu)
    try:
        if psu is not None:
            psu.write_register(18, 1, functioncode=6)
            time.sleep(0.6)
            supply["before_flash"] = powered_readback(psu)
        if args.install_bootloader:
            probe("download", "--verify", str(IMAGE.with_name("pdcan-bootloader")))
        probe("download", "--verify", str(IMAGE))
        probe("reset")
        time.sleep(1.2)
        reply = probe("read", "b32", "0xe000ed08", "1", capture=True).stdout.strip()
        if int(reply.rsplit(":", 1)[-1].strip(), 16) != 0x08006000:
            raise RuntimeError(f"Application vector table not active after reset: {reply}")
        print("Arming CH2 for the PA1 level capture.", flush=True)
        scope.write(":SING")
        triggered = wait_stopped(scope, 6)
        if not triggered:
            scope.write(":TFOR")
            if not wait_stopped(scope, 5):
                raise TimeoutError("Rigol did not finish the forced acquisition.")
        if psu is not None:
            supply["after_capture"] = powered_readback(psu)
    finally:
        if psu is not None:
            disable(psu)

    print("Reading the frozen CH2 waveform.", flush=True)
    (origin, dt), values = read_record(scope, 2, POINTS)
    samples = values.tolist()
    stamp = datetime.now(timezone.utc)
    folder = args.out / f"pa1-levels-{stamp:%Y%m%dT%H%M%S.%fZ}"
    folder.mkdir(parents=True)
    with gzip.open(folder / "ch2.csv.gz", "wt", newline="") as stream:
        writer = csv.writer(stream)
        writer.writerow(["time_s", column])
        writer.writerows((origin + i*dt, value) for i, value in enumerate(samples))
    quartiles = quantiles(samples, n=4)
    # Hysteresis rejects small noise crossings without requiring a 3.3 V high.
    high = samples[0] >= 0.8
    rises = []
    for i, value in enumerate(samples):
        if not high and value >= 0.9:
            rises.append(i)
            high = True
        elif value <= 0.6:
            high = False
    periods = [(b-a)*dt for a, b in zip(rises, rises[1:])]
    report = dict(scope=identity, probe_point=contact, supply=supply, image=IMAGE.name, trigger="edge" if triggered else "forced",
                  sample_interval_s=dt, duration_s=len(samples)*dt, p25_V=quartiles[0],
                  p75_V=quartiles[2], rising_edges=len(rises),
                  median_period_s=median(periods) if periods else None)
    (folder / "summary.json").write_text(json.dumps(report, indent=2) + "\n")
    print(f"Saved {folder}\n25th/75th percentile: {quartiles[0]:.3f} / {quartiles[2]:.3f} V; "
          f"{len(rises)} rising edges; trigger: {report['trigger']}.")
    check_errors(scope)  # Preserve the acquired files even if this final query times out.


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--install-bootloader", action="store_true",
                        help="also flash and verify the project bootloader on this bring-up board")
    parser.add_argument("--point", choices=("din", "pa1", "vdd"), default="din", help="physical CH2 probe location")
    parser.add_argument("--delay", type=int, default=20, help="seconds to position the probe")
    parser.add_argument("--host", default=os.getenv("SCOPE_IP"))
    parser.add_argument("--power", choices=("programmer", "rd6006"), default="programmer",
                        help="programmer assumes target power is already present (default); rd6006 switches bench power")
    parser.add_argument("--port", default=os.getenv("RD6006_PORT"), help="serial device (default RD6006_PORT)")
    parser.add_argument("--out", type=Path, default=Path(os.environ.get("BENCH_CAPTURE_DIR", Path.home() / "bench-captures")).expanduser())
    args = parser.parse_args()
    if args.power == "rd6006" and not args.port:
        parser.error("Set RD6006_PORT in mise.local.toml or pass --port.")
    if not args.host or args.delay < 0:
        parser.error("Set SCOPE_IP or pass --host, and use a nonnegative delay.")
    subprocess.run(["cargo", "build", "--release", "--target", TARGET, "-p", "backplane-firmware",
                    "--features", "firmware-bin", "--bin", IMAGE.name], cwd=FIRMWARE, check=True)
    if args.install_bootloader:
        subprocess.run(["cargo", "build", "--release", "--target", TARGET, "-p", "pdcan-bootloader"],
                       cwd=FIRMWARE, check=True)
    signal.signal(signal.SIGTERM, terminate)
    psu = None
    try:
        if args.power == "rd6006":
            psu = BenchSupply(args.port, 1)
            psu.serial.baudrate = 115200
            psu.serial.timeout = 1.0
        print(f"Connecting to Rigol at {args.host}:5555.", flush=True)
        with socket.create_connection((args.host, 5555), timeout=10) as connection:
            scope = DiagnosticScope(connection)
            try:
                acquire(scope, psu, args)
            finally:
                scope.reader.close()
    finally:
        if psu is not None:
            psu.serial.close()


if __name__ == "__main__":
    main()
