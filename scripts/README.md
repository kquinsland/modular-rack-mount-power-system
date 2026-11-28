# Scripts

Project automation goes here, such as KiCad CLI exports for schematics, BOMs, fabrication files, and 3D models.

## Local bench dashboard

Run `mise run bench:dashboard` on the Linux bench host and open
[the dashboard](http://127.0.0.1:8765/). The task builds the workspace `pdcan`
and uses `uv` to launch the coordinator. To select a different CAN interface
or HTTP port, use `mise run bench:dashboard -- --interface can1 --port 8766`.

The coordinator listens to `pdcan monitor --format jsonl` and to bench events
on a Unix datagram socket. It binds HTTP to loopback, retries an offline
CAN interface, and keeps a rolling five minutes of plot data and 2,048 CAN
frames in memory. Opening additional tabs shares the existing monitor.
The graphs use coordinator receipt time and retain the last observation in
each half-second interval. Use the instrument capture files for transient analysis.

A script in this directory can publish a sample and a command marker like this:

```python
from bench_events import publish, publish_power

publish_power("km003c", voltage_V=19.98, current_A=5.51)
publish("bw600", "load_command", enabled=True, setpoint_A=5.45)
```

The socket defaults to `$XDG_RUNTIME_DIR/pdcan-bench/events.sock`, with
`/tmp/pdcan-bench-<uid>/events.sock` as the fallback. Set
`PDCAN_BENCH_SOCKET` for both processes to choose another path. Each script
keeps its instrument connection and capture workflow. Publishing drops an
update if the coordinator is unavailable or its receive queue is full.

## PCB power-capacity reports

`pcb_power_capacity.py` reads the filled copper geometry for a KiCad net and
estimates its current capacity at selected conductor temperature rises using
the IPC-2221 relationship published by KiCad. It reports every participating
copper layer's shared geometry, a natural current-sharing aggregate, an
ideal-sharing ceiling, voltage drop, copper loss, and a separate via-barrel
screening estimate. A scenario may compare multiple named copper stackups
without duplicating the geometry views. The generated SVG provides stackup
summary cards, color-coded limiting cuts, one conservative-temperature
capacity profile per stackup, and aggregate temperature-rise proxy heatmaps.
Each heatmap locally inverts the IPC-2221 capacity relationship; it is useful
for locating relative hot regions but is not a thermal-spreading or airflow
simulation.

The host needs Python 3.11 or newer, KiCad 10 with its `pcbnew` Python
bindings, and Shapely 2.x. The same dependencies are already used by the
repository's panel-generation workflow.

Generate both checked-in scenarios under `build/power-capacity/`:

```sh
mise run power:reports
```

Generate one named scenario or list the configured scenarios:

```sh
mise run power:report backplane-vcc
mise run power:report carrier-vcc
mise run power:report --list
```

Scenarios and their source/sink currents are defined in
`pcb_power_scenarios.toml`. The backplane scenario uses six 5.5 A slot loads;
it compares 2 oz outer / 1 oz inner copper with 1 oz outer / 0.5 oz inner
copper in one report. The carrier scenario follows `VCC` from `J1.1` to the
upstream side of the current shunt at `R1.1` and uses the board's KiCad
stackup. Reports show both micrometres and nominal PCB copper weight using
34.8 µm per oz/ft². Stackup comparisons use repeated `stackups` tables in the
scenario configuration. An ad-hoc invocation—or explicit `--copper` overrides
on a named scenario—generates a single custom-stackup report:

```sh
mise run power:report -- \
  --board hardware/boards/carrier/carrier.kicad_pcb \
  --net VCC \
  --source J1.1 \
  --sink R1.1=5.5 \
  --layer F.Cu \
  --layer In1.Cu \
  --layer In2.Cu \
  --layer B.Cu \
  --copper F.Cu=35 \
  --copper In1.Cu=17.5 \
  --copper In2.Cu=17.5 \
  --copper B.Cu=35
```

Omit `--layer` to use every enabled copper layer carrying the selected net.
Add one or more `--cut X1,Y1:X2,Y2` arguments to evaluate explicit board-space
cross-sections alongside the automatic sweep. A manual cut appears in the SVG
when it is limiting; every cut remains available in the complete JSON inventory.
The automatic sweep projects the source pad's actual polygon along the load
direction and places its first sample half a scan pitch beyond the pad edge, so
the source pad itself cannot be reported as a downstream copper bottleneck.

Each report directory contains:

- `report.md`: concise human-readable results and qualifications;
- `report.svg`: shared aggregate/per-layer geometry, stackup-specific limiting
  cuts and capacity profiles, and estimated temperature-rise proxy maps; and
- `report.json`: machine-readable inputs plus every stackup's scanned cuts,
  electrical estimates, limiting results, and peak temperature-rise proxy for
  future CI checks.

The all-scenarios task also writes `index.md` and `summary.json` at the report
root. The summary includes a board SHA-256 and an explicit pass/fail boolean
for each requested temperature rise, making it suitable for later CI policy
checks without scraping Markdown.

Run the formula and real-board integration tests with:

```sh
mise run power:test
```

This is a screening calculation, not a released board rating or a coupled
electro-thermal simulation. Review the SVG, heed extrapolation warnings, and
validate connectors, components, via topology, airflow, and first-article
temperatures separately.

## PCB production exports

Generate either board's checked-in BOM, component-placement file, Gerber/drill
archive, STEP assembly, IPC-D-356 netlist, designator inventory, assembly-count report, and validation manifest with:

```sh
mise run production:carrier
mise run production:backplane
```

The task runs ERC and DRC with schematic-parity checking before publishing any
files. It requires the selected board's design inputs to be committed, verifies
that the BOM and placement references agree exactly, checks the required
four-layer CAM file set, and stages everything before publishing the complete
file set in `hardware/boards/<board>/production/<silkscreen-id>/`, for example
`hardware/boards/backplane/production/mrp.backplane-v2.1-26-09-10-abcdef1/`.
The ZIP, CSVs, IPC netlist, reports, STEP and validation manifest all go inside
that release directory. Re-exporting the same release replaces only that
directory; other releases and any legacy files in the production root remain
intact. The manifest records `release_id`. DRC warnings are retained in
`validation.json`; ERC findings, DRC errors, unconnected items, parity errors,
missing sourcing fields, or BOM/CPL disagreement stop the export and leave the
previous production directory intact.

`assembly-report.md` lists the four PCBWay quote fields per single board:
unique parts (distinct LCSC codes), SMD components, BGA/QFP-category components,
and through-hole components. It follows PCBWay's tooltip definitions: the fields
count parts, despite the site's “SMT Pads” image labels. BGA/QFP includes ICs with
more than 16 pins (including QFN/SOP) and other SMD parts with more than 10 pins;
it is a subset of SMD. Only exported BOM/CPL references count, so hand-installed
connectors/modules excluded from those files do not enter the assembly quote.
The report includes a separate SMT contact count for reference. Repeated numbered
exposed-pad segments count once. Details are also stored under
`assembly.pcbway_quote` in `validation.json`. KiCad's Python bindings (`pcbnew`)
must be available to the task's Python interpreter. This report is published
alongside the fabrication ZIP and is covered by the validation manifest hash.

STEP assemblies are published alongside the ZIP as
`mrp.<board>-v<version>-YY-MM-DD-<hash>.step`, for example
`mrp.carrier-v2.1-26-09-10-abcdef1.step`. The project family, board name,
version, source-commit date and short hash come from the same release variables
as the silkscreen; filename dates use hyphens. STEP
exports use the center of the Edge.Cuts bounding box as the XY origin, cut via
holes in the board body, and include silkscreen and solder-mask faces. All
component categories are included, including DNP and unspecified footprints,
independently of BOM/CPL exclusions. VRML references use matching STEP/IGES models
where available. Footprints without assigned models cannot contribute component
geometry; their references and the export settings/origin are recorded under
`step` in `validation.json`. KiCad's model/geometry diagnostics are preserved in
the matching `<release-name>.step.log` as well as the task output. The exact STEP
filename is recorded in `step.file`. STEP text variables match the CAM release, and model paths resolve
relative to the original board project. STEP files are hashed in the manifest;
their internal exporter timestamps are not normalized.

The bottom silkscreen's `BUILD_DATE` and `SHORT_HASH` variables are baked from
the source commit. KiCad CAM timestamps are normalized to that same commit time
so every file carries consistent source provenance. For an isolated test
export, pass another output root after `--`; the release-ID subdirectory is
still appended:

```sh
mise run production:carrier -- --output-dir /tmp/carrier-production
mise run production:backplane -- --output-dir /tmp/backplane-production
```

## PCB release pipeline

The new KiBot/KiKit pipeline is described in the
[release tooling guide](../.kibot/release/README.md).

```sh
mise run release:setup
mise run release:check
mise run docs:pcb-renders
mise run docs:pcb-iboms
mise run release:build
```

`build_pcb_release.py` snapshots a committed hardware revision and stages the
pipeline configuration. `pcb_release_worker.py` runs checks and exports in a
digest-pinned container. `panel_layout.py` owns the six-carrier/one-backplane
geometry. `convert_pcb_render.py` is the PEP 723 lossless WebP converter, and
`validate_pcb_release.py` checks assembly and archive invariants.

Renders and per-board manifests publish into each page's `_files/` directory
under `site/content/system/hardware/`. Vendor proof WebPs stay outside fabrication
upload ZIPs. Preview mode never produces fabrication packages. Release mode
requires both source boards, the panel, and vendor variants to pass their gates.

`panel:build` invokes the new release builder and publishes to
`releases/pcb-release/`. The old `build_carrier_backplane_panel.py` and
standalone production exporter remain for historical comparison; existing Rev A
exports are not regenerated by this migration.

The architecture and Mermaid diagrams are in
[pcb-release-pipeline-refactor.md](../docs/pcb-release-pipeline-refactor.md).

### Compare MOD1 online indication and IRQ

Use `check_mod1_irq.py` with the bench-only carrier image built with
`firmware-bin,embedded-can,diag-irq-test` (0.1.11). Start with RD6006 output off,
the BW600 disabled, and the trigger attached downstream of the separately powered
KM003C. Keep the existing CH1 TP20 and CH2 VBUS connections for bench setup.
PC6 is sampled on the carrier using its fitted pull-up. The interactive runner
uses the existing instrument environment variables and leaves the supply off.

For each pin mode, the runner records physical detach and attach, negotiated
20→5→20→5 V transitions, and re-advertisement without changing policy. It then
pulses MOD1 enable low for 800 ms without reapplying policy, captures the first
offers, reads the reset register state, and restores the normal startup profile.
In IRQ mode it enables scene-change, buck-on and buck-off events and writes
only observed pending bits back to 0x20 to acknowledge them. After the restart
it leaves pending flags untouched until readback. No automatic reconciliation
runs during the experiment.

Compare `events.jsonl`, `pd.log` and `km003c.csv`. A useful IRQ source should
repeatedly assert on the relevant event, yield an identifiable pending flag,
and release after acknowledgement. A scene-change flag during same-policy
re-advertisement matters when designing a future recovery loop. The runner
records initial level separately, refuses to silently skip overwritten ring
entries, and logs both source-clock anchors for the restart. A first offer
outside the 5 V-only profile is compared with the first timestamped low
transition during the interruption. Treat overlapping timing intervals,
nonoverlapping clock anchors, or missing witnesses as inconclusive. A low
transition caused by removal of module power is an early warning at most.
Check post-reset 0x11 and 0x28 before attributing a subsequent assertion to
IRQ mode. Timestamps are software observations; short transitions can coalesce.

### Carrier recovery acceptance

`check_carrier_recovery.py {preserve,module,bank,idle,all} --expected-version VERSION`
tests an already-installed image on the unloaded carrier. Build the candidate with
`firmware-bin,embedded-can,diag-recovery-test`. Version 0.1.12 instruments the
unfixed baseline. The 0.1.14 diagnostic fixes retained bank selection. Build
with `diag-policy-recovery` in addition to `firmware-bin,embedded-can` for the
0.1.15 live-policy experiment. A successful high-level `fixed-5v` starts
supervision of the port settings in carrier RAM. PC6 changes prompt a register
check, with a 100 ms fallback poll even if the module loses its IRQ configuration.
A raw register write hands control back to the operator. MOD1 power loss and an
MCU reset are separate cases: the live policy snapshot lasts only while the
MCU runs. The candidate must record
`irq_observer::policy_mismatch_detected()` at its first actual mismatch decision;
a missing marker leaves detection latency unknown. The runner never clears IRQ
flags, writes policy registers to repair a fault, or flashes the carrier.

Start with the RD6006 output off, KM003C connected to MOD1, BW600 trigger
attached and load off. Use CH1 on TP20 (MOD1 VIN) and CH2 on USB VBUS.
Each case starts with a fresh 20 V contract (at least 0.60 A requested). The source
uses the marked-cable 5 A profile and the BW600 remains off. The module and
preserve cases also require the sink to accept a 5 V-only offer. `all` runs each case in its own
power cycle and directory under `BENCH_CAPTURE_DIR`. The normal fixture cleanup
disables the load and supply and restores supply limits.

- **preserve** uses the high-level fixed-5 V command, verifies a completed
  5 V-only contract, prompts for physical detach/reattach, and issues ON again.
  It checks for out-of-policy offers, verifies register state and VBUS, and
  watches a five-second settled window for continuing capability advertisements.
- **module** pulses module power low for 800 ms with the MCU alive. The KM003C
  records the first observed offer, any subsequent correction, the contract,
  and VBUS discharge. The report separates recovery from exposure to an
  out-of-policy PDO. Wire-clock delta measures time between advertisements.
  Host receipt gives an upper bound from injection to the correct offer.
  The firmware marker gives detection latency on a single MCU clock. IRQ
  rearming is checked by reading the pin-mode bit and interrupt mask.
- **idle** is a separate six-second control for the bank test. Keep CH1 on TP20,
  CH2 on USB VBUS and the 20 V decoy connected. The runner checks continuous MCU
  uptime and counts samples below each rail threshold on both sides of the forced
  trigger. A threshold failure still saves the waveform and results.
- **bank** checks the base and extended signatures, selects the extended bank,
  verifies its signature, acknowledges, and resets only the MCU with a warm
  power handoff. A boot-local recorder freezes the first signature reads on
  the first protected register write attempt; missing signatures are 65535.
  The host retrieves that evidence before making either register read itself.
  This witness covers the SW3538 driver's protected write path. A candidate
  bypassing it for policy writes needs equivalent instrumentation. CH1 verifies
  input retention and CH2 measures minimum VBUS during the reset. The report
  separates correct bank recovery from the 19 V service-continuity measurement.

The observation windows and the scope's sampled minimum bound the claims.
Missing packets, missing signatures and interrupted runs must not be counted
as passes. Captures include the original PD/ADC logs, event timestamps and a
per-case verdict. The bank case also saves the two-channel scope waveform.

### Rev A bench closeout

Run from the repository root with the J-Link target supply disconnected. The runners
use `BENCH_CAPTURE_DIR`, `CAN_INTERFACE`, `SCOPE_IP`, `RD6006_PORT`, `BW600_PORT` and
`KM003C_BIN` as applicable. Begin each run with RD6006 output off. Use two 10×
probes referenced to board ground. Use the marked cable and capture the negotiated 20 V contract. The loaded
fan test requires 5 A available. The 0.50 A retention and rollback tests
accept a fixed trigger requesting at least 0.60 A. The BW600 retains its own undervoltage
shutdown behavior with either trigger.

| Run | Scope and fixture | Evidence |
| --- | --- | --- |
| `mise exec -- uv run scripts/check_reva_bench.py fan-loss --fan both` | Backplane alone, both fans fitted. CH1 J9 tach, CH2 J11 tach. RD6006 at 24 V / 200 mA, OCP 250 mA. Attend the blade prompts. | Each fan steps through its measured running floor, 0% and full-speed recovery while its neighbor stays at 100%. Record fresh CAN tach windows, waveforms and observed blade motion. |
| `mise exec -- uv run scripts/check_reva_bench.py loaded-fans` | Mate one carrier, connect BW600 and KM003C. CH1 TP4 (+12 V), CH2 R10 pad 2 (12 V PGOOD), OVP 25 V. | Both fans coast down and restart together under a 4.95 A sink setpoint. Capture spans the CAN command. Record both INAs, tach, PD, supply and sink evidence. Bench criteria are 11.4–12.6 V and PGOOD ≥2 V throughout the recorded step. |
| `mise exec -- uv run scripts/check_carrier_recovery.py all --expected-version "$FIXED_VERSION"` | CH1 carrier TP20, CH2 USB VBUS. Install the corrected carrier image with recovery instrumentation. Detach/reconnect the sink only when prompted. | Compare with the 0.1.12 baselines. Check 5 V-only first offer, repeated ON, GPIO-induced MOD1 restart, IRQ re-arm and retained bank across warm MCU reset. Missing first offer remains inconclusive even when a later request succeeds. Use an individual case (`module`, `preserve`, `bank`) when only that path changed. |
| `mise exec -- uv run scripts/check_reva_bench.py loaded-rollback --baseline "$BASELINE_VERSION" --bundle "$TRIAL" --sha256 "$TRIAL_SHA256"` | Same probes as MOD1 recovery. Install a confirmed warm-update carrier baseline with the reset-cause witness from this branch. One addressed carrier, 500 mA sink load. | Stage under load, activate a non-confirming trial, observe its version on CAN, and check for return to baseline, IWDG reset flag, fault-off state, cold boot, and a fresh contract on explicit enable. An interrupted activation may leave the trial staged. Inspect node 1 firmware status before retrying. |

For the persistent-overload prerequisite, set the fixed trigger to 20 V and wire
MOD1 → KM003C → trigger → BW600 DC input. Omit the BW600 negotiation accessory.
With the supply output and electronic load off, run
`mise exec -- uv run scripts/check_reva_bench.py fixture-retention`.
The runner verifies a 20 V contract with at least 600 mA available, draws
500 mA, interrupts MOD1 for three seconds and records the first return of VBUS.
It leaves the load controls untouched during the 15-second observation.
Review current onset and BW600 switch state before planning a bounded overload.
If the front-panel cutoff has changed, pass the reported DP112 value with
`--cutoff-centivolts`. This checks the setting without writing it. With the
low/off front-panel settings, this BW600 reported 70, remained enabled at
9 mV, and reached 0.42 A about 2.9 s after VBUS returned to 4.5 V. Include
the load's ramp when interpreting any subsequent MOD1 retry.

For the 9 V policy test, build `carrier-diag` with
`firmware-bin,embedded-can,diag-policy-9v` and bundle it as carrier 0.1.16.
The image starts with MOD1 off. Its explicit ON uses the shared policy
validator and translator with ceilings of 9 V, 2.50 A and 18 W. Start the
KM003C PD/ADC capture before enabling MOD1, with the negotiating accessory
connected and the BW600 load off. Decode the first SOP SourceCapabilities
after attach (ID 0) and subsequent offers. Expect exactly two fixed PDOs:
5 V at 2.50 A and 9 V at 2.00 A. Check the sink requests PDO 2, the source
sends Accept and PS_RDY, and measured VBUS settles at 9 V. A missing first
offer leaves startup unverified. The diagnostic policy is compiled into this
test image; persistence and the host set-policy command are separate tests.

#### Saved-policy startup comparison

Use CH1 on carrier TP20 and CH2 on MOD1 USB-C VBUS, both referenced to board
GND. Leave the KM003C externally powered, the negotiating sink attached, and
the BW600 load off. Start with the carrier policy disabled and RD6006 output
off at 24 V with the existing protected low-current settings. Leave other CAN
control or polling tools idle. Run from the repository root.

```sh
mise exec -- uv run scripts/check_persisted_pdo.py compare
```

On a stable carrier image this records host enable and cold restore in
separate directories under one capture. Both use 9 V, 2.5 A and 18 W limits.
A failure in the host phase still allows the cold comparison if the enabled
policy was saved. Each phase saves raw PD packets, KM003C samples, both scope
channels and its verdict. A failing verdict returns exit code 1 after cleanup.
The runner restores the initial disabled limits and verifies RD6006 output off.

For the instrumented run, build the carrier-only 0.1.22 bundle from `firmware/`.

```sh
CARGO_PROFILE_RELEASE_OPT_LEVEL=s CARGO_PROFILE_RELEASE_LTO=thin \
  mise exec -- cargo build --locked --release --target thumbv6m-none-eabi \
  -p carrier-firmware --bin carrier-diag --features firmware-bin,embedded-can,diag-startup-trace
mkdir -p target/bench-closeout
llvm-objcopy -O binary target/thumbv6m-none-eabi/release/carrier-diag target/bench-closeout/carrier-startup-trace.bin
mise exec -- cargo xtask firmware bundle carrier 0.1.22 target/bench-closeout/carrier-startup-trace.bin target/bench-closeout/carrier-startup-trace.pdcan
mise exec -- pdcan firmware inspect target/bench-closeout/carrier-startup-trace.pdcan
```

Once the instrumented image is installed and confirmed, run this from the root.

```sh
mise exec -- uv run scripts/check_persisted_pdo.py trace
```

Trace mode checks the read-only diagnostic before changing settings. Each cold
boot proceeds without CAN commands from the runner. After capture, it reads
the MCU's volatile record of the last enable attempt, startup stage, shutdown
reason, elapsed milliseconds, and current PGOOD and enable levels. A reset
clears this record. For qualification after a fix, use `trace --cycles 3` to
require three consecutive cold boots with the expected first offer, a completed
9 V contract and stable VBUS through the observation window.

Build the bench-only trial offline from `firmware/`. Set `TRIAL` to the resulting
bundle path and `TRIAL_SHA256` to its whole-file checksum. The script checks
both the digest and the reserved bench version before accessing the fixture.

```sh
mise exec -- cargo build --locked --release --target thumbv6m-none-eabi -p carrier-firmware --bin carrier-diag --features firmware-bin,embedded-can,diag-watchdog-trial
mkdir -p target/bench-closeout
llvm-objcopy -O binary target/thumbv6m-none-eabi/release/carrier-diag target/bench-closeout/watchdog-trial.bin
mise exec -- cargo xtask firmware bundle carrier 0.1.65001 target/bench-closeout/watchdog-trial.bin target/bench-closeout/watchdog-trial.pdcan
sha256sum target/bench-closeout/watchdog-trial.pdcan
```

The trial skips confirmation only in the swap state. It services CAN briefly
before ceasing watchdog refresh. The reset flag is read from the recovered
baseline before cold boot. This exercises a watchdog fault during trial. Other
watchdog timings, including ordinary operation and a reset during swap, have
separate coverage in `modular-rack-power-ksn`.

For expiry on an already confirmed carrier application, use CH1 on TP20,
CH2 on MOD1 USB VBUS, and the KM003C and BW600 with a negotiating sink.
The two bench-only variants use the same build and bundle commands above,
with these feature names and bundle versions:

| Feature | Version | Fault |
| --- | --- | --- |
| `diag-watchdog-running` | 0.1.65002 | Hang while MOD1 supplies the load |
| `diag-watchdog-stale-marker` | 0.1.65003 | Publish the warm-update marker, then hang |

Install and confirm one variant over CAN, then power down. On its next cold
boot, 30 seconds of continuous MOD1 enable starts the hang. The independent
watchdog remains armed. After the watchdog reset, the fault injection stays
disarmed for that boot so the operator can explicitly re-enable the output.

```sh
mise exec -- uv run scripts/check_reva_bench.py loaded-watchdog
# With 65003 installed, also stage the original bundle without activating it.
mise exec -- uv run scripts/check_reva_bench.py loaded-watchdog --staged-baseline firmware/target/bench-closeout/policy-9v.pdcan
```

The fixture qualifies 0.5 A at 20 V, captures the falling rails, checks the
RCC watchdog flag and MCU uptime over CAN, and checks the port stays off
until commanded on. Restore the original application after using these images.

The two mated-board tests below use the carrier's `0.1.16` reduced-PDO
diagnostic, CH1 on carrier TP20, CH2 on MOD1 USB VBUS, and both fans attached.
The KM003C records the 9 V contract and the BW600 draws 0.50 A. Both tests
start and finish with the bench supply output off.

```sh
mise exec -- uv run scripts/check_loaded_firmware.py interrupted-stage
mise exec -- uv run scripts/check_loaded_firmware.py backplane-watchdog
```

Run the first with the original backplane `0.1.6`. It interrupts the host
sender during transfer of the archived carrier `live-policy.pdcan`, checks
the refusal to activate, and aborts both the partial and full re-stages.
For the second, build `backplane-diag` with
`firmware-bin,embedded-can,diag-watchdog-fans` and bundle it as backplane
`0.1.65004`. Install, confirm, and cold boot it. On a confirmed cold boot,
holding both fan PWM outputs at zero for 18 seconds stops watchdog refresh.
The runner reads the reset flag, PWM compare registers, and fresh fan tach
windows after reset. Restore the archived `fan-diag/backplane-0.1.6.pdcan`
after testing. Both runners save CAN, KM003C, BW600, and two-channel scope data.

### CAN FD throughput

For the adapter test, use a short twisted pair between the RH02 Elite and Pro,
two end terminators, and a common CAN-side reference. Disconnect the prototypes.
Configure both SocketCAN interfaces for 500 kbit/s arbitration, FD enabled and
the same data rate. With both at 2 Mbit/s, start with
`mise exec -- uv run scripts/check_can_goodput.py pair can0 can1 --data-rate 2000000`.
Repeat with both links at 4 and 5 Mbit/s. Each run checks 10,000 full-length
FD+BRS frames per direction. Repeat the fastest clean configuration with
`--count 100000`. The summary records delivered payload rate, frame counts,
queue pressure, USB identities and interface counters. The window defaults
to eight queued frames; use `--window` to investigate host-side pacing.

For the application test, reconnect the powered carrier/backplane with normal
end termination and restore 500 kbit/s arbitration and 2 Mbit/s data first.
Run `mise exec -- uv run scripts/check_can_goodput.py node can0 --node 1`
(carrier) or `--node 2` (backplane). It measures sequential, correlated firmware
status requests on one socket and reports host-observed latency and completed
requests per second. It does not activate a port or write flash.

## Rev A protocol 2 commissioning

These runners target the bench backplane `510028000e50425551333020` and carrier
`520002000e50425551333020`. The only hardware needed is the mated pair, RD6006,
CAN FD adapter and J-Link. A DS18B20 enables the external sensor identity and
temperature-alias check. If it is disconnected, run `cold --skip-ds18b20`;
the capture records that check as skipped. Leave the electronic load disconnected from
MOD1. Fans may stay attached. The scope, KM003C and BW600 readings are optional.

Build the kit and rehearse on virtual CAN with the physical bench off.

```sh
mise exec -- uv run scripts/prepare_commissioning.py
mise exec -- uv run scripts/tests/rehearse_commissioning.py
mise exec -- uv run scripts/check_reva_commissioning.py preflight
```

The preparation step builds both bootloaders, application images, and matching
host CLI. It checks the loader identity and flash ranges and records hashes in
`firmware/target/commissioning-kits/current/kit.json`. The backplane starts
with a distinct bench version built from the same source so a completed update
can be distinguished from a rollback to the original image. The carrier uses
the opt-in warm bootloader previously fitted to this bench article. The virtual
rehearsal uses the real CLI, simulated boards and synthetic claim/button frames
in a private network namespace.

For physical runs, connect RD6006 to the backplane at 24.00 V, output off, OVP
above 24 V and at most 26 V. Use the RD6006 as the sole board supply. Connect
the terminated FD bus at 500 kbit/s arbitration and 2 Mbit/s data. Keep other
CAN command tools idle during the claim capture. The runner sets a 750 mA
limit and 1 A OCP while powered, verifies output off at exit and restores
the previous current settings. Each phase writes evidence and a private
deployment YAML under `BENCH_CAPTURE_DIR`.

| Phase | Operator action and evidence |
| --- | --- |
| `flash-backplane` | Seat the target-powered J-Link on the backplane with the adapter's 3.3 V feed disconnected. Reads the STM32 UID and boot state before writing and verifying the combined bootloader/application image. |
| `flash-carrier` | With supply output off, move the probe to the carrier. The same UID and state checks protect the other board. Both bootstrap images cover only bootloader and ACTIVE flash addresses. |
| `cold` | Remove the J-Link. At the listening prompt, briefly bridge carrier TP29 to board GND and release. The runner checks the unassigned UID, DS18B20 identity, aliases, loss of the temporary address across a real power cycle, and newly assigned route. It briefly commands FAN1/FAN2 to 95%/100% and releases the override. |
| `probes` | Use the backplane alone or with the carrier attached. Connect two externally powered DS18B20s in parallel on J12. On the normal release, save both ROMs, assign a distinct alias to each and read three live samples per alias. Repeat after a power cycle to verify both probes are rediscovered and retain their aliases. |
| `warm` | Leave the probe off and wiring unchanged. The runner commissions the unloaded pair, stages the normal distribution on the backplane, activates it and checks the installed version, address claim, carrier UID and advancing carrier uptime. A successful run leaves the normal application installed. To repeat, flash the backplane baseline again. |

Run one phase per invocation, for example
`mise exec -- uv run scripts/check_reva_commissioning.py flash-backplane`.
Each command must finish before moving the probe. A failed activation may
already have rebooted the backplane; inspect the capture and live firmware
status before retrying.

Cold evidence requires the backplane's recall and two distinct proposals
followed by ownership. Warm evidence requires two proposals, ownership of
the same block and no cold recall in the observed window. A single pair can
exercise this path at the default block. Physical proof that an empty
backplane retains a *non-default* block beside a live neighboring backplane
belongs to the multi-backplane test.

### Rev A carrier OTA, unassigned emergency and bootloader watchdog

Run from the repository root. Preparation uses the previously qualified Rev A
commissioning kit and builds two bench-only carrier applications and two
fault-injecting bootloaders. Each kit pins its recovery images by checksum.
The artifact checks and runner evidence tests can run with the bench unplugged.

```sh
mise exec -- python3 scripts/prepare_carrier_qualification.py
mise exec -- uv run scripts/check_carrier_qualification.py verify-kit
mise exec -- uv run --script scripts/tests/test_carrier_qualification.py
```

Use the isolated Rev A pair with the RD6006 as sole board supply, output off
at 24 V, and the normal 500 kbit/s / 2 Mbit/s CAN FD link. Start on the normal
images, with carrier output policy disabled and both emergency latches clear.
Leave other hosts and bench scripts idle. No TP29 press or DS18B20 is required.

| Runner mode | Equipment and pass criteria |
| --- | --- |
| `ota` | Unloaded, CAN and RD6006. Stage via the carrier alias, clear the lease, assign another address, verify the old address is silent and activation of the expired stage is refused. Re-stage, activate, find the same UID unassigned on the distinct version and restore the normal distribution over CAN. |
| `unassigned-emergency` | Add the scope and BW600. Check 20 V and 150 mA on both sides of clearing the lease, broadcast emergency, capture both rails falling and verify both board latches. Reassign the carrier, verify an enable is refused, unload, acknowledge both nodes, and check the original settings. |
| `emergency-telemetry` | With the BW600 and 20 V trigger, verify sustained load across lease loss, current after broadcast, both latches, enable refusal and restored settings. Run `unassigned-emergency` for TP20 and VBUS waveforms. |
| `watchdog-swap` | Add target-powered J-Link on the **carrier** with its 3.3 V feed disconnected. Verify forward journal checkpoint 16 and a fresh hardware watchdog reset, then the confirmed trial, fault-off behavior and explicit load recovery. Restore the normal loader and release. |
| `watchdog-revert` | Same wiring. A deliberately non-confirming trial starts rollback. Witness reverse-copy checkpoint 126 and a second, fresh watchdog reset during rollback. Verify return to the normal application and restore the normal loader. |

For the three waveform captures, use 10× probes with CH1 at carrier TP20, CH2 at
MOD1 USB-C VBUS and both ground clips at board GND. Connect the 20 V trigger
and BW600 in CC mode with the load off. The KM003C can remain inline.
Start each mode separately, for example
`mise exec -- uv run scripts/check_carrier_qualification.py ota`.
Events, SWD samples and scope waveforms go under `BENCH_CAPTURE_DIR`.
A completed loaded run restores the load setpoint and leaves both outputs off.

If a watchdog run fails with an incomplete recovery, disconnect the USB load
before re-energizing. The saved policy may still enable the port at cold boot.
With the target-powered carrier probe seated, use the **same kit** listed in
the failed capture and run
`mise exec -- uv run scripts/check_carrier_qualification.py restore --kit PATH`.
This disables the saved carrier policy, checks the SWD UID and boot journal,
and verifies the restored images. An emergency latch left by a failed test
requires a separate acknowledgement after inspecting the cause.
