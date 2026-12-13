"""Run consumer tests against locally built wheel or npm archives."""

from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path

from tools.artifacts import ROOT
from tools.build import run as build_run
from tools.native_runtime import retain_native, runtime_from_build
from tools.node_packages import PUBLIC_PACKAGE_NAME, targets
from tools.qualification import run_sdk_tests
from tools.test_recipes import (
    attachment_recipes,
    install_node,
    node_recipe,
    python_recipe,
)
from tools.version import current


def environment() -> dict[str, str]:
    """Do not let a checkout import path or loader override select other bytes."""
    result = os.environ.copy()

    for name in list(result):
        if name.startswith(("DYLD_", "LD_")) or name in {
            "PYTHONPATH",
            "PYTHONHOME",
            "PYTHONOPTIMIZE",
            "NODE_OPTIONS",
            "NODE_PATH",
            "PYTEST_ADDOPTS",
            "PYTEST_PLUGINS",
            "MYPYPATH",
        }:
            result.pop(name, None)

    result["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = "1"
    result.setdefault("npm_config_cache", str(ROOT / ".cache/npm"))
    result.setdefault("UV_CACHE_DIR", str(ROOT / ".cache/uv"))
    return result


def run(command: list[str], directory: Path, env: dict[str, str]) -> None:
    print("+ " + " ".join(command), flush=True)
    subprocess.run(command, cwd=directory, env=env, check=True, timeout=1800)


def build_probes(kind: str, directory: Path, python: str) -> dict[str, Path]:
    os.environ["PYO3_PYTHON"] = python
    os.environ.setdefault("PYO3_BUILD_EXTENSION_MODULE", "1")

    output = build_run(
        [
            "cargo",
            "build",
            "-p",
            "mikrio-" + kind,
            "--examples",
            "--release",
            "--locked",
            "--message-format=json-render-diagnostics",
        ]
    )

    records = [json.loads(line) for line in output.splitlines() if line.startswith("{")]

    runtime = runtime_from_build(records)

    result = {}

    for item in records:
        if item.get("reason") != "compiler-artifact":
            continue

        for probe in ("stream", "diagnostics"):
            if item["target"]["name"] != f"{kind}_{probe}_probe":
                continue

            paths = [
                Path(name)
                for name in item["filenames"]
                if name.endswith((".so", ".dylib", ".dll"))
            ]

            if len(paths) != 1:
                raise ValueError("missing or ambiguous native probe")

            suffix = ".node" if kind == "node" else ".pyd" if os.name == "nt" else ".so"
            destination = directory / (f"_mikrio_{probe}_probe" + suffix)

            if probe in result:
                raise ValueError("duplicate native probe build output")

            retain_native(paths[0], destination, runtime=runtime)
            result[probe] = destination

    if set(result) != {"stream", "diagnostics"}:
        raise ValueError("missing native probes")

    return result


def isolated_environment(directory: Path) -> dict[str, str]:
    """Isolate installed clients from shared credentials and proxy settings."""

    env = {
        key: value
        for key, value in environment().items()
        if not key.upper().startswith("AWS_") and not key.upper().endswith("_PROXY")
    }

    env.update(
        AWS_CONFIG_FILE=str(directory / "empty-config"),
        AWS_SHARED_CREDENTIALS_FILE=str(directory / "empty-credentials"),
        AWS_EC2_METADATA_DISABLED="true",
        BOTO_CONFIG=os.devnull,
        MIKRIO_PREVIEW_VERSION=current(),
    )

    for name in ("MIKRIO_PREVIEW_RESULTS", "MIKRIO_PLATFORM_RESULTS"):
        if name in env:
            env[name] = str(Path(env[name]).resolve())

    return env


def run_python_sdk(
    directory: Path, python: Path, uv: str, sdk: bool, recipes: list[str]
) -> None:
    env = isolated_environment(directory)
    env.pop("VIRTUAL_ENV", None)
    env["UV_PROJECT_ENVIRONMENT"] = str(directory / "venv")

    # Use the same cache as the locked installs, preserving the installed wheel.
    if "UV_CACHE_DIR" not in os.environ:
        env.pop("UV_CACHE_DIR")

    projects = ["tests/sdk/python"]

    if sdk:
        projects.append("packages/python")

    if recipes:
        projects.append("tests/sdk/pytest")

    for project in projects:
        run(
            [
                uv,
                "sync",
                "--project",
                str(ROOT / project),
                "--python",
                str(python),
                "--inexact",
                "--offline",
                "--locked",
                "--no-install-project",
                "--no-build",
            ],
            directory,
            env,
        )

    if recipes:
        shutil.copy2(ROOT / "tests/sdk/pytest/test_workers.py", directory)

    for runner in recipes:
        python_recipe(directory, python, env, runner)

    if not sdk:
        return

    for name in (
        "conditional_write.py",
        "fixture_client.py",
        "scenario.py",
        "observations.py",
        "qualification.json",
        "test_embedded.py",
        "test_preview_lifecycle.py",
    ):
        shutil.copy2(ROOT / "tests/sdk" / name, directory / name)

    shutil.copy2(ROOT / "examples/python/test_s3_fixture.py", directory)

    run_sdk_tests(
        [str(python), "-I", "-m", "unittest", "discover", "-p", "test_s3_fixture.py"],
        directory,
        env,
        "unittest",
        expected=1,
    )

    lifecycle = "test_preview_lifecycle.LifecycleTests"

    if env.get("MIKRIO_PREVIEW_LONG") != "1":
        lifecycle += ".test_concurrent_conditional_writers"

    run_sdk_tests(
        [str(python), "-m", "unittest", "test_embedded", lifecycle],
        directory,
        env,
        "unittest",
    )

    run_sdk_tests(
        [str(python), "-m", "pytest", "-q", "--disable-warnings", "plugin_cases.py"],
        directory,
        env,
        "pytest",
    )

    run(
        [str(python), "-m", "mypy", "--strict", "test_testing.py", "plugin_cases.py"],
        directory,
        env,
    )


def run_node_sdk(
    directory: Path, node: str, pnpm: str, sdk: bool, recipes: list[str]
) -> None:
    # The SDK project resolves the installed wrapper from its parent. Its
    # compiler and runtime see no source-workspace package links or paths.
    env = isolated_environment(directory)
    project = ROOT / "tests/sdk/node"
    consumer = install_node("node", directory, pnpm, env)
    # Keep the SDK project's strict settings. Its checkout-only path mapping
    # must not substitute local declarations for the installed package.
    config = json.loads((project / "tsconfig.json").read_text(encoding="utf-8"))
    del config["compilerOptions"]["paths"]
    (consumer / "tsconfig.json").write_text(json.dumps(config), encoding="utf-8")
    (consumer / "src").mkdir()

    for name in (
        "framework.mts",
        "embedded.test.mts",
        "scenario.mts",
        "pipe.mts",
        "fixture-worker.mts",
    ):
        shutil.copy2(project / "src" / name, consumer / "src")

    run(
        [
            node,
            str(ROOT / "node_modules/typescript-compiler/bin/tsc"),
            "-p",
            "tsconfig.json",
            "--typeRoots",
            str(ROOT / "node_modules/@types"),
        ],
        consumer,
        env,
    )

    installed = json.loads(
        (consumer / "node_modules/@aws-sdk/client-s3/package.json").read_bytes()
    )

    version = (
        subprocess.check_output([node, "--version"], encoding="ascii")
        .strip()
        .removeprefix("v")
    )

    for runner in recipes:
        node_recipe(consumer, node, pnpm, env, runner, installed["version"], version)

    if not sdk:
        return

    shutil.copy2(ROOT / "examples/node/test-s3-fixture.mjs", consumer)

    run_sdk_tests(
        [
            node,
            "--no-global-search-paths",
            "--test",
            "--test-reporter=tap",
            "test-s3-fixture.mjs",
        ],
        consumer,
        env,
        "node",
        expected=1,
    )

    run_sdk_tests(
        [
            node,
            "--no-global-search-paths",
            "--test",
            "--test-reporter=tap",
            "node/dist/embedded.test.mjs",
        ],
        directory,
        env,
        "node",
    )

    for name in ("observations.py", "qualification.json"):
        shutil.copy2(ROOT / "tests/sdk" / name, directory)

    run(
        [
            sys.executable,
            "observations.py",
            node,
            "node/dist/pipe.mjs",
            installed["version"],
            version,
        ],
        directory,
        env,
    )


def run_python_tests(
    wheel: Path,
    uv: str,
    selected: list[str],
    probes: bool,
    sdk: bool,
    recipes: list[str],
) -> None:
    with tempfile.TemporaryDirectory(prefix="mikrio-python-tests-") as temporary:
        directory = Path(temporary).resolve()
        env = environment()
        shutil.copytree(ROOT / "examples/scenarios", directory / "scenarios")
        virtualenv = directory / "venv"
        run([uv, "venv", "--python", sys.executable, str(virtualenv)], directory, env)

        python = virtualenv / (
            "Scripts/python.exe" if os.name == "nt" else "bin/python"
        )

        run(
            [
                uv,
                "pip",
                "install",
                "--no-index",
                "--no-deps",
                "--python",
                str(python),
                str(wheel),
            ],
            directory,
            env,
        )

        test_directory = ROOT / "packages/python/tests"

        for source in test_directory.glob("*.py"):
            shutil.copy2(source, directory / source.name)

        shutil.copy2(
            ROOT / "tests/bindings/native_guard.py", directory / "native_guard.py"
        )

        if recipes and not (sdk or selected or probes):
            run_python_sdk(directory, python, uv, sdk, recipes)
            return

        tests = selected or sorted(
            path.name
            for path in test_directory.glob("test_*.py")
            if probes or path.name not in {"test_streams.py", "test_diagnostics.py"}
        )

        if not tests:
            raise ValueError("no Python consumer tests selected")

        if probes:
            packages = Path(
                subprocess.check_output(
                    [
                        str(python),
                        "-c",
                        "import sysconfig; print(sysconfig.get_path('platlib'))",
                    ],
                    encoding="utf-8",
                ).strip()
            )

            build_probes("python", packages, str(python))

        run(
            [str(python), "-m", "unittest", "-v", *tests],
            directory,
            env,
        )

        if "MIKRIO_PLATFORM_RESULTS" in env:
            shutil.copy2(ROOT / "tests/contract/http_sigv4.py", directory)
            shutil.copy2(ROOT / "tests/sdk/installed_fixture.py", directory)

            run(
                [str(python), "installed_fixture.py"],
                directory,
                isolated_environment(directory),
            )

        if sdk or recipes:
            run_python_sdk(directory, python, uv, sdk, recipes)


def run_node_tests(
    package: Path,
    native: Path,
    node: str,
    npm: str,
    selected: list[str],
    probes: bool,
    sdk: bool,
    pnpm: str,
    recipes: list[str],
) -> None:
    with tempfile.TemporaryDirectory(prefix="mikrio-node-tests-") as temporary:
        directory = Path(temporary).resolve()
        env = environment()

        (directory / "package.json").write_text(
            json.dumps(
                {"name": "mikrio-consumer-tests", "private": True, "type": "module"}
            )
            + "\n",
            encoding="utf-8",
            newline="\n",
        )

        run(
            [
                npm,
                "install",
                "--ignore-scripts",
                "--offline",
                "--no-audit",
                "--no-fund",
                "--omit=optional",
                str(package),
                str(native),
            ],
            directory,
            env,
        )

        shutil.copytree(ROOT / "examples/scenarios", directory / "scenarios")

        if recipes and not (sdk or selected or probes):
            run_node_sdk(directory, node, pnpm, sdk, recipes)
            return

        source = directory / "src"
        source.mkdir()
        files = []

        for path in (ROOT / "packages/node/tests").iterdir():
            if path.suffix not in {".mts", ".cts"}:
                continue

            shutil.copy2(path, source / path.name)
            files.append("src/" + path.name)

        (directory / "tsconfig.json").write_text(
            json.dumps(
                {
                    "extends": str(ROOT / "packages/node/tsconfig.json"),
                    "compilerOptions": {
                        "rootDir": "src",
                        "outDir": ".",
                        "declaration": False,
                        "typeRoots": [str(ROOT / "node_modules/@types")],
                    },
                    "include": [],
                    "exclude": [],
                    "files": sorted(files),
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
            newline="\n",
        )

        run(
            [
                node,
                str(ROOT / "node_modules/typescript-compiler/bin/tsc"),
                "-p",
                "tsconfig.json",
            ],
            directory,
            env,
        )

        shutil.copy2(
            ROOT / "tests/bindings/native_guard.py", directory / "native_guard.py"
        )

        fixtures = directory / "fixtures"
        fixtures.mkdir()

        env["mikrio_test_directory"] = str(fixtures)
        env["mikrio_test_python"] = sys.executable

        if probes:
            for name, path in build_probes("node", directory, sys.executable).items():
                env[f"mikrio_{name}_probe"] = str(path)

        excluded = {
            "streams.test.mjs",
            "diagnostics.test.mjs",
        }

        tests = selected or sorted(
            path.name
            for path in directory.glob("*.test.mjs")
            if probes or path.name not in excluded
        )

        if not tests:
            raise ValueError("no Node consumer tests selected")

        run(
            [
                node,
                "--no-global-search-paths",
                "--test",
                "--test-concurrency=1",
                *tests,
            ],
            directory,
            env,
        )

        with tempfile.TemporaryDirectory(prefix="mikrio-package-controls-") as controls:
            started = time.monotonic()

            child = subprocess.run(
                [
                    node,
                    "--no-global-search-paths",
                    str(directory / "package-loading.mjs"),
                ],
                cwd=controls,
                env=env,
                capture_output=True,
                timeout=180,
            )

            expected = ["missing", "wrong-version", "wrong-name", "wrong-public-name"]

            if child.returncode or child.stdout.splitlines() != [
                f"PASS {case}".encode("ascii") for case in expected
            ]:
                raise ValueError("installed Node package controls did not pass")

            if "MIKRIO_PLATFORM_RESULTS" in env:
                runtime = (
                    subprocess.check_output([node, "--version"], encoding="ascii")
                    .strip()
                    .removeprefix("v")
                )

                row = dict(
                    case="A16",
                    fixture=current(),
                    runtime=runtime,
                    platform=platform.system(),
                    arch=platform.machine(),
                    client="node",
                    entry="installed-tarballs",
                    suite="platform",
                    checks=expected,
                    duration_ms=round((time.monotonic() - started) * 1000),
                    result="pass",
                )

                with Path(env["MIKRIO_PLATFORM_RESULTS"]).open(
                    "x", encoding="ascii"
                ) as output:
                    json.dump([row], output)

        if sdk or recipes:
            run_node_sdk(directory, node, pnpm, sdk, recipes)


def run_attachment_tests(
    package: Path,
    native: Path,
    node: str,
    pnpm: str,
    selected: list[str],
    recipes: list[str],
) -> None:
    with tempfile.TemporaryDirectory(prefix="mikrio-attachments-") as temporary:
        directory = Path(temporary).resolve() / "consumer"
        env = environment()

        run(
            [
                pnpm,
                "--filter",
                "@mikrio/attachments-example",
                "--fail-if-no-match",
                "deploy",
                "--prod",
                "--offline",
                "--frozen-lockfile",
                "--ignore-scripts",
                "--no-runtime",
                str(directory),
            ],
            ROOT,
            env,
        )

        # Install the exact local native archives beside the locked SDK closure.
        package_names = {PUBLIC_PACKAGE_NAME} | {target["name"] for target in targets()}

        for archive_path in (package, native):
            with tarfile.open(archive_path) as archive:
                member = archive.extractfile("package/package.json")

                if member is None:
                    raise ValueError("npm archive is missing its manifest")

                with member:
                    manifest = json.load(member)

                name = manifest["name"]

                if not isinstance(name, str) or name not in package_names:
                    raise ValueError("unexpected npm package name")

                destination = directory / "node_modules" / name
                destination.mkdir(parents=True)

                with tempfile.TemporaryDirectory(dir=directory) as unpacked:
                    archive.extractall(unpacked, filter="data")

                    shutil.copytree(
                        Path(unpacked) / "package", destination, dirs_exist_ok=True
                    )

        run(
            [
                node,
                str(ROOT / "node_modules/typescript-compiler/bin/tsc"),
                "-p",
                "tsconfig.json",
                "--typeRoots",
                str(ROOT / "node_modules/@types"),
            ],
            directory,
            env,
        )

        shutil.copy2(
            directory / "tests/sdk-listener-policy.json",
            directory / "dist/tests/sdk-listener-policy.json",
        )

        if recipes:
            attachment_recipes(
                directory, node, pnpm, isolated_environment(directory), recipes
            )

            if not selected:
                return

        tests = selected or sorted(
            path.name for path in (directory / "dist/tests").glob("*.test.mjs")
        )

        if not tests:
            raise ValueError("no attachment consumer tests selected")

        run(
            [
                node,
                "--no-global-search-paths",
                "--test",
                "--test-concurrency=1",
                *["dist/tests/" + name for name in tests],
            ],
            directory,
            env,
        )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("kind", choices=("python", "node", "attachments"))
    parser.add_argument("package", type=Path)

    parser.add_argument(
        "--native", type=Path, help="Node platform package built from the same revision"
    )

    parser.add_argument("--uv", default="uv")
    parser.add_argument("--node", default="node")
    parser.add_argument("--npm", default="npm.cmd" if os.name == "nt" else "npm")
    parser.add_argument("--pnpm", default="pnpm")
    parser.add_argument("--test", action="append", default=[])

    parser.add_argument(
        "--probes",
        action="store_true",
        help="Also build and exercise native stream and diagnostic test extensions",
    )

    parser.add_argument(
        "--sdk",
        action="store_true",
        help="Also test with the locked optional SDK inputs",
    )

    parser.add_argument(
        "--recipe",
        action="append",
        default=[],
        help="Run an installed framework recipe",
    )

    arguments = parser.parse_args()

    runners = {
        "python": {"pytest", "pytest-xdist"},
        "node": {"vitest", "jest"},
        "attachments": {"browser", "late-upload"},
    }

    if len(set(arguments.recipe)) != len(arguments.recipe):
        parser.error("duplicate recipe")

    if any(name not in runners[arguments.kind] for name in arguments.recipe):
        parser.error("unexpected framework for this package")

    if arguments.kind == "python":
        run_python_tests(
            arguments.package.resolve(strict=True),
            arguments.uv,
            arguments.test,
            arguments.probes,
            arguments.sdk,
            arguments.recipe,
        )

        return

    if arguments.native is None:
        parser.error("Node tests require --native")

    if arguments.kind == "attachments":
        run_attachment_tests(
            arguments.package.resolve(strict=True),
            arguments.native.resolve(strict=True),
            arguments.node,
            arguments.pnpm,
            arguments.test,
            arguments.recipe,
        )

        return

    run_node_tests(
        arguments.package.resolve(strict=True),
        arguments.native.resolve(strict=True),
        arguments.node,
        arguments.npm,
        arguments.test,
        arguments.probes,
        arguments.sdk,
        arguments.pnpm,
        arguments.recipe,
    )


if __name__ == "__main__":
    main()
