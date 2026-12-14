"""Builds preserve native exports, source inventory, and dependency order."""

from __future__ import annotations

import io
import json
import os
import shutil
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from typing import Any
from unittest.mock import patch

from tools import build
from tools.artifacts import ROOT


class WindowsExportTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.declared = {"mikrio_v1_first", "mikrio_v1_second"}
        self.dll = self.root / "mikrio.dll"

    def test_windows_link_uses_header_exports_and_checks_the_final_dll(self) -> None:
        target = "x86_64-pc-windows-msvc"
        git = self.root / "Git" / "usr" / "bin"
        msvc = self.root / "Visual Studio" / "bin"
        git.mkdir(parents=True)
        msvc.mkdir(parents=True)
        for tool in (git / "link.exe", msvc / "cl.exe", msvc / "link.exe"):
            tool.touch(mode=0o755)

        header = self.root / "include/mikrio.h"
        header.parent.mkdir()
        header.write_text(
            "void mikrio_v1_second(void);\nvoid mikrio_v1_first(void);\n",
            encoding="utf-8",
        )
        runtime = self.root / "sqlite/mikrio_sqlite3.dll"
        runtime.parent.mkdir()
        runtime.touch()
        archive = self.root / "mikrio_ffi.lib"
        libraries = self.root / "native-libs.rsp"
        definition = self.root / "mikrio.def"
        records = [
            {
                "reason": "build-script-executed",
                "package_id": "mikrio-libsqlite3-sys",
                "out_dir": str(runtime.parent),
            },
            {
                "reason": "compiler-artifact",
                "target": {"name": "mikrio_ffi"},
                "filenames": [str(archive)],
            },
        ]
        leaked = (
            "          4 number of functions\n"
            "          4 number of names\n"
            "          1    0 00001000 mikrio_v1_first\n"
            "          2    1 00002000 mikrio_v1_second\n"
            "          3    2 00003000 crc_fast_checksum\n"
            "          4    3 00004000 aws_lc_0_47_0_jent_version\n"
        )

        with (
            patch.dict(os.environ, PATH=os.pathsep.join((str(git), str(msvc)))),
            patch.object(build, "host_target", return_value=target),
            patch.object(
                build,
                "run",
                side_effect=["\n".join(map(json.dumps, records)), "", leaked],
            ) as run,
            redirect_stderr(io.StringIO()),
            self.assertRaisesRegex(ValueError, "unexpected=.*jent_version.*crc_fast"),
        ):
            build.build_windows_ffi(self.root, target, offline=True)

        cargo, linker, inspect = [call.args[0] for call in run.call_args_list]
        self.assertEqual(cargo[:2], ["cargo", "rustc"])
        self.assertIn("--crate-type=staticlib", cargo)
        self.assertIn('env.AWS_LC_SYS_CFLAGS="-Ddllexport="', cargo)
        self.assertIn(f"--print=native-static-libs={libraries}", cargo)
        self.assertIn("--locked", cargo)
        self.assertIn("--offline", cargo)
        self.assertEqual(linker[0], str(msvc / "link.exe"))
        self.assertIn(str(archive), linker)
        self.assertIn(f"@{libraries}", linker)
        self.assertIn(f"/libpath:{runtime.parent}", linker)
        self.assertIn(f"/def:{definition}", linker)
        self.assertIn(f"/implib:{self.root / 'lib/mikrio.lib'}", linker)
        self.assertEqual(
            definition.read_text(encoding="utf-8"),
            'LIBRARY "mikrio.dll"\nEXPORTS\nmikrio_v1_first\nmikrio_v1_second\n',
        )
        self.assertIn(f"/out:{self.dll}", linker)
        self.assertEqual(inspect, ["dumpbin.exe", "/nologo", "/exports", str(self.dll)])

    def test_windows_link_requires_the_msvc_toolchain_before_building(self) -> None:
        (self.root / "include").mkdir()
        (self.root / "include/mikrio.h").write_text(
            "void mikrio_v1_first(void);\n", encoding="utf-8"
        )
        for present, missing in (("link.exe", "cl.exe"), ("cl.exe", "link.exe")):
            directory = self.root / present.removesuffix(".exe")
            directory.mkdir()
            (directory / present).touch(mode=0o755)
            with (
                self.subTest(missing=missing),
                patch.dict(os.environ, PATH=str(directory)),
                patch.object(build, "build_native") as build_native,
                self.assertRaisesRegex(FileNotFoundError, missing),
            ):
                build.build_windows_ffi(
                    self.root, "x86_64-pc-windows-msvc", offline=True
                )

            build_native.assert_not_called()

    def test_empty_header_fails_before_building(self) -> None:
        (self.root / "include").mkdir()
        (self.root / "include/mikrio.h").touch()
        with (
            patch.object(build, "run") as run,
            self.assertRaisesRegex(ValueError, "no C exports"),
        ):
            build.build_windows_ffi(self.root, "x86_64-pc-windows-msvc", offline=True)

        run.assert_not_called()

    def test_export_names_are_independent_of_alias_annotations_and_line_endings(
        self,
    ) -> None:
        for annotation in ("", " = mikrio_v1_first", " = implementation (void)"):
            for newline in ("\n", "\r\n"):
                with self.subTest(annotation=annotation, newline=newline):
                    output = newline.join(
                        [
                            "          2 number of functions",
                            "          2 number of names",
                            "    ordinal hint RVA      name",
                            "          1    0 00001000 mikrio_v1_first",
                            "          2    1 00001000 mikrio_v1_second" + annotation,
                            "",
                            "  Summary",
                            "        1000 .text",
                        ]
                    )

                    with patch.object(build, "run", return_value=output):
                        build.verify_windows_exports(self.dll, self.declared)

    def test_incomplete_or_mismatched_export_tables_are_rejected(self) -> None:
        valid = (
            "          2 number of functions\n"
            "          2 number of names\n"
            "          1    0 00001000 mikrio_v1_first\n"
            "          2    1 00002000 mikrio_v1_second\n"
        )

        cases = {
            "missing": "          1    0 00001000 mikrio_v1_first\n",
            "extra": valid + "          3    2 00003000 unexpected_export\n",
            "duplicate": valid + "          3    2 00003000 mikrio_v1_first\n",
            "annotation_only": "          1    0 00001000 mikrio_v1_first = mikrio_v1_second\n",
            "unparsed_export": valid.replace("2 number", "3 number")
            + "          3    2          unexpected_export (forwarded to other.function)\n",
            "unnamed_export": valid.replace(
                "2 number of functions", "3 number of functions"
            ),
            "missing_counts": "\n".join(valid.splitlines()[2:]),
        }

        for name, output in cases.items():
            diagnostics = io.StringIO()

            with (
                self.subTest(name=name),
                patch.object(build, "run", return_value=output),
                redirect_stderr(diagnostics),
            ):
                with self.assertRaisesRegex(ValueError, "C export table differs"):
                    build.verify_windows_exports(self.dll, self.declared)

                self.assertEqual(diagnostics.getvalue(), output)


class SourceArchiveTests(unittest.TestCase):
    def test_sql_schema_bytes_survive_windows_checkout(self) -> None:
        schemas = Path("crates/mikrio-core/sql")

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            shutil.copy2(ROOT / ".gitattributes", root)
            shutil.copytree(ROOT / schemas, root / schemas)

            subprocess.run(["git", "init", "--quiet"], cwd=root, check=True)
            subprocess.run(
                ["git", "-c", "core.autocrlf=false", "add", "."], cwd=root, check=True
            )
            subprocess.run(
                [
                    "git",
                    "-c",
                    "core.autocrlf=true",
                    "checkout-index",
                    "--all",
                    "--prefix=checkout/",
                ],
                cwd=root,
                check=True,
            )

            for path in (ROOT / schemas).glob("*.sql"):
                with self.subTest(schema=path.name):
                    checked_out = root / "checkout" / schemas / path.name
                    self.assertEqual(checked_out.read_bytes(), path.read_bytes())

    def test_rust_packages_follow_local_build_and_inherited_dependencies(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()

            (root / "Cargo.toml").write_text(
                '[workspace.dependencies]\nengine = { path = "crates/engine" }\n',
                encoding="utf-8",
                newline="\n",
            )

            manifests = {
                "cli": "[dependencies]\nengine = { workspace = true }\n",
                "engine": "[target.'cfg(unix)'.build-dependencies]\ncodegen = { path = \"../codegen\" }\n",
                "codegen": "",
                "private": "publish = false\n",
            }

            for name, dependencies in manifests.items():
                path = root / "crates" / name / "Cargo.toml"
                path.parent.mkdir(parents=True)

                path.write_text(
                    f'[package]\nname = "{name}"\n' + dependencies,
                    encoding="utf-8",
                    newline="\n",
                )

            with patch.object(build, "ROOT", root):
                self.assertEqual(
                    [path.parent.name for path in build.rust_package_manifests()],
                    ["codegen", "engine", "cli"],
                )

                path = root / "crates/codegen/Cargo.toml"

                path.write_text(
                    path.read_text(encoding="utf-8")
                    + '[dependencies]\ncli = { path = "../cli" }\n',
                    encoding="utf-8",
                    newline="\n",
                )

                with self.assertRaisesRegex(
                    ValueError, "cyclic local package dependencies"
                ):
                    build.rust_package_manifests()

    def test_sdist_stages_new_sources_and_excludes_deleted_or_ignored_files(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            subprocess.run(["git", "init", "--quiet", str(root)], check=True)

            sources = {
                "Cargo.toml": "[workspace]\n",
                "packages/python/pyproject.toml": "[tool.maturin]\n",
                "crates/core/sql/old.sql": "old schema",
                ".gitignore": "ignored.sql\n",
            }

            for name, content in sources.items():
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(content, encoding="utf-8", newline="\n")

            subprocess.run(["git", "add", "."], cwd=root, check=True)
            (root / "crates/core/sql/old.sql").unlink()

            (root / "crates/core/sql/local-1.sql").write_text(
                "current schema", encoding="utf-8", newline="\n"
            )

            (root / "crates/core/sql/ignored.sql").write_text(
                "build output", encoding="utf-8", newline="\n"
            )

            (root / "notes.txt").write_text(
                "outside source directories", encoding="utf-8", newline="\n"
            )

            actual_run = subprocess.run
            staged = False

            def run(command: list[str], **kwargs: Any) -> Any:
                nonlocal staged

                if "maturin" not in command:
                    return actual_run(command, **kwargs)

                stage = Path(kwargs["cwd"])

                self.assertEqual(
                    (stage / "crates/core/sql/local-1.sql").read_text(encoding="utf-8"),
                    "current schema",
                )

                self.assertTrue((stage / "Cargo.toml").is_file())
                self.assertFalse((stage / "crates/core/sql/old.sql").exists())
                self.assertFalse((stage / "crates/core/sql/ignored.sql").exists())
                self.assertFalse((stage / "notes.txt").exists())
                staged = True
                return subprocess.CompletedProcess(command, 0)

            with patch.object(build, "ROOT", root), patch("subprocess.run", run):
                build.build_sdist(root / "dist", offline=True)

            self.assertTrue(staged)
