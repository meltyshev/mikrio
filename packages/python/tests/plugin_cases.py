"""Opt-in pytest consumers run separately from the dependency-free suite."""

import os
import subprocess
import sys
from pathlib import Path

import pytest
from mikrio.testing import S3Test

pytest_plugins = ["mikrio.testing.pytest"]


@pytest.mark.parametrize("iteration", range(2))
def test_isolated_empty_fixture(mikrio_s3: S3Test, iteration: int) -> None:
    assert mikrio_s3.events().items == []
    client = mikrio_s3.boto3_client(total_attempts=1)
    assert not client.list_buckets()["Buckets"]
    client.create_bucket(Bucket="photos")
    assert len(client.list_buckets()["Buckets"]) == 1


def test_teardown_reports_unmet_rules_alongside_test_failure(tmp_path: Path) -> None:
    test = tmp_path / "test_failure.py"

    test.write_text(
        """
pytest_plugins = ["mikrio.testing.pytest"]


def test_both(mikrio_s3):
    mikrio_s3.arm({
        "id": "unused",
        "match": {"operation": "PutObject", "bucket": "photos"},
        "action": {"type": "loseResponse"},
    })

    raise AssertionError("application failed")
""",
        encoding="utf-8",
    )

    command = [sys.executable, "-I", "-m", "pytest", "-q"]

    if "PYTEST_XDIST_WORKER" in os.environ:
        command.extend(["-p", "xdist.plugin", "-n", "2"])

    child = subprocess.run(
        [*command, test.name],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=60,
    )

    assert child.returncode == 1
    assert "1 failed, 1 error" in child.stdout
    assert "application failed" in child.stdout
    assert "UnmetRules" in child.stdout
