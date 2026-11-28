"""Build local-only carrier qualification images against a pinned recovery kit."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

FW = Path(__file__).resolve().parents[1] / "firmware"
KITS = FW / "target/carrier-qualification"
CURRENT = KITS / "current"
TRIALS = {"swap": "0.1.65022", "revert": "0.1.65023"}


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def verify_loader_segments(elf):
    # SWD download follows ELF physical addresses, including any flash initializer for RAM.
    headers = subprocess.check_output(["readelf", "-lW", elf], text=True)
    spans = [
        (int(parts[3], 16), int(parts[4], 16))
        for line in headers.splitlines()
        if (parts := line.split()) and parts[0] == "LOAD" and int(parts[4], 16)
    ]
    if (
        not spans
        or min(addr for addr, _ in spans) != 0x08000000
        or any(addr + size > 0x08004000 for addr, size in spans)
    ):
        raise ValueError(f"Loader would write outside the 16 KiB boot partition: {elf}")


def verify(folder):
    data = json.loads((folder / "qualification.json").read_text())
    baseline = Path(data["baseline"])
    expected = {
        "carrier-rev-a.pdcan",
        "bootloader-carrier-warm-rev-a.elf",
        "pdcan-linux-x86_64",
        "kit.json",
    }
    if set(data["recovery_hashes"]) != expected or set(data["fixtures"]) != {
        name for phase in TRIALS for name in (phase + ".elf", phase + ".pdcan")
    }:
        raise ValueError("Incomplete qualification kit")
    for directory, hashes in [
        (baseline, data["recovery_hashes"]),
        (folder, data["fixtures"]),
    ]:
        for name, checksum in hashes.items():
            if digest(directory / name) != checksum:
                raise ValueError(f"Checksum mismatch: {directory / name}")
    for elf in [
        baseline / "bootloader-carrier-warm-rev-a.elf",
        *(folder / (phase + ".elf") for phase in TRIALS),
    ]:
        verify_loader_segments(elf)
    return baseline


def prepare():
    baseline = (FW / "target/commissioning-kits/current").resolve(strict=True)
    subprocess.run(
        ["sha256sum", "--check", "--quiet", "SHA256SUMS"], cwd=baseline, check=True
    )
    release = json.loads((baseline / "kit.json").read_text())["release"].split("+")[0]
    if release in TRIALS.values():
        raise ValueError("Bench marker collides with release")
    KITS.mkdir(parents=True, exist_ok=True)
    dest = Path(tempfile.mkdtemp(prefix="images-", dir=KITS))
    target = FW / "target/thumbv6m-none-eabi/release"

    def run(*args, version=release):
        return subprocess.check_output(
            args,
            cwd=FW,
            text=True,
            env={
                **os.environ,
                "CARGO_TARGET_DIR": str(FW / "target"),
                "PDCAN_RELEASE_VERSION": version,
            },
        ).strip()

    host = next(
        s[6:] for s in run("rustc", "-vV").splitlines() if s.startswith("host: ")
    )
    objcopy = (
        Path(run("rustc", "--print", "sysroot"))
        / "lib/rustlib"
        / host
        / "bin/llvm-objcopy"
    )
    build = [
        "cargo",
        "build",
        "--locked",
        "--release",
        "--target",
        "thumbv6m-none-eabi",
        "--config",
        'profile.release.opt-level="z"',
        "--config",
        "profile.release.lto=true",
        "--config",
        "profile.release.codegen-units=1",
    ]
    hashes = {}
    for phase, version in TRIALS.items():
        loader, bundle = dest / (phase + ".elf"), dest / (phase + ".pdcan")
        run(*build, "-p", "pdcan-bootloader", "--features", f"bench-{phase}-watchdog")
        shutil.copyfile(target / "pdcan-bootloader", loader)
        raw = dest / "image.bin"
        run(objcopy, "-O", "binary", loader, raw)
        data = raw.read_bytes()
        if len(data) > 0x4000 or data[0x100:0x120] != bytes(32):
            raise ValueError("Unexpected fixture loader identity or size")
        features = "deploy,diag-watchdog-trial" if phase == "revert" else "deploy"
        app = "carrier-diag" if phase == "revert" else "carrier"
        run(
            *build,
            "-p",
            "carrier-firmware",
            "--bin",
            app,
            "--features",
            features,
            version=version,
        )
        run(objcopy, "-O", "binary", target / app, raw)
        if raw.stat().st_size > 0x1B800:
            raise ValueError("Carrier image exceeds ACTIVE")
        run("cargo", "xtask", "firmware", "bundle", "carrier", version, raw, bundle)
        info = run(
            baseline / "pdcan-linux-x86_64", "firmware", "inspect", bundle
        ).splitlines()
        if not {"role=Carrier", f"version={version}", f"sha256={digest(raw)}"} <= set(
            info
        ):
            raise ValueError(f"Unexpected {phase} bundle metadata")
        raw.unlink()
        hashes.update({p.name: digest(p) for p in (loader, bundle)})
    if len(set(hashes.values())) != 4:
        raise ValueError("Fixture images must be distinct")
    names = [
        "kit.json",
        "carrier-rev-a.pdcan",
        "bootloader-carrier-warm-rev-a.elf",
        "pdcan-linux-x86_64",
    ]
    (dest / "qualification.json").write_text(
        json.dumps(
            dict(
                baseline=str(baseline),
                recovery_hashes={n: digest(baseline / n) for n in names},
                fixtures=hashes,
            ),
            indent=2,
        )
        + "\n"
    )
    verify(dest)
    with tempfile.TemporaryDirectory(dir=KITS) as tmp:
        pointer = Path(tmp) / "current"
        pointer.symlink_to(dest)
        pointer.replace(CURRENT)
    print(dest)


if __name__ == "__main__":
    prepare()
