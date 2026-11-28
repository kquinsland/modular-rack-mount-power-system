# `pdcan` Host Utility

`pdcan` is a Clap-derived CLI. Linux builds use CAN-FD with bit-rate switching
through SocketCAN. Artifact inspection, ID decoding, help, and schema discovery
are portable.

Run `pdcan --help` or a subcommand's `--help` for the human interface. Automated
clients should use the `clap_schema` contract generated from the same command
tree:

```sh
pdcan schema --full
pdcan schema firmware activate
```

The schema includes canonical command paths, positional order, inherited global
options, defaults, possible values, conflicts, required argument groups, and
successful-output contracts where declared. Clap remains authoritative for
parsing.

## Deployment files and aliases

Each YAML file describes one CAN bus. `pdcan scan` prints the current bus inventory.
Use `scan --save` to create or update the selected deployment file. Selection priority is
`--config PATH`, then `PD_CAN_CONFIG`, then `$XDG_CONFIG_HOME/pdcan/config.yaml`.
The default with no absolute XDG config directory is `~/.config/pdcan/config.yaml`.
An explicit `--interface` overrides the saved interface for that invocation.

```sh
pdcan scan --save
pdcan doctor
pdcan config schema > pdcan-config.schema.json
pdcan config validate
pdcan --config ~/.config/pdcan/mini_rack.yaml -i can1 scan --save
```

Use an editor to add aliases to discovered UIDs and child 1-Wire ROMs. For example,
this deployment has one backplane and an intake temperature probe.

```yaml
schema_version: 1
interface: can0
nodes:
  '510028000e50425551333020':
    alias: rack-top
    observed:
      at: '2026-11-28T12:30:00Z'
      node_id: 32
      role: backplane
      hardware_revision: 1
      firmware_version: 0.1.10+abcdef01
    onewire:
      '280102030405069e':
        alias: intake
        last_seen_at: '2026-11-28T12:30:00Z'
```

`observed` describes the last saved scan. Subsequent scans preserve labels, comments,
manual surveys and entries for equipment that was offline. Child ROMs come from
passive 1-Wire temperature reports during the observation window (3.5 seconds by
default, adjustable with `--observe-ms`). I²C probing requires an explicit diagnostic
command. Firmware build provenance and physical slot observations appear when
reported by the hardware.

```sh
pdcan status rack-top
pdcan status uid:510028000e50425551333020
pdcan monitor --sensor intake --format jsonl --count 3
pdcan diag --node rack-top backplane-fan-tach
pdcan doctor --live --json
```

An alias or UID selects an immutable board identity. The CLI discovers its current
address for operational commands and refuses an ambiguous or unassigned route.
A numeric target such as `pdcan status 32` uses that address directly. Raw UIDs
and addresses work without a deployment file. Use `pdcan assign UID 17` to claim a
temporary individual address for a standalone carrier. `doctor` shows effective
values and their sources offline. Add `--live` for missing boards, changed addresses,
address conflicts and reported allocation faults. `config validate` also checks
cross-references and alias uniqueness.

## Common operations

```sh
pdcan scan
pdcan status 17
pdcan set-policy 17 --enabled \
  --max-voltage-mv 20000 --max-current-ma 5000 --max-power-mw 100000
pdcan set-fan 3 FAN1 --duty 70
pdcan bind 17 aabbccddeeff001122334455 0
pdcan emergency-disable all
pdcan acknowledge-resolved 17
```

Carriers are addressed as nodes, never `NODE.PORT`. Use FAN1 and FAN2 in fan commands. The wire IDs are 0 and 1 respectively. Capability discovery determines whether a command applies.

### Identify a carrier by pressing its button

Run `pdcan listen-button`, then press and release SW1 on the carrier of
interest. On a Rev A carrier with the switch unpopulated, momentarily bridge
TP29 to board ground. The command passively waits for one press and prints the
carrier's STM32 UID and current CAN node ID. Use `--json` for machine-readable
output. Carrier stable firmware 0.1.19 introduces this event. Holding the
button produces one event; the input must be released before another press.
The button identifies a board independently of LED1 and its output policy.

### Survey rack placement

`pdcan topology build` stores the manual survey in the selected deployment. For a
separate rack inventory use `pdcan topology build --output rack.yaml`. Import an
existing standalone survey with `pdcan topology import rack.yaml`. The wizard scans the bus and walks physical
slots 1 through 6 on a selected Rev A backplane. If several backplanes reply,
select one by UID or type `all`. At the prompt for an occupied slot, press the
carrier button and confirm the displayed UID. On the bench carrier, momentarily
bridge TP29 to board ground. The wizard uses discovery and unsolicited button
events; carrier firmware 0.1.19 supports both.

`e` or `empty` records an empty slot. `s` or `skip` preserves its previous
observation, or leaves a new slot unsurveyed. `undo` revisits the previous slot
on the current backplane. `finish` goes to the summary and `quit` cancels.
Confirm the final save to write the host file. Rerun with the same path to
resurvey. Moving a known UID clears its old claim when you confirm the move.
The YAML includes the scan snapshot, immutable UIDs, physical slot numbers
and observation times. `--json` also prints the saved inventory to stdout.

### Hardware maps

Run `pdcan hardware-map` to list the built-in GPIO maps offline. Use
`pdcan hardware-map 2` to select the map from node 2's advertised role, carrier
profile and hardware revision. Add `--json` for one JSON object per board.
On the Rev A backplane, FAN1 is J9 (wire ID 0, supply PWM PA2, tach PB8).
FAN2 is J11 (wire ID 1, supply PWM PA0, tach PA8). The calibration console
also accepts the original J9/J11 names. Each selected-channel log entry
includes its fan label and physical header.

### Persistent settings on the Rev A bench

Use `pdcan scan` for the MCU UID and board descriptor. On the Rev A carrier
from 0.1.23 and backplane from 0.1.9, `pdcan status NODE` reports live node
state and board info including firmware version. The status exchange carries
no UID. Carrier `output_enabled` samples the MOD1 enable GPIO and
`power_good` samples BUCK_PGOOD (PA8). A negotiated USB voltage can be read
separately. The backplane has no switched output, so its `output_enabled`
is false and `power_good` samples PGOOD_12V (PA3). A latched emergency or
unhealthy configuration sets a fault even when the board keeps answering CAN.
Earlier bench builds used fixed addresses 1 and 2. Deployable firmware claims
volatile addresses. Obtain the current addresses with `pdcan scan`, or use
deployment aliases. An unknown installed bootloader version is omitted from
the deployment snapshot. Both boards use the CONFIG flash partition.
Build the normal applications from `firmware/`.

```sh
cargo xtask firmware build carrier --release
cargo xtask firmware build backplane --release
```

On a blank carrier, MOD1 starts off. On a blank backplane, both fans start at
100%. Use the following commands with the bench carrier at node 1 and the
backplane at node 2.

```sh
pdcan set-policy 1 --enabled --max-voltage-mv 9000 --max-current-ma 2500 --max-power-mw 18000
pdcan diag carrier-settings
pdcan set-fan 2 FAN1 --duty 95
pdcan diag backplane-settings
```

On carrier 0.1.27, a request to re-enable soon after ordinary disable waits
for MOD1 to discharge. The firmware enforces at least 350 ms with PD_ENABLE
low, then applies and verifies the requested policy. The request stays in RAM
during the wait. A superseding disable or emergency cancels it; repeating the
cancelled request ID returns its earlier rejection.

The readbacks report the saved settings, generation, and emergency state.
Use the KM003C to check what MOD1 actually advertises. On cold power-up, the
carrier checks board health before applying its saved enable and limits.
Carrier 0.1.21 gives MOD1 120 ms of quiet after switching on its supply.
A single 250 ms deadline covers startup on that supply, including programming
and verifying the PDOs. On timeout the carrier drops PD_ENABLE and reports
NotReady. An explicit enable can retry on the still-powered rack. A
watchdog reset leaves MOD1 off and drives both fans at full duty on the
affected board. Each backplane setting is a fixed duty, with FAN1 on J9 and
FAN2 on J11. A manual duty override is temporary. The calibration console can save a fan policy.

```sh
pdcan emergency-disable 1
pdcan diag carrier-settings
pdcan acknowledge-resolved 1
```

Emergency disable persists across power loss. Acknowledging a carrier leaves
MOD1 off. Acknowledging a backplane leaves both fans at 100%. Send a new
policy or duty command to resume the desired operation. Older diagnostic
builds ignore these settings, so disable the carrier before downgrading.

## Passive monitor

`pdcan monitor --format jsonl` writes one JSON object per received SocketCAN frame.
Use `--count N` to stop after N records. Classic CAN, CAN FD, remote, error and
unknown frames appear in the same stream. Version 1 includes the interface,
host receipt time in Unix seconds (`timestamp_s`), numeric identifier, frame
flags, DLC, payload byte length, and hexadecimal `data`. Recognized frames
include a `decoded` object. Sensor samples include a `source` label and
`measurements` in volts, amperes, watts or degrees Celsius. The monitor sends
no requests. Another client can poll devices that only report on request.

## Backplane fan diagnostics

On the Rev A bench backplane (node 2), `pdcan diag backplane-fan-tach`
returns rising-edge counts and frequency for J9 and J11 in the latest
completed one-second window. The sequence identifies repeated reads of one
window. `max_gap_us` reports the longest interval between GPIO samples.
The first window is available about a second after application startup.

`pdcan diag fan-duty 85 100` temporarily commands 85% supply duty on FAN1
(J9) and 100% on FAN2 (J11). TIM2 switches the fan supplies at 50 Hz.
These manual duties span 0–100% to allow calibration. `pdcan diag fan-release`
resumes autonomous control immediately. A lost host lets the override expire
after 30 seconds. In ordinary operation the backplane uses its saved settings
continuously, including across cold boots and loss of CAN. Factory defaults
run both fans at full duty. During reset and early boot, both headers can be at
full duty until the application loads CONFIG. The calibrated limits and the
optional startup boost apply after that point.

### Persistent fan calibration

On a backplane supporting fan policies, inspect, save, or clear a single
channel from the shell. Supply the measured values for the fan fitted to that
header. This example assumes two tach pulses per revolution.

```sh
pdcan diag fan-policy show FAN1
pdcan diag fan-policy set FAN1 --min 89 --max 98 --running-floor 89 \
  --start 87 --full-speed-hz 61.0 --pulses-per-rev 2
pdcan set-fan 2 FAN1 --duty 95
pdcan diag fan-policy clear FAN1
```

Saving a policy brings the previous target inside the new range. Subsequent
`set-fan` commands outside the range return an error. Clearing a profile
keeps the current saved target. Readback shows the target, the currently
applied duty, the tach feedback fault, and the saved profile. The RPM estimate
is full-speed tach frequency × 60 / pulses per revolution. It assumes two
pulses per revolution unless you supply the fan's value. Supply switching can
introduce extra edges.

The minimum must be at least the measured running floor. By default it must
also cover the measured start duty. To allow gentler running after a harder
start, opt in with `--boost-seconds 1..60`. This authorizes the measured
start duty for that interval, including a start duty above the normal maximum.
A missing or unusable tach signal after the startup grace period puts that
channel at its configured maximum. The backplane holds this recovery duty
until an explicit set or resume. The startup grace is the greater of 15 seconds
and boost duration plus three seconds. Three healthy tach windows clear the
fault indication. An emergency, watchdog reset or invalid settings storage
selects full duty regardless of the configured ceiling.

When rolling back, earlier duty-only firmware can read the saved duties.
Writing settings with that older firmware discards the calibrated profiles.
The JSONL session log retains the measurements needed to recreate them.

### Interactive fan calibration

Power the backplane and run `pdcan diag fan-calibrate` with fan-policy capable firmware. The session starts both headers at 100%. Type a fan label and an
absolute percentage (for example `fan1 0`), then `+`, `-`, or a signed step
such as `+5`. Each command changes only the selected header. Wait for the
rotor to come to rest before looking for its start threshold. Once it is
running, step down to find its lowest sustained setting.

Type `mark first motion`, `mark running steadily`, `mark stalled`, or any
other observation. The timestamped JSONL log includes the selected header,
both commanded duties, the text, and a subsequent CAN reading of both tach
frequencies and the aggregate backplane INA current. `read` takes a sample
on demand. Allow two seconds after a change for a complete tach window at
the new duty. Allow longer for spin-up or coast-down.

Type `help` to repeat the startup help, including during an automatic run.
After an automatic run, `FAN1 save 89 98 no-boost` saves that fan's measured
starting duty, reliable tach floor and full-speed frequency along with the
chosen bounds. `boost` uses the measured slowest time to stable feedback,
rounded up to seconds. `boost=5` explicitly allows five seconds. An optional
final argument supplies pulses per revolution, for example
`FAN1 save 89 98 no-boost 4`. The console prints the firmware readback and
records it in the session log.

The tool renews the 30-second override while waiting for input. `quit`,
end-of-input and Ctrl-C release both overrides immediately. Loss of the host
allows the firmware override to expire. Older diagnostic images do not support
the release command. An unconfirmed release leaves the last manual command
to expire after its 30-second lease. The log path is printed at startup;
`--log PATH` selects a new file, and the default directory comes from
`BENCH_CAPTURE_DIR` or the current directory. Calibration observations do
not change persistent limits until you issue `save`.

### Automatic fan calibration

At the calibration prompt, enter `FAN1 auto` or `FAN2 auto`. This clears the
selected header's current calibration result and records the reset in the
session log. The other fan keeps its commanded duty. Each phase prints its
findings before the next begins.

1. Hold 100% for at least 30 seconds to establish a stable tach reference.
2. Descend in five percentage point steps until the tach becomes unreliable.
3. Return to full speed and verify recovery within 10% of the reference
   (with a 2 Hz tolerance at low speeds). Start up to ten points above the
   coarse boundary and descend in one-point steps. Repeat three times and
   report the highest observed running floor.
4. The fan holds full speed until you type `ready` to confirm you can watch
   it. Timing begins when the fan drive is switched off. Type `stopped` when
   the blades stop. Alternatively,
   `FAN1 auto 12` supplies a previously measured full-speed coast time of 12
   seconds. The conclusion prints the command for this fan, rounding the
   spin-down time up to a whole second. Each start trial waits the supplied or measured time plus 25% or two seconds,
   whichever margin is greater. Try duty directly from rest, first qualifying
   100%, then searching at one-point resolution for the lowest duty with
   three successful starts. The search assumes starting gets easier as duty
   increases.

The diagnostic supplies one-second edge-count windows. A step requires at
least five consecutive fresh windows, each at least 3 Hz, with limited spread
and drift. The tool discards the first two seconds after each change and
reports stale or inadequate sampling as an error. A reported floor is the
limit of reliable electrical feedback at this PWM frequency. Inspect blade
motion before adopting it as a physical stall threshold. Startup time in the
result includes the observation period needed to establish stable feedback.

`abort` returns to the prior manual duties. Normal completion also restores
those duties. `result` displays the selected header's latest successful
result, and `quit` releases the override on both channels.
The timestamped JSONL log retains raw samples, duty changes, phase transitions,
errors, and results. The routine does not persist or enable a startup boost.

## Diagnostic I2C access

The raw `diag i2c` and `diag reg` operations require a raw-access diagnostic
image. Rev A `stable-bench` firmware filters these requests and the CLI will
time out. Use its named INA237, MOD1 and settings diagnostics for readback.

Select the board with `--node UID`, its deployment alias, or its current numeric address.
Supply the peripheral's unshifted 7-bit address for every register operation or
raw transfer. The scan probes addresses 0x08 through 0x77 with address-only
writes and reports which ones acknowledge. Limit the range with `--first` and
`--last`. Scanning leaves module power as configured.

```sh
pdcan diag i2c scan --node 1
pdcan diag reg read --node 1 --addr 0x3c 0x115
pdcan diag reg read --node 2 --addr 0x40 0x3e --count 2
pdcan diag i2c transfer --node 2 --addr 0x40 --write 0x3e --read 2
```

Generic register pointers default to one byte. Use `--reg-width 2` for a
two-byte big-endian pointer. For the carrier's SW3538 at 0x3c, register
commands take logical register numbers and the firmware manages bank selection
and protected writes. Use register commands for banked access. Raw writes
that would change the bank selector are rejected.

`reg write` takes the starting register followed by one or more data bytes.
`reg update` takes the register, `--mask`, and `--value`. It updates the
selected bits in a single byte and returns the previous, written, and read-back
values. Use it on registers with ordinary read/write semantics. A combined
raw transfer uses a repeated START between the write and read. Transfers allow
up to 32 bytes in each direction. A peripheral can accept a prefix of a
multi-byte write before reporting a bus error.

After a lost CAN reply, the CLI requests the cached result. If the node
has reset or another transaction has displaced the result, it reports an
unknown outcome. Check the peripheral state before issuing another write.

## Firmware updates

```sh
pdcan firmware inspect carrier-1.0.0.pdcan
pdcan firmware status 17
pdcan firmware stage 17 carrier-1.0.0.pdcan
pdcan firmware activate 17 --allow-interruption
pdcan firmware update 17 carrier-1.0.0.pdcan --allow-interruption
pdcan firmware abort 17
```

`stage` transfers one bundle directly from the host to one node using 48-byte
chunks, an eight-frame window, and cumulative acknowledgements. The node writes
the candidate into the DFU partition and verifies its digest. The current
diagnostic receiver keeps the staging session in RAM. If the node resets before
activation, it boots the confirmed image and reports `Idle` with `staged=None`.
Run `stage` again before activating. `activate` first reads node status.
If update impact is `interrupt`, the CLI refuses activation unless the operator
passes `--allow-interruption`. `update` is only stage followed by activate; it
does not give the backplane control over a carrier.

## Errors

Clap owns syntax and argument-validation failures and exits with status 2. The
host tool uses a `thiserror` enum for operational failures. Stable categories
are `invalid_input`, `artifact`, `transport`, `timeout`, `codec`,
`node_rejected`, `interruption_required`, and `internal`. With `--json`, errors
are emitted to stderr as a stable `{ok:false,error:{code,message}}` envelope;
callers should branch on `code`, not prose. Exit statuses are respectively 2,
3, 4, 5, 6, 7, 8, and 1.

The checked-in `json-schema.json` describes the currently supported JSON
records. JSON success records are presently available for discovery; commands
without a declared JSON success record retain their human-readable output.
