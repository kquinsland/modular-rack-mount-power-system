import json
import os
from pathlib import Path
import socket
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from scripts.bench_events import publish, publish_power, socket_path


class BenchEventsTests(unittest.TestCase):
    def test_dashboard_can_be_absent_restarted_or_full(self):
        with TemporaryDirectory() as directory, patch.dict(os.environ, {"XDG_RUNTIME_DIR": directory}):
            os.environ.pop("PDCAN_BENCH_SOCKET", None)
            path = Path(directory, "pdcan-bench", "events.sock")
            self.assertEqual(socket_path(), path)
            publish_power("rd6006", 24, 1.5)
            path.parent.mkdir()
            for _ in range(2):
                with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as receiver:
                    receiver.bind(str(path))
                    receiver.settimeout(1)
                    publish_power("rd6006", 24, 1.5)
                    self.assertEqual(json.loads(receiver.recv(1024)), {
                        "v": 1, "source": "rd6006", "event": "sample",
                        "power_W": 36, "voltage_V": 24, "current_A": 1.5})
                    # Exceed the local queue capacity without a consuming reader.
                    for i in range(1000):
                        publish("test", "load_command", enabled=True, sequence=i)
                path.unlink()

    def test_invalid_value_leaves_control_loop_running(self):
        with TemporaryDirectory() as directory, patch.dict(os.environ, {
            "PDCAN_BENCH_SOCKET": str(Path(directory, "dashboard.sock"))
        }):
            with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as receiver:
                receiver.bind(str(socket_path()))
                receiver.setblocking(False)
                publish("sensor", "sample", current_A=float("nan"))
                with self.assertRaises(BlockingIOError):
                    receiver.recv(1024)
