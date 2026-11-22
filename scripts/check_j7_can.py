"""Check the backplane j7-can-test responder on a 500 kbit/s Classical CAN bus."""
import argparse
import secrets
import socket
import struct
import time
from pathlib import Path

FRAME = struct.Struct("=IB3x8s")
REQUEST = 0x671
REPLY = 0x672
SOURCE = Path(__file__).resolve().parents[1] / "firmware/backplane/src/j7_can_test.rs"


def query(bus, opcode):
    token = bytes([opcode]) + secrets.token_bytes(3)
    bus.send(FRAME.pack(REQUEST, len(token), token))
    deadline = time.monotonic() + 1
    while (remaining := deadline - time.monotonic()) > 0:
        bus.settimeout(remaining)
        try:
            frame_id, length, data = FRAME.unpack(bus.recv(FRAME.size))
        except TimeoutError:
            break
        if frame_id == REPLY and length == 8 and data[:4] == token:
            return int.from_bytes(data[4:], "little")
    raise SystemExit(f"No matching reply on 0x{REPLY:x} for request {token.hex()}.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("interface", nargs="?", default="can0")
    args = parser.parse_args()
    expected = 0x811c9dc5
    for byte in SOURCE.read_bytes():
        expected = ((expected ^ byte) * 0x01000193) & 0xffffffff
    with socket.socket(socket.AF_CAN, socket.SOCK_RAW, socket.CAN_RAW) as bus:
        bus.setsockopt(socket.SOL_CAN_RAW, socket.CAN_RAW_FILTER,
                       struct.pack("=II", REPLY, socket.CAN_EFF_FLAG | socket.CAN_RTR_FLAG | socket.CAN_SFF_MASK))
        bus.bind((args.interface,))
        build = query(bus, 0)
        if build != expected:
            raise SystemExit(f"Expected source ID {expected:08x}, received {build:08x}.")
        if query(bus, 2):
            raise SystemExit("Board reported CAN errors before the sequence.")
        times = []
        for _ in range(64):
            times.append(query(bus, 1))
            time.sleep(0.02)
        if any(a >= b for a, b in zip(times, times[1:])):
            raise SystemExit("Board uptime failed to advance.")
        errors = query(bus, 2)
        print(f"source={build:08x} 64/64 uptime replies, "
              f"{times[0]}..{times[-1]} ms, TEC={errors & 255} REC={(errors >> 8) & 255}")
        if errors:
            raise SystemExit("Board reported CAN errors after the sequence.")


if __name__ == "__main__":
    main()
