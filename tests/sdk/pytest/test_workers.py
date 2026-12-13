"""Run once in pytest or once on each xdist worker with --dist=each."""

import os
import time
from contextlib import closing
from pathlib import Path

import pytest
from botocore.exceptions import ClientError
from mikrio.testing import S3Test

pytest_plugins = ["mikrio.testing.pytest"]


def test_private_upload(mikrio_s3: S3Test) -> None:
    worker = os.environ.get("PYTEST_XDIST_WORKER", "main")
    workers = int(os.environ.get("PYTEST_XDIST_WORKER_COUNT", "1"))
    directory = Path(os.environ["MIKRIO_TEST_RESULTS"])

    client = mikrio_s3.boto3_client(total_attempts=1)
    assert not client.list_buckets()["Buckets"]
    client.create_bucket(Bucket="photos")
    target = {"Bucket": "photos", "Key": "shared"}

    mikrio_s3.arm(
        {
            "id": "transient",
            "match": {"operation": "PutObject", "bucket": "photos"},
            "action": {"type": "fail", "code": "SlowDown"},
        }
    )

    with pytest.raises(ClientError) as rejected:
        client.put_object(**target, Body=b"rejected")

    assert rejected.value.response["Error"]["Code"] == "SlowDown"
    client.put_object(**target, Body=worker.encode())

    # Every worker must hold its fixture until all writes have completed.
    (directory / f"{worker}.ready").touch(exist_ok=False)
    deadline = time.monotonic() + 90

    while len(list(directory.glob("*.ready"))) != workers:
        assert time.monotonic() < deadline
        time.sleep(0.05)

    with closing(client.get_object(**target)["Body"]) as body:
        assert body.read() == worker.encode()

    items = mikrio_s3.events(operation="PutObject").items
    assert [event.status for event in items] == [503, 200]

    with (directory / f"{worker}.count").open("x", encoding="ascii") as output:
        output.write(str(len(items)))
