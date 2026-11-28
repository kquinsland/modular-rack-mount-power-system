"""Best-effort, nonblocking updates for the local bench dashboard.

One UTF-8 JSON object per Unix datagram. Each observation contains v=1, source,
event, and event-specific fields. The scripts retain their own capture files.
"""

import json
import os
from pathlib import Path
import socket


_sender = None


def socket_path() -> Path:
    override = os.environ.get("PDCAN_BENCH_SOCKET")
    if override:
        return Path(override)
    runtime = os.environ.get("XDG_RUNTIME_DIR")
    if runtime:
        return Path(runtime) / "pdcan-bench" / "events.sock"
    return Path(f"/tmp/pdcan-bench-{os.getuid()}") / "events.sock"


def publish(source: str, event: str, **fields) -> None:
    """Drop the event if the viewer is offline or its receive queue is full."""
    global _sender
    try:
        if _sender is None:
            _sender = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM | socket.SOCK_NONBLOCK)
        payload = json.dumps({**fields, "v": 1, "source": source, "event": event},
                             separators=(",", ":"), allow_nan=False)
        _sender.sendto(payload.encode(), str(socket_path()))
    except (OSError, TypeError, ValueError):
        # No retries, output, or dashboard dependency in an instrument control loop.
        pass


def publish_power(source: str, voltage_V: float, current_A: float, **fields) -> None:
    """Voltage and current acquired together; watts are their product."""
    publish(source, "sample", voltage_V=voltage_V, current_A=current_A,
            power_W=voltage_V * current_A, **fields)
