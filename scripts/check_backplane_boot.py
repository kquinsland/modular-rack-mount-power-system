"""Flash once with --flash. After a cold start, run without arguments to read over SWD."""

import argparse
import re
import subprocess
import time
from pathlib import Path

FIRMWARE = Path(__file__).resolve().parents[1] / "firmware"
TARGET = "thumbv6m-none-eabi"
BIN = "boot-sensor-test"
FLAGS = ["--chip", "STM32C092GC", "--protocol", "swd", "--speed", "100"]


def run(*args, capture=False):
    return subprocess.run(args, cwd=FIRMWARE, check=True, text=True,
                          stdout=subprocess.PIPE if capture else None, timeout=120).stdout


def sample(address, source_id):
    for _ in range(3):
        reply = run("probe-rs", "read", *FLAGS, "b32", hex(address), "13", capture=True)
        words = [int(w, 16) for line in reply.splitlines() if ":" in line
                 for w in line.split(":", 1)[1].split()]
        if len(words) != 13:
            raise RuntimeError(f"Unexpected SWD read: {reply}")
        seq, magic, build, flags, uptime, status, manufacturer, temp, streak, low, high, bus_mv, end = words
        if magic != 0x424f4f54 or build != source_id:
            raise RuntimeError("Expected diagnostic image is not reporting. Check power and bootloader.")
        if seq == end and not seq % 2:
            def degrees(word):
                return (word if word < 2**31 else word - 2**32) / 100

            causes = [label for bit, label in enumerate(
                ["option", "pin", "power/BOR", "software", "IWDG", "WWDG", "low-power"], 25)
                      if flags & (1 << bit)]
            print(f"source={build:08x} uptime={uptime}s reset_flags={flags:08x} "
                  f"({', '.join(causes) or 'none'}) TI_ID={manufacturer:04x} "
                  f"INA237={['OK', 'register read failed', 'unexpected ID', 'measurement failed', 'configure failed', 'config mismatch'][status]}"
                  + (f" die={degrees(temp):.2f} °C streak={streak} range={degrees(low):.2f}..{degrees(high):.2f} °C bus={bus_mv} mV" if status == 0 else ""), flush=True)
            return uptime, status, flags, streak, degrees(low), degrees(high)
        time.sleep(0.05)
    raise RuntimeError("Status changed during all SWD reads. Retry the read-only check.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--cold", action="store_true", help="require the power/BOR flag after an operator power cycle")
    mode.add_argument("--flash", action="store_true", help="download, verify, and reset the diagnostic")
    parser.add_argument("--exercise", action="store_true", help="check 60 production-driver samples, then trigger one watchdog reset")
    args = parser.parse_args()
    image = FIRMWARE / "target" / TARGET / "release" / BIN
    if args.flash:
        run("cargo", "build", "--locked", "--release", "--target", TARGET, "-p", "backplane-firmware",
            "--features", "firmware-bin,embassy-stm32/unstable-pac", "--bin", BIN)
        run("probe-rs", "download", *FLAGS, "--verify", str(image))
        run("probe-rs", "reset", *FLAGS)
        time.sleep(2)
    symbols = run("nm", "-C", str(image), capture=True)
    match = re.search(r"^([0-9a-fA-F]+) \w boot_sensor_test::BOOT_SENSOR_STATUS$", symbols, re.M)
    if not match:
        raise RuntimeError("Missing diagnostic status symbol in ELF.")
    address = int(match[1], 16)
    source_id = 0x811c9dc5
    for byte in (FIRMWARE / "backplane/src/boot_sensor_test.rs").read_bytes():
        source_id = ((source_id ^ byte) * 0x01000193) & 0xffffffff
    start, _, initial_flags, *_ = sample(address, source_id)
    time.sleep(2)
    end, status, flags, *_ = sample(address, source_id)
    if end <= start:
        raise SystemExit("Uptime did not advance across reads.")
    if flags != initial_flags:
        raise SystemExit("Reset flags changed between samples.")
    if args.cold and not flags & (1 << 27):
        raise SystemExit("Power/BOR reset flag absent. Cold boot is unconfirmed.")
    if status:
        raise SystemExit("Uptime advanced; INA237 check is pending.")

    if args.exercise:
        # Allow enough time for 60 new production-driver reads since this invocation.
        _, _, _, baseline, *_ = sample(address, source_id)
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            time.sleep(3)
            before, status, current_flags, streak, low, high = sample(address, source_id)
            if status or current_flags != flags or streak < baseline:
                raise SystemExit("Sensor error or restart during the sampling window.")
            if streak >= baseline + 60:
                break
        else:
            raise SystemExit("Did not observe 60 consecutive new samples.")
        if not (10 <= low <= high <= 35):
            raise SystemExit("Temperature outside the 10–35 °C ambient bench window.")
        print("60 consecutive production-driver samples passed.", flush=True)
        request = re.search(r"^([0-9a-fA-F]+) \w boot_sensor_test::WATCHDOG_REQUEST$", symbols, re.M)
        if not request:
            raise RuntimeError("Missing watchdog request symbol in ELF.")
        run("probe-rs", "write", *FLAGS, "b32", "0x" + request[1], "0x57444721")
        time.sleep(4)
        fresh, status, cause, count, *_ = sample(address, source_id)
        if status or not cause & (1 << 29) or fresh >= before or fresh > 5:
            raise SystemExit("Fresh watchdog reset and sensor recovery not confirmed.")
        time.sleep(5)
        later, status, later_flags, later_count, *_ = sample(address, source_id)
        if status or later_flags != cause or later < fresh + 4 or later_count <= count:
            raise SystemExit("Sustained sampling after watchdog reset not confirmed.")
        print("One-shot IWDG reset and resumed sampling passed.")


if __name__ == "__main__":
    main()
