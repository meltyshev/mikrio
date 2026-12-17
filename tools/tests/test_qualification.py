"""Require complete and correctly attributed SDK and fixture results."""

import json
import os
import platform
import runpy
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from tools.artifacts import ROOT
from tools.check_jobs import failed_jobs
from tools.qualification import ENTRIES, MANIFEST, SCENARIOS, SDK, sdk_results, validate
from tools.version import current


class QualificationTests(unittest.TestCase):
    def test_requires_exactly_one_pass_for_every_selected_identity(self) -> None:
        required = {
            (client, entry, scenario)
            for client, entries in ENTRIES.items()
            for entry in entries
            for scenario in SCENARIOS
        }

        rows = [
            dict(
                client=client,
                entry=entry,
                scenario=scenario,
                expected=MANIFEST[scenario]["attempts"],
                actual=MANIFEST[scenario]["attempts"],
                case="A17",
                suite="long"
                if os.environ.get("MIKRIO_PREVIEW_LONG") == "1"
                else "fast",
                fixture=current(),
                protocol=1 if entry == "pipe" else None,
                os=platform.system(),
                arch=platform.machine(),
                sdk=SDK[client],
                runtime={
                    "python": "3.14.10",
                    "node": "26.14.0",
                    "go": "1.27.4",
                    "rust": "1.100.1",
                }[client],
                retry=1,
                transfer="multipart" if scenario == "multipart" else "put",
                transport="http",
                duration_ms=1,
                result="pass",
                failure=None,
            )
            for client, entry, scenario in sorted(required)
        ]

        self.assertEqual(len(required), 21)
        validate(rows, required)

        for invalid in (rows[:-1], [*rows, rows[0]]):
            with self.assertRaises(ValueError):
                validate(invalid, required)

        for result, failure in (
            ("fail", "off-loopback"),
            ("not-run", "not-executed"),
            ("unsupported", "unexpected-skip"),
        ):
            row = dict(rows[0], result=result, failure=failure, actual=None)

            with (
                self.subTest(result=result),
                self.assertRaisesRegex(ValueError, result),
            ):
                validate([row, *rows[1:]], required)

        for changed in (
            {"result": "unsupported"},
            {"result": "not-run"},
            {"result": "fail"},
            {"result": "skip"},
            {"actual": 0},
            {"actual": True},
            {"runtime": "secret-sentinel"},
            {"runtime": "1.2.3"},
            {"endpoint": "endpoint-sentinel"},
            {"failure": "off-loopback"},
            {"scenario": "unknown"},
            {"client": "java"},
            {"duration_ms": -1},
            {"sdk": "0.0.0"},
            {"case": "A11"},
        ):
            with self.subTest(changed=changed), self.assertRaises(ValueError):
                validate([{**rows[0], **changed}, *rows[1:]], required)

    def test_full_manifest_requires_each_client_and_recipe_on_the_right_host(
        self,
    ) -> None:
        from tests.sdk.observations import observe
        from tools.qualification import FRAMEWORKS, RUNTIMES, required_cases

        required = required_cases(True, full=True)
        preview = required_cases(True)
        self.assertEqual(len(preview), 66)
        self.assertEqual(len(required - preview), 39)
        self.assertIn(("go", "pipe", "cleanup"), preview)

        for client in ("java", "dotnet"):
            for name in (
                *SCENARIOS,
                *MANIFEST["coverage"]["pipe"],
                "expiry",
            ):
                self.assertIn((client, "pipe", name), required)

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.dict(
                os.environ,
                MIKRIO_PREVIEW_LONG="1",
                MIKRIO_PREVIEW_RESULTS=temporary,
                MIKRIO_PREVIEW_VERSION=current(),
            ),
        ):
            for client, entry, name in required:
                count = MANIFEST[name]["attempts"]

                if isinstance(count, dict):
                    count = count[client]

                framework = FRAMEWORKS.get(
                    "playwright" if name == "form-post" else entry
                )

                observe(
                    client,
                    entry,
                    name,
                    SDK[client],
                    RUNTIMES[client],
                    Mock(return_value=count),
                    framework=framework,
                )

            rows = sdk_results(Path(temporary))
            validate(rows, required)

            selected = {("node", "vitest", "upload")}
            (vitest,) = sdk_results(Path(temporary), selected)
            validate([vitest], selected)

            with self.assertRaisesRegex(ValueError, "incorrect qualification settings"):
                validate([dict(vitest, runtime="24.15.0")], selected)

            for entry in (
                "junit",
                "xunit",
                "jest",
                "vitest",
                "pytest",
                "pytest-xdist",
                "playwright",
            ):
                row = next(item for item in rows if item["entry"] == entry)
                others = [item for item in rows if item is not row]

                for invalid in (
                    [],
                    [row, row],
                    [dict(row, framework="1.0.0")],
                    [dict(row, entry="pipe")],
                    [dict(row, runtime="3.13.0")],
                    [dict(row, arch="unknown")],
                    [dict(row, actual=True)],
                    [
                        dict(
                            row,
                            result="unsupported",
                            failure="unexpected-skip",
                            actual=None,
                        )
                    ],
                ):
                    with self.subTest(entry=entry), self.assertRaises(ValueError):
                        validate([*others, *invalid], required)

    def test_rejects_misnamed_records_and_duplicate_json_fields(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            path = directory / "python-pipe-clean.json"
            path.write_text('{"client":"python","entry":"pipe","scenario":"retry"}')

            with self.assertRaisesRegex(ValueError, "identity"):
                sdk_results(directory)

            with self.assertRaisesRegex(ValueError, "identity"):
                sdk_results(directory, {("python", "pipe", "clean")})

            path.write_text(
                '{"client":"python","entry":"pipe","scenario":"retry","scenario":"clean"}'
            )

            with self.assertRaisesRegex(ValueError, "duplicate"):
                sdk_results(directory)

            path.write_text(
                '{"client":"python","entry":"pipe","scenario":"clean","extra":"body-sentinel"}'
            )

            with self.assertRaisesRegex(ValueError, "private fixture data"):
                sdk_results(directory)

    def test_sdk_reporters_reject_skips_empty_runs_and_private_diagnostics(
        self,
    ) -> None:
        from tools.qualification import run_sdk_tests

        reports = {
            "unittest": b"Ran 1 test in 0.1s\n\nOK\n",
            "pytest": b"1 passed in 0.12s\n",
            "node": (
                b"# tests 1\n# suites 0\n# pass 1\n# fail 0\n"
                b"# cancelled 0\n# skipped 0\n# todo 0\n"
            ),
        }

        for runner, report in reports.items():
            with (
                self.subTest(runner=runner),
                patch("tools.qualification.subprocess.run") as run,
            ):
                child = subprocess.CompletedProcess(["test"], 0, report, b"")
                run.return_value = child
                run_sdk_tests(["test"], ROOT, {}, runner)

                for output in (
                    b"",
                    report + report,
                    report.replace(b"1", b"0"),
                    report + b"secret-sentinel",
                ):
                    child.stdout = output

                    with self.assertRaises(ValueError) as rejected:
                        run_sdk_tests(["test"], ROOT, {}, runner)

                    self.assertNotIn("sentinel", str(rejected.exception))

                child.stdout = (
                    report.replace(b"OK", b"OK (skipped=1)")
                    .replace(b"passed in", b"passed, 1 skipped in")
                    .replace(b"skipped 0", b"skipped 1")
                )

                with self.assertRaises(ValueError):
                    run_sdk_tests(["test"], ROOT, {}, runner)

    def test_node_failure_keeps_only_the_test_location_and_http_status(self) -> None:
        from tools.qualification import run_sdk_tests

        command = ["node", "--test", "--test-reporter=tap", "dist/http-post.test.mjs"]
        report = (
            b"TAP version 13\nnot ok 1 - private test name\n  ---\n"
            b"  location: '/private/dist/http-post.test.mjs:7:1'\n"
            b"  error: |-\n    Unexpected HTTP status\n    private response\n"
            b"  code: 'ERR_ASSERTION'\n  name: 'AssertionError'\n"
            b"  expected: 204\n  actual: 403\n  operator: 'strictEqual'\n"
            b"  stack: |-\n    TestContext.<anonymous> (file:///private/dist/http-post.test.mjs:48:12)\n"
            b"  ...\n"
        )
        child = subprocess.CompletedProcess(command, 1, report, b"private stderr")
        message = "node SDK checks failed (exit 1)\nhttp-post.test.mjs"

        with patch("tools.qualification.subprocess.run", return_value=child):
            for output, detail in (
                (report, ":48 AssertionError (expected HTTP 204, got 403)"),
                (
                    report.replace(b"Unexpected HTTP status", b"private data") + report,
                    ":48 AssertionError",
                ),
                (report.replace(b"403", b"'private object'"), ":48 AssertionError"),
                (b"private launcher output", ""),
            ):
                child.stdout = output

                with (
                    self.subTest(detail=detail),
                    self.assertRaises(ValueError) as failed,
                ):
                    run_sdk_tests(command, ROOT, {}, "node")

                self.assertEqual(str(failed.exception), message + detail)

            child.stderr = b"secret-sentinel"

            with self.assertRaisesRegex(ValueError, "private fixture data"):
                run_sdk_tests(command, ROOT, {}, "node")

    def test_failed_checks_record_only_controlled_outcomes_and_still_raise(
        self,
    ) -> None:
        observe = runpy.run_path(str(ROOT / "tests/sdk/observations.py"))["observe"]

        for error, result, failure in (
            (AssertionError("secret-sentinel"), "fail", "check-failed"),
            (subprocess.TimeoutExpired("secret-sentinel", 1), "fail", "timeout"),
            (unittest.SkipTest("secret-sentinel"), "unsupported", "unexpected-skip"),
        ):
            with (
                self.subTest(failure=failure),
                tempfile.TemporaryDirectory() as temporary,
                patch.dict(
                    os.environ,
                    MIKRIO_PREVIEW_RESULTS=temporary,
                    MIKRIO_PREVIEW_VERSION=current(),
                ),
            ):
                with self.assertRaises(type(error)):
                    observe(
                        "python",
                        "embedded",
                        "retry",
                        SDK["python"],
                        "3.14.10",
                        Mock(side_effect=error),
                    )

                (row,) = sdk_results(Path(temporary))
                self.assertEqual((row["result"], row["failure"]), (result, failure))
                self.assertIsNone(row["actual"])

    def test_comparison_requires_real_attempts_and_exact_rule_counts(self) -> None:
        compare = runpy.run_path(str(ROOT / "tests/sdk/observations.py"))["compare"]
        path = ROOT / "examples/scenarios/retry.json"
        scenario = json.loads(path.read_bytes())
        common = dict(operation="PutObject", durationMs=1, delivery="response")

        rejected = dict(
            common,
            seq=2,
            attempt=1,
            requestId="a" * 32,
            status=503,
            errorCode="SlowDown",
            outcome="NotCommitted",
            ruleId="transient",
            effect="applied",
        )

        success = dict(
            common,
            seq=1,
            attempt=2,
            requestId="b" * 32,
            status=200,
            outcome="Committed",
        )

        rule = dict(id="transient", times=1, claimed=1, applied=1, missed=0)
        page = dict(items=[success, rejected], next=2, through=2, dropped=0, inFlight=0)
        self.assertEqual(compare("retry", page, [rule], scenario), 2)

        for incomplete in (
            dict(page, through=3),
            dict(page, next=1),
            dict(page, inFlight=1),
            dict(page, dropped=1),
            dict(page, items=[rejected, success]),
        ):
            with self.assertRaises(AssertionError):
                compare("retry", incomplete, [rule], scenario)

        for event, counts in (
            (dict(rejected, attempt=0), rule),
            (dict(rejected, attempt=2), rule),
            (dict(rejected, attempt=3), rule),
            (dict(rejected, requestId="z" * 32), rule),
            (dict(rejected, status=503.0), rule),
            (dict(rejected, requestId=success["requestId"]), rule),
            (dict(rejected, outcome="Committed"), rule),
            (rejected, dict(rule, applied=True)),
            (rejected, dict(rule, missed=1)),
        ):
            with self.assertRaises(AssertionError):
                compare("retry", dict(page, items=[success, event]), [counts], scenario)

    def test_ci_matrix_refuses_an_absent_host_or_a_mislabeled_report(self) -> None:
        from tools import qualification

        hosts = {"linux": ["Linux", "x86_64", "linux-x86_64"]}

        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.dict(os.environ, MIKRIO_PREVIEW_LONG="0"),
            patch.dict(qualification.COVERAGE, sdkHosts=hosts),
            patch.object(
                qualification,
                "required_cases",
                return_value={("python", "pipe", "clean")},
            ),
            patch.object(qualification, "SHARED", {"A02": ("embedded", "ownership")}),
        ):
            directory = Path(temporary)

            with self.assertRaises(FileNotFoundError):
                qualification.validate_matrix(directory)

            host = directory / "preview-linux"
            host.mkdir()

            sdk = dict(
                case="A01",
                client="python",
                entry="pipe",
                scenario="clean",
                fixture=current(),
                protocol=1,
                suite="fast",
                os="Linux",
                arch="x86_64",
                sdk=SDK["python"],
                runtime="3.14.10",
                retry=1,
                transfer="list",
                transport="http",
                expected=1,
                actual=1,
                duration_ms=0,
                result="pass",
                failure=None,
            )

            shared = dict(
                qualification.shared_identity(
                    "A02", "1.100.1", "x86_64-unknown-linux-gnu"
                ),
                duration_ms=0,
                result="pass",
            )

            report = host / "preview.json"
            report.write_text(json.dumps([sdk, shared]))
            qualification.validate_matrix(directory)

            extra = host / "duplicate.json"
            extra.write_text(report.read_text())

            with self.assertRaises(ValueError):
                qualification.validate_matrix(directory)

            extra.unlink()

            for invalid in (
                [sdk],
                [sdk, shared, shared],
                [{**sdk, "os": "Darwin"}, shared],
            ):
                report.write_text(json.dumps(invalid))

                with self.assertRaises(ValueError):
                    qualification.validate_matrix(directory)

    def test_installed_attempts_require_integer_counts(self) -> None:
        from tools.qualification import validate_installed

        rows = [
            dict(
                case=case,
                fixture=current(),
                suite="platform",
                runtime="3.14.10",
                platform="Linux",
                arch="x86_64",
                client="stdlib",
                entry="installed-wheel",
                transport="http",
                expected=count,
                actual=count,
                duration_ms=1,
                result="pass",
            )
            for case, count in (("A01", 1), ("A02", 5), ("A15", 1), ("A16", 1))
        ]

        validate_installed(rows, "python", "3.14.10", "linux-x86_64")

        for field in ("actual", "expected"):
            for invalid in (True, 1.0, "1"):
                altered = [{**rows[0], field: invalid}, *rows[1:]]

                with (
                    self.subTest(field=field, value=invalid),
                    self.assertRaises(ValueError),
                ):
                    validate_installed(altered, "python", "3.14.10", "linux-x86_64")

    def test_reference_evidence_requires_measured_values(self) -> None:
        from tools.measure_preview import BASELINE
        from tools.qualification import BudgetExceeded, validate_measurement

        cycles = dict(
            warm_ms={"p50": 1, "p95": 2},
            cold_ms={"p50": 2, "p95": 3},
            embedded_open_close_ms={"p50": 2, "p95": 4},
            cli_peak_rss_kib=100,
            peak_rss_kib=200,
            residual=[dict(fd=3, threads=2, sockets=0, children=0, directories=0)]
            * 101,
        )

        report = dict(
            case="A18",
            result="pass",
            suite="performance",
            fixture=current(),
            protocol=1,
            sdk=SDK["python"],
            runner="ubuntu-24.04",
            stream_mib=[16, 256],
            concurrency=1,
            cycles_per_entry=100,
            arch="x86_64",
            baseline=BASELINE,
            duration_ms=1,
            runtime="3.14.10",
            cycles=cycles,
            rss_kib=[100, 104],
            additional_rss_kib=4,
            paired_operations_per_second=[dict(baseline=50, candidate=50)] * 5,
            median_regression_percent=0,
        )

        validate_measurement(report)

        validate_measurement(
            dict(
                report,
                paired_operations_per_second=[dict(baseline=100, candidate=95)] * 5,
                median_regression_percent=100 * (1 - 95 / 100),
            )
        )

        with self.assertRaises(BudgetExceeded) as failed:
            validate_measurement(
                dict(
                    report,
                    cycles=dict(
                        cycles,
                        warm_ms={"p50": 1, "p95": 500},
                        cold_ms={"p50": 1, "p95": 2000},
                    ),
                    rss_kib=[100, 32868],
                    additional_rss_kib=32768,
                    paired_operations_per_second=[
                        dict(baseline=100, candidate=rate)
                        for rate in (120, 94, 90, 100, 80)
                    ],
                    median_regression_percent=100 * (1 - 94 / 100),
                )
            )

        self.assertEqual(
            str(failed.exception),
            "reference budget requires review\n"
            "warm startup p95 500.00 ms (required < 500 ms)\n"
            "cold startup p95 2000.00 ms (required < 2000 ms)\n"
            "additional stream RSS 32.00 MiB (required < 32 MiB)\n"
            "median throughput regression 6.00% (limit 5%)",
        )

        changes: list[dict[str, object]] = [
            {"stream_mib": [16.0, 256.0]},
            {"rss_kib": []},
            {"additional_rss_kib": 0},
            {"rss_kib": [100, 32868], "additional_rss_kib": 32768},
            {"cycles": dict(cycles, warm_ms={"p50": 1, "p95": 500})},
            {"cycles": dict(cycles, cold_ms={"p50": 1, "p95": 2000})},
            {
                "paired_operations_per_second": [dict(baseline=50, candidate=25)] * 5,
                "median_regression_percent": 50,
            },
            {"median_regression_percent": 1},
            {"cycles": {"residual": [{}] * 101}},
            {
                "cycles": {
                    **cycles,
                    "residual": [
                        dict(fd=3, threads=2, sockets=0, children=1, directories=0)
                    ]
                    * 101,
                }
            },
            {"paired_operations_per_second": [None] * 5},
            {"private": "key-sentinel"},
        ]

        for change in changes:
            with self.subTest(field=next(iter(change))), self.assertRaises(ValueError):
                validate_measurement({**report, **change})

    def test_java_consumer_and_junit_use_ipv4_loopback(self) -> None:
        from tools.test_sdk import java_commands

        consumer, junit = java_commands(Path("java"))

        for command, main in (
            (consumer, "Consumer"),
            (junit, "org.junit.platform.console.ConsoleLauncher"),
        ):
            with self.subTest(main=main):
                options = command[1 : command.index(main)]
                self.assertIn("-Djava.net.preferIPv4Stack=true", options)

    def test_junit_failures_report_only_test_methods_types_and_source_lines(
        self,
    ) -> None:
        from tools.test_sdk import verify_invocations

        setup = (
            b"    MethodSource [className = 'UploadTest', methodName = 'synchronous', "
            b"methodParameterTypes = 'private arguments']\n"
            b"    => org.junit.jupiter.api.extension.ParameterResolutionException: private input\n"
            b"       Suppressed: java.io.IOException: cleanup error\n"
            b"         S3Extension$Fixture.close(S3Extension.java:109)\n"
            b"     Caused by: java.io.IOException: private output\n"
            b"       S3Extension$Fixture.command(S3Extension.java:76)\n"
        )
        upload = (
            b"    MethodSource [className = 'UploadTest', methodName = 'asynchronous']\n"
            b"    => org.opentest4j.AssertionFailedError: private object data\n"
            b"       UploadTest.upload(UploadTest.java:44)\n"
        )

        with self.assertRaises(ValueError) as failed:
            verify_invocations("java", setup + setup + upload, ROOT, returncode=1)

        self.assertEqual(
            str(failed.exception),
            "java framework checks failed (exit 1)\n"
            "UploadTest.synchronous ParameterResolutionException -> IOException at S3Extension.java:76\n"
            "UploadTest.asynchronous AssertionFailedError at UploadTest.java:44",
        )

        for name in ("java", "dotnet"):
            with self.subTest(name=name), self.assertRaises(ValueError) as failed:
                verify_invocations(name, b"private launcher output", ROOT, returncode=2)

            self.assertEqual(
                str(failed.exception), f"{name} framework checks failed (exit 2)"
            )

            with self.assertRaisesRegex(ValueError, "private fixture data"):
                verify_invocations(name, setup + b"secret-sentinel", ROOT, returncode=1)

    def test_framework_reports_require_each_invocation_and_zero_skips(self) -> None:
        from tools.test_sdk import verify_invocations

        junit = (
            b"[ 4 tests found ]\n[ 0 tests skipped ]\n[ 4 tests started ]\n"
            b"[ 0 tests aborted ]\n[ 4 tests successful ]\n[ 0 tests failed ]\n"
        )

        xunit = b"Total: 1, Errors: 0, Failed: 0, Skipped: 0, Not Run: 0, Time: 1s"

        with tempfile.TemporaryDirectory() as work:
            java = Path(work) / "java"
            dotnet = Path(work) / "dotnet"
            java.mkdir()
            dotnet.mkdir()

            for name in ("sync-1", "sync-2", "first", "second"):
                (java / f"{name}.count").write_text("2")

            (dotnet / "transfer.count").write_text("1")
            self.assertEqual(verify_invocations("java", junit, java), 8)
            self.assertEqual(verify_invocations("dotnet", xunit, dotnet), 1)

            for runner, report in (
                ("java", junit.replace(b"0 tests skipped", b"1 tests skipped")),
                ("java", junit.replace(b"0 tests aborted", b"1 tests aborted")),
                ("java", junit + junit),
                ("dotnet", xunit.replace(b"Skipped: 0", b"Skipped: 1")),
                ("dotnet", xunit.replace(b"Not Run: 0", b"Not Run: 1")),
                ("dotnet", xunit + xunit),
            ):
                with self.subTest(runner=runner), self.assertRaises(ValueError):
                    verify_invocations(runner, report, Path(work) / runner)

            (java / "first.count").write_text("1")
            (java / "second.count").write_text("3")

            with self.assertRaises(ValueError):
                verify_invocations("java", junit, java)

    def test_worker_attempts_cannot_compensate_for_a_missing_or_extra_write(
        self,
    ) -> None:
        from tools.qualification import count_attempts

        with tempfile.TemporaryDirectory() as work:
            directory = Path(work)
            names = ["gw0", "gw1"]
            first = directory / "gw0.count"
            second = directory / "gw1.count"
            first.write_text("4")

            with self.assertRaises(ValueError):
                count_attempts(directory, names, 2)

            first.write_text("1")
            second.write_text("3")

            with self.assertRaises(ValueError):
                count_attempts(directory, names, 2)

            first.write_text("2")
            second.write_text("2")
            self.assertEqual(count_attempts(directory, names, 2), 4)
            (directory / "gw2.count").write_text("0")

            with self.assertRaises(ValueError):
                count_attempts(directory, names, 2)

    def test_go_parallel_probe_requires_every_named_subtest(self) -> None:
        from tools.test_sdk import verify_go_fixtures

        names = [
            "TestCleanupAfterFailure",
            "TestPrivateFixtures",
            *(f"TestPrivateFixtures/fixture-{i:02}" for i in range(16)),
        ]

        lines = [
            json.dumps({"Test": name, "Action": "pass"}).encode() for name in names
        ]

        lines.extend(
            json.dumps(
                {"Test": name, "Action": "output", "Output": "observed 3 requests\n"}
            ).encode()
            for name in names[2:]
        )

        self.assertEqual(verify_go_fixtures(b"\n".join(reversed(lines))), 48)

        skipped = json.dumps({"Test": names[1], "Action": "skip"}).encode()
        failed = json.dumps({"Test": names[1], "Action": "fail"}).encode()

        for incomplete in (
            [],
            lines[:-1],
            lines[1:],
            [*lines[:-1], lines[-1].replace(b"3 requests", b"30 requests")],
            [*lines, lines[-1]],
            [*lines, skipped],
            [*lines, failed],
        ):
            with self.assertRaises(ValueError):
                verify_go_fixtures(b"\n".join(incomplete))

    def test_reference_reader_bounds_work_and_supports_checksum_rewinds(self) -> None:
        measure = runpy.run_path(str(ROOT / "tests/sdk/performance/measure.py"))
        source = measure["Source"](256 << 20)
        self.assertEqual(len(source.read(256 << 20)), 65536)
        self.assertEqual(source.seek(-1, 2), (256 << 20) - 1)
        self.assertEqual(source.read(10), bytes(1))
        self.assertEqual(source.read(10), b"")
        self.assertEqual(source.seek(0), 0)

        with self.assertRaises(ValueError):
            source.read()

    def test_shared_results_require_all_named_tests(self) -> None:
        from tools.qualification import SHARED, shared_identity, shared_results

        rustc = subprocess.check_output(["rustc", "--version"], encoding="ascii")
        runtime = rustc.split()[1]

        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            shared = directory / "shared"
            shared.mkdir()

            for case in SHARED:
                row = dict(shared_identity(case, runtime), result="pass", duration_ms=1)
                (shared / f"{case}.json").write_text(json.dumps(row))

            self.assertEqual(len(shared_results(directory, None)), len(SHARED))
            (shared / "A15.json").unlink()

            with self.assertRaises(ValueError):
                shared_results(directory, None)

    def test_workflow_requires_selected_jobs_including_scheduled_results(self) -> None:
        base = {"dependencies", "sdk", "native"}

        for event, release, required in (
            ("pull_request", False, base | {"lint", "rust"}),
            ("schedule", False, base | {"runtimes"}),
            (
                "workflow_call",
                True,
                base | {"lint", "rust", "runtimes", "sources", "assemble"},
            ),
        ):
            results = {job: {"result": "success"} for job in required}

            with self.subTest(event=event, release=release):
                self.assertEqual(failed_jobs(results, event=event, release=release), [])

            for job in sorted(required):
                with self.subTest(event=event, release=release, job=job):
                    incomplete = results.copy()
                    del incomplete[job]

                    self.assertEqual(
                        failed_jobs(incomplete, event=event, release=release), [job]
                    )

                    incomplete[job] = {"result": "skipped"}

                    self.assertEqual(
                        failed_jobs(incomplete, event=event, release=release), [job]
                    )
