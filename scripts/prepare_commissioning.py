# /// script
# requires-python = ">=3.11"
# dependencies = ["intelhex==2.3.0"]
# ///
"""Build a checksummed Rev A qualification kit without opening bench devices."""

import hashlib
import json
import os
from pathlib import Path
import struct
import subprocess
import tempfile

from intelhex import IntelHex

FW = Path(__file__).resolve().parents[1] / "firmware"
KIT = FW / "target/commissioning-kits"
BASELINE = (
    "0.1.65021"  # Bench-only backplane marker; OTA installs the normal distribution.
)


def run(*args, env=None):
    return subprocess.run(
        args, cwd=FW, check=True, env=env, text=True, stdout=subprocess.PIPE
    ).stdout.strip()


def prepare():
    KIT.mkdir(parents=True, exist_ok=True)
    dest = Path(tempfile.mkdtemp(prefix="rev-a-", dir=KIT))
    version = (FW / "version.txt").read_text().strip()
    if version == BASELINE:
        raise ValueError(
            "The baseline and release must have different observable versions"
        )
    env = {**os.environ, "CARGO_TARGET_DIR": str(FW / "target")}
    run("bash", "scripts/package-release.sh", dest, env=env)
    run(
        "cargo",
        "xtask",
        "firmware",
        "build",
        "backplane",
        "--release",
        env={**env, "PDCAN_RELEASE_VERSION": BASELINE},
    )
    host = next(
        s[6:] for s in run("rustc", "-vV").splitlines() if s.startswith("host: ")
    )
    objcopy = (
        Path(run("rustc", "--print", "sysroot"))
        / "lib/rustlib"
        / host
        / "bin/llvm-objcopy"
    )

    def binary(elf):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "image"
            run(objcopy, "-O", "binary", elf, out)
            return out.read_bytes()

    boot = binary(dest / "bootloader-rev-a.elf")
    record = boot[0x100:0x120]
    if (
        len(boot) > 0x4000
        or struct.unpack_from("<I", boot)[0] != 0x200077F0
        or record[:5] != b"PDBL\x02"
        or record[5] not in (1, 3)
        or any(a ^ b != 255 for a, b in zip(record[:16], record[16:]))
    ):
        raise ValueError("Bootloader layout or build identity mismatch")
    suffix = "+" + record[12:16].hex() + (".dirty" if record[5] == 3 else "")
    loader_version = ".".join(map(str, struct.unpack_from("<3H", record, 6))) + suffix
    for role, elf in [
        ("carrier", dest / "carrier-rev-a.elf"),
        ("backplane", FW / "target/thumbv6m-none-eabi/release/backplane"),
    ]:
        app = binary(elf)
        if (
            len(app) > 0x1B800
            or not 0x08006000 <= struct.unpack_from("<I", app, 4)[0] < 0x08021800
        ):
            raise ValueError(f"Unexpected ACTIVE partition image for {role}")
        # This carrier previously ran the opt-in warm loader in the ksn bench test.
        loader = (
            binary(dest / "bootloader-carrier-warm-rev-a.elf")
            if role == "carrier"
            else boot
        )
        if len(loader) > 0x4000 or loader[0x100:0x120] != record:
            raise ValueError(f"Wrong boot identity or size for {role}")
        image = IntelHex()
        image.puts(0x08000000, loader)
        image.puts(0x08006000, app)
        image.write_hex_file(str(dest / f"{role}-bootstrap.hex"))
    files = [
        "pdcan-linux-x86_64",
        "backplane-rev-a.pdcan",
        "backplane-bootstrap.hex",
        "carrier-bootstrap.hex",
    ]
    manifest = dict(
        release=version + suffix,
        baseline=BASELINE + suffix,
        loader=loader_version,
        sha256={
            name: hashlib.sha256((dest / name).read_bytes()).hexdigest()
            for name in files
        },
    )
    (dest / "kit.json").write_text(json.dumps(manifest, indent=2) + "\n")
    # Replace the pointer only after all builds and checks succeed. Each kit is immutable.
    with tempfile.TemporaryDirectory(dir=KIT) as tmp:
        link = Path(tmp) / "current"
        link.symlink_to(dest.name)
        link.replace(KIT / "current")
    print(dest)


if __name__ == "__main__":
    prepare()
