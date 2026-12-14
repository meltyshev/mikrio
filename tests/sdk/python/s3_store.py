"""Compare embedded boto3 transfers with direct requests to a local listener."""

import base64
import hashlib
import json
import os
import subprocess
import sys
import time
from collections.abc import Callable
from contextlib import closing
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import TYPE_CHECKING, Any

import boto3
from botocore.config import Config
from botocore.exceptions import ClientError
from mikrio import S3Store, Server, StorageError, Store

# The fixture-only entry point is absent from the installed package.
if TYPE_CHECKING:
    open_fixture: Callable[[str, str, str, Server], S3Store]
else:
    from mikrio._native import _open_s3_fixture as open_fixture

BUCKET = "field-photos"
KEY = "originals/4217.jpg"
DATA = hashlib.shake_256(b"mikrio").digest(9 << 20)

type RequestTrace = tuple[str, bytes | None, bytes | None, bytes | None]


def socket_client(server: Server) -> Any:
    return boto3.Session().client(
        "s3",
        endpoint_url=server.endpoint,
        region_name=server.region,
        aws_access_key_id=server.credentials.access_key_id,
        aws_secret_access_key=server.credentials.secret_access_key,
        config=Config(s3={"addressing_style": "path"}, retries={"max_attempts": 0}),
    )


def download(client: Any, target: Path) -> list[RequestTrace]:
    trace: list[RequestTrace] = []

    def observe(request: Any, **kwargs: Any) -> None:
        trace.append(
            (
                request.method,
                request.headers.get("Range"),
                request.headers.get("If-Match"),
                request.headers.get("x-amz-checksum-mode"),
            )
        )

    client.meta.events.register("before-send.s3", observe)
    client.download_file(BUCKET, KEY, str(target))
    assert hashlib.sha256(target.read_bytes()).digest() == hashlib.sha256(DATA).digest()
    assert len(trace) == 3 and trace[0][0] == "HEAD"
    assert {row[1] for row in trace[1:]} == {b"bytes=0-8388607", b"bytes=8388608-"}
    assert all(row[2] and row[3] == b"ENABLED" for row in trace[1:])
    return [trace[0], *sorted(trace[1:])]


def exercise(root: Path) -> None:
    sockets: list[str] = []

    def observe(event: str, args: tuple[object, ...]) -> None:
        if event in {"socket.bind", "socket.getaddrinfo", "socket.connect"}:
            sockets.append(event)

    # The direct control must use Python's transport. No embedded request,
    # including a rejected one, may fall through to that transport.
    sys.addaudithook(observe)

    with Store.open(directory=root / "origin") as origin:
        origin.create_bucket(bucket=BUCKET)
        owner = origin.get_owner_info().account_id
        origin.put_object(bucket=BUCKET, key=KEY, body=DATA, metadata={"source": "one"})

        with origin.listen() as server:
            with closing(socket_client(server)) as direct:
                control = download(direct, root / "direct.jpg")

            assert "socket.connect" in sockets
            sockets.clear()

            for warm in (False, True):
                with open_fixture(str(root / "cache"), BUCKET, owner, server) as store:
                    client = store.boto3_client()
                    assert download(client, root / "photo.jpg") == control
                    stats = store.get_cache_stats()

                    assert stats.remote_requests == 3
                    assert stats.validation_requests == (2 if warm else 0)
                    assert stats.remote_read_bytes == (0 if warm else len(DATA))
                    assert stats.local_read_bytes == (len(DATA) if warm else 0)
                    assert stats.resident_bytes == len(DATA)

            with open_fixture(str(root / "cache"), BUCKET, owner, server) as store:
                client = store.boto3_client()
                client.head_bucket(Bucket=BUCKET)
                page = client.list_objects_v2(Bucket=BUCKET, Prefix="originals/")
                assert [item["Key"] for item in page["Contents"]] == [KEY]
                result = client.get_object(Bucket=BUCKET, Key=KEY)
                assert result["Metadata"] == {"source": "one"}

                with result["Body"] as body:
                    assert body.read(1) + body.read() == DATA

                assert store.get_cache_stats().remote_read_bytes == len(DATA)

                with store.get_object(bucket=BUCKET, key=KEY).body as body:
                    assert body.read_all(max_bytes=len(DATA)) == DATA

                assert store.head_object(bucket=BUCKET, key=KEY).version_id is None

                keys = ["a//b/%2F +?#", "a/../b", "caf\u00e9", "cafe\u0301"]

                for key in keys:
                    origin.put_object(bucket=BUCKET, key=key, body=b"raw")

                    with client.get_object(Bucket=BUCKET, Key=key)["Body"] as body:
                        assert body.read() == b"raw"

                pages = client.get_paginator("list_objects_v2").paginate(
                    Bucket=BUCKET, PaginationConfig={"PageSize": 1}
                )

                assert [
                    item["Key"] for page in pages for item in page["Contents"]
                ] == sorted([KEY, *keys])

                count = store.get_cache_stats().remote_requests

                request = {"Bucket": BUCKET, "Key": KEY}

                for operation, arguments, status in (
                    (client.get_object, {**request, "VersionId": "null"}, 501),
                    (client.get_object, {**request, "PartNumber": 1}, 501),
                    (client.get_object, {**request, "RequestPayer": "requester"}, 501),
                    (client.delete_object, {**request, "VersionId": "null"}, 501),
                    (client.get_object, {**request, "Bucket": "another-bucket"}, 403),
                    (
                        client.get_object,
                        {**request, "ExpectedBucketOwner": "999999999999"},
                        403,
                    ),
                ):
                    try:
                        operation(**arguments)
                    except ClientError as error:
                        assert (
                            error.response["ResponseMetadata"]["HTTPStatusCode"]
                            == status
                        ), error
                    else:
                        raise AssertionError(
                            "unsupported operation returned successfully"
                        )

                assert store.get_cache_stats().remote_requests == count

                name = "writes/+%2f"

                created = client.put_object(
                    Bucket=BUCKET,
                    Key=name,
                    Body=b"first",
                    IfNoneMatch="*",
                    CacheControl="max-age=123",
                )

                head = client.head_object(Bucket=BUCKET, Key=name, Range="bytes=1-3")
                assert head["ContentLength"] == 3
                assert head["ContentRange"] == "bytes 1-3/5"

                for operation in (client.get_object, client.head_object):
                    try:
                        operation(Bucket=BUCKET, Key=name, IfNoneMatch=created["ETag"])
                    except ClientError as error:
                        response = error.response["ResponseMetadata"]
                        assert response["HTTPStatusCode"] == 304
                        assert response["HTTPHeaders"]["etag"] == created["ETag"]
                        assert response["HTTPHeaders"]["cache-control"] == "max-age=123"
                    else:
                        raise AssertionError("matching If-None-Match returned success")

                store.pin_object(bucket=BUCKET, key=name)
                assert store.get_cache_stats().pinned_bytes == 5
                store.put_object(bucket=BUCKET, key=name, body=b"second")

                assert (
                    client.get_object(Bucket=BUCKET, Key=name)["Body"].read()
                    == b"second"
                )

                client.delete_object(Bucket=BUCKET, Key=name)
                store.unpin_object(bucket=BUCKET, key=name)
                assert store.get_cache_stats().pinned_bytes == 0

                upload = client.create_multipart_upload(
                    Bucket=BUCKET, Key=name, ChecksumAlgorithm="CRC32"
                )

                parts = {"Bucket": BUCKET, "Key": name, "UploadId": upload["UploadId"]}

                part = client.upload_part(
                    **parts, PartNumber=1, Body=b"part", ChecksumAlgorithm="CRC32"
                )

                assert client.list_parts(**parts)["Parts"][0]["ETag"] == part["ETag"]

                client.complete_multipart_upload(
                    **parts,
                    MultipartUpload={
                        "Parts": [
                            {
                                "PartNumber": 1,
                                "ETag": part["ETag"],
                                "ChecksumCRC32": part["ChecksumCRC32"],
                            }
                        ]
                    },
                )

                assert (
                    client.get_object(Bucket=BUCKET, Key=name)["Body"].read() == b"part"
                )

                store.delete_object(bucket=BUCKET, key=name)

                client.upload_file(str(root / "photo.jpg"), BUCKET, name)

                with client.get_object(Bucket=BUCKET, Key=name)["Body"] as body:
                    assert body.read() == DATA

                store.delete_object(bucket=BUCKET, key=name)

                origin.put_bucket_policy(
                    bucket=BUCKET,
                    document=json.dumps(
                        {
                            "Version": "2012-10-17",
                            "Statement": {
                                "Effect": "Deny",
                                "Principal": "*",
                                "Action": "s3:GetObject",
                                "Resource": f"arn:aws:s3:::{BUCKET}/{KEY}",
                            },
                        }
                    ),
                )

                local_bytes = store.get_cache_stats().local_read_bytes

                try:
                    client.get_object(Bucket=BUCKET, Key=KEY)
                except ClientError as error:
                    assert error.response["Error"]["Code"] == "AccessDenied"
                else:
                    raise AssertionError("denied origin returned cached data")
                finally:
                    origin.delete_bucket_policy(bucket=BUCKET)

                assert store.get_cache_stats().local_read_bytes == local_bytes

                try:
                    client.get_object(Bucket=BUCKET, Key="missing")
                except ClientError as error:
                    assert error.response["Error"]["Code"] == "NoSuchKey"
                else:
                    raise AssertionError("missing key returned successfully")

                try:
                    store.get_object(bucket=BUCKET, key="missing")
                except StorageError as error:
                    assert error.remote_status == 404
                    assert error.remote_code == "NoSuchKey"
                    assert error.mutation_outcome is None
                else:
                    raise AssertionError("missing key returned successfully")

                assert not sockets, sockets

                with (
                    store.listen() as listener,
                    closing(socket_client(listener)) as sdk,
                ):
                    payload = DATA[:130000]
                    digest = base64.b64encode(hashlib.sha256(payload).digest()).decode()
                    target = {"Bucket": BUCKET, "Key": "listener/+/file"}

                    written = sdk.put_object(
                        **target,
                        Body=payload,
                        ChecksumSHA256=digest,
                        Metadata={"source": "socket"},
                    )

                    assert written["ChecksumSHA256"] == digest
                    observed = origin.get_object(bucket=BUCKET, key=target["Key"])
                    assert observed.metadata == {"source": "socket"}

                    with observed.body as current:
                        assert current.read_all(max_bytes=len(payload)) == payload

                    with sdk.get_object(**target)["Body"] as current:
                        assert current.read() == payload

                    removed = store.evict_object(bucket=BUCKET, key=target["Key"])
                    assert removed.entries_removed == 1
                    assert removed.bytes_retired == len(payload)
                    assert removed.entries_skipped == 0
                    sdk.delete_object(**target, IfMatch=written["ETag"])

                assert "socket.connect" in sockets

        with S3Store.open(
            directory=root / "cache",
            bucket=BUCKET,
            region=origin.info.region,
            expected_bucket_owner=owner,
            create_if_missing=False,
        ) as reopened:
            assert reopened.info.bucket == BUCKET
            assert reopened.get_cache_stats().remote_requests == 0


def replace(root: Path) -> None:
    with Store.open(directory=root / "origin") as origin, origin.listen() as server:
        owner = origin.get_owner_info().account_id

        with open_fixture(str(root / "write-through"), BUCKET, owner, server) as writer:
            writer.put_object(
                bucket=BUCKET,
                key="process",
                body=b"replacement",
                metadata={"source": "writer"},
                checksum_algorithm="SHA256",
            )


def cross_process(root: Path) -> None:
    with Store.open(directory=root / "origin") as origin, origin.listen() as server:
        owner = origin.get_owner_info().account_id
        origin.put_object(bucket=BUCKET, key="process", body=b"before")

        with open_fixture(str(root / "write-through"), BUCKET, owner, server) as reader:
            reader.pin_object(bucket=BUCKET, key="process")

            subprocess.run(
                [sys.executable, __file__, "replace", str(root)],
                check=True,
                timeout=60,
            )

            stats = reader.get_cache_stats()
            assert stats.resident_bytes == stats.pinned_bytes == 6
            result = reader.get_object(bucket=BUCKET, key="process")

            with result.body as body:
                assert body.read_all(max_bytes=32) == b"replacement"

            assert result.metadata == {"source": "writer"}
            assert reader.get_cache_stats().validation_requests == 0
            reader.unpin_object(bucket=BUCKET, key="process")


def multipart_xml_keys(store: S3Store, client: Any) -> None:
    key = "line\tbreak\r\n"
    created = client.create_multipart_upload(Bucket=BUCKET, Key=key)
    assert created["Key"] == key
    client.abort_multipart_upload(Bucket=BUCKET, Key=key, UploadId=created["UploadId"])

    key = "east\x1fridge"

    try:
        client.create_multipart_upload(Bucket=BUCKET, Key=key)
    except ClientError as error:
        assert error.response["ResponseMetadata"]["HTTPStatusCode"] == 400
        assert error.response["Error"]["Code"] == "InvalidArgument"
    else:
        raise AssertionError("created an upload with an unrepresentable XML key")

    assert not store.list_multipart_uploads(bucket=BUCKET).uploads

    # A native upload can already exist for a key that XML cannot represent.
    key = "zero\0byte"
    upload = store.create_multipart_upload(bucket=BUCKET, key=key)
    page = client.list_multipart_uploads(
        Bucket=BUCKET, KeyMarker="a", UploadIdMarker="id+%/="
    )
    assert page["EncodingType"] == "url"
    assert page["UploadIdMarker"] == "id+%/="
    assert page["Uploads"][0]["Key"] == "zero%00byte"

    target = {"Bucket": BUCKET, "Key": key, "UploadId": upload.upload_id}
    part = client.upload_part(**target, PartNumber=1, Body=b"data")
    parts = [{"PartNumber": 1, "ETag": part["ETag"]}]

    for operation, arguments in (
        (
            client.list_multipart_uploads,
            {"Bucket": BUCKET, "UploadIdMarker": "id\0", "EncodingType": "url"},
        ),
        (client.list_parts, target),
        (
            client.complete_multipart_upload,
            {**target, "MultipartUpload": {"Parts": parts}},
        ),
    ):
        try:
            operation(**arguments)
        except ClientError as error:
            assert error.response["ResponseMetadata"]["HTTPStatusCode"] == 400
            assert error.response["Error"]["Code"] == "InvalidArgument"
        else:
            raise AssertionError("returned an unrepresentable XML value")

    assert not store.list_deliveries(key=key).items
    client.abort_multipart_upload(**target)


def local_views(root: Path) -> None:
    for offline in (False, True):
        with S3Store.open(
            directory=root / "outbox",
            region="eu-west-1",
            bucket=BUCKET,
            expected_bucket_owner="012345678901",
            write_mode="WriteBack",
            offline=offline,
            min_free_bytes=0,
        ) as store:
            assert store.info.write_mode == "WriteBack"
            assert store.info.offline == offline
            client = store.boto3_client()
            result = client.put_object(Bucket=BUCKET, Key="small", Body=b"pending")
            headers = result["ResponseMetadata"]["HTTPHeaders"]
            assert headers["x-mikrio-delivery-state"] == "Pending"
            assert ("x-mikrio-offline" in headers) == offline
            receipt = store.get_delivery(delivery_id=headers["x-mikrio-delivery-id"])
            assert receipt.key == "small"
            native = store.put_object(bucket=BUCKET, key="native", body=b"data")
            assert native.delivery_id and native.delivery_state == "Pending"

            if offline:
                multipart_xml_keys(store, client)
                client.upload_file(str(root / "photo.jpg"), BUCKET, KEY)

                assert [
                    item["Key"]
                    for item in client.list_objects_v2(Bucket=BUCKET)["Contents"]
                ] == ["native", KEY, "small"]

                with client.get_object(Bucket=BUCKET, Key=KEY)["Body"] as body:
                    assert body.read() == DATA

                try:
                    client.get_object(Bucket=BUCKET, Key="unknown")
                except ClientError as error:
                    response = error.response["ResponseMetadata"]
                    assert response["HTTPStatusCode"] == 503
                    assert response["HTTPHeaders"]["x-mikrio-offline"] == "true"
                else:
                    raise AssertionError("offline miss returned an object")

            assert store.get_cache_stats().remote_requests == 0


def produce(root: Path) -> None:
    origin = Store.open(directory=root / "origin")

    store = S3Store.open(
        directory=root / "delivery",
        region=origin.info.region,
        bucket=BUCKET,
        expected_bucket_owner=origin.get_owner_info().account_id,
        capacity_bytes=len(DATA),
        min_free_bytes=0,
    )

    receipt = store.enqueue_object(
        delivery_id="photo-42",
        bucket=BUCKET,
        key="accepted/42",
        body=DATA,
        content_length=len(DATA),
    )

    assert receipt.state == "Pending"
    assert receipt.sha256 == hashlib.sha256(DATA).hexdigest()
    assert store.get_cache_stats().remote_requests == 0
    os._exit(0)


def delivery(root: Path) -> None:
    # Die before the producer can record its reply. Replay at full capacity.
    for _ in range(2):
        subprocess.run(
            [sys.executable, __file__, "produce", str(root)], check=True, timeout=60
        )

    directory = str(root / "delivery")

    with Store.open(directory=root / "origin") as origin:
        owner = origin.get_owner_info().account_id

        # Stop the origin before the first worker can dispatch.
        with origin.listen() as server:
            identity = server.credentials.access_key_id
            disconnected = open_fixture(directory, BUCKET, owner, server)

        with disconnected:
            with disconnected.start_delivery():
                deadline = time.monotonic() + 30

                while disconnected.get_cache_stats().remote_requests == 0:
                    assert time.monotonic() < deadline
                    time.sleep(0.05)

            assert disconnected.get_cache_stats().delivery_bytes == len(DATA)

            try:
                disconnected.enqueue_object(
                    bucket=BUCKET,
                    key="accepted/43",
                    delivery_id="photo-43",
                    body=b"x",
                    content_length=1,
                )
            except StorageError as error:
                assert error.code == "CapacityExceeded"
            else:
                raise AssertionError("overcommitted protected capacity")

        with (
            origin.listen() as server,
            open_fixture(directory, BUCKET, owner, server) as worker,
        ):
            assert server.credentials.access_key_id != identity
            assert len(worker.list_deliveries().items) == 1
            assert worker.get_cache_stats().remote_requests == 0

            with worker.get_delivery_body(delivery_id="photo-42") as body:
                assert body.read_all(max_bytes=len(DATA)) == DATA

            with worker.start_delivery():
                assert worker.flush_deliveries(timeout_ms=30_000).complete

            receipt = worker.get_delivery(delivery_id="photo-42")
            assert receipt.state == "Confirmed" and receipt.attempts >= 2
            assert worker.get_cache_stats().delivery_bytes == 0

        with origin.get_object(bucket=BUCKET, key="accepted/42").body as body:
            assert body.read_all(max_bytes=len(DATA)) == DATA


def interrupted(root: Path) -> None:
    origin = Store.open(directory=root / "crash-origin")
    origin.create_bucket(bucket=BUCKET)
    origin.put_object(bucket=BUCKET, key=KEY, body=DATA)
    server = origin.listen()
    owner = origin.get_owner_info().account_id
    store = open_fixture(str(root / "crash"), BUCKET, owner, server)
    body = store.get_object(bucket=BUCKET, key=KEY).body
    assert body.read_chunk(max_bytes=1) == DATA[:1]
    assert store.get_cache_stats().reserved_bytes == len(DATA)
    os._exit(0)


def recovery(root: Path) -> None:
    subprocess.run([sys.executable, __file__, "interrupt", str(root)], check=True)
    directory = root / "crash"

    with Store.open(directory=root / "crash-origin") as origin:
        with S3Store.open(
            directory=directory,
            region=origin.info.region,
            bucket=BUCKET,
            expected_bucket_owner=origin.get_owner_info().account_id,
            create_if_missing=False,
        ) as store:
            deadline = time.monotonic() + 30

            while True:
                stats = store.get_cache_stats()
                assert stats.resident_bytes == stats.remote_requests == 0

                if stats.reserved_bytes + stats.retired_bytes == 0:
                    break

                assert time.monotonic() < deadline
                time.sleep(0.05)

            assert not any(
                path.is_file() for path in (directory / "staging").rglob("*")
            )


def compete(root: Path, key: str) -> None:
    with Store.open(directory=root / "origin") as origin, origin.listen() as server:
        owner = origin.get_owner_info().account_id

        with open_fixture(str(root / "shared"), BUCKET, owner, server) as store:
            expected = DATA if key == KEY else b"new"

            with store.get_object(bucket=BUCKET, key=key).body as body:
                assert body.read_all(max_bytes=len(DATA)) == expected

            stats = store.get_cache_stats()
            assert stats.remote_read_bytes == len(expected)
            assert stats.bypasses == 1
            assert stats.resident_bytes == 0
            assert stats.reserved_bytes == (len(DATA) if key == KEY else 0)
            assert stats.retired_bytes == (0 if key == KEY else len(DATA))


def shared_budget(root: Path) -> None:
    directory = root / "shared"

    with Store.open(directory=root / "origin") as origin:
        owner = origin.get_owner_info().account_id
        origin.put_object(bucket=BUCKET, key="replacement", body=b"new")

        with S3Store.open(
            directory=directory,
            bucket=BUCKET,
            expected_bucket_owner=owner,
            region=origin.info.region,
            capacity_bytes=len(DATA),
            min_free_bytes=0,
        ) as store:
            assert store.info.capacity_bytes == len(DATA)

        with (
            origin.listen() as server,
            open_fixture(str(directory), BUCKET, owner, server) as store,
        ):
            # First hold a fill, then a published reader. Neither charge can
            # be released by a second process trying to reserve the last bytes.
            for key in (KEY, "replacement"):
                with store.get_object(bucket=BUCKET, key=KEY).body as body:
                    assert body.read_chunk(max_bytes=1) == DATA[:1]

                    subprocess.run(
                        [sys.executable, __file__, "compete", str(root), key],
                        check=True,
                        timeout=60,
                    )

                    assert body.read_all(max_bytes=len(DATA)) == DATA[1:]

            stats = store.get_cache_stats()
            assert stats.remote_read_bytes == stats.local_read_bytes == len(DATA)


if __name__ == "__main__":
    if sys.argv[1:2] == ["interrupt"]:
        interrupted(Path(sys.argv[2]))
    elif sys.argv[1:2] == ["produce"]:
        produce(Path(sys.argv[2]))
    elif sys.argv[1:2] == ["replace"]:
        replace(Path(sys.argv[2]))
    elif sys.argv[1:2] == ["compete"]:
        compete(Path(sys.argv[2]), sys.argv[3])
    else:
        with TemporaryDirectory() as work:
            exercise(Path(work))
            local_views(Path(work))
            cross_process(Path(work))
            shared_budget(Path(work))
            delivery(Path(work))
            recovery(Path(work))
