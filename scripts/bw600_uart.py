"""BW600 Tuya UART control and status. CC setpoint units are 10 mA.

UART framing, checksum, and commands 0x06 (write) and 0x07 (status):
https://developer.tuya.com/en/docs/iot/mcu-protocol?id=K9hrdpyujeotg

BW600 data point definitions (104 load switch, 108 mode, 109 setpoint):
https://github.com/sq6emm/bw600/blob/06231cf556f31e97fdc7691ffaab0c90a9fb790c/bw600/tuya.py
"""
import time

from bench_events import publish

# Tuya report units converted to the dashboard's SI fields.
MEASUREMENT_FIELDS = {
    101: ("voltage_V", 100),
    102: ("current_A", 1000),
    103: ("power_W", 100),
    114: ("temperature_C", 10),
}


class BW600:
    def __init__(self, port, log):
        self.port = port
        self.log = log
        self.buffer = bytearray()
        self.fields = {}

    def poll(self):
        """Return fresh reports in wire order, including repeated data points."""
        reports = []
        data = self.port.read(self.port.in_waiting)
        self.log.write(data)
        self.buffer.extend(data)
        while len(self.buffer) >= 7:
            pos = self.buffer.find(b"\x55\xaa")
            if pos < 0:
                self.buffer[:] = self.buffer[-1:]
                break
            del self.buffer[:pos]
            if len(self.buffer) < 7:
                break
            size = int.from_bytes(self.buffer[4:6], "big")
            if size > 512:
                del self.buffer[0]
                continue
            end = size + 7
            if len(self.buffer) < end:
                break
            packet = self.buffer[:end]
            if sum(packet[:-1]) & 255 != packet[-1]:
                del self.buffer[0]
                continue
            del self.buffer[:end]
            if packet[3] == 7 and size >= 5 and int.from_bytes(packet[8:10], "big") == size-4:
                value = int.from_bytes(packet[10:-1], "big")
                self.fields[packet[6]] = value
                reports.append((packet[6], value))
        # Only fresh fields go in a sample. Poll can drain multiple UART reports.
        sample = {}
        for dp, value in reports:
            if dp in MEASUREMENT_FIELDS:
                name, divisor = MEASUREMENT_FIELDS[dp]
                sample[name] = value / divisor
        if sample:
            publish("bw600", "sample", **sample)
        return reports

    def wait_for(self, expected):
        deadline = time.monotonic() + 3
        while time.monotonic() < deadline:
            self.poll()
            if all(self.fields.get(k) == v for k, v in expected.items()):
                return
            time.sleep(.02)
        raise RuntimeError(f"BW600 did not confirm {expected}; last fields {self.fields}")

    def request_switch(self, on):
        """Send a load-switch command without consuming its acknowledgement."""
        self.fields.pop(104, None)
        command = bytes.fromhex("55 aa 00 06 00 05 68 01 00 01") + bytes([on])
        self.port.write(command + bytes([sum(command) & 255]))
        publish("bw600", "load_command", enabled=bool(on))

    def switch(self, on):
        self.poll()
        self.request_switch(on)
        self.wait_for({104: int(on)})
