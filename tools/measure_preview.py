"""Measure S3 fixture overhead on the ubuntu-24.04 x86_64 runner."""

import argparse
import json
import os
import platform
import shutil
import statistics
import subprocess
import tarfile
import tempfile
import time
import tomllib
from pathlib import Path
from typing import Any

from tools.artifacts import ROOT
from tools.native_runtime import retain_native, runtime_from_build
from tools.qualification import COVERAGE, BudgetExceeded, validate_measurement
from tools.test_bindings import isolated_environment
from tools.test_rust import build_consumer

BASELINE = COVERAGE["baseline"]


def listener(source: Path, work: Path) -> Path:
    work.mkdir()
    manifest = tomllib.loads((source / "Cargo.toml").read_text())
    tokio = manifest["workspace"]["dependencies"]["tokio"]["version"]

    (work / "Cargo.toml").write_text(
        '[package]\nname = "ordinary-listener"\nversion = "0.0.0"\nedition = "2024"\n'
        "\n[dependencies]\n"
        f"mikrio = {{ path = {json.dumps(str(source / 'crates/mikrio'))} }}\n"
        f'tokio = {{ version = "{tokio}", features = ["macros", "rt"] }}\n',
        encoding="utf-8",
        newline="\n",
    )

    (work / "src").mkdir()
    shutil.copy2(ROOT / "tests/sdk/performance/listener.rs", work / "src/main.rs")
    shutil.copy2(ROOT / "rust-toolchain.toml", work)
    shutil.copy2(ROOT / "tests/sdk/rust/build.rs", work)
    shutil.copy2(source / "Cargo.lock", work)
    lock = tomllib.loads((work / "Cargo.lock").read_text())

    approved = {
        (item["name"], item["version"], item["source"], item["checksum"])
        for item in lock["package"]
        if "source" in item
    }

    output = build_consumer(work, dict(os.environ), approved, offline=True)
    records = [json.loads(line) for line in output.splitlines() if line.startswith("{")]
    (binary,) = [Path(row["executable"]) for row in records if row.get("executable")]
    installed = work / "installed" / binary.name
    installed.parent.mkdir()
    retain_native(binary, installed, runtime=runtime_from_build(records))
    return installed


def worker(python: Path, mode: str, argument: Path | int) -> Any:
    with tempfile.TemporaryDirectory() as temporary:
        env = isolated_environment(Path(temporary))
        env["TMPDIR"] = temporary
        probe = ROOT / "tests/sdk/performance/measure.py"

        output = subprocess.run(
            [python, "-I", probe, mode, str(argument)],
            cwd=temporary,
            env=env,
            capture_output=True,
            timeout=1200,
        )

        if output.returncode:
            raise RuntimeError(f"{mode} measurement failed")

        return json.loads(output.stdout)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)

    parser.add_argument(
        "--python",
        type=Path,
        required=True,
        help="Interpreter with the optimized wheel and locked boto3 installed",
    )

    parser.add_argument("--cli", type=Path, required=True, help="Extracted release CLI")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()

    if platform.system() != "Linux" or platform.machine() != "x86_64":
        raise SystemExit("use the ubuntu-24.04 x86_64 reference runner")

    release = platform.freedesktop_os_release()

    if release.get("ID") != "ubuntu" or release.get("VERSION_ID") != "24.04":
        raise SystemExit("use Ubuntu 24.04 for comparable measurements")

    python, cli = args.python.absolute(), args.cli.resolve(strict=True)
    fixture, sdk, runtime = worker(python, "versions", cli)

    with tempfile.TemporaryDirectory() as root:
        work = Path(root)
        archive = work / "baseline.tar"

        subprocess.run(
            ["git", "archive", "-o", str(archive), BASELINE], cwd=ROOT, check=True
        )

        with tarfile.open(archive) as source:
            source.extractall(work / "baseline", filter="data")

        binaries = {
            "baseline": listener(work / "baseline", work / "old"),
            "candidate": listener(ROOT, work / "new"),
        }

        started = time.monotonic()
        cycles = worker(python, "cycles", cli)
        streaming = [worker(python, "stream", size) for size in (16, 256)]
        pairs = []

        for index in range(5):
            order = tuple(binaries) if index % 2 == 0 else tuple(reversed(binaries))

            pairs.append(
                {name: worker(python, "throughput", binaries[name]) for name in order}
            )

        regression = [
            100 * (1 - pair["candidate"] / pair["baseline"]) for pair in pairs
        ]

        report = {
            "case": "A18",
            "result": "pass",
            "duration_ms": round((time.monotonic() - started) * 1000),
            "suite": "performance",
            "fixture": fixture,
            "protocol": 1,
            "sdk": sdk,
            "runtime": runtime,
            "runner": "ubuntu-24.04",
            "stream_mib": [16, 256],
            "concurrency": 1,
            "cycles_per_entry": 100,
            "arch": platform.machine(),
            "baseline": BASELINE,
            "cycles": cycles,
            "rss_kib": streaming,
            "additional_rss_kib": streaming[1] - streaming[0],
            "paired_operations_per_second": pairs,
            "median_regression_percent": statistics.median(regression),
        }

        try:
            validate_measurement(report)
        except BudgetExceeded:
            report["result"] = "fail"
            args.output.write_text(json.dumps(report, indent=2) + "\n")
            raise

        args.output.write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()
