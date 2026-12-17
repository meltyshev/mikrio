"""Validate redacted results from SDKs and installed packages."""

import argparse
import json
import math
import os
import platform
import re
import statistics
import subprocess
import time
from pathlib import Path
from typing import Any

from tools.artifacts import ROOT
from tools.build import host_target
from tools.native_runtime import TARGETS
from tools.version import current

MANIFEST = json.loads((ROOT / "tests/sdk/qualification.json").read_bytes())
COVERAGE = MANIFEST["coverage"]
ENTRIES = COVERAGE["entries"]
SCENARIOS = COVERAGE["sharedScenarios"]

SDK = {
    "python": "1.44.18",
    "node": "3.1185.0",
    "go": "1.117.1",
    "rust": "1.164.0",
    "java": "2.60.0",
    "dotnet": "4.1.4",
    "aws-cli": "2.42.5",
}
RUNTIMES = {
    "python": (ROOT / ".python-version").read_text(encoding="ascii").strip(),
    "node": (ROOT / ".node-version").read_text(encoding="ascii").strip(),
    "go": "1.27.4",
    "rust": "1.100.1",
    "java": "21.0.13.1",
    "dotnet": "10.0.16",
    "aws-cli": "3.14.10",
}

FRAMEWORKS = {
    "pytest": "9.2.0",
    "pytest-xdist": "3.8.0",
    "vitest": "5.1.2",
    "jest": "30.5.2",
    "junit": "5.14.5",
    "xunit": "4.0.3",
    "playwright": "1.65.2 / Chromium 159.0.8154.6",
}


def check_diagnostics(output: bytes) -> None:
    lowered = output.lower()

    if any(
        marker in lowered
        for marker in (b"-sentinel", b"x-amz-signature=", b"secretaccesskey")
    ):
        raise ValueError("private fixture data in qualification output")


def count_attempts(directory: Path, names: list[str], expected: int) -> int:
    """Each invocation must meet its own budget before the counts are combined."""

    counts = {
        path.stem: int(path.read_text(encoding="ascii"))
        for path in directory.glob("*.count")
    }

    if counts != dict.fromkeys(names, expected):
        raise ValueError("unexpected framework attempt count")

    return sum(counts.values())


def node_failure(test: str, output: bytes) -> str:
    """Report the first failing TAP assertion without printing fixture data."""
    filename = Path(test).name

    if not re.fullmatch(r"[a-z-]+(?:\.test)?\.mjs", filename):
        return ""

    report = output.replace(b"\r\n", b"\n").partition(b"\nnot ok ")[2]
    failure = report.partition(b"\n  ...")[0]
    stack = failure.partition(b"\n  stack: |-")[2]
    frame = re.search(
        rb"/" + re.escape(filename.encode()) + rb":(\d{1,5}):\d+\)?$",
        stack,
        re.MULTILINE,
    )
    detail = filename

    if frame:
        detail += f":{int(frame[1])}"

    error = re.search(
        rb"^  name: '(AssertionError|TypeError|RangeError|Error)'$",
        failure,
        re.MULTILINE,
    )

    if error:
        detail += " " + error[1].decode("ascii")

    # Other assertions can compare private object data, including numbers.
    if b"\n  error: |-\n    Unexpected HTTP status\n" in failure:
        status = re.search(
            rb"^  expected: ([1-5]\d\d)\n  actual: ([1-5]\d\d)$",
            failure,
            re.MULTILINE,
        )

        if status:
            detail += f" (expected HTTP {int(status[1])}, got {int(status[2])})"

    return detail


def run_sdk_tests(
    command: list[str],
    directory: Path,
    env: dict[str, str],
    runner: str,
    *,
    timeout: int = 1800,
    expected: int | None = None,
) -> None:
    """Keep SDK failures private and require a positive, unskipped test count."""

    completed = subprocess.run(
        command, cwd=directory, env=env, capture_output=True, timeout=timeout
    )

    output = completed.stdout + completed.stderr
    check_diagnostics(output)

    if completed.returncode:
        message = f"{runner} SDK checks failed (exit {completed.returncode})"

        if runner == "node" and (detail := node_failure(command[-1], completed.stdout)):
            message += f"\n{detail}"

        raise ValueError(message)

    # Each invocation runs one suite with the reporter selected by its caller.
    summaries = {
        "unittest": rb"^Ran ([1-9][0-9]*) tests? in [^\n]+\n\s*OK$",
        "pytest": rb"^([1-9][0-9]*) passed in ",
        "node": rb"^# tests ([1-9][0-9]*)\n# suites [0-9]+\n# pass \1\n# fail 0\n# cancelled 0\n# skipped 0\n# todo 0$",
    }

    matches = re.findall(
        summaries[runner], output.replace(b"\r\n", b"\n"), re.MULTILINE
    )

    if len(matches) != 1 or (expected is not None and int(matches[0]) != expected):
        raise ValueError(f"incomplete {runner} SDK checks")

    print(f"{runner} SDK checks passed ({int(matches[0])})", flush=True)


def required_cases(long: bool, *, full: bool = False) -> set[tuple[str, str, str]]:
    required = {
        (client, entry, scenario)
        for client, entries in ENTRIES.items()
        for entry in entries
        for scenario in SCENARIOS
    }

    pipe = COVERAGE["pipe"] + (COVERAGE["longPipe"] if long else [])
    required.update((client, "pipe", name) for client in ENTRIES for name in pipe)

    if long:
        required.add(("go", "pipe", "cleanup"))

    if full:
        required.update(
            (client, "pipe", name)
            for client in COVERAGE["additionalClients"]
            for name in [*SCENARIOS, *pipe]
        )

        required.update(
            (client, entry, name)
            for client, entries in COVERAGE["recipes"].items()
            for entry, names in entries.items()
            for name in names
        )

    return required


def check_fields(
    row: dict[str, Any], expected: dict[str, Any], measured: set[str]
) -> None:
    if row.keys() != expected.keys() | measured:
        raise ValueError("unexpected evidence fields")

    # JSON booleans and floating-point values can compare equal to integer counts.
    for key, value in expected.items():
        if type(row[key]) is not type(value) or row[key] != value:
            raise ValueError("incorrect qualification settings")

        if isinstance(value, list) and any(
            type(actual) is not type(required)
            for actual, required in zip(row[key], value, strict=True)
        ):
            raise ValueError("incorrect qualification settings")


def validate(
    rows: list[dict[str, Any]],
    required: set[tuple[str, str, str]],
    *,
    system: str | None = None,
    arch: str | None = None,
) -> None:
    seen = set()
    failures = []
    version = current()
    suite = "long" if os.environ.get("MIKRIO_PREVIEW_LONG") == "1" else "fast"

    for row in rows:
        identity = row.get("client"), row.get("entry"), row.get("scenario")

        if identity not in required or identity in seen:
            raise ValueError("unexpected or duplicate scenario identity")

        client, entry, scenario = identity
        spec = MANIFEST[scenario]
        attempts = spec["attempts"]
        transfer = spec["transfer"]

        expected = {
            "case": spec["case"],
            "suite": suite,
            "fixture": version,
            "protocol": 1 if entry in {"pipe", "junit", "xunit"} else None,
            "os": system or platform.system(),
            "arch": arch or platform.machine(),
            "sdk": SDK[client],
            "runtime": RUNTIMES[client],
            "entry": entry,
            "client": client,
            "scenario": scenario,
            "retry": spec["retries"],
            "transport": "http",
            "transfer": transfer[client] if isinstance(transfer, dict) else transfer,
            "expected": attempts[client] if isinstance(attempts, dict) else attempts,
        }

        if entry in FRAMEWORKS or scenario == "form-post":
            expected["framework"] = FRAMEWORKS[
                "playwright" if scenario == "form-post" else entry
            ]

        check_fields(row, expected, {"actual", "duration_ms", "result", "failure"})

        if type(row["duration_ms"]) is not int or row["duration_ms"] < 0:
            raise ValueError("invalid duration")

        state = row["result"]

        if state not in ("pass", "fail", "not-run", "unsupported"):
            raise ValueError("invalid qualification result")

        if state == "pass":
            if row["failure"] is not None:
                raise ValueError("unexpected failure code for pass")

            if type(row["actual"]) is not int or row["actual"] != row["expected"]:
                raise ValueError("incorrect observed attempts")
        else:
            codes = {
                "fail": {"check-failed", "off-loopback", "timeout"},
                "unsupported": {"unexpected-skip"},
                "not-run": {"not-executed"},
            }

            if row["failure"] not in codes[state] or row["actual"] is not None:
                raise ValueError("invalid controlled failure")

            failures.append((identity, state))

        seen.add(identity)

    failures.extend((identity, "not-run") for identity in required - seen)

    if failures:
        summary = ", ".join(
            f"{'/'.join(identity)} {state}" for identity, state in sorted(failures)
        )

        raise ValueError("required cases did not pass: " + summary)


# These cases require fixture internals or native process ownership. Each
# named Rust test must actually execute; libtest exits zero for an empty filter.
SHARED = {
    "A02": ("embedded", "snapshots_are_detached_and_fixtures_are_independent"),
    "A03": (
        "http",
        "testing::tests::concurrent_admission_reserves_exactly_three_claims",
    ),
    "A08": (
        "http",
        "testing::tests::a_deferred_error_replays_the_full_document_and_trailers",
    ),
    "A09": ("embedded", "close_settles_a_request_held_before_dispatch"),
    "A13": ("pipe", "stdio::eviction_reports_the_oldest_sequence_before_filtering"),
    "A14": ("pipe", "stdio::invalid_frames_are_fatal_even_inside_ignored_fields"),
    "A15": (
        "runner",
        "runner::child_failures_take_precedence_over_verification_and_cleanup_diagnostics",
    ),
    "A16": ("archive", "installed-cli"),
}


def shared_identity(
    case: str, runtime: str, target: str | None = None
) -> dict[str, Any]:
    entry, test = SHARED[case]

    return {
        "case": case,
        "test": test,
        "entry": entry,
        "client": "cli" if entry == "archive" else "rust",
        "fixture": current(),
        "protocol": 1 if entry == "pipe" else None,
        "target": target or host_target(),
        "runtime": runtime,
        "suite": "long" if os.environ.get("MIKRIO_PREVIEW_LONG") == "1" else "fast",
    }


def validate_pass(row: dict[str, Any], identity: dict[str, Any]) -> None:
    check_fields(row, dict(identity, result="pass"), {"duration_ms"})
    duration = row["duration_ms"]

    if type(duration) is not int or duration < 0:
        raise ValueError("invalid duration")


def shared_results(directory: Path, archive: Path | None) -> list[dict[str, Any]]:
    rustc = subprocess.check_output(["rustc", "--version"], encoding="ascii")
    runtime = rustc.split()[1]
    target_triple = host_target()
    result = []
    shared = directory / "shared"

    if archive:
        from tools.build_release import test_cli

        shared.mkdir()

        commands = {
            "embedded": ["-p", "mikrio", "--features", "testing", "--test", "testing"],
            "http": ["-p", "mikrio-http", "--features", "testing", "--lib"],
            "pipe": ["-p", "mikrio-cli", "--test", "cli"],
            "runner": ["-p", "mikrio-cli", "--test", "cli"],
        }

        for case, (entry, test) in SHARED.items():
            started = time.monotonic()

            if entry == "archive":
                target = next(
                    name for name, triple in TARGETS.items() if triple == target_triple
                )

                test_cli(archive, target, current())
            else:
                child = subprocess.run(
                    [
                        "cargo",
                        "test",
                        "--offline",
                        "--locked",
                        *commands[entry],
                        "--",
                        "--exact",
                        test,
                    ],
                    cwd=ROOT,
                    capture_output=True,
                    timeout=300,
                )

                check_diagnostics(child.stdout + child.stderr)

                if (
                    child.returncode
                    or f"test {test} ... ok".encode() not in child.stdout.splitlines()
                ):
                    raise ValueError(f"{case} shared regression did not pass")

            row = dict(
                shared_identity(case, runtime, target_triple),
                result="pass",
                duration_ms=round((time.monotonic() - started) * 1000),
            )

            (shared / f"{case}.json").write_text(json.dumps(row), encoding="ascii")

    if {path.name for path in shared.iterdir()} != {f"{case}.json" for case in SHARED}:
        raise ValueError("missing or unexpected shared result")

    for case in SHARED:
        row = read_evidence(shared / f"{case}.json")
        validate_pass(row, shared_identity(case, runtime, target_triple))
        result.append(row)

    return result


def read_evidence(path: Path) -> Any:
    def unique(fields: list[tuple[str, Any]]) -> dict[str, Any]:
        row = dict(fields)

        if len(row) != len(fields):
            raise ValueError("duplicate evidence field")

        return row

    data = path.read_bytes()
    check_diagnostics(data)
    return json.loads(data, object_pairs_hook=unique)


def sdk_results(
    directory: Path, required: set[tuple[str, str, str]] | None = None
) -> list[dict[str, Any]]:
    paths = (
        directory.glob("*.json")
        if required is None
        else (directory / ("-".join(key) + ".json") for key in required)
    )

    rows = []

    for path in sorted(paths):
        row = read_evidence(path)

        if not isinstance(row, dict) or path.stem != "-".join(
            str(row.get(field)) for field in ("client", "entry", "scenario")
        ):
            raise ValueError("incorrect evidence file identity")

        rows.append(row)

    return rows


def validate_installed(
    rows: list[dict[str, Any]], client: str, runtime: str, target: str
) -> None:
    host, cpu = target.split("-")
    system = {"windows": "Windows", "macos": "Darwin", "linux": "Linux"}[host]
    arch = {"windows-x86_64": "AMD64", "linux-arm64": "aarch64"}.get(target, cpu)
    cases = ["A16"] if client == "node" else ["A01", "A02", "A15", "A16"]

    if [row["case"] for row in rows] != cases:
        raise ValueError("missing or duplicate installed case")

    for row in rows:
        expected = dict(
            case=row["case"],
            fixture=current(),
            suite="platform",
            runtime=runtime,
            platform=system,
            arch=arch,
        )

        if client == "node":
            expected.update(
                client="node",
                entry="installed-tarballs",
                checks=["missing", "wrong-version", "wrong-name", "wrong-public-name"],
            )
        else:
            count = 5 if row["case"] == "A02" else 1

            expected.update(
                client="stdlib",
                entry="installed-wheel",
                transport="http",
                expected=count,
                actual=count,
            )

        validate_pass(row, expected)


def validate_matrix(directory: Path) -> None:
    long = os.environ.get("MIKRIO_PREVIEW_LONG") == "1"

    hosts = {f"preview-{runner}" for runner in COVERAGE["sdkHosts"]}

    if long:
        hosts.add("preview-performance")

        hosts.update(
            f"platform-{target}-python-{python}-node-{node}"
            for target in COVERAGE["distributionTargets"]
            for python, node in COVERAGE["packageRuntimes"]
        )

    if any(path.name not in hosts for path in directory.iterdir()):
        raise ValueError("unexpected qualification host")

    for runner, (system, arch, target) in COVERAGE["sdkHosts"].items():
        required = required_cases(long, full=long and target in COVERAGE["fullTargets"])
        report = directory / f"preview-{runner}/preview.json"
        rows = read_evidence(report)

        if list(report.parent.iterdir()) != [report]:
            raise ValueError("unexpected SDK report")

        sdk = [row for row in rows if "scenario" in row]
        shared = [row for row in rows if "scenario" not in row]
        validate(sdk, required, system=system, arch=arch)

        if (
            len(shared) != len(SHARED)
            or {row["case"] for row in shared} != SHARED.keys()
        ):
            raise ValueError("missing or duplicate shared cases")

        for row in shared:
            identity = shared_identity(row["case"], RUNTIMES["rust"], TARGETS[target])
            validate_pass(row, identity)

    if not long:
        return

    for target in COVERAGE["distributionTargets"]:
        for python, node in COVERAGE["packageRuntimes"]:
            records = directory / f"platform-{target}-python-{python}-node-{node}"

            if {path.name for path in records.iterdir()} != {
                "platform-python.json",
                "platform-node.json",
            }:
                raise ValueError("missing or unexpected installed result")

            for client, runtime in (("python", python), ("node", node)):
                rows = read_evidence(records / f"platform-{client}.json")
                validate_installed(rows, client, runtime, target)

    performance = directory / "preview-performance/performance.json"

    if list(performance.parent.iterdir()) != [performance]:
        raise ValueError("missing or unexpected performance report")

    validate_measurement(read_evidence(performance))


class BudgetExceeded(ValueError):
    """The measured report is well formed but needs a performance review."""


def validate_measurement(report: dict[str, Any]) -> None:
    fixed = {
        "case": "A18",
        "result": "pass",
        "suite": "performance",
        "fixture": current(),
        "protocol": 1,
        "sdk": SDK["python"],
        "runner": COVERAGE["reference"],
        "stream_mib": [16, 256],
        "concurrency": 1,
        "cycles_per_entry": 100,
        "arch": "x86_64",
        "baseline": COVERAGE["baseline"],
    }

    measured = {
        "duration_ms",
        "runtime",
        "cycles",
        "rss_kib",
        "additional_rss_kib",
        "paired_operations_per_second",
        "median_regression_percent",
    }

    check_fields(report, fixed, measured)

    def count(value: Any) -> bool:
        return type(value) is int and value >= 0

    def finite(value: Any) -> bool:
        return type(value) in (int, float) and math.isfinite(value)

    rss = report["rss_kib"]
    pairs = report["paired_operations_per_second"]
    cycles = report["cycles"]
    percentiles = ("warm_ms", "cold_ms", "embedded_open_close_ms")
    peaks = ("cli_peak_rss_kib", "peak_rss_kib")

    if (
        not isinstance(report["runtime"], str)
        or report["runtime"] != RUNTIMES["python"]
        or not count(report["duration_ms"])
    ):
        raise ValueError("invalid reference runtime or duration")

    if (
        not isinstance(rss, list)
        or len(rss) != 2
        or not all(count(peak) and peak > 0 for peak in rss)
    ):
        raise ValueError("missing stream peak RSS")

    if (
        type(report["additional_rss_kib"]) is not int
        or report["additional_rss_kib"] != rss[1] - rss[0]
    ):
        raise ValueError("incorrect additional stream RSS")

    if not isinstance(pairs, list) or len(pairs) != 5:
        raise ValueError("missing paired throughput runs")

    ratios = []

    for pair in pairs:
        if (
            not isinstance(pair, dict)
            or pair.keys() != {"candidate", "baseline"}
            or not all(finite(rate) and rate > 0 for rate in pair.values())
        ):
            raise ValueError("invalid listener throughput")

        ratios.append(pair["candidate"] / pair["baseline"])

    median_ratio = statistics.median(ratios)
    regression = report["median_regression_percent"]
    if not finite(regression) or 100 * (1 - median_ratio) != regression:
        raise ValueError("incorrect median throughput regression")

    if not isinstance(cycles, dict) or cycles.keys() != {
        *percentiles,
        *peaks,
        "residual",
    }:
        raise ValueError("missing lifecycle measurement")

    for name in percentiles:
        values = cycles[name]

        if (
            not isinstance(values, dict)
            or values.keys() != {"p50", "p95"}
            or not all(finite(duration) for duration in values.values())
            or not 0 <= values["p50"] <= values["p95"]
        ):
            raise ValueError("invalid startup or lifetime percentiles")

    if not all(count(cycles[name]) and cycles[name] > 0 for name in peaks):
        raise ValueError("missing lifecycle peak RSS")

    residual = cycles["residual"]

    if not isinstance(residual, list) or len(residual) != 101:
        raise ValueError("missing residual resource samples")

    for sample in residual:
        if (
            not isinstance(sample, dict)
            or sample.keys() != {"fd", "threads", "children", "sockets", "directories"}
            or not all(count(value) for value in sample.values())
        ):
            raise ValueError("invalid residual resource sample")

        if sample["children"] or sample["directories"]:
            raise ValueError("unreleased fixture children or directories")

    for field in ("fd", "threads", "sockets"):
        if max(row[field] for row in residual[-10:]) > max(
            row[field] for row in residual[:10]
        ):
            raise ValueError("growing fixture resource count")

    exceeded = []

    for entry, limit in (("warm", 500), ("cold", 2000)):
        p95 = cycles[f"{entry}_ms"]["p95"]
        if p95 >= limit:
            exceeded.append(f"{entry} startup p95 {p95:.2f} ms (required < {limit} ms)")

    additional = report["additional_rss_kib"]
    if additional >= 32 * 1024:
        exceeded.append(
            f"additional stream RSS {additional / 1024:.2f} MiB (required < 32 MiB)"
        )

    # Compare the ratio directly so exactly 95% of baseline still passes.
    if median_ratio < 0.95:
        exceeded.append(f"median throughput regression {regression:.2f}% (limit 5%)")

    if exceeded:
        raise BudgetExceeded("reference budget requires review\n" + "\n".join(exceeded))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)

    parser.add_argument(
        "--shared-cli",
        type=Path,
        help="Run required native cases and test this CLI archive",
    )

    parser.add_argument(
        "--matrix",
        action="store_true",
        help="Validate the downloaded CI results across hosts",
    )

    arguments = parser.parse_args()

    if arguments.matrix:
        validate_matrix(arguments.directory)
        return

    if host_target() not in {
        TARGETS[host[2]] for host in COVERAGE["sdkHosts"].values()
    }:
        raise ValueError("unqualified SDK host")

    shared = shared_results(arguments.directory, arguments.shared_cli)
    rows = sdk_results(arguments.directory)
    full = any(host_target() == TARGETS[name] for name in COVERAGE["fullTargets"])
    long = os.environ.get("MIKRIO_PREVIEW_LONG") == "1"
    required = required_cases(long, full=long and full)
    validate(rows, required)
    print(json.dumps([*rows, *shared], separators=(",", ":")))


if __name__ == "__main__":
    main()
