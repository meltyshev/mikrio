"""Reconcile a conditional create using only the application's S3 clients."""

import contextlib
import threading
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from typing import Any, Literal, NamedTuple

from botocore.exceptions import ClientError, ConnectionClosedError


class Readback(NamedTuple):
    write_id: str
    body: bytes


def owns_write(expected: Readback, stored: Readback) -> bool:
    return expected == stored


def create(
    writer: Any,
    reader: Any,
    bucket: str,
    key: str,
    write: Readback,
    reconcile: Callable[[Readback, Readback], bool] = owns_write,
) -> tuple[bool, bool, Readback]:
    target = {"Bucket": bucket, "Key": key}

    def put() -> None:
        writer.put_object(
            **target,
            Body=write.body,
            IfNoneMatch="*",
            Metadata={"write-id": write.write_id},
        )

    lost = False

    try:
        try:
            put()
        except ConnectionClosedError:
            lost = True
            put()
    except ClientError as error:
        if (
            error.response["ResponseMetadata"]["HTTPStatusCode"] != 412
            or error.response["Error"]["Code"] != "PreconditionFailed"
        ):
            raise
    else:
        return True, lost, write

    head = reader.head_object(**target)
    response = reader.get_object(**target)

    with contextlib.closing(response["Body"]) as body:
        stored = Readback(response["Metadata"]["write-id"], body.read())

    if head["Metadata"]["write-id"] != stored.write_id:
        raise ValueError("inconsistent readback")

    return reconcile(write, stored), lost, stored


def check_conflict(client: Any, bucket: str, key: str) -> Literal["conflict"]:
    competing = Readback("B", b"competing writer")

    client.put_object(
        Bucket=bucket,
        Key=key,
        Body=competing.body,
        Metadata={"write-id": competing.write_id},
    )

    ours, lost, stored = create(client, client, bucket, key, Readback("A", b"writer A"))

    if ours or lost or stored != competing:
        raise AssertionError("conditional create did not preserve the competing write")

    return "conflict"


def check_race(first: Any, second: Any, bucket: str, key: str) -> None:
    clients = [first, second]
    start = threading.Barrier(2, timeout=10)
    target = {"Bucket": bucket, "Key": key}

    def write(number: int) -> bool:
        start.wait()

        try:
            clients[number].put_object(
                **target,
                IfNoneMatch="*",
                Body=bytes([number]),
                Metadata={"write-id": str(number)},
            )
        except ClientError as error:
            assert error.response["Error"]["Code"] == "PreconditionFailed"
            assert error.response["ResponseMetadata"]["HTTPStatusCode"] == 412
            return False

        return True

    with ThreadPoolExecutor(2) as pool:
        results = list(pool.map(write, (0, 1)))

    assert sorted(results) == [False, True]
    winner = results.index(True)

    try:
        first.put_object(**target, IfMatch='"stale"', Body=b"changed")
    except ClientError as error:
        assert error.response["Error"]["Code"] == "PreconditionFailed"
        assert error.response["ResponseMetadata"]["HTTPStatusCode"] == 412
    else:
        raise AssertionError("stale PUT succeeded")

    response = second.get_object(**target)

    with contextlib.closing(response["Body"]) as body:
        assert body.read() == bytes([winner])

    assert response["Metadata"]["write-id"] == str(winner)
    first.delete_object(**target)
    second.put_object(**target, IfNoneMatch="*", Body=b"new")
