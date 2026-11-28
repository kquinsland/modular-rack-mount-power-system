#!/usr/bin/env bash
# Run on Linux x86-64 with firmware/rust-toolchain.toml installed.
set -euo pipefail

cd "$(dirname "$0")/.."
output=$(realpath -m "${1:?usage: package-release.sh EMPTY_OUTPUT_DIRECTORY [TAG]}")
version=$(<version.txt)
tag=${2:-pdcan-v$version}
if [[ $tag != "pdcan-v$version" ]]; then
    echo "Tag $tag disagrees with firmware/version.txt ($version)" >&2
    exit 1
fi
python3 - "$version" <<'PY'
import json
import sys
from pathlib import Path

manifest = json.loads(Path("../.release-please-manifest.json").read_text())
if manifest["firmware"] != sys.argv[1]:
    sys.exit("Release manifest disagrees with firmware/version.txt")
PY
mkdir -p "$output"
if [[ -n $(ls -A "$output") ]]; then
    echo "Use an empty output directory: $output" >&2
    exit 1
fi

host=$(rustc -vV | sed -n 's/^host: //p')
if [[ $host != x86_64-unknown-linux-gnu ]]; then
    echo "The published SocketCAN CLI is built for x86_64-unknown-linux-gnu" >&2
    exit 1
fi
# xtask resolves firmware images relative to the workspace target directory.
export CARGO_TARGET_DIR="$PWD/target"
export PDCAN_RELEASE_VERSION="$version"
llvm_bin="$(rustc --print sysroot)/lib/rustlib/$host/bin"
embedded="$CARGO_TARGET_DIR/thumbv6m-none-eabi/release"
pdcan="$CARGO_TARGET_DIR/release/pdcan"
cargo metadata --locked --format-version 1 --no-deps > /dev/null
cargo build --locked --release --package pdcan
[[ $("$pdcan" --version) == "pdcan $version" ]]
install -m 755 "$pdcan" "$output/pdcan-linux-x86_64"
cargo xtask firmware build all --release

for role in backplane carrier; do
    base="$output/$role-rev-a"
    install -m 644 "$embedded/$role" "$base.elf"
    "$llvm_bin/llvm-objcopy" -O binary "$base.elf" "$base.bin"
    cargo xtask firmware bundle "$role" "$version" "$base.bin" "$base.pdcan"
    # Bundle::parse checks integrity; also compare target, version, and raw image.
    inspected=$("$pdcan" firmware inspect "$base.pdcan")
    grep -Fxq "version=$version" <<< "$inspected"
    grep -Fxq "role=${role^}" <<< "$inspected"
    image_digest=$(sha256sum "$base.bin" | cut -d ' ' -f 1)
    grep -Fxq "sha256=$image_digest" <<< "$inspected"
    rm -- "$base.bin"
done

install -m 644 "$embedded/pdcan-bootloader" "$output/bootloader-rev-a.elf"
cargo build --locked --release --target thumbv6m-none-eabi --package pdcan-bootloader \
    --features carrier-warm-update --config 'profile.release.opt-level="z"' \
    --config profile.release.lto=true --config profile.release.codegen-units=1
install -m 644 "$embedded/pdcan-bootloader" "$output/bootloader-carrier-warm-rev-a.elf"
(cd "$output" && sha256sum -- *.elf *.pdcan pdcan-linux-x86_64 > SHA256SUMS && sha256sum --check SHA256SUMS)
