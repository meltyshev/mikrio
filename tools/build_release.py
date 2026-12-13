"""Build and test release distributions using the package tools."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import zipfile
from pathlib import Path
from urllib.parse import urlsplit

from tools.artifacts import ROOT, digest
from tools.build import run
from tools.native_runtime import TARGETS
from tools.node_packages import PUBLIC_PACKAGE_NAME, archive_name, target_metadata
from tools.package_cli import binary_names, unpack
from tools.release import inspect_sdist, read_tar_members
from tools.test_bindings import environment
from tools.version import check


def invoke(*arguments: str) -> None:
    subprocess.run([sys.executable, "-m", *arguments], cwd=ROOT, check=True)


def audit_linux_wheel(path: Path, target: str) -> Path:
    """Audit the final wheel without allowing native companion rewrites."""
    platform = "manylinux_2_28_" + ("aarch64" if target == "linux-arm64" else "x86_64")
    distribution, version, _ = path.name.split("-", 2)

    metadata_members = {
        f"{distribution}-{version}.dist-info/{name}" for name in ("WHEEL", "RECORD")
    }

    with tempfile.TemporaryDirectory(prefix="mikrio-auditwheel-") as temporary:
        run(
            [
                "auditwheel",
                "repair",
                "--only-plat",
                "--plat",
                platform,
                "--wheel-dir",
                temporary,
                str(path),
            ]
        )

        wheels = list(Path(temporary).glob("*.whl"))

        if len(wheels) != 1:
            raise ValueError("auditwheel did not produce exactly one wheel")

        with zipfile.ZipFile(path) as original, zipfile.ZipFile(wheels[0]) as repaired:
            # Repacking adds directory entries; only file contents are payloads.
            before = {
                member.filename: original.read(member)
                for member in original.infolist()
                if not member.is_dir() and member.filename not in metadata_members
            }

            after = {
                member.filename: repaired.read(member)
                for member in repaired.infolist()
                if not member.is_dir() and member.filename not in metadata_members
            }

            if before != after:
                added = sorted(after.keys() - before.keys())
                removed = sorted(before.keys() - after.keys())

                changed = sorted(
                    name
                    for name in before.keys() & after.keys()
                    if before[name] != after[name]
                )

                raise ValueError(
                    "auditwheel changed wheel payload: "
                    f"added={added}, removed={removed}, changed={changed}"
                )

        destination = path.parent / wheels[0].name
        shutil.copyfile(wheels[0], destination)

        if destination != path:
            path.unlink()

    return destination


def build_native(
    target: str, destination: Path, *, go: str | None = None, attachments: bool = False
) -> None:
    version = check()

    npm = "npm.cmd" if os.name == "nt" else "npm"
    os.environ["PYO3_PYTHON"] = sys.executable
    os.environ["PYO3_BUILD_EXTENSION_MODULE"] = "1"

    for kind in ("cli", "ffi", "node", "python"):
        invoke(
            "tools.build",
            kind,
            "--target",
            TARGETS[target],
            "--output",
            str(destination),
            "--npm",
            npm,
        )

    wheels = list(destination.glob("*.whl"))

    if len(wheels) != 1:
        raise ValueError("expected exactly one native wheel")

    wheel = (
        audit_linux_wheel(wheels[0], target)
        if target.startswith("linux-")
        else wheels[0]
    )

    invoke("tools.test_bindings", "python", str(wheel))

    public_package = destination / archive_name(PUBLIC_PACKAGE_NAME, version)

    native_package = destination / archive_name(
        target_metadata(target)["name"], version
    )

    if set(destination.glob("*.tgz")) != {public_package, native_package}:
        raise ValueError("expected the public and matching native npm archives")

    invoke(
        "tools.test_bindings",
        "node",
        str(public_package),
        "--native",
        str(native_package),
        "--npm",
        npm,
    )

    if attachments:
        invoke(
            "tools.test_bindings",
            "attachments",
            str(public_package),
            "--native",
            str(native_package),
        )

    invoke(
        "tools.test_ffi",
        str(destination / f"mikrio-c-{version}-{target}.tar.gz"),
        *(["--go", go] if go else []),
    )

    archive = destination / f"mikrio-cli-{version}-{target}.tar.gz"
    test_cli(archive, target, version)

    (destination / "SHA256SUMS").write_text(
        "".join(
            f"{digest(path)}  {path.name}\n"
            for path in sorted(destination.iterdir())
            if path.name != "SHA256SUMS"
        ),
        encoding="utf-8",
        newline="\n",
    )


def test_cli(archive: Path, target: str, version: str) -> None:
    """Exercise the extracted executable without a loader-path override."""
    contents = read_tar_members(archive)

    metadata = json.loads(
        next(
            value
            for name, value in contents.items()
            if name.endswith("/mikrio-build.json")
        )
    )

    with tempfile.TemporaryDirectory(prefix="mikrio-cli-test-") as temporary:
        installed = unpack(archive, Path(temporary) / "installed", metadata)
        executable = installed / binary_names(target)[0]

        reported = subprocess.check_output(
            [str(executable), "--version"],
            cwd=temporary,
            env=environment(),
            encoding="utf-8",
        )

        if version not in reported.split():
            raise ValueError("installed CLI reports a different version")

        subprocess.run(
            [
                str(executable),
                "init",
                str(Path(temporary) / "store"),
                "--bucket",
                "release-check",
            ],
            cwd=temporary,
            env=environment(),
            stdout=subprocess.DEVNULL,
            check=True,
        )

        test_fixtures(executable, Path(temporary))

        damaged = Path(temporary) / "missing-companion"
        damaged.mkdir()
        probe = Path(shutil.copy2(executable, damaged))
        companion = binary_names(target)[1]

        for missing in (True, False):
            if not missing:
                # A native executable for this target has the wrong library ABI.
                shutil.copyfile(executable, damaged / companion)

            result = subprocess.run(
                [str(probe), "--version"],
                env=environment(),
                cwd=damaged,
                capture_output=True,
                timeout=30,
            )

            if result.returncode == 0 or result.stdout:
                raise ValueError("damaged CLI installation reached normal startup")

            if target == "windows-x86_64":
                # DLL load failures can precede main and have no diagnostics.
                if (result.returncode & 0xFFFFFFFF) not in {
                    0xC0000135,
                    0xC000007B,
                    0xC0000139,
                    0xC000012F,
                }:
                    raise ValueError("unexpected Windows loader status")
            elif companion.encode() not in result.stderr:
                raise ValueError("loader failure did not identify the SQLite companion")


def test_fixtures(executable: Path, directory: Path) -> None:
    """Check both process clients with only staged inputs and the installed pair."""
    fixtures = directory / "fixtures"
    fixtures.mkdir(mode=0o700)

    env = dict(
        environment(), TMPDIR=str(fixtures), TEMP=str(fixtures), TMP=str(fixtures)
    )

    with tempfile.TemporaryFile() as diagnostics:
        pipe = subprocess.Popen(
            [str(executable), "test", "stdio"],
            cwd=directory,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=diagnostics,
        )

        watchdog = threading.Timer(60, pipe.kill)
        watchdog.start()

        try:
            with pipe:
                check_controller(pipe)
        finally:
            watchdog.cancel()
            watchdog.join()

        if pipe.returncode or diagnostics.tell() or any(fixtures.iterdir()):
            raise ValueError("installed controller failed to exit cleanly")

    for name in ("cli_fixture.py", "http_sigv4.py"):
        shutil.copyfile(ROOT / "tests/contract" / name, directory / name)

    shutil.copyfile(ROOT / "examples/scenarios/retry.json", directory / "retry.json")

    child = subprocess.run(
        [
            str(executable),
            "test",
            "run",
            "--scenario",
            "retry.json",
            "--",
            sys.executable,
            "-E",
            "-s",
            "-B",
            "cli_fixture.py",
        ],
        cwd=directory,
        env=env,
        capture_output=True,
        timeout=60,
    )

    if child.returncode or child.stdout or child.stderr or any(fixtures.iterdir()):
        raise ValueError("installed scenario failed to exit cleanly")


def check_controller(pipe: subprocess.Popen[bytes]) -> None:
    """Keep the handshake private and send only one command at a time."""
    assert pipe.stdin is not None and pipe.stdout is not None
    scenario = {"schemaVersion": 1, "buckets": ["photos"]}

    for index, op in enumerate(("open", "verify", "close"), 1):
        command: dict[str, object] = {"schemaVersion": 1, "id": index, "op": op}

        if op == "open":
            command["args"] = {"scenario": scenario}

        pipe.stdin.write(json.dumps(command).encode() + b"\n")
        pipe.stdin.flush()
        line = pipe.stdout.readline(512 * 1024)

        try:
            reply = json.loads(line)

            if (
                not line.endswith(b"\n")
                or type(reply["schemaVersion"]) is not int
                or reply["schemaVersion"] != 1
                or type(reply["id"]) is not int
                or reply["id"] != index
                or "error" in reply
            ):
                raise ValueError

            result = reply["result"]

            if op == "open":
                endpoint = result["endpoint"]
                port = urlsplit(endpoint).port

                if not port or endpoint != f"http://127.0.0.1:{port}":
                    raise ValueError
            elif result["rules"] != [] or (
                op == "close" and result["closed"] is not True
            ):
                raise ValueError
        except (AttributeError, KeyError, TypeError, ValueError):
            raise ValueError("invalid installed controller reply") from None

    if pipe.stdout.read(1):
        raise ValueError("unexpected installed controller output")


def build_sources(destination: Path) -> None:
    invoke("tools.build", "rust", "--output", str(destination))

    # Existing maintained crate versions retain their original registry bytes.
    invoke("tools.publish", "reuse-crates", str(destination))
    invoke("tools.test_rust", str(destination))

    invoke("tools.build", "sdist", "--output", str(destination))
    sdist = destination / f"mikrio-{check()}.tar.gz"
    inspect_sdist(read_tar_members(sdist), check())

    with tempfile.TemporaryDirectory(prefix="mikrio-sdist-test-") as temporary:
        directory = Path(temporary)

        with tarfile.open(sdist) as archive:
            archive.extractall(directory, filter="data")

        source = directory / f"mikrio-{check()}"
        output = directory / "wheels"

        run(
            [
                sys.executable,
                "-m",
                "maturin",
                "build",
                "--release",
                "--locked",
                "--interpreter",
                sys.executable,
                "--out",
                str(output),
            ],
            cwd=source,
        )

        wheels = list(output.glob("*.whl"))

        if len(wheels) != 1:
            raise ValueError("sdist did not produce exactly one wheel")

        invoke("tools.test_bindings", "python", str(wheels[0]))

    # Cargo's intermediate files are not distribution artifacts.
    shutil.rmtree(destination / "cargo")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("kind", choices=("native", "sources"))
    parser.add_argument("--target", choices=tuple(TARGETS))
    parser.add_argument("--output", type=Path, default=ROOT / "dist")

    parser.add_argument(
        "--go", help="Also test the native C archive with this Go executable"
    )

    parser.add_argument(
        "--attachments",
        action="store_true",
        help="Also test the installed Node.js attachment example",
    )

    arguments = parser.parse_args()

    if arguments.kind == "sources" and (
        arguments.target or arguments.go or arguments.attachments
    ):
        parser.error("source builds do not accept native target or consumer options")

    destination = arguments.output.resolve()

    if destination.exists() and any(destination.iterdir()):
        parser.error("release builds require an empty output directory")

    os.environ.setdefault("CARGO_TARGET_DIR", str(ROOT / "target"))

    if arguments.kind == "sources":
        build_sources(destination)
    elif arguments.target:
        build_native(
            arguments.target,
            destination,
            go=arguments.go,
            attachments=arguments.attachments,
        )
    else:
        parser.error("native builds require --target")


if __name__ == "__main__":
    main()
