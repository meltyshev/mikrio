"""Run SDK interoperability checks against owned local fixtures."""

from __future__ import annotations

import argparse
import contextlib
import importlib.metadata
import json
import os
import platform
import queue
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import tomllib
from pathlib import Path
from typing import Any

from tests.sdk.observations import observe
from tools.artifacts import ROOT
from tools.build import host_target, run
from tools.native_runtime import (
    TARGETS,
    retain_native,
    runtime_from_build,
    stage_runtime,
)
from tools.node_packages import native_manifest
from tools.qualification import (
    check_diagnostics,
    count_attempts,
    required_cases,
    run_sdk_tests,
    sdk_results,
    validate,
)
from tools.test_bindings import isolated_environment


def cargo_records(
    arguments: list[str], *, offline: bool, release: bool = False
) -> list[dict[str, Any]]:
    command = [
        "cargo",
        *arguments,
        "--locked",
        "--message-format=json-render-diagnostics",
    ]

    if offline:
        command.append("--offline")

    if release:
        command.append("--release")

    output = run(command)
    return [json.loads(line) for line in output.splitlines() if line.startswith("{")]


def build_fixture(mode: str, offline: bool, release: bool) -> tuple[Path, Path]:
    if mode == "stdio":
        command = ["build", "-p", "mikrio-cli", "--bin", "mikrio"]
    else:
        package = "mikrio" if mode in {"listener", "testing"} else "mikrio-http"
        command = ["test", "-p", package, "--no-run"]

        if mode == "testing":
            command += ["--features", "testing", "--test", "testing"]
        elif mode == "listener":
            command += ["--test", "listener_sdk"]
        else:
            command.append("--lib")

    records = cargo_records(command, offline=offline, release=release)
    runtime = runtime_from_build(records)
    candidates = []

    for item in records:
        if item.get("reason") == "compiler-artifact" and item.get("executable"):
            candidates.append(Path(item["executable"]))

    if len(candidates) != 1:
        raise ValueError("missing or ambiguous SDK fixture executable")

    return candidates[0], runtime


def python_suite(env: dict[str, str], *cases: str, timeout: int) -> None:
    run_sdk_tests(
        [sys.executable, "-m", "unittest", "-v", *cases],
        ROOT / "tests/sdk",
        env,
        "unittest",
        timeout=timeout,
    )


def node_suite(node: str, env: dict[str, str], suite: str, *, timeout: int) -> None:
    run_sdk_tests(
        [
            node,
            "--test",
            "--test-concurrency=1",
            "--test-reporter=tap",
            f"dist/http-{suite}.test.mjs",
        ],
        ROOT / "tests/sdk/node",
        env,
        "node",
        timeout=timeout,
    )


def test_embedded(node: str, offline: bool, release: bool) -> None:
    """Run both SDKs through the CLI and the in-process transports."""

    command = [
        "build",
        "-p",
        "mikrio-python",
        "-p",
        "mikrio-node",
        "-p",
        "mikrio-cli",
        "--features",
        "s3-fixture",
    ]

    os.environ["PYO3_PYTHON"] = sys.executable
    os.environ["PYO3_BUILD_EXTENSION_MODULE"] = "1"
    records = cargo_records(command, offline=offline, release=release)
    runtime = runtime_from_build(records)

    def library(name: str) -> Path:
        paths = [
            Path(path)
            for record in records
            if record["reason"] == "compiler-artifact"
            and record["target"]["name"] == name
            for path in record["filenames"]
            if path.endswith((".so", ".dylib", ".dll"))
        ]

        if len(paths) != 1:
            raise ValueError(f"missing or ambiguous {name} fixture")

        return paths[0]

    with tempfile.TemporaryDirectory(prefix="mikrio-embedded-") as temporary:
        directory = Path(temporary)
        env = isolated_environment(directory)

        (binary,) = [
            Path(record["executable"])
            for record in records
            if record["reason"] == "compiler-artifact"
            and record["target"]["name"] == "mikrio"
            and record["executable"]
        ]

        (directory / "bin").mkdir()

        launcher = retain_native(
            binary, directory / "bin" / binary.name, runtime=runtime
        )

        for program, script in (
            (sys.executable, "python/s3_run.py"),
            (node, "node/s3-run.mjs"),
        ):
            for flags in (
                (),
                ("--write-mode", "write-back", "--no-worker"),
                ("--write-mode", "write-back", "--offline"),
            ):
                subprocess.run(
                    [
                        str(launcher),
                        "s3",
                        "run",
                        "launcher" if not flags else "outbox",
                        *flags,
                        "--bucket",
                        "field-photos",
                        "--region",
                        "eu-west-1",
                        "--expected-bucket-owner",
                        "012345678901",
                        "--",
                        program,
                        str(ROOT / "tests/sdk" / script),
                        *flags,
                    ],
                    cwd=directory,
                    env=env,
                    check=True,
                    timeout=60,
                )

        python = shutil.copytree(
            ROOT / "packages/python/mikrio",
            directory / "mikrio",
            ignore=shutil.ignore_patterns(
                "__pycache__", "*.so", "*.pyd", "*.dll", "*.dylib"
            ),
        )

        extension = "_native.pyd" if os.name == "nt" else "_native.so"
        retain_native(library("_native"), python / extension, runtime=runtime)

        subprocess.run(
            [sys.executable, str(ROOT / "tests/sdk/python/s3_store.py")],
            cwd=directory,
            env={**env, "PYTHONPATH": str(directory)},
            check=True,
            timeout=300,
        )

        dist = directory / "dist"

        run(
            [
                node,
                "node_modules/typescript-compiler/bin/tsc",
                "-p",
                "packages/node/tsconfig.json",
                "--outDir",
                str(dist),
            ]
        )

        manifest = directory / "package.json"
        shutil.copy2(ROOT / "packages/node/package.json", manifest)
        package = json.loads(manifest.read_text(encoding="utf-8"))
        host = host_target()
        matrix = next(key for key, target in TARGETS.items() if target == host)
        native = native_manifest(package["version"], matrix, package["engines"])
        implementation = directory / "node_modules" / native["name"]
        implementation.mkdir(parents=True)

        (implementation / "package.json").write_text(
            json.dumps(native), encoding="utf-8"
        )

        retain_native(
            library("mikrio_node"), implementation / "mikrio.node", runtime=runtime
        )

        subprocess.run(
            [node, str(ROOT / "tests/sdk/node/s3-store.mjs"), str(dist)],
            cwd=directory,
            env=env,
            check=True,
            timeout=300,
        )


def test_stdio(binary: Path, runtime: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="mikrio-stdio-") as temporary:
        directory = Path(temporary).resolve()
        stage_runtime(runtime, directory)
        executable = shutil.copy2(binary, directory / binary.name)
        env = isolated_environment(directory)
        env["MIKRIO_CLI_TEST_BINARY"] = str(executable)

        python_suite(env, "test_http_stdio", "test_http_controls", timeout=300)


def test_preview(
    binary: Path, runtime: Path, node: str, go: str, offline: bool
) -> None:
    with tempfile.TemporaryDirectory(prefix="mikrio-preview-") as temporary:
        directory = Path(temporary).resolve()
        stage_runtime(runtime, directory)
        cli = shutil.copy2(binary, directory / binary.name)
        env = isolated_environment(directory)
        manifest = ROOT / "tests/sdk/rust/Cargo.toml"

        records = cargo_records(
            ["build", "--manifest-path", str(manifest)], offline=offline
        )

        (consumer,) = [
            Path(row["executable"]) for row in records if row.get("executable")
        ]

        rust = directory / "rust"
        stage_runtime(runtime_from_build(records), rust)
        shutil.copy2(consumer, rust / consumer.name)
        go_binary = directory / ("sdk-go.exe" if os.name == "nt" else "sdk-go")

        run(
            [go, "build", "-mod=readonly", "-o", str(go_binary), "."],
            cwd=ROOT / "tests/sdk/go",
        )

        results = Path(
            os.environ.get("MIKRIO_PREVIEW_RESULTS", directory / "results")
        ).resolve()

        results.mkdir(exist_ok=True)

        node_sdk = json.loads(
            (
                ROOT / "tests/sdk/node/node_modules/@aws-sdk/client-s3/package.json"
            ).read_bytes()
        )

        rust_lock = tomllib.loads(manifest.with_name("Cargo.lock").read_text())

        rust_sdk = next(
            package["version"]
            for package in rust_lock["package"]
            if package["name"] == "aws-sdk-s3"
        )

        go_sdk = (
            run(
                [
                    go,
                    "list",
                    "-mod=readonly",
                    "-m",
                    "-f",
                    "{{.Version}}",
                    "github.com/aws/aws-sdk-go-v2/service/s3",
                ],
                cwd=ROOT / "tests/sdk/go",
            )
            .strip()
            .removeprefix("v")
        )

        versions = {
            "python": [importlib.metadata.version("boto3"), platform.python_version()],
            "node": [
                node_sdk["version"],
                run([node, "--version"]).strip().removeprefix("v"),
            ],
            "go": [go_sdk, run([go, "env", "GOVERSION"]).strip().removeprefix("go")],
            "rust": [rust_sdk, run(["rustc", "--version"]).split()[1]],
        }

        env.update(
            MIKRIO_CLI_TEST_BINARY=str(cli),
            MIKRIO_PREVIEW_RESULTS=str(results),
            PREVIEW_VERSIONS=json.dumps(versions),
            PREVIEW_NODE=node,
            PREVIEW_NODE_SCRIPT=str(ROOT / "tests/sdk/node/dist/pipe.mjs"),
            PREVIEW_GO=str(go_binary),
            PREVIEW_RUST=str(rust / consumer.name),
        )

        poison = directory / "invalid-config"
        poison.write_text("[invalid-profile", encoding="ascii")

        env.update(
            AWS_PROFILE="missing-profile",
            AWS_CONFIG_FILE=str(poison),
            AWS_SHARED_CREDENTIALS_FILE=str(poison),
            AWS_EC2_METADATA_DISABLED="false",
            AWS_EC2_METADATA_SERVICE_ENDPOINT="http://127.0.0.1:1",
            AWS_ENDPOINT_URL="http://127.0.0.1:1",
            AWS_ACCESS_KEY_ID="access-sentinel",
            AWS_SECRET_ACCESS_KEY="secret-sentinel",
            HTTP_PROXY="http://127.0.0.1:1",
            HTTPS_PROXY="http://127.0.0.1:1",
            NO_PROXY="",
        )

        python_suite(env, "test_preview.PreviewTests", timeout=1200)

        cancellation = subprocess.run(
            [env["PREVIEW_RUST"], "embedded", "cancel"],
            input=b'{"schemaVersion":1,"buckets":["photos"]}',
            cwd=directory,
            env=env,
            capture_output=True,
            check=True,
            timeout=30,
        )

        check_diagnostics(cancellation.stdout + cancellation.stderr)

        if json.loads(cancellation.stdout) != {}:
            raise ValueError("unexpected Rust cancellation result")

        if env.get("MIKRIO_PREVIEW_LONG") == "1":

            def cleanup() -> int:
                completed = subprocess.run(
                    [
                        go,
                        "test",
                        "-json",
                        "-mod=readonly",
                        "-tags=preview",
                        "-parallel=16",
                        "-count=1",
                        "-run",
                        "^Test(PrivateFixtures|CleanupAfterFailure)$",
                        ".",
                    ],
                    cwd=ROOT / "tests/sdk/go",
                    env=env,
                    capture_output=True,
                    timeout=300,
                    check=True,
                )

                check_diagnostics(completed.stdout + completed.stderr)
                return verify_go_fixtures(completed.stdout)

            sdk, runtime_version = versions["go"]
            observe("go", "pipe", "cleanup", sdk, runtime_version, cleanup, env=env)

        required = {
            identity
            for identity in required_cases(env.get("MIKRIO_PREVIEW_LONG") == "1")
            if identity[:2] not in {("python", "embedded"), ("node", "embedded")}
        }

        validate(sdk_results(results, required), required)


def verify_go_fixtures(output: bytes) -> int:
    expected = [
        "TestCleanupAfterFailure",
        "TestPrivateFixtures",
        *(f"TestPrivateFixtures/fixture-{i:02}" for i in range(16)),
    ]

    passed = []
    observed = []

    for line in output.splitlines():
        event = json.loads(line)

        if event["Action"] in {"skip", "fail"}:
            raise ValueError("parallel Go fixture skipped or failed")

        if event.get("Test") and event["Action"] == "pass":
            passed.append(event["Test"])

        if event["Action"] == "output":
            match = re.search(r"observed (\d+) requests$", event["Output"].rstrip())

            if match:
                observed.append((event["Test"], int(match[1])))

    if sorted(passed) != expected or sorted(observed) != [
        (name, 3) for name in expected[2:]
    ]:
        raise ValueError("missing or duplicate parallel Go fixture results")

    return sum(count for _, count in observed)


def junit_failures(output: bytes) -> list[str]:
    """Keep SDK messages, test arguments and request data out of CI logs."""
    source = b"MethodSource [className = 'UploadTest', methodName = '"
    failures = []

    for case in output.split(source)[1:]:
        method = case.partition(b"'")[0]

        if method not in {b"synchronous", b"asynchronous"}:
            continue

        errors = re.findall(
            rb"^ +(?:=> |Caused by: )(?:[a-z]\w*\.)+([A-Z]\w{0,80}(?:Exception|Error))(?=:|\r?$)",
            case,
            re.MULTILINE,
        )
        failure = b"UploadTest." + method

        if errors:
            failure += b" " + b" -> ".join(errors)

        # A suppressed cleanup error can precede the cause of the test failure.
        for cause in reversed(case.split(b"Caused by: ")):
            frame = re.search(
                rb"^ +[\w$.]+\(((?:UploadTest|Consumer|Connection|S3Extension)\.java:\d{1,5})\)\r?$",
                cause.partition(b"Suppressed: ")[0],
                re.MULTILINE,
            )

            if frame:
                failure += b" at " + frame[1]
                break

        failures.append(failure.decode("ascii"))

    return list(dict.fromkeys(failures))


def verify_invocations(
    name: str, output: bytes, directory: Path, *, returncode: int = 0
) -> int:
    check_diagnostics(output)

    if returncode:
        message = f"{name} framework checks failed (exit {returncode})"

        if name == "java":
            message = "\n".join([message, *junit_failures(output)])

        raise ValueError(message)

    if name == "java":
        summaries = re.findall(rb"\[\s*(\d+) tests (\w+)\s*\]", output)

        if summaries != [
            (b"4", b"found"),
            (b"0", b"skipped"),
            (b"4", b"started"),
            (b"0", b"aborted"),
            (b"4", b"successful"),
            (b"0", b"failed"),
        ]:
            raise ValueError("incomplete JUnit checks")

        names = ["sync-1", "sync-2", "first", "second"]
        return count_attempts(directory, names, 2)

    summary = (
        rb"Total:\s*(\d+),\s*Errors:\s*(\d+),\s*Failed:\s*(\d+),"
        rb"\s*Skipped:\s*(\d+),\s*Not Run:\s*(\d+)"
    )

    if re.findall(summary, output) != [(b"1", b"0", b"0", b"0", b"0")]:
        raise ValueError("incomplete xUnit checks")

    return count_attempts(directory, ["transfer"], 1)


def java_commands(consumer: Path) -> tuple[list[str], list[str]]:
    """Build the SDK consumer and JUnit commands with the same JVM options."""
    # The fixture binds 127.0.0.1. The macOS sandbox can reject IPv4-mapped
    # IPv6 connections even when it allows IPv4 loopback.
    base = [
        "java",
        "-Djava.net.preferIPv4Stack=true",
        "-cp",
        f"{consumer}{os.pathsep}{consumer}/*",
    ]
    tests = [
        *base,
        "org.junit.platform.console.ConsoleLauncher",
        "execute",
        "--select-class=UploadTest",
        "--fail-if-no-tests",
        "--disable-ansi-colors",
    ]

    return [*base, "Consumer"], tests


def test_client(name: str, cli: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="mikrio-client-") as work:
        directory = Path(work).resolve()
        env = isolated_environment(directory)
        env["MIKRIO_CLI_TEST_BINARY"] = str(cli.resolve(strict=True))
        env["MIKRIO_TEST_RESULTS"] = str(directory)
        env["MIKRIO_SDK_CLIENT"] = name
        env.setdefault("MIKRIO_PREVIEW_RESULTS", str(directory))

        env.update(
            HOME=str(directory),
            DOTNET_CLI_TELEMETRY_OPTOUT="1",
            TESTINGPLATFORM_TELEMETRY_OPTOUT="1",
        )

        project = ROOT / "tests/sdk" / name
        framework = None
        command: list[str]
        tests: list[str]

        if name == "java":
            consumer = shutil.copytree(project / "build/consumer", directory / "java")
            command, tests = java_commands(consumer)

            (jar,) = consumer.glob("s3-[0-9]*.jar")
            sdk = jar.stem.removeprefix("s3-")
            (junit,) = consumer.glob("junit-jupiter-engine-*.jar")
            framework = junit.stem.removeprefix("junit-jupiter-engine-")

            runtime = subprocess.check_output(
                ["java", "--version"], env=env, encoding="ascii"
            ).split()[1]
        elif name == "dotnet":
            consumer = shutil.copytree(
                project / "bin/Release/net10.0", directory / "dotnet"
            )

            base = ["dotnet", str(consumer / "Consumer.dll")]
            command = [*base, "pipe"]
            tests = [*base, "-noColor", "-failSkips", "-failWarns"]

            manifest = json.loads((consumer / "Consumer.deps.json").read_bytes())
            libraries = [item.split("/") for item in manifest["libraries"]]

            (sdk,) = [
                version for package, version in libraries if package == "AWSSDK.S3"
            ]

            (framework,) = [
                version for package, version in libraries if package == "xunit.v3"
            ]

            runtime = subprocess.check_output(
                [*base, "version"], env=env, encoding="ascii"
            ).strip()
        else:
            command = ["aws"]

            version = subprocess.check_output(
                ["aws", "--version"], env=env, encoding="ascii"
            ).split()

            sdk = version[0].removeprefix("aws-cli/")
            runtime = version[1].removeprefix("Python/")

        env.update(
            PREVIEW_VERSIONS=json.dumps({name: [sdk, runtime]}),
            PREVIEW_APPLICATION=json.dumps(command),
        )

        if framework is not None:

            def invocations() -> int:
                result = subprocess.run(
                    tests, cwd=directory, env=env, capture_output=True, timeout=300
                )

                return verify_invocations(
                    name,
                    result.stdout + result.stderr,
                    directory,
                    returncode=result.returncode,
                )

            entry, scenario = (
                ("junit", "invocations") if name == "java" else ("xunit", "transfer")
            )

            observe(
                name,
                entry,
                scenario,
                sdk,
                runtime,
                invocations,
                env=env,
                framework=framework,
            )

        suite = "test_aws_cli" if name == "aws-cli" else "test_preview.PreviewTests"
        python_suite(env, suite, timeout=1200)

        required = {
            identity
            for identity in required_cases(
                env.get("MIKRIO_PREVIEW_LONG") == "1", full=True
            )
            if identity[0] == name
        }

        results = Path(env["MIKRIO_PREVIEW_RESULTS"])
        validate(sdk_results(results, required), required)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)

    parser.add_argument(
        "mode",
        choices=(
            "embedded",
            "integrity",
            "phases",
            "storage",
            "listener",
            "testing",
            "stdio",
            "preview",
            "java",
            "dotnet",
            "aws-cli",
        ),
        default="storage",
        nargs="?",
    )

    parser.add_argument(
        "--cli", type=Path, help="Extracted mikrio executable with its SQLite companion"
    )

    parser.add_argument("--node", default="node")
    parser.add_argument("--offline", action="store_true")

    parser.add_argument(
        "--release",
        action="store_true",
        help="Use an optimized fixture for large SDK transfer suites",
    )

    parser.add_argument(
        "--go", help="Go executable for the listener or preview SDK tests"
    )

    parser.add_argument(
        "--suite",
        action="append",
        choices=("multipart", "post", "transfers"),
        default=[],
        help="Additional suite for the listener fixture; may be repeated",
    )

    arguments = parser.parse_args()

    if arguments.suite and arguments.mode != "listener":
        parser.error("additional suites require the listener fixture")

    if arguments.go and arguments.mode not in {"listener", "preview"}:
        parser.error("--go requires the listener or preview fixture")

    if arguments.mode in {"java", "dotnet", "aws-cli"}:
        if not arguments.cli:
            parser.error("this consumer requires --cli")

        test_client(arguments.mode, arguments.cli)
        return

    if arguments.cli:
        parser.error("--cli requires a Java, .NET or AWS CLI consumer")

    os.environ.setdefault("CARGO_INCREMENTAL", "0")

    if arguments.mode == "embedded":
        test_embedded(arguments.node, arguments.offline, arguments.release)
        return

    binary, runtime = build_fixture(
        "stdio" if arguments.mode == "preview" else arguments.mode,
        arguments.offline,
        arguments.release,
    )

    if arguments.mode == "stdio":
        test_stdio(binary, runtime)
        return

    if arguments.mode != "testing":
        for project in ("packages/node", "tests/sdk/node"):
            subprocess.run(
                [
                    arguments.node,
                    "node_modules/typescript-compiler/bin/tsc",
                    "-p",
                    f"{project}/tsconfig.json",
                ],
                cwd=ROOT,
                check=True,
            )

    if arguments.mode == "preview":
        test_preview(
            binary, runtime, arguments.node, arguments.go or "go", arguments.offline
        )

        return

    fixture = {
        "integrity": "tests::sdk_fixture::sdk_fixture_child",
        "phases": "tests::sdk_fixture::phase_fixture_child",
        "storage": "tests::sdk_fixture::storage_fixture_child",
        "listener": "listener_fixture_child",
        "testing": "testing_fixture_child",
    }[arguments.mode]

    python_cases = {
        "integrity": ["test_http_integrity.IntegrityTests", "test_http_raw.RawTests"],
        "phases": ["test_http_phases.PhaseTests"],
        "storage": ["test_http_storage.StorageTests"],
        "listener": ["test_http_listener.ListenerTests"],
        "testing": ["test_http_testing.IsolationTests"],
    }[arguments.mode]

    with tempfile.TemporaryDirectory(prefix="mikrio-sdk-") as temporary:
        directory = Path(temporary).resolve()
        go_binary = directory / ("sdk-go.exe" if os.name == "nt" else "sdk-go")
        go_cases = []

        if arguments.go:
            run(
                [arguments.go, "test", "-mod=readonly", "./..."],
                cwd=ROOT / "tests/sdk/go",
            )

            run(
                [arguments.go, "build", "-mod=readonly", "-o", str(go_binary), "."],
                cwd=ROOT / "tests/sdk/go",
            )

            go_cases = json.loads(
                subprocess.check_output([str(go_binary), "--list"], encoding="utf-8")
            )

            if not go_cases or len(go_cases) != len(set(go_cases)):
                raise ValueError("missing or duplicate Go SDK cases")

        stage_runtime(runtime, directory)
        binary = Path(shutil.copy2(binary, directory / binary.name))

        env = isolated_environment(directory)
        env["PYTHONPATH"] = str(ROOT / "tests/contract")
        records = directory / "results"
        records.mkdir()
        env["mikrio_sdk_live_record"] = str(records)
        session = directory / "session"
        session.touch(mode=0o600)
        env["mikrio_fixture_session"] = str(session)

        if arguments.mode == "testing":
            fixtures = directory / "fixtures"
            fixtures.mkdir(mode=0o700)

            child_env = dict(
                env, TMPDIR=str(fixtures), TEMP=str(fixtures), TMP=str(fixtures)
            )
        else:
            env["mikrio_fixture_store"] = str(directory / "store")
            child_env = env

        with (directory / "fixture.log").open("w+", encoding="utf-8") as log:
            child = subprocess.Popen(
                [
                    str(binary),
                    "--ignored",
                    "--exact",
                    fixture,
                    "--nocapture",
                    "--format=terse",
                ],
                cwd=ROOT,
                env=child_env,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=log,
                encoding="utf-8",
            )

            messages: queue.Queue[str | None] = queue.Queue()

            def read_output() -> None:
                assert child.stdout is not None

                for line in child.stdout:
                    messages.put(line)

                messages.put(None)

            reader = threading.Thread(target=read_output, daemon=True)
            reader.start()

            try:
                while True:
                    line = messages.get(timeout=30)

                    if line is None:
                        raise RuntimeError("SDK fixture stopped before readiness")

                    if line.startswith("mikrio_ready "):
                        if arguments.mode == "testing":
                            if len(list(fixtures.iterdir())) != 2:
                                raise RuntimeError("expected two independent fixtures")
                        else:
                            env["mikrio_fixture_endpoint"] = line.removeprefix(
                                "mikrio_ready "
                            ).strip()

                        break

                if arguments.mode == "listener":
                    peer, _, key, secret = session.read_text(
                        encoding="utf-8"
                    ).splitlines()

                    env.update(
                        mikrio_fixture_peer=peer,
                        mikrio_fixture_key=key,
                        mikrio_fixture_secret=secret,
                    )

                python_suite(env, *python_cases, timeout=90)

                if arguments.mode == "testing":
                    assert child.stdin is not None
                    child.stdin.write("close-first\n")
                    child.stdin.flush()

                    if messages.get(timeout=30) != "mikrio_closed first\n":
                        raise RuntimeError("first fixture did not confirm shutdown")

                    if len(list(fixtures.iterdir())) != 1:
                        raise RuntimeError("expected only the surviving fixture")

                    python_suite(env, "test_http_testing.SurvivorTests", timeout=30)
                else:
                    node_suite(arguments.node, env, arguments.mode, timeout=90)

                if arguments.mode == "listener":
                    for suite in arguments.suite:
                        case = {
                            "multipart": "MultipartTests",
                            "post": "PostTests",
                            "transfers": "TransferTests",
                        }[suite]

                        python_suite(env, f"test_http_{suite}.{case}", timeout=300)
                        node_suite(arguments.node, env, suite, timeout=300)

                    for case in go_cases:
                        if case != "revoked_key_denied_on_both_listeners":
                            subprocess.run(
                                [str(go_binary), "--case", case],
                                cwd=directory,
                                env=env,
                                check=True,
                                timeout=60,
                            )

                    subprocess.run(
                        [
                            str(binary),
                            "--ignored",
                            "--exact",
                            "listener_revoke_child",
                            "--nocapture",
                        ],
                        cwd=ROOT,
                        env=env,
                        check=True,
                        timeout=30,
                    )

                    python_suite(env, "test_http_listener.RevokedTests", timeout=30)
                    node_suite(arguments.node, env, "listener-revoked", timeout=30)

                    if arguments.go:
                        subprocess.run(
                            [
                                str(go_binary),
                                "--case",
                                "revoked_key_denied_on_both_listeners",
                            ],
                            cwd=directory,
                            env=env,
                            check=True,
                            timeout=30,
                        )

                assert child.stdin is not None
                child.stdin.write("stop\n")
                child.stdin.flush()
                child.stdin.close()

                if child.wait(timeout=30) != 0:
                    raise RuntimeError(
                        "SDK fixture shutdown or independent native assertions failed"
                    )

                if arguments.mode == "testing" and any(fixtures.iterdir()):
                    raise RuntimeError("fixture shutdown left temporary storage")
            finally:
                if child.stdin is not None and not child.stdin.closed:
                    with contextlib.suppress(BrokenPipeError):
                        child.stdin.close()

                if arguments.mode == "testing" and child.poll() is None:
                    # The child closes both fixtures on EOF even if the SDK failed.
                    with contextlib.suppress(subprocess.TimeoutExpired):
                        child.wait(timeout=30)

                if child.poll() is None:
                    child.kill()
                    child.wait()

                reader.join(timeout=5)

                if child.stdout is not None:
                    child.stdout.close()

                if child.returncode:
                    if arguments.mode == "testing":
                        print("S3 fixture child failed", file=sys.stderr)
                    else:
                        log.seek(0)
                        print(log.read(), file=sys.stderr)


if __name__ == "__main__":
    main()
