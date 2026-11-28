# /// script
# requires-python = ">=3.10"
# dependencies = ["minimalmodbus>=2.1,<3", "numpy", "python-vxi11==0.9", "standard-xdrlib; python_version >= '3.13'"]
# ///
"""Live SW3538 transitions followed by overload recovery on the isolated mated bench.

CH1: TP20; CH2: MOD1 USB VBUS. KM003C stays attached and HID powered.
Unplug only the sink when prompted. Register reference: docs/data-sheets/iSmartWare/sw3538.registry.pdf.
KM003C: https://github.com/ChargerLAB/POWER-Z ; BW600 references: bw600_uart.py.
"""
import argparse
import json
import os
import re
import select
import signal
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

from bench_events import publish, publish_power
from qualify_bw600_pulse import (
    contract_ok, diag, powered_bench, require, scope_arm, scope_save, terminate,
)


def packet_evidence(text):
    """Report only offers and transactions seen in this observation window."""
    offers = []
    offered_five_only = requested = accepted = ready = False
    for line in text.splitlines():
        if "Data(SourceCapabilities)" in line:
            offers.append([])
            offered_five_only = requested = accepted = ready = False
        elif offers and (pdo := re.search(r"PDO\[\d+\]: (.+)", line)):
            offers[-1].append(pdo[1])
            offered_five_only = len(offers[-1]) == 1 and pdo[1].startswith("Fixed 5V @")
        elif "Data(Request)" in line:
            requested = accepted = ready = False
        elif "RDO: PDO#1 (Fixed 5V @" in line:
            requested = offered_five_only
        elif "Control(Accept)" in line:
            accepted = requested
        elif "Control(PsRdy)" in line:
            ready = accepted
        elif any(word in line for word in ("** DISCONNECT", "HardReset", "Control(SoftReset)", "Control(Reject)")):
            offered_five_only = requested = accepted = ready = False
    return dict(offers=offers, fixed_5v_contract=ready, sop0_messages=text.count("SOP0:"),
                detach_events=text.count("** DISCONNECT"))


def run(folder, km, recovery_only):
    with powered_bench(folder, km, duration=900, initial_load_ma=50) as bench, (
        folder / "events.jsonl"
    ).open("x", buffering=1) as events:
        interface, scope, ps, load, preset, write, pd, proc = bench
        adc = folder / "km003c.csv"

        def event(name, **data):
            print(json.dumps(dict(event=name, monotonic_s=time.monotonic(),
                                  utc_s=time.time(), pd_log_bytes=pd.stat().st_size, **data)), file=events)
            if name not in ("sample", "reply"):
                if "v" in data:
                    data["voltage_V"] = data.pop("v")
                publish("port recovery", name, **data)

        def command(name):
            event("command", operation=name)
            result = diag(interface, name)
            event("reply", **result)
            return result

        def measure():
            require(proc.poll() is None and time.time()-adc.stat().st_mtime < 1,
                    "KM003C capture stopped or stale")
            with adc.open("rb") as stream:
                stream.seek(max(0, stream.seek(0, 2)-1024))
                row = stream.read().split(b"\n")[-2].split(b",")
            v, i = int(row[3])/1e6, int(row[4])/1e6
            regs = ps.read_registers(10, 9)
            publish_power("km003c", v, i, adc_us=int(row[1]))
            publish_power("rd6006", regs[0] / 100, regs[1] / 1000)
            require(regs[6:9] == [0, 0, 1] and 2280 <= regs[0] <= 2500,
                    f"RD6006 lost 24 V CV: {regs}")
            require(-0.1 < i < 5.95, f"Port current guard: {i} A")
            event("sample", adc_us=int(row[1]), v=v, a=i, supply=regs)
            return v, i

        def observe(seconds):
            end = time.monotonic()+seconds
            while time.monotonic() < end:
                measure()
                load.poll()  # Drain unsolicited BW600 reports during the observation.
                time.sleep(0.2)
            command("module-status")

        def prompt(message):
            print(message + " Press Enter when done (60 s).", flush=True)
            require(select.select([sys.stdin], [], [], 60)[0] and sys.stdin.readline(),
                    "Operator step timed out")
            event("operator", action=message)

        def contract20():
            v, _ = measure()
            return 19 < v < 21 and contract_ok(pd.read_text())

        def light_load(ma, expected_v):
            preset(ma)
            try:
                load.switch(True)
                observe(5)
                v, i = measure()
                valid = abs(v-expected_v) < expected_v*.05 and ma/1000*.9 <= i <= ma/1000+.15
                event("load_verification", target_mA=ma, expected_v=expected_v, v=v, a=i, valid=valid)
                return valid
            finally:
                load.switch(False)

        def save_scope(name):
            result = scope_save(scope, folder / (name+".csv"))
            event("scope", case=name, trigger="forced snapshot" if "forced" in result else result)

        write(83, 1600)
        write(9, 1400)
        original = command("port-controls")
        require(original["pd_enabled"] and not original["cc_undriven"], "Unexpected baseline")
        cases = () if recovery_only else ("cc-undrive", "fixed-5v", "typec-only")
        for case in cases:
            require(contract20(), "Missing starting 20 V / 5 A contract")
            scope.write(":TRIG:EDGE:LEV 18")
            scope_arm(scope)
            offset = pd.stat().st_size
            command(case)
            observe(10)
            event("attached_observation", case=case, **packet_evidence(pd.read_bytes()[offset:].decode()))
            save_scope(case)
            prompt("Unplug the trigger accessory downstream of the KM003C.")
            observe(3)
            offset = pd.stat().st_size
            prompt("Reconnect the trigger accessory.")
            observe(12)
            v, _ = measure()
            event("reattach_observation", case=case, v=v, **packet_evidence(pd.read_bytes()[offset:].decode()))
            if case != "cc-undrive" and 4.75 <= v <= 5.25:
                light_load(100, 5)
            restored = command("port-restore")
            require(all(restored[k] == original[k] for k in
                        ("cc_undriven", "pd_enabled", "dpdm_enabled", "voltage_options")),
                    "Restored controls differ")
            observe(10)
            if not contract20():
                prompt("Disconnect and reconnect the trigger accessory to restore the baseline.")
                observe(10)
            require(contract20(), "20 V contract did not return; ending sequence")
        # The first KM003C sample below 3 V ends overload. Keep module input up.
        profile = command("pdo-settings")
        require(profile["emarker_policy"] and not profile["automatic_fixed_current"]
                and profile["manual_20v_mA"] == 5000 and contract20(), "Invalid overload profile")
        preset(5500)
        scope.write(":TRIG:EDGE:LEV 3")
        scope_arm(scope)
        write(83, 5750)
        write(9, 5600)
        deadline = time.monotonic()+8
        event("overload_on", setpoint_mA=5500)
        peak = 0
        collapsed = False
        try:
            load.request_switch(True)
            while time.monotonic() < deadline:
                v, i = measure()
                peak = max(i, peak)
                if v < 3:
                    collapsed = True
                    event("collapse", v=v)
                    break
                load.poll()
                time.sleep(.02)
        finally:
            load.request_switch(False)
            event("unload_command")
        load.switch(False)
        write(9, 1400)
        write(83, 1600)
        # Start the passive window before the slow scope download.
        for _ in range(6):
            observe(5)
        save_scope("overload")
        require(collapsed, "No hard cutoff in bounded pulse; recovery untested")
        require(peak >= 5.3, f"Collapse occurred below expected overload region: {peak} A")
        for action in ("automatic", "cc-cycle", "module-power-cycle"):
            if action == "cc-cycle":
                command("cc-undrive")
                observe(2)
                command("port-restore")
                observe(12)
            elif action == "module-power-cycle":
                command("off")
                time.sleep(2)
                command("on")
                observe(12)
            if contract20() and light_load(1000, 20):
                event("recovered_under_1A", action=action)
                print("Recovery verified:", action, flush=True)
                break
        else:
            raise RuntimeError("20 V contract did not recover")
        command("off")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--km003c", default=os.getenv("KM003C_BIN", "km003c"))
    parser.add_argument("--recovery-only", action="store_true")
    args = parser.parse_args()
    if not args.recovery_only:
        require(sys.stdin.isatty(), "Run interactively for the physical reattach steps")
    signal.signal(signal.SIGTERM, terminate)
    folder = Path(os.getenv("BENCH_CAPTURE_DIR", "~/bench-captures")).expanduser() / (
        "mod1-port-recovery-"+datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S.%fZ"))
    folder.mkdir(parents=True)
    print(folder, flush=True)
    run(folder, args.km003c, args.recovery_only)


if __name__ == "__main__":
    main()
