"""Release builds select matching archives and preserve audited wheel payloads."""

from __future__ import annotations

import io
import os
import subprocess
import tempfile
import unittest
import zipfile
from itertools import product
from pathlib import Path
from unittest.mock import patch

from tools import build_release
from tools.artifacts import digest


class ReleaseBuildTests(unittest.TestCase):
    def test_installed_fixtures_require_clean_exit_and_confirmed_removal(self) -> None:
        replies = (
            b'{"schemaVersion":1,"id":1,"result":{"endpoint":"http://127.0.0.1:1234"}}\n'
            b'{"schemaVersion":1,"id":2,"result":{"rules":[]}}\n'
            b'{"schemaVersion":1,"id":3,"result":{"closed":true,"rules":[]}}\n'
        )

        for failure in ("pipe", "reply", "origin", "id", "child", "cleanup", None):
            with (
                self.subTest(failure=failure),
                tempfile.TemporaryDirectory() as temporary,
                patch("tools.build_release.subprocess.Popen") as start,
                patch("tools.build_release.subprocess.run") as run,
            ):
                directory = Path(temporary)
                executable = directory / "installed" / "mikrio"
                pipe = start.return_value
                pipe.returncode = 1 if failure == "pipe" else 0
                pipe.stdin = io.BytesIO()

                output = replies

                if failure == "reply":
                    output = b"credential-sentinel"
                elif failure == "origin":
                    output = replies.replace(b":1234", b":1234@outside.invalid")
                elif failure == "id":
                    output = replies.replace(b'"id":1', b'"id":true')

                pipe.stdout = io.BytesIO(output)

                run.return_value = subprocess.CompletedProcess(
                    [], 7 if failure == "child" else 0, b"", b""
                )

                if failure == "cleanup":
                    pipe.__exit__.side_effect = lambda *_, root=directory: (
                        root / "fixtures" / "leftover"
                    ).touch()

                if failure is not None:
                    with self.assertRaisesRegex(ValueError, "installed") as caught:
                        build_release.test_fixtures(executable, directory)

                    self.assertNotIn("sentinel", str(caught.exception))
                    continue

                build_release.test_fixtures(executable, directory)

                for call, mode in [(start.call_args, "stdio"), (run.call_args, "run")]:
                    self.assertEqual(call.args[0][:3], [str(executable), "test", mode])
                    self.assertEqual(call.kwargs["cwd"], directory)
                    self.assertNotIn("PYTHONPATH", call.kwargs["env"])
                    self.assertNotIn("LD_LIBRARY_PATH", call.kwargs["env"])

    def test_optional_consumers_receive_matching_archives_and_selected_tools(
        self,
    ) -> None:
        for go, attachments in product((None, "go"), (False, True)):
            with (
                self.subTest(go=go, attachments=attachments),
                tempfile.TemporaryDirectory() as temporary,
                patch.dict(os.environ),
            ):
                directory = Path(temporary)
                public_package = directory / "mikrio-node-0.1.0.tgz"
                native_package = directory / "mikrio-node-darwin-arm64-0.1.0.tgz"

                for path in (public_package, native_package, directory / "test.whl"):
                    path.write_bytes(b"reviewed archive")

                with (
                    patch.object(build_release, "check", return_value="0.1.0"),
                    patch.object(build_release, "invoke") as invoke,
                    patch.object(build_release, "test_cli"),
                ):
                    build_release.build_native(
                        "macos-arm64", directory, go=go, attachments=attachments
                    )

                commands = [call.args for call in invoke.call_args_list]

                self.assertEqual(
                    [command for command in commands if command[0] == "tools.test_ffi"],
                    [
                        (
                            "tools.test_ffi",
                            str(directory / "mikrio-c-0.1.0-macos-arm64.tar.gz"),
                            *(["--go", go] if go else []),
                        )
                    ],
                )

                attachment_tests = [
                    command
                    for command in commands
                    if command[:2] == ("tools.test_bindings", "attachments")
                ]

                self.assertEqual(
                    attachment_tests,
                    [
                        (
                            "tools.test_bindings",
                            "attachments",
                            str(public_package),
                            "--native",
                            str(native_package),
                        )
                    ]
                    if attachments
                    else [],
                )

    def test_native_build_selects_the_matching_scoped_archives(self) -> None:
        for target, suffix in (
            ("macos-arm64", "darwin-arm64"),
            ("macos-x86_64", "darwin-x64"),
            ("linux-arm64", "linux-arm64-gnu"),
            ("linux-x86_64", "linux-x64-gnu"),
            ("windows-x86_64", "win32-x64-msvc"),
        ):
            for change in ("none", "missing-public", "missing-native", "extra-native"):
                with (
                    self.subTest(target=target, change=change),
                    tempfile.TemporaryDirectory() as temporary,
                    patch.dict(os.environ),
                ):
                    directory = Path(temporary)
                    public_package = directory / "mikrio-node-0.1.0.tgz"
                    native_package = directory / f"mikrio-node-{suffix}-0.1.0.tgz"
                    wheel = directory / "test.whl"

                    for path in (public_package, native_package, wheel):
                        path.write_bytes(b"artifact")

                    if change == "missing-public":
                        public_package.unlink()
                    elif change == "missing-native":
                        native_package.unlink()
                    elif change == "extra-native":
                        (directory / "mikrio-node-unexpected-0.1.0.tgz").touch()

                    with (
                        patch.object(build_release, "check", return_value="0.1.0"),
                        patch.object(build_release, "invoke") as invoke,
                        patch.object(
                            build_release, "audit_linux_wheel", return_value=wheel
                        ),
                        patch.object(build_release, "test_cli"),
                    ):
                        if change != "none":
                            with self.assertRaisesRegex(
                                ValueError, "matching native npm"
                            ):
                                build_release.build_native(target, directory)

                            continue

                        build_release.build_native(target, directory)

                    node_tests = [
                        call.args
                        for call in invoke.call_args_list
                        if call.args[:2] == ("tools.test_bindings", "node")
                    ]

                    self.assertEqual(len(node_tests), 1)
                    self.assertEqual(node_tests[0][2], str(public_package))
                    self.assertEqual(node_tests[0][4], str(native_package))

    def test_wheel_audit_accepts_directory_entries_and_rejects_payload_changes(
        self,
    ) -> None:
        cases = (
            "directories",
            "extension",
            "runtime",
            "renamed_runtime",
            "missing_extension",
            "added_library",
            "python",
            "nested_metadata_name",
        )

        for (target, architecture), platform, change in product(
            (("linux-arm64", "aarch64"), ("linux-x86_64", "x86_64")),
            ("linux", "manylinux_2_28"),
            cases,
        ):
            with (
                self.subTest(target=target, platform=platform, change=change),
                tempfile.TemporaryDirectory() as temporary,
            ):
                path = (
                    Path(temporary)
                    / f"mikrio-0.1.0-cp312-abi3-{platform}_{architecture}.whl"
                )

                self.check_wheel_audit(path, target, architecture, change)

    def check_wheel_audit(
        self, path: Path, target: str, architecture: str, change: str
    ) -> None:
        metadata_prefix = "mikrio-0.1.0.dist-info/"

        contents = {
            "mikrio/_native.abi3.so": b"native extension",
            "mikrio/libmikrio_sqlite3.so": b"shared runtime",
            "mikrio/__init__.py": b"Python wrapper",
            "mikrio/WHEEL": b"ordinary package file",
            metadata_prefix + "WHEEL": b"original tags",
            metadata_prefix + "RECORD": b"original record",
        }

        with zipfile.ZipFile(path, "w") as archive:
            for name, payload in contents.items():
                archive.writestr(name, payload)

        original_checksum = digest(path)

        def repair(command: list[str]) -> str:
            self.assertEqual(
                command[command.index("--plat") + 1], "manylinux_2_28_" + architecture
            )

            destination = Path(command[command.index("--wheel-dir") + 1])

            repaired = (
                destination
                / f"mikrio-0.1.0-cp312-abi3-manylinux_2_28_{architecture}.whl"
            )

            members = dict(contents)
            members[metadata_prefix + "WHEEL"] = b"audited tags"
            members[metadata_prefix + "RECORD"] = b"audited record"

            if change == "renamed_runtime":
                members["mikrio/libmikrio_sqlite3-renamed.so"] = members.pop(
                    "mikrio/libmikrio_sqlite3.so"
                )
            elif change == "missing_extension":
                del members["mikrio/_native.abi3.so"]
            elif change == "added_library":
                members["mikrio/libextra.so"] = b"extra library"
            elif change != "directories":
                name = {
                    "extension": "mikrio/_native.abi3.so",
                    "runtime": "mikrio/libmikrio_sqlite3.so",
                    "python": "mikrio/__init__.py",
                    "nested_metadata_name": "mikrio/WHEEL",
                }[change]

                members[name] = b"changed payload"

            with zipfile.ZipFile(repaired, "w") as archive:
                # auditwheel rebuilds directory entries when repacking a wheel.
                archive.writestr("mikrio/", b"")
                archive.writestr(metadata_prefix, b"")

                for name, payload in members.items():
                    archive.writestr(name, payload)

            return ""

        with patch.object(build_release, "run", side_effect=repair):
            if change != "directories":
                with self.assertRaisesRegex(ValueError, "changed wheel payload"):
                    build_release.audit_linux_wheel(path, target)

                self.assertEqual(digest(path), original_checksum)
                self.assertEqual(list(path.parent.iterdir()), [path])
                return

            result = build_release.audit_linux_wheel(path, target)

        self.assertEqual(list(path.parent.iterdir()), [result])

        with zipfile.ZipFile(result) as archive:
            for name, payload in contents.items():
                if name not in {metadata_prefix + "WHEEL", metadata_prefix + "RECORD"}:
                    self.assertEqual(archive.read(name), payload)

            self.assertEqual(archive.read(metadata_prefix + "WHEEL"), b"audited tags")

            self.assertEqual(
                archive.read(metadata_prefix + "RECORD"), b"audited record"
            )
