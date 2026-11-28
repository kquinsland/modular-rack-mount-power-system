# /// script
# requires-python = ">=3.10"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Acceptance tests for an already-installed carrier built with diag-recovery-test.
No flash operation. Each case cold-starts with the BW600 off and a confirmed 20 V contract.
Fixtures and evidence limits: scripts/README.md, Carrier recovery acceptance.
"""

import argparse
import csv
import json
import math
import os
import re
import signal
import socket
import statistics
import struct
import subprocess
import time
from datetime import datetime, timezone
from pathlib import Path

from check_mod1_irq import Recorder, OFFER, first_extra_offer
from check_mod1_port_recovery import packet_evidence
from qualify_bw600_pulse import powered_bench, require, scope_save, terminate


def offers(text):
    """Pair each decoded source offer with its own (possibly wrapped) raw packet."""
    result = []
    for match in OFFER.finditer(text):
        raw_start = text.rfind("RAW[", 0, match.start())
        require(raw_start >= 0, "Missing raw PDO evidence")
        window = text[text.rfind("\n", 0, raw_start) + 1 : match.end()]
        result.append((float(match[1]), first_extra_offer(window) is None))
    return result


def first_attach_offer(text):
    """A later advertisement cannot establish what the sink saw on attachment."""
    marker = "** CONNECT **"
    if marker not in text:
        return "missing"
    after = text.split(marker, 1)[1]
    after = after.split("** DISCONNECT", 1)[0]
    first = re.search(r"^.*?SOP0: (.*)$", after, re.M)
    if not first or "Data(SourceCapabilities)" not in first[1] or "(ID=0," not in first[1]:
        return "missing"
    return "within-policy" if offers(after)[0][1] else "out-of-policy"


def force_bank_capture(scope):
    scope.write(":RUN;:TRIG:SWE AUTO;:TIM:SCAL 0.5;:TIM:OFFS 0")
    time.sleep(1)
    scope.write(":TRIG:SWE NORM;:TRIG:EDGE:LEV 27;:SING")
    for _ in range(100):
        if scope.ask(":TRIG:STAT?").strip() == "WAIT":
            break
        time.sleep(0.1)
    else:
        raise RuntimeError("Scope did not arm")
    scope.write(":TFOR")
    return time.monotonic()


def summarize_rail(rows, column, floor):
    times = [float(row["trigger_relative_s"]) for row in rows]
    values = [float(row[column]) for row in rows]
    require(all(math.isfinite(v) for v in values), f"Invalid samples on {column}")
    i = min(range(len(values)), key=values.__getitem__)
    return dict(min_V=values[i], min_at_s=times[i], median_V=statistics.median(values),
                below_before=sum(v < floor and t < 0 for t, v in zip(times, values)),
                below_after=sum(v < floor and t >= 0 for t, v in zip(times, values)))


class Acceptance(Recorder):
    def window(self, pos):
        return self.pd.read_bytes()[pos:].decode()

    def voltage(self):
        return int(self.adc.read_bytes().splitlines()[-2].split(b",")[3]) / 1e6

    def five(self):
        pos = self.pd.stat().st_size
        self.call("diag", "fixed-5v")
        self.wait(5)
        text = self.window(pos)
        contract = packet_evidence(text)["fixed_5v_contract"]
        vbus = self.voltage()
        options = self.reg("read", 0x124)
        self.event("five_volt_precondition", contract=contract, vbus_V=vbus,
                   options=options, offers=offers(text))
        require(contract and 4.75 <= vbus <= 5.25 and options == [0],
                f"Missing confirmed 5 V starting policy (contract={contract}, "
                f"VBUS={vbus:.3f} V, options={options})")

    def stable(self):
        pos = self.pd.stat().st_size
        self.wait(5)
        exchange = self.window(pos)
        self.event(
            "settled_observation", offers=offers(exchange), vbus_V=self.voltage()
        )
        return not OFFER.search(exchange) and 4.75 <= self.voltage() <= 5.25

    def preserve(self):
        self.five()
        self.link_offset = self.pd.stat().st_size
        print("Disconnect the trigger downstream of KM003C.", flush=True)
        self.await_link(False)
        print("Reconnect the trigger; leave the BW600 off.", flush=True)
        trace = self.await_link(True)
        self.wait(1)
        self.event("reattach", offers=offers(trace), vbus_V=self.voltage())
        first = first_attach_offer(trace)
        attached_ok = (
            first == "within-policy" and packet_evidence(trace)["fixed_5v_contract"]
            and first_extra_offer(trace) is None
        )
        pos = self.pd.stat().st_size
        self.call("diag", "on")
        self.wait(2)
        quiet = self.stable()
        post_on = self.window(pos)
        options = self.reg("read", 0x124)[0]
        initial_offers = offers(trace)
        followup_ok = False
        if not attached_ok and first_extra_offer(trace) is None:
            # Re-advertise unchanged registers only after the unassisted observations.
            fresh = self.pd.stat().st_size
            self.reg("write", 0xa7, 10)
            self.wait(5)
            followup = self.window(fresh)
            followup_ok = (packet_evidence(followup)["fixed_5v_contract"]
                           and first_extra_offer(followup) is None
                           and 4.75 <= self.voltage() <= 5.25)
            self.event("followup_advertisement", offers=offers(followup), confirmed=followup_ok)
        return dict(
            passed=attached_ok and quiet and first_extra_offer(post_on) is None and options == 0,
            first_attach_offer=first, reattach_5v=attached_ok, initial_offers=initial_offers,
            repeated_on_options=options, quiet=quiet, followup_5v=followup_ok,
        )

    def await_link(self, attached):
        # Take the offset before prompting (the operator may act immediately).
        pos = self.link_offset
        deadline = time.monotonic() + 120
        marker = "** CONNECT" if attached else "** DISCONNECT"
        while marker not in self.window(pos):
            require(time.monotonic() < deadline, "Missing physical link transition")
            self.wait(0.1)
        self.wait(5)
        if not attached:
            require(self.voltage() < 1, "Detach did not discharge VBUS")
        self.link_offset = self.pd.stat().st_size
        return self.window(pos)

    def module(self):
        self.five()
        self.wait(2)
        adc_pos = self.adc.stat().st_size
        pos = self.pd.stat().st_size
        lo, _, reply = self.exchange(128, 0, 16)
        require(reply[10:12] == bytes([0, 1]), "Module restart injection failed")
        seen_by = {}
        while time.monotonic() - lo < 12:
            self.wait(0.1)
            for stamp, _ in offers(self.window(pos)):
                seen_by.setdefault(stamp, time.monotonic() - lo)
        # Drop partial boundary rows. The 50 Hz ADC is independent of PD decode.
        adc_rows = self.adc.read_bytes()[adc_pos:].splitlines()[1:-1]
        require(adc_rows, "No ADC witness across restart")
        vmin = min(int(row.split(b",")[3]) / 1e6 for row in adc_rows)
        trace = self.window(pos)
        observed = offers(trace)
        _, _, timing = self.exchange(132, 0, 48)
        start, detected = struct.unpack_from("<QQ", timing, 16)
        require(
            start > 0 and (detected == 0 or detected >= start), "Invalid fault timing"
        )
        regs = {hex(r): self.reg("read", r)[0] for r in (0x11, 0x28, 0x124)}
        rearmed = bool(regs["0x11"] & 128) and (regs["0x28"] & 7) == 7
        bad = next((t for t, ok in observed if not ok), None)
        corrected = next(
            (t for t, ok in observed if ok and (bad is None or t > bad)), None
        )
        policy_ok = bool(
            observed
            and observed[-1][1]
            and packet_evidence(trace)["fixed_5v_contract"]
            and regs["0x124"] == 0
            and 4.75 <= self.voltage() <= 5.25
        )
        first = first_attach_offer(trace)
        return dict(
            passed=policy_ok and first == "within-policy" and bad is None
            and rearmed and detected != 0 and vmin < 1,
            first_attach_offer=first,
            min_restart_vbus_V=vmin,
            correct_offer_seen_by_ms=seen_by[corrected] * 1000
            if corrected in seen_by
            else None,
            registers=regs,
            host_injection_s=lo,
            detection_ms=(detected - start) / 1000 if detected else None,
            offers_wire_s=observed,
            first_offer_within_policy=observed[0][1] if observed else None,
            first_out_of_policy_wire_s=bad,
            first_correct_wire_s=corrected,
            correction_after_bad_ms=(corrected - bad) * 1000
            if corrected and bad
            else None,
            recovered=policy_ok,
            irq_rearmed=rearmed,
            vbus_V=self.voltage(),
        )

    def idle(self, scope, folder):
        # Match the bank case preamble and timebase. Send only read-only requests
        # during the control capture; the module is already at the agreed 20 V.
        require([self.reg("read", r)[0] for r in (0x24, 0x124)] == [0, 8],
                "Expected the same starting profile as the reset capture")
        before, _, old = self.exchange(131, 0, 48)
        trigger = force_bank_capture(scope)
        time.sleep(4)
        _, after, fresh = self.exchange(131, 0, 48)
        elapsed = (struct.unpack_from("<Q", fresh, 20)[0] - struct.unpack_from("<Q", old, 20)[0]) / 1e6
        require(abs(elapsed - (after - before)) < 0.25, "MCU uptime discontinuity")
        require(scope.ask(":TRIG:STAT?").strip() == "STOP", "Idle waveform not frozen")
        path = folder / "idle-waveform.csv"
        scope_save(scope, path)
        with path.open() as f:
            rows = list(csv.DictReader(f))
        require(rows and float(rows[0]["trigger_relative_s"]) <= -2.9
                and float(rows[-1]["trigger_relative_s"]) >= 2.9,
                "Expected six seconds centered on the forced trigger")
        vin = summarize_rail(rows, "tp20_V", 22)
        vbus = summarize_rail(rows, "protected_vbus_V", 19)
        require(22 <= vin["median_V"] <= 26 and 19 <= vbus["median_V"] <= 21,
                "Check CH1 TP20 and CH2 USB VBUS levels")
        self.poll()
        return dict(passed=vin["min_V"] >= 22 and vbus["min_V"] >= 19,
                    uptime_delta_s=elapsed, trigger_monotonic_s=trigger,
                    samples=len(rows), tp20=vin, vbus=vbus)

    def verify_first_bank_write(self):
        # The BW600 is off. Reduce the advertised voltage mask and verify that
        # only the extended alias changed, then restore the original mask.
        before = [self.reg("read", reg)[0] for reg in (0x24, 0x124)]
        require(before == [0, 8], "Unexpected bank witnesses before protected write")
        try:
            self.reg("write", 0x124, 1)
            after = [self.reg("read", reg)[0] for reg in (0x24, 0x124)]
            _, _, snapshot = self.exchange(131, 0, 48)
            witnesses = list(struct.unpack_from("<HHH", snapshot, 39))
            require(after == [0, 1] and witnesses == [0, 8, 0x124],
                    f"Protected write verification failed: {after}, {witnesses}")
        except Exception:
            # A failed witness leaves the selected bank uncertain. Drop MOD1
            # power before trying another register transaction.
            self.call("diag", "off")
            raise
        self.reg("write", 0x124, 8)
        restored = [self.reg("read", reg)[0] for reg in (0x24, 0x124)]
        require(restored == before, "Extended voltage mask restoration failed")
        return dict(after=after, witnesses=witnesses, restored=restored)

    def bank(self, scope, folder):
        signature = [self.reg("read", r)[0] for r in (0x24, 0x124)]
        require(
            signature == [0, 8], "Expected distinct base and extended witnesses at 20 V"
        )
        _, _, old = self.exchange(131, 0, 48)
        time.sleep(0.1)
        trigger = force_bank_capture(scope)
        sent, acked, reply = self.exchange(129, 0, 16)
        require(
            reply[10:13] == bytes([0, 1, 8]),
            "Missing retained-bank injection acknowledgement",
        )
        time.sleep(2)
        _, _, fresh = self.exchange(131, 0, 48)
        uptime = struct.unpack_from("<Q", fresh, 20)[0]
        require(
            fresh[45] == 1 and uptime < struct.unpack_from("<Q", old, 20)[0],
            "MCU restart unconfirmed",
        )
        # Snapshot before host register reads, which could otherwise supply the witnesses.
        base, ext, write = struct.unpack_from("<HHH", fresh, 39)
        try:
            current = [self.reg("read", r)[0] for r in (0x24, 0x124)]
        except subprocess.CalledProcessError as error:
            self.event("host_read_failed", exit_status=error.returncode)
            current = None
        scope_path = folder / "reset-waveform.csv"
        time.sleep(2)
        require(scope.ask(":TRIG:STAT?").strip() == "STOP", "Reset waveform not frozen")
        scope_save(scope, scope_path)
        with scope_path.open() as f:
            rows = list(csv.DictReader(f))
        end = float(rows[-1]["trigger_relative_s"])
        require(
            end > acked - trigger + 0.1 and sent >= trigger,
            "Reset outside captured waveform",
        )
        low = min(float(r["protected_vbus_V"]) for r in rows)
        vin_min = min(float(r["tp20_V"]) for r in rows)
        first = None
        if write == 65535 and [base, ext] == signature and current == signature:
            first = self.verify_first_bank_write()
        # Keep electrical continuity and bank-address correctness separately observable.
        return dict(
            passed=first is not None and vin_min >= 22,
            bank_verified=first is not None,
            vin_stayed_above_22V=vin_min >= 22,
            protected_write=first,
            min_mod1_vin_V=vin_min,
            before=signature,
            before_first_protected_write=[base, ext],
            first_write=first["witnesses"][2] if first else (None if write == 65535 else write),
            host_readback=current,
            min_vbus_V=low,
            vbus_stayed_above_19V=low >= 19,
            reset_ack_after_trigger_s=acked - trigger,
            uptime_us=uptime,
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("case", choices=["preserve", "module", "bank", "idle", "all"])
    parser.add_argument("--expected-version", required=True)
    args = parser.parse_args()
    signal.signal(signal.SIGTERM, terminate)
    root = Path(
        os.getenv("BENCH_CAPTURE_DIR", "~/bench-captures")
    ).expanduser() / datetime.now(timezone.utc).strftime(
        "carrier-recovery-%Y%m%dT%H%M%S.%fZ"
    )
    print(root, flush=True)
    results = {}
    for case in ("preserve", "module", "bank") if args.case == "all" else (args.case,):
        folder = root / case
        folder.mkdir(parents=True)
        with (
            powered_bench(
                folder,
                os.getenv("KM003C_BIN", "km003c"),
                duration=480,
                initial_load_ma=50,
                minimum_contract_ma=600,  # Fixed DIP sink, electronic load off throughout.
                supply_timeout_s=0.7,
            ) as bench,
            (folder / "events.jsonl").open("x") as log,
            socket.socket(socket.AF_CAN, socket.SOCK_RAW, socket.CAN_RAW) as can,
        ):
            can.setsockopt(socket.SOL_CAN_RAW, socket.CAN_RAW_FD_FRAMES, 1)
            can.setsockopt(
                socket.SOL_CAN_RAW,
                socket.CAN_RAW_FILTER,
                struct.pack("=II", 0x676, 0x7FF),
            )
            can.bind((bench[0],))
            r = Acceptance(bench, folder, log, can)
            r.phase = case
            require(
                f"running={args.expected_version} " in r.call("firmware", "status", 1),
                "Unexpected carrier version",
            )
            _, _, data = r.exchange(131, 0, 48)
            require(data[45] == 1, "Recovery-test instrumentation missing")
            bench[5](83, 500)
            bench[5](9, 350)
            if case == "preserve":
                results[case] = r.preserve()
            elif case == "module":
                results[case] = r.module()
            elif case == "idle":
                results[case] = r.idle(bench[1], folder)
            else:
                results[case] = r.bank(bench[1], folder)
            (root / "results.json").write_text(json.dumps(results, indent=2))
            print(case, results[case], flush=True)
            r.call("diag", "off")
    return 0 if all(v["passed"] for v in results.values()) else 1


if __name__ == "__main__":
    raise SystemExit(main())
