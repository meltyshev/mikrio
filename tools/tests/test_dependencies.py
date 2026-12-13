"""Reject unreviewed Rust archives before their build scripts can execute."""

from __future__ import annotations

import datetime
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest.mock import patch

from tools import dependencies


class DependencyTests(unittest.TestCase):
    def test_independent_sdk_lock_is_required_and_checked(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "fuzz").mkdir()

            for path in (root / "Cargo.lock", root / "fuzz/Cargo.lock"):
                path.write_text("package = []")

            with self.assertRaises(FileNotFoundError):
                dependencies.check(root)

            sdk = root / "tests/sdk/rust"
            sdk.mkdir(parents=True)
            package = dependencies.CargoPackage("aws-sdk-s3", "1.164.0", "a" * 64)

            (sdk / "Cargo.lock").write_text(
                f'[[package]]\nname="{package.name}"\nversion="{package.version}"\n'
                f'source="{dependencies.CARGO_REGISTRY}"\nchecksum="{package.checksum}"\n'
            )

            with patch.object(dependencies, "verify_registry_release") as verify:
                dependencies.check(root)
                verify.assert_called_once_with(package)

    def test_release_accepts_age_boundary_and_rejects_unverified_archives(self) -> None:
        package = dependencies.CargoPackage("example", "1.2.3", "a" * 64)
        now = datetime.datetime(2020, 1, 4, tzinfo=datetime.UTC)

        release: dict[str, Any] = {
            "num": "1.2.3",
            "checksum": "a" * 64,
            "yanked": False,
            "created_at": "2020-01-01T00:00:00Z",
        }

        dependencies.check_release(package, release, now)

        rejected_fields = [
            ("num", "1.2.4", "wrong registry version"),
            ("checksum", "b" * 64, "registry checksum mismatch"),
            ("yanked", True, "yanked release"),
            ("created_at", "2020-01-01T00:00:01Z", "less than 72 hours"),
            ("created_at", "2020-02-01T00:00:00Z", "less than 72 hours"),
            ("created_at", "2020-01-01", "missing publication timezone"),
        ]

        for field, value, message in rejected_fields:
            changed_release = {**release, field: value}

            with self.subTest(field=field, value=value):
                with self.assertRaisesRegex(ValueError, message):
                    dependencies.check_release(package, changed_release, now)

    def test_release_age_exception_applies_only_to_the_reviewed_archive(self) -> None:
        package = dependencies.CargoPackage("example", "1.2.3", "a" * 64)
        published = datetime.datetime(2020, 1, 1, tzinfo=datetime.UTC)
        now = published + datetime.timedelta(hours=1)
        expires = published + datetime.timedelta(hours=2)

        release = {
            "num": package.version,
            "checksum": package.checksum,
            "yanked": False,
            "created_at": published.isoformat(),
        }

        with patch.dict(dependencies.RELEASE_AGE_EXCEPTIONS, {package: expires}):
            with patch("builtins.print") as report:
                dependencies.check_release(package, release, now)

                dependencies.check_release(
                    package, release, published + dependencies.MINIMUM_RELEASE_AGE
                )

                report.assert_called_once_with(
                    f"example@1.2.3: using release-age exception until {expires.isoformat()}"
                )

            for other in (
                dependencies.CargoPackage("other", package.version, package.checksum),
                dependencies.CargoPackage(package.name, "1.2.4", package.checksum),
                dependencies.CargoPackage(package.name, package.version, "b" * 64),
            ):
                with (
                    self.subTest(other=other),
                    self.assertRaisesRegex(ValueError, "less than 72 hours"),
                ):
                    dependencies.check_release(
                        other,
                        {**release, "num": other.version, "checksum": other.checksum},
                        now,
                    )

            for changed, when, message in (
                ({"checksum": "b" * 64}, now, "registry checksum mismatch"),
                ({"num": "1.2.4"}, now, "wrong registry version"),
                ({"yanked": True}, now, "yanked release"),
                ({"created_at": "2020-01-01"}, now, "missing publication timezone"),
                ({"created_at": expires.isoformat()}, now, "less than 72 hours"),
                ({}, expires, "less than 72 hours"),
            ):
                with (
                    self.subTest(changed=changed, when=when),
                    self.assertRaisesRegex(ValueError, message),
                ):
                    dependencies.check_release(package, {**release, **changed}, when)


if __name__ == "__main__":
    unittest.main()
