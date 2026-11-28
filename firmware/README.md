# Firmware

This Cargo workspace targets the finalized Generation-2 hardware. Every backplane
and carrier is an independent STM32C092GCU6 CAN-FD node. I2C is board-local; the
host addresses nodes directly for control, telemetry, commissioning, and
application firmware updates.

## Workspace

- `backplane/`: backplane hardware contract and Embassy application target.
- `carrier/`: current SW3538 carrier contract and Embassy application target.
- `bootloader/`: common Embassy Boot swap/rollback bootloader.
- `crates/pdcan-types/`: shared role, capability, policy, telemetry, and update types.
- `crates/pdcan-protocol/`: strict CAN-FD codecs and message catalog.
- `crates/pdcan-core/`: transport-independent safety, commissioning, and update state machines.
- `crates/pdcan-drivers/`: INA237, DS18B20, and SW3538 drivers plus flash records.
- `crates/pdcan-artifact/`: versioned, signed-ready application update bundles.
- `tools/pdcan/`: Clap-based SocketCAN host utility with `clap_schema` discovery.
- `tools/pdcan-sim/`: deterministic Generation-2 backplane/carrier simulator.
- `xtask/`: CI, embedded builds, size gates, bundle construction, and DBC generation.

Firmware retains manual binary codecs; **Deku is not adopted**. See
[decision 0002](../docs/decisions/0002-do-not-use-deku-in-firmware.md) for the
rationale and supporting tests. The [benchmark report](docs/pdcan/deku-benchmark.md)
preserves the completed POWER and carrier-policy trial and reproduction commands.

## Commands

Run Cargo commands from this directory:

```sh
cargo xtask ci
cargo xtask firmware build backplane --release
cargo xtask firmware build carrier --release
cargo xtask firmware build bootloader --release
cargo xtask dbc --check
cargo run --package pdcan -- --help
cargo run --package pdcan -- schema --full
cargo run --package pdcan-sim -- --help
```

The normal `carrier` and `backplane` binaries run the Rev A CAN services.
The build task selects the `deploy` feature and size-optimizes the release against
the existing 100 KiB growth budget. Both report their factory UID and live
status, store settings, and accept application updates over CAN. The carrier
retains the bounded MOD1 startup and policy verification. The backplane owns
fan control, tach, and 1-Wire sampling. LED1 remains undriven on Rev A.
Use a separately selected `*-diag` build for raw register access or fault
injection. A deployed backplane claims its own address block on CAN. On Rev A,
run `pdcan scan` to find the carrier UID, then `pdcan assign <UID> 1` to give
it a free individual address for this boot. Rev A uses the button survey for
physical placement. See [commissioning](docs/pdcan/commissioning.md) for
address ranges, slot-capable boards, and recovery.

Build an unsigned application bundle after converting the linked application to
the raw ACTIVE-partition image expected by Embassy Boot:

```sh
cargo xtask firmware bundle carrier 1.0.0 carrier.bin carrier-1.0.0.pdcan
cargo run --package pdcan -- firmware inspect carrier-1.0.0.pdcan
```

Only Linux builds open SocketCAN interfaces. Host tests, artifact inspection,
Clap help, and schema discovery work on macOS. Embedded binaries use
`thumbv6m-none-eabi` and the `stm32c092gc` Embassy feature.

## Stable releases

Release-please tracks changes under `firmware/` as one distribution. A
`pdcan-vX.Y.Z` tag identifies the Linux x86-64 SocketCAN CLI and the two
Rev A applications built against the same protocol. The board role, profile
and partition layout are checked independently during an update. The SWD
bootloader has its own installed identity and can span application releases.

1. Use a Conventional Commit title when squash-merging a firmware or host
   change, e.g. `fix(carrier): enforce the MOD1 restart interval` or
   `feat(pdcan): add fan calibration`. A change limited to PCB or site files
   does not queue a firmware release.
2. Release-please opens or updates a release PR against `main`, updating
   `firmware/CHANGELOG.md`, `firmware/version.txt`, and the release manifest.
   Review the version and changelog and require the **Host tests, protocol
   drift, and Generation-2 builds** check. Build and bench-test the candidate
   from the release PR when the change warrants hardware validation.
3. Merging the release PR creates a tagged draft. The release workflow checks
   out that exact tag, repeats CI, builds and inspects the bundles, and
   uploads the assets and `SHA256SUMS` before publication. If this step
   fails, rerun **Release pdcan and firmware** from `main` using the existing
   draft tag. Published releases cannot be overwritten by the repair path.

Run the same packaging checks from `firmware/` on an x86-64 Linux host:

```sh
./scripts/package-release.sh "$(mktemp -d)"
```

The script stamps the CLI, deploy applications and CAN bundle manifests with
the reviewed distribution version. Ordinary local builds retain the
development versions. The downloadable `carrier-rev-a.pdcan` and
`backplane-rev-a.pdcan` files are unsigned CAN application updates.
The matching application ELFs and `bootloader-rev-a.elf` are for SWD.
`bootloader-carrier-warm-rev-a.elf` is the optional SWD bootloader for
best-effort carrier warm updates. The release excludes bench images and
raw captures. To verify downloads, fetch all assets into one directory and run
`sha256sum --check SHA256SUMS`. Use `chmod +x pdcan-linux-x86_64` before
running the downloaded CLI.

For first-time setup, enable **Allow GitHub Actions to create and approve pull
requests** if using the repository token. To have release-please PRs trigger
ordinary PR checks automatically, configure `RELEASE_PLEASE_TOKEN` with
repository contents, issues and pull-request write access. With the default
token, run the firmware CI workflow against the exact release PR head when
GitHub suppresses its event. See the [release-please action documentation](https://github.com/googleapis/release-please-action#github-credentials).

## Safety and update contract

Carrier outputs start disabled. A persisted enable is restored only after local
hardware checks and a deterministic UID-derived startup delay. Emergency and
fault handling always override policy. Backplane fans start at the safe 100%
duty state.

The host stages an image directly to the target node over CAN, verifies its
SHA-256 digest, and activates it separately. The current SW3538 profile advertises
`interrupt`, so `pdcan firmware activate` and the convenience `update` command
require `--allow-interruption`. A future profile may advertise `live` only after
its complete activation, trial-boot, failure, and rollback sequence has passed
profile-specific hardware-in-the-loop continuity testing.

### Carrier warm updates (experimental, opt-in)

Power continuity during activation is **best effort**. A connected load can
lose power. Schedule activation when the load can tolerate an interruption.
The carrier continues to advertise `interrupt` and the host requires
`--allow-interruption`.

Build the carrier bootloader, outgoing diagnostic application, and incoming
diagnostic application with `carrier-warm-update`. Run these commands from the firmware directory.

```sh
cargo build --release --target thumbv6m-none-eabi -p pdcan-bootloader --features carrier-warm-update
cargo build --release --target thumbv6m-none-eabi -p carrier-firmware --bin carrier-diag --features firmware-bin,embedded-can,carrier-warm-update
```

When an enabled carrier activates a staged image, the outgoing application
writes a one-shot SRAM marker before requesting a software reset. The
bootloader checks the reset cause, consumes the marker, and reasserts PB3
before swapping flash. The incoming application takes over the asserted pin.
Cold boot and ordinary reset default the module off.

On one carrier at 20 V and 0.50 A, the application changed from 0.1.1 to 0.1.2
with the load enabled throughout. The scope detected no falling edge through
19 V and the PD monitor recorded no renegotiation. Higher loads, watchdog
resets during the handoff, and failed-trial rollback need separate validation.

The bootloader itself is SWD-only. Initial unsigned bundles provide transfer
integrity, not sender authentication; the artifact reserves Ed25519 algorithm,
key-ID, and signature fields for later enforcement.

See [plan.md](plan.md), [the firmware architecture](docs/pdcan/firmware-architecture.md),
and [the protocol specification](docs/pdcan/protocol.md).
