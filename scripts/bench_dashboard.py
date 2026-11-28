# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Read-only local development dashboard. Run with mise run bench:dashboard."""

import argparse
import asyncio
import errno
import fcntl
import json
import math
import os
import signal
import socket
import stat
import sys
import threading
import time
import uuid
from collections import deque
from contextlib import contextmanager, suppress
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

from bench_events import socket_path


FIELDS = {"power_W", "voltage_V", "current_A", "temperature_C"}
HISTORY_S = 300
ASSETS = Path(__file__).with_suffix("")


class Feed:
    def __init__(self):
        self.lock = threading.Lock()
        self.session = uuid.uuid4().hex
        self.sequence = 0
        self.frames = deque(maxlen=2048)
        self.markers = deque(maxlen=128)
        self.series = {}
        self.can_status = "Starting monitor"

    def status(self, message):
        with self.lock:
            self.can_status = message

    def add(self, payload, *, can=False):
        if not isinstance(payload, dict):
            return
        if can:
            if type(payload.get("id")) != int or not isinstance(payload.get("data"), str):
                return
            decoded = payload.get("decoded")
            decoded = decoded if isinstance(decoded, dict) else {}
            source = decoded.get("source")
            readings = decoded.get("measurements")
            event = "sample"
        else:
            source, event = payload.get("source"), payload.get("event")
            if payload.get("v") != 1 or not isinstance(source, str) or not isinstance(event, str):
                return
            readings = payload

        with self.lock:
            self.sequence += 1
            seq, stamp = self.sequence, time.time()
            if can:
                self.frames.append((seq, stamp, payload))
            elif event != "sample":
                self.markers.append((seq, stamp, payload))
                return
            self._sample(source, readings, seq, stamp)
            if can and source == "MOD1 output" and "input_voltage_V" in decoded:
                self._sample("MOD1 input", {"voltage_V": decoded["input_voltage_V"]}, seq, stamp)

    def _sample(self, source, readings, seq, stamp):
        if not isinstance(readings, dict) or not isinstance(source, str) or not source:
            return
        for field in FIELDS.intersection(readings):
            value = readings[field]
            if type(value) not in (float, int) or abs(value) > 1e100 or not math.isfinite(value):
                continue
            key = source, field
            if key not in self.series:
                if len(self.series) >= 128:
                    # Reuse the least recently updated series slot.
                    del self.series[min(self.series, key=lambda k: self.series[k][-1][1])]
                self.series[key] = deque(maxlen=2 * HISTORY_S + 1)
            points = self.series[key]
            point = (seq, stamp, value)
            if points and int(stamp * 2) == int(points[-1][1] * 2):
                points[-1] = point
            else:
                points.append(point)

    def snapshot(self, after, session):
        cutoff = time.time() - HISTORY_S
        with self.lock:
            if session != self.session:
                after = 0
            series = []
            for (source, field), points in self.series.items():
                recent = [p for p in points if p[0] > after and p[1] >= cutoff]
                if recent:
                    series.append({"source": source, "field": field, "points": recent})
            return {
                "session": self.session, "cursor": self.sequence, "now": time.time(),
                "status": self.can_status, "series": series,
                "frames": [f for f in self.frames if f[0] > after],
                "markers": [m for m in self.markers if m[0] > after and m[1] >= cutoff],
            }


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        url = urlsplit(self.path)
        static = {"/": ("index.html", "text/html"), "/app.js": ("app.js", "text/javascript"),
                  "/style.css": ("style.css", "text/css")}
        if url.path in static:
            name, mime = static[url.path]
            body = (ASSETS / name).read_bytes()
        elif url.path == "/api/live":
            query = parse_qs(url.query)
            try:
                after = int(query.get("after", ["0"])[0])
            except ValueError:
                self.send_error(400)
                return
            result = self.server.feed.snapshot(after, query.get("session", [""])[0])
            body = json.dumps(result, separators=(",", ":"), allow_nan=False).encode()
            mime = "application/json"
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", mime + "; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        with suppress(BrokenPipeError, ConnectionResetError):
            self.wfile.write(body)

    def log_message(self, *_args):
        pass


@contextmanager
def listener(path):
    path.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
    with path.with_name(path.name + ".lock").open("a") as lock, socket.socket(
        socket.AF_UNIX, socket.SOCK_DGRAM
    ) as sock:
        # The file remains between runs. The kernel releases the lock on exit.
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as exc:
            raise RuntimeError(f"Dashboard already listening at {path}") from exc
        if path.is_symlink() or path.exists():
            if not stat.S_ISSOCK(path.lstat().st_mode):
                raise RuntimeError(f"Occupied socket path: {path}")
            with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as probe:
                try:
                    probe.connect(str(path))
                except OSError as exc:
                    if exc.errno != errno.ECONNREFUSED:
                        raise
                else:
                    raise RuntimeError(f"Socket in use: {path}")
            path.unlink()
        sock.bind(str(path))
        inode = path.lstat().st_ino
        try:
            path.chmod(0o600)
            sock.setblocking(False)
            yield sock
        finally:
            if path.exists() and path.lstat().st_ino == inode:
                path.unlink()


def parse(data):
    def invalid(value):
        raise ValueError(value)
    try:
        def finite_float(text):
            value = float(text)
            if not math.isfinite(value):
                raise ValueError(text)
            return value

        return json.loads(data, parse_constant=invalid, parse_float=finite_float)
    except (ValueError, UnicodeDecodeError, RecursionError):
        return None


async def instruments(sock, feed):
    loop = asyncio.get_running_loop()
    while True:
        data = await loop.sock_recv(sock, 16385)
        if len(data) <= 16384:
            feed.add(parse(data))
        # Yield even when the receive queue remains full.
        await asyncio.sleep(0)


async def monitor(interface, feed):
    while True:
        try:
            proc = await asyncio.create_subprocess_exec(
                "pdcan", "-i", interface, "monitor", "--format", "jsonl",
                stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
            )
        except OSError as exc:
            feed.status(f"{interface} offline · {exc.strerror}")
        else:
            last_error = ""

            async def errors():
                nonlocal last_error
                async for line in proc.stderr:
                    last_error = line.decode(errors="replace").strip()[:240]

            drain = asyncio.create_task(errors())
            try:
                feed.status(f"Listening on {interface}")
                async for line in proc.stdout:
                    feed.add(parse(line), can=True)
                await proc.wait()
                await drain
            finally:
                if proc.returncode is None:
                    with suppress(ProcessLookupError):
                        proc.terminate()
                    try:
                        await asyncio.wait_for(proc.wait(), 2)
                    except TimeoutError:
                        with suppress(ProcessLookupError):
                            proc.kill()
                        await proc.wait()
                drain.cancel()
                await asyncio.gather(drain, return_exceptions=True)
            feed.status(f"{interface} offline · {last_error or f'pdcan exited {proc.returncode}'}")
        await asyncio.sleep(3)


async def serve(args):
    feed = Feed()
    with listener(args.socket) as sock, ThreadingHTTPServer(("127.0.0.1", args.port), Handler) as http:
        http.feed = feed
        stop = asyncio.Event()
        loop = asyncio.get_running_loop()
        for sig in (signal.SIGTERM, signal.SIGINT):
            loop.add_signal_handler(sig, stop.set)
        thread = threading.Thread(target=http.serve_forever, daemon=True)
        thread.start()
        print(f"Bench dashboard http://127.0.0.1:{http.server_port}/\nInstrument socket {args.socket}", flush=True)
        tasks = [asyncio.create_task(instruments(sock, feed)), asyncio.create_task(monitor(args.interface, feed)),
                 asyncio.create_task(stop.wait())]
        try:
            done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
            for task in done:
                task.result()
        finally:
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
            http.shutdown()
            thread.join()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=8765)
    parser.add_argument("--interface", default=os.environ.get("CAN_INTERFACE", "can0"))
    parser.add_argument("--socket", type=Path, default=socket_path())
    try:
        asyncio.run(serve(parser.parse_args()))
    except (OSError, RuntimeError) as exc:
        sys.exit(str(exc))
