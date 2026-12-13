"""Single-attempt scenario checks shared by the installed and pipe consumers."""

import base64
import contextlib
import time
import zlib
from concurrent.futures import ThreadPoolExecutor
from typing import Any

from botocore.exceptions import ClientError, ConnectionClosedError
from conditional_write import Readback, create


def multipart(client: Any) -> str:
    target = {"Bucket": "photos", "Key": "video.mp4"}

    created = client.create_multipart_upload(
        **target, ChecksumAlgorithm="CRC32", ChecksumType="COMPOSITE"
    )

    upload = {**target, "UploadId": created["UploadId"]}

    bodies = [
        bytes([1]) * (5 * 1024 * 1024),
        bytes([2]) * (5 * 1024 * 1024),
        bytes([3]),
    ]

    def part(number: int) -> dict[str, Any]:
        response = client.upload_part(
            **upload, PartNumber=number, Body=bodies[number - 1]
        )

        checksum = zlib.crc32(bodies[number - 1]).to_bytes(4, "big")
        assert response["ChecksumCRC32"] == base64.b64encode(checksum).decode("ascii")

        return {
            "ETag": response["ETag"],
            "PartNumber": number,
            "ChecksumCRC32": response["ChecksumCRC32"],
        }

    start = time.monotonic()

    with ThreadPoolExecutor(max_workers=2) as pool:
        parts = list(pool.map(part, (1, 2)))

    assert time.monotonic() - start >= 0.25

    for _ in range(2):
        try:
            part(3)
        except ClientError as error:
            assert error.response["Error"]["Code"] == "SlowDown"
            assert error.response["ResponseMetadata"]["HTTPStatusCode"] == 503
        else:
            raise AssertionError("third part succeeded early")

    parts.append(part(3))

    def complete() -> None:
        client.complete_multipart_upload(**upload, MultipartUpload={"Parts": parts})

    try:
        complete()
    except ConnectionClosedError:
        pass
    else:
        raise AssertionError("completion reply was delivered")

    with contextlib.closing(client.get_object(**target)["Body"]) as body:
        assert body.read() == b"".join(bodies)

    assert not client.list_multipart_uploads(Bucket="photos").get("Uploads")

    try:
        complete()
    except ClientError as error:
        assert error.response["Error"]["Code"] == "NoSuchUpload"
        assert error.response["ResponseMetadata"]["HTTPStatusCode"] == 404
    else:
        raise AssertionError("completion replay succeeded")

    digests = b"".join(base64.b64decode(part["ChecksumCRC32"]) for part in parts)
    composite = base64.b64encode(zlib.crc32(digests).to_bytes(4, "big")).decode("ascii")
    head = client.head_object(**target, ChecksumMode="ENABLED")
    assert head["ChecksumCRC32"] == f"{composite}-3"

    with contextlib.closing(client.get_object(**target)["Body"]) as body:
        assert body.read() == b"".join(bodies)

    return str(created["UploadId"])


def exercise(name: str, writer: Any, reader: Any) -> None:
    if name == "multipart":
        multipart(writer)
    elif name == "lost-write":
        first = Readback("A", b"writer-A")
        assert create(writer, reader, "reports", "42", first) == (True, True, first)
    elif name == "retry":
        target = {"Bucket": "photos", "Key": "cover.jpg"}

        try:
            writer.put_object(**target, Body=b"retry")
        except ClientError as error:
            assert error.response["Error"]["Code"] == "SlowDown"
            assert error.response["ResponseMetadata"]["HTTPStatusCode"] == 503
        else:
            raise AssertionError("initial PUT succeeded")

        try:
            reader.head_object(**target)
        except ClientError as error:
            assert error.response["ResponseMetadata"]["HTTPStatusCode"] == 404
        else:
            raise AssertionError("rejected PUT published an object")

        writer.put_object(**target, Body=b"retry")

        with contextlib.closing(reader.get_object(**target)["Body"]) as body:
            assert body.read() == b"retry"
    else:
        raise ValueError("unknown scenario")


def lost_parts(sdk: Any) -> None:
    target = {"Bucket": "photos", "Key": "parts"}

    def pending() -> list[dict[str, Any]]:
        uploads: list[dict[str, Any]] = sdk.list_multipart_uploads(Bucket="photos").get(
            "Uploads", []
        )

        return uploads

    try:
        sdk.create_multipart_upload(**target)
    except ConnectionClosedError:
        pass
    else:
        raise AssertionError("initiation reply was delivered")

    (stranded,) = pending()
    sdk.abort_multipart_upload(**target, UploadId=stranded["UploadId"])
    assert not pending()

    upload = {
        **target,
        "UploadId": sdk.create_multipart_upload(**target, ChecksumAlgorithm="CRC32")[
            "UploadId"
        ],
    }

    try:
        sdk.upload_part(**upload, PartNumber=1, Body=b"original")
    except ConnectionClosedError:
        pass
    else:
        raise AssertionError("part reply was delivered")

    (first,) = sdk.list_parts(**upload)["Parts"]
    reply = sdk.upload_part(**upload, PartNumber=1, Body=b"replacement")
    (last,) = sdk.list_parts(**upload)["Parts"]
    assert first["PartNumber"] == last["PartNumber"] == 1
    assert first["ChecksumCRC32"] != last["ChecksumCRC32"] == reply["ChecksumCRC32"]

    try:
        sdk.head_object(**target)
    except ClientError as error:
        assert error.response["ResponseMetadata"]["HTTPStatusCode"] == 404
    else:
        raise AssertionError("upload part published an object")

    sdk.abort_multipart_upload(**upload)
    assert not pending()
