"""Run optional framework consumers from a clean installation."""

import json
import shutil
import subprocess
import tempfile
from functools import partial
from pathlib import Path

from tests.sdk.observations import observe
from tools.artifacts import ROOT
from tools.qualification import (
    FRAMEWORKS,
    check_diagnostics,
    count_attempts,
    read_evidence,
    run_sdk_tests,
    validate,
)

SDK = ROOT / "tests/sdk"


def install_node(project: str, parent: Path, pnpm: str, env: dict[str, str]) -> Path:
    source = SDK / project
    directory = parent / project
    directory.mkdir()

    for name in ("package.json", "pnpm-lock.yaml", "pnpm-workspace.yaml"):
        shutil.copy2(source / name, directory)

    subprocess.run(
        [
            pnpm,
            "install",
            "--frozen-lockfile",
            "--offline",
            "--ignore-scripts",
            "--store-dir",
            str(source / ".cache/pnpm-store"),
            "--cache-dir",
            str(source / ".cache/pnpm-cache"),
        ],
        cwd=directory,
        env=env,
        timeout=180,
        check=True,
    )

    return directory


def python_recipe(
    directory: Path, python: Path, env: dict[str, str], runner: str
) -> None:
    xdist = runner == "pytest-xdist"
    command = [str(python), "-I", "-m", "pytest", "-q", "--disable-warnings"]
    workers = [f"gw{i}" for i in range(16)] if xdist else ["main"]

    parallel = (
        ["-p", "xdist.plugin", "--dist=each", "-n", str(len(workers))] if xdist else []
    )

    versions = subprocess.check_output(
        [
            python,
            "-I",
            "-c",
            "import platform\n"
            "import sys\n"
            "from importlib.metadata import version\n"
            "print(platform.python_version(), version('boto3'), version(sys.argv[1]))",
            runner,
        ],
        env=env,
        cwd=directory,
        encoding="ascii",
    )

    runtime, sdk, framework = versions.split()

    def check() -> int:
        with tempfile.TemporaryDirectory(dir=directory) as work:
            settings = dict(env, MIKRIO_TEST_RESULTS=work)

            run_sdk_tests(
                [*command, *parallel, "test_workers.py"],
                directory,
                settings,
                "pytest",
                expected=len(workers),
            )

            # A failing worker must report both the application and teardown errors.
            if xdist:
                run_sdk_tests(
                    [*command, "-p", "xdist.plugin", "-n", "2", "plugin_cases.py"],
                    directory,
                    settings,
                    "pytest",
                    expected=3,
                )

            return count_attempts(Path(work), workers, 2)

    identity = ("python", runner, "workers" if xdist else "upload")
    row = observe(*identity, sdk, runtime, check, env=env, framework=framework)
    validate([row], {identity})


def node_recipe(
    consumer: Path,
    node: str,
    pnpm: str,
    env: dict[str, str],
    runner: str,
    sdk: str,
    runtime: str,
) -> None:
    directory = install_node(runner, consumer, pnpm, env)
    shutil.copy2(SDK / runner / "upload.test.mjs", directory)
    package = directory / "node_modules" / runner
    version = json.loads((package / "package.json").read_bytes())["version"]

    if runner == "jest":
        command = [
            node,
            "--experimental-vm-modules",
            str(package / "bin/jest.js"),
            "--config",
            '{"transform":{}}',
            "--detectOpenHandles",
            "--testTimeout=60000",
            "--json",
            "--outputFile=results.json",
        ]
    else:
        command = [
            node,
            str(package / "vitest.mjs"),
            "run",
            "--testTimeout=60000",
            "--hookTimeout=60000",
            "--reporter=json",
            "--outputFile=results.json",
        ]

    def check() -> int:
        result = subprocess.run(
            command,
            cwd=directory,
            capture_output=True,
            timeout=120,
            env=dict(env, MIKRIO_TEST_RESULTS=str(directory)),
        )

        output = result.stdout + result.stderr
        check_diagnostics(output)

        if (
            result.returncode
            or b"open handle" in output.lower()
            or b"close timed out" in output.lower()
        ):
            raise ValueError(f"{runner} worker failed")

        report = read_evidence(directory / "results.json")
        (suite,) = report["testResults"]

        tests = sorted(
            (test["title"], test["status"]) for test in suite["assertionResults"]
        )

        expected = [
            ("closes after an exception", "passed"),
            ("retries a rejected upload", "passed"),
        ]

        if (
            report["success"] is not True
            or report.get("openHandles")
            or tests != expected
        ):
            raise ValueError(f"incomplete {runner} checks")

        return count_attempts(directory, ["upload"], 2)

    identity = ("node", runner, "upload")
    row = observe(*identity, sdk, runtime, check, env=env, framework=version)
    validate([row], {identity})


def attachment_recipes(
    directory: Path, node: str, pnpm: str, env: dict[str, str], recipes: list[str]
) -> None:
    sdk = json.loads(
        (directory / "node_modules/@aws-sdk/client-s3/package.json").read_bytes()
    )["version"]

    runtime = (
        subprocess.check_output([node, "--version"], env=env, encoding="ascii")
        .strip()
        .removeprefix("v")
    )

    if "browser" in recipes:
        browser = install_node("browser", directory, pnpm, env)
        shutil.copy2(SDK / "browser/upload.mjs", browser)

        version = json.loads(
            (browser / "node_modules/playwright/package.json").read_bytes()
        )["version"]

        def launch(name: str) -> int:
            child = subprocess.run(
                [node, "--no-global-search-paths", "browser/upload.mjs", name],
                cwd=directory,
                env=env,
                capture_output=True,
                timeout=180,
            )

            check_diagnostics(child.stdout + child.stderr)

            if child.returncode:
                raise ValueError(f"{name} browser check failed")

            report = json.loads(child.stdout)

            if f"{version} / Chromium {report['browser']}" != FRAMEWORKS["playwright"]:
                raise ValueError("unexpected browser version")

            count: int = report["actual"]
            return count

        for entry, name in (("playwright", "cors"), ("attachments", "form-post")):
            identity = ("node", entry, name)

            row = observe(
                *identity,
                sdk,
                runtime,
                partial(launch, name),
                env=env,
                framework=FRAMEWORKS["playwright"],
            )

            validate([row], {identity})

    if "late-upload" in recipes:

        def late_upload() -> int:
            run_sdk_tests(
                [
                    node,
                    "--no-global-search-paths",
                    "--test",
                    "--test-reporter=tap",
                    "dist/tests/late-upload.test.mjs",
                ],
                directory,
                dict(env, MIKRIO_TEST_RESULTS=str(directory)),
                "node",
                expected=1,
            )

            statuses = read_evidence(directory / "late-upload.json")

            if statuses != [403, 200]:
                raise ValueError("unexpected late upload responses")

            return len(statuses)

        identity = ("node", "attachments", "late-upload")
        row = observe(*identity, sdk, runtime, late_upload, env=env)
        validate([row], {identity})
