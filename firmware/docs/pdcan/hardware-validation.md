# Generation-2 Firmware Hardware Validation

- Hardware under test: one mated Rev A carrier and backplane
- Scope: observations that compilation, unit tests, simulation, and fake flash
  cannot establish

A checked item needs the board revision/serial, firmware commit, supply and
load conditions, instrument setup, measured result, and pass/fail rationale.

## Rev A release evidence

The carrier with UID `520002000e50425551333020` and backplane with UID
`510028000e50425551333020` completed CAN update, trial confirmation and
discovery at 500 kbit/s arbitration and 2 Mbit/s data. With a 24 V input,
carrier 0.1.23 and backplane 0.1.9 restored a saved 9 V policy and independent
fan settings after cold boot. A loaded emergency disable dropped measured USB
VBUS from 9.109 V to 0.006 V. The emergency latch survived removal of rack
power; acknowledgement alone left the port off. The local capture is
`final-smoke-20261128T162756Z-j8g9` (Beads `2q1`, `37o`, `e8g`).

The retained-bank test used instrumented carrier 0.1.15. After an MCU-only
reset with MOD1 still powered, the before-write witnesses at base 0x24 and
extended 0x124 were 0 and 8. Writing 1 to 0x124 changed only the extended
witness. Restoring 8 returned the pair to 0 and 8 (Beads `6tk`). This run
measured register behavior. USB continuity requires its own waveform.

The normal release targets were tested as carrier **0.1.27** and backplane
**0.1.10** on the same rack. At 1 kHz, the KM003C recorded 10.695 V and
10.735 V on two 40 ms disable/enable requests to carrier 0.1.25 under a saved
9 V ceiling. No PD offer exceeded that ceiling. Carrier 0.1.27 holds MOD1 off
for at least 350 ms before reasserting PB3. On three 40 ms requests the peaks
were 9.127, 9.128 and 9.126 V with no missing meter samples. Both emergency
and ordinary disable cancelled an early enable; replaying the original nonce
left the port off. Both cold boots and all 40/150/350 ms restart checks
negotiated 9 V. Loaded telemetry, sticky emergency and explicit recovery passed
again with the BW600 set to 150 mA.

On the same backplane, the fan console recorded FAN1 at 57.0 Hz at full duty,
a 92% reliable running floor, and an 86% starting duty. Saving the 92–100%
range without a boost survived cold boot. Separate checks on both fans
rejected out-of-range requests and restored 95%/98% targets after manual
release, lease expiry and cold boot. The CAN adapter remained connected during
the host-silent checks. Two 1-Wire ROMs were exercised on a simulated bus.
Evidence: local `deploy-smoke-20261128T170513Z-dMyU/summary.json`, Beads
`rjp`, `afj`, `17z` and `0fv`.

## Common MCU, boot, and safe state

- [ ] Confirm both boards boot the common STM32C092GCU6 bootloader and their
  role-specific application from the documented flash partitions.
- [ ] Confirm the bootloader never enables carrier power output or changes a
  backplane fan from its hardware-safe state.
- [ ] Measure reset-to-application and watchdog-reset behavior, including every
  RCC reset-cause flag that firmware reports.
- [ ] Cut power during configuration erase, payload programming, and commit;
  verify the last complete record is selected and outputs remain safe.
- [ ] Verify a persisted emergency latch survives full power loss and watchdog
  reset, and explicit acknowledgement clears it without enabling an output.
- [ ] Measure stack high-water marks, worst-case interrupt latency, and watchdog
  margins under maximum CAN, sensor, LED, and flash activity.

## CAN-FD network

- [ ] Verify STM32 PB0 RX/PB1 TX and the permanently enabled TCAN3413 on both
  boards at the selected nominal/data bit rates over the intended harness.
- [ ] Verify extended CAN-FD+BRS traffic among a host, at least one backplane,
  and multiple carriers; confirm classic, standard-ID, and non-BRS traffic is
  ignored.
- [ ] Validate the commissioning claim window with startup skew, duplicate Node
  IDs, token collisions/retries, multiple backplanes, and representative load.
- [ ] Exercise error-passive, bus-off, recovery, unplug/replug, missing
  termination, and excessive-stub cases without unsafe output transitions.
- [ ] Measure emergency-command latency to each carrier's `PD_ENABLE` low state
  under idle, saturated-bus, I2C-busy, flash-write, and watchdog conditions.
- [ ] Confirm loss of any backplane does not prevent the host from addressing a
  carrier which remains powered and attached to the CAN trunk.

## Backplane

Rev A LED1 is unavailable as a status indicator. On two backplanes, PA1
reached 1.56 V with LED1 installed. On the reworked board it reached 3.34 V
after removal. The cause remains unresolved. Use CAN discovery and advancing
uptime to check firmware liveness.

- [ ] Confirm fan 0 PWM/tach is PA2/PB8 and fan 1 PWM/tach is PA0/PA8.
- [ ] Validate 3-wire fan supply-PWM polarity/frequency, tach scaling, startup,
  stall detection, and the pair's combined load on the 1 A 12 V rail.
- [ ] Confirm I2C2 PA6/PA7 communicates only with INA237 address `0x40`, and INA
  alert on PA4 wakes/flags the expected path.
- [ ] Validate the 1 mOhm shunt in narrow-range mode across expected current,
  temperature, reverse-current, overrange, and alert conditions.
- [ ] Confirm DS18B20 1-Wire on PA15 with external power, including CRC failure,
  missing sensor, conversion timeout, unplug/replug, and long-cable behavior.
- [ ] Confirm PA3 12 V power-good gating and recovery behavior.
- [ ] Verify aggregate inrush and fan startup remain within supply/backplane
  limits when several independently booting carriers are inserted.

## Current SW3538 carrier

- [ ] Confirm PB3 `PD_ENABLE` is held low before peripheral initialization and
  remains low after reset, corrupt configuration, emergency, or unrecoverable
  fault.
- [ ] Confirm PA15 `PD_PGOOD`, PC6 `PD_IRQ`, PA8 `BUCK_PGOOD`, PB5 INA alert,
  and PC15 user button against the production board. Rev A LED1 on PB8 is
  excluded from bring-up.
- [ ] Confirm I2C1 PB6/PB7 reaches only the local INA237 and SW3538 circuitry;
  inject stuck SDA/SCL and verify bounded recovery or safe disable.
- [ ] Validate the 6 mOhm INA237 configuration across output operating range and
  compare measured current/power with calibrated instruments.
- [ ] Validate SW3538 identity, unlock/bank transitions, enable/disable,
  interrupt handling, contract/fault decoding, and return to the base bank after
  interrupted transactions.
- [ ] Prove advertised fixed PDOs remain at or below 20 V, 5 A, and 100 W and
  that unsupported PPS, EPR, and nonstandard 7 A behavior cannot be enabled.
- [ ] Measure the interval from enable through policy application and confirm
  failures or timeouts return `PD_ENABLE` low.
- [ ] Verify the SW3538 profile advertises `interrupt` update impact and that the
  host refuses activation without `--allow-interruption`.

## Firmware update and rollback

- [ ] Stage valid backplane and carrier bundles from the host over CAN and
  confirm target/profile/revision/layout mismatches are rejected before write.
- [ ] Drop, duplicate, reorder, corrupt, and delay data frames; verify cumulative
  ACK/retry behavior, byte-for-byte duplicate checks, gap rejection, and final
  SHA-256 verification.
- [ ] Reset or remove power during every erase/write/finish/activate boundary;
  verify the node boots either the last confirmed image or a fully verified
  staged image, never partial data.
- [ ] Confirm staging does not interrupt normal service for both update-impact
  profiles; activation follows the profile's declared live/interrupt contract.
- [ ] Boot an intentionally unhealthy candidate and verify Embassy Boot rollback
  after the bounded confirmation window.
- [ ] Boot a healthy candidate and verify `mark_booted`, durable running-version
  metadata, subsequent reset, and another update.
- [ ] Confirm a host can update a carrier while its backplane is absent; observe
  that no backplane-to-carrier updater traffic exists.

## Release evidence

Before calling firmware production-ready, archive CAN traces, firmware bundle
hashes, flash maps, power-interruption matrix, timing distributions, thermal and
load conditions, and all deviations. Promote provisional constants only after
the measured worst case and margin have been reviewed.
