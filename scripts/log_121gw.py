# /// script
# requires-python = ">=3.10"
# dependencies = ["bleak>=1,<4"]
# ///
"""Log the 121GW main display on the high-current DC A input to a fresh CSV.

Enable BT on the meter (long press 1ms PEAK), then:
    mise exec -- uv run scripts/log_121gw.py --scan
    mise exec -- uv run scripts/log_121gw.py --address AA:BB:CC:DD:EE:FF --seconds 60

Host monotonic_s shares the clock used in compare_carrier_telemetry.py.
Times reflect reception of a complete frame. Only ordinary live DC A samples
get a current_A value. Other display states retain their flags and raw packet.

Meter packet and display format:
https://github.com/EEVblog/EEVblog-121GW/blob/master/App%20112GW/App_112GW/Controls/Multimeter/Packet121GW.cs
https://github.com/sigrokproject/libsigrok/blob/master/src/dmm/eev121gw.c
BLE characteristic and observed fragmented notifications:
https://github.com/tjhowse/121gw-esphome/blob/main/config.yaml
"""
import argparse
import asyncio
import csv
from datetime import datetime, timezone
from functools import reduce
from operator import xor
import os
from pathlib import Path
import sys
import time

CHARACTERISTIC = "e7add780-b042-4876-aae1-112855353cc1"
SERVICE = "0bd51666-e7cb-469b-8e4d-2742f1ba77cc"
DECIMAL_PLACES = (5, 4, 3)  # 500 mA, 5 A and 10 A display ranges, in amperes


def frames(buffer, chunk):
    """Reassemble notifications, discarding noise until the next valid frame."""
    buffer.extend(chunk)
    while buffer:
        offset = buffer.find(b"\xf2")
        if offset < 0:
            buffer.clear()
            return
        del buffer[:offset]
        if len(buffer) < 19:
            return
        packet = bytes(buffer[:19])
        if reduce(xor, packet):
            del buffer[0]
            continue
        del buffer[:19]
        yield packet


def reading(packet, dc_mv=False):
    decimals = (3, 2) if dc_mv else DECIMAL_PLACES
    mode = packet[5] & 0x1f
    index = packet[6] & 0x0f
    status = []
    if mode != (3 if dc_mv else 21):
        status.append("select DC mV" if dc_mv else "select DC A")
    if index >= len(decimals):
        status.append("unsupported range")
    if packet[6] & 0x80:
        status.append("overload")
    if packet[15] & 0x10:
        status.append("AC component")
    if packet[15] & 0x20:
        status.append("peak")
    if packet[16] & 0x10:
        status.append("relative")
    if packet[16] & 7:
        status.append("min/max/avg")
    if packet[17] & 0x0c:
        status.append("hold")
    if packet[17] & 0x30:
        status.append("memory")
    if status:
        return mode, index, "+".join(status), ""
    counts = ((packet[5] >> 6) << 16) | int.from_bytes(packet[7:9], "big")
    if packet[6] & 0x40:
        counts = -counts
    places = decimals[index]
    return mode, index, "ok", f"{counts / 10 ** places:.{places}f}"


async def capture(args):
    from bleak import BleakClient, BleakScanner
    if __package__:
        from .bench_events import publish
    else:
        from bench_events import publish

    results = await BleakScanner.discover(timeout=6, return_adv=True)
    meters = [device for device, adv in results.values()
              if "121gw" in (adv.local_name or device.name or "").lower()
              or SERVICE in adv.service_uuids]
    if args.scan:
        for meter in meters:
            print(meter.address, meter.name)
        if not meters:
            raise RuntimeError("No advertising 121GW found. Enable BT and disconnect any other logger.")
        return
    if args.address:
        meters = [device for device, _ in results.values()
                  if device.address.lower() == args.address.lower()]
    if len(meters) != 1:
        raise RuntimeError(f"Found {len(meters)} matching meters. Enable BT, use --scan and select --address.")
    meter = meters[0]
    events = asyncio.Queue()

    def receive(_, chunk):
        events.put_nowait((time.monotonic(), datetime.now(timezone.utc), bytes(chunk)))

    def disconnected(_):
        events.put_nowait(None)

    async with BleakClient(meter, disconnected_callback=disconnected) as client:
        stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S.%fZ")
        output = args.output or Path(os.environ.get("BENCH_CAPTURE_DIR", Path.home() / "bench-captures")).expanduser() / f"121gw-{stamp}.csv"
        output.parent.mkdir(parents=True, exist_ok=True)
        with output.open("x", newline="") as stream:
            writer = csv.writer(stream)
            writer.writerow(("utc", "monotonic_s", "address", "mode", "range", "status", "voltage_mV" if args.dc_mv else "current_A", "packet_hex"))
            await client.start_notify(CHARACTERISTIC, receive)
            print(f"Listening to {meter.address}, writing {output}", file=sys.stderr)
            started = last_frame = time.monotonic()
            end = started + args.seconds if args.seconds else float("inf")
            buffer = bytearray()
            valid = 0
            last_status = None
            while time.monotonic() < end:
                until = min(end, last_frame + 8)
                try:
                    event = await asyncio.wait_for(events.get(), max(0, until - time.monotonic()))
                except asyncio.TimeoutError:
                    if until < end:
                        raise RuntimeError("No valid 121GW frame for 8 seconds.")
                    break
                if event is None:
                    raise RuntimeError("Meter disconnected during capture.")
                mono, utc, chunk = event
                for packet in frames(buffer, chunk):
                    last_frame = mono
                    mode, index, status, value = reading(packet, args.dc_mv)
                    writer.writerow((utc.isoformat(), f"{mono:.9f}", meter.address, mode, index,
                                     status, value, packet.hex()))
                    stream.flush()
                    valid += status == "ok"
                    if status == "ok":
                        field = {"voltage_V": float(value) / 1000} if args.dc_mv else {"current_A": float(value)}
                        publish("121gw", "sample", mode="DC mV" if args.dc_mv else "DC A",
                                location=args.location, **field)
                    elif last_status != status:
                        publish("121gw", "meter_status", status=status)
                    if last_status != status:
                        print(f"121GW: {status} {value}", file=sys.stderr)
                        last_status = status
            if valid == 0:
                raise RuntimeError("No live samples in the requested mode. Check the meter's mode and range.")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--dc-mv", action="store_true", help="record DC millivolts instead of amperes")
    parser.add_argument("--location", help="probe location to identify in the dashboard")
    parser.add_argument("--scan", action="store_true", help="list nearby advertising 121GW meters")
    parser.add_argument("--address", help="select a meter by its BLE address")
    parser.add_argument("--seconds", type=int, help="capture duration after subscription (default: until Ctrl-C)")
    parser.add_argument("--output", type=Path, help="new CSV path (default: 121gw-<UTC>.csv under BENCH_CAPTURE_DIR or ~/bench-captures)")
    args = parser.parse_args()
    if args.seconds is not None and args.seconds <= 0:
        parser.error("--seconds must be positive")
    try:
        asyncio.run(capture(args))
    except KeyboardInterrupt:
        pass
    except (RuntimeError, OSError) as exc:
        parser.exit(1, f"{exc}\n")


if __name__ == "__main__":
    main()
