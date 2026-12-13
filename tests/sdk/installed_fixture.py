"""Platform smoke checks against an installed wheel with only the standard library."""

import json
import os
import platform
import socket
import time
from http.client import HTTPResponse
from importlib.metadata import version
from pathlib import Path
from urllib.parse import urlsplit

from http_sigv4 import request
from mikrio.testing import S3Connection, s3_test


def exchange(
    owner: S3Connection, endpoint: str, method: str, path: str, payload: bytes = b""
) -> tuple[int, bytes]:
    port = urlsplit(endpoint).port
    assert port and endpoint == f"http://127.0.0.1:{port}"
    assert owner.path_style and owner.region == "us-east-1"
    credentials = owner.credentials

    signed = request(
        method,
        path,
        "header",
        credentials.access_key_id,
        credentials.secret_access_key,
        owner.region,
        "s3",
        payload,
    )

    with socket.create_connection(("127.0.0.1", port), timeout=5) as connection:
        connection.sendall(signed)

        with HTTPResponse(connection, method=method) as response:
            response.begin()
            return response.status, response.read()


def main() -> None:
    installed = version("mikrio")
    assert installed == os.environ["MIKRIO_PREVIEW_VERSION"]
    rows = []

    def passed(case: str, started: float, actual: int, expected: int) -> None:
        assert actual == expected

        rows.append(
            dict(
                case=case,
                fixture=installed,
                platform=platform.system(),
                arch=platform.machine(),
                runtime=platform.python_version(),
                client="stdlib",
                entry="installed-wheel",
                suite="platform",
                transport="http",
                expected=expected,
                actual=actual,
                duration_ms=round((time.monotonic() - started) * 1000),
                result="pass",
            )
        )

    start = time.monotonic()

    with s3_test() as empty:
        connection = empty.connection
        assert exchange(connection, connection.endpoint, "GET", "/")[0] == 200
        settings = empty.client_kwargs()
        credentials = connection.credentials
        assert settings["endpoint_url"] == connection.endpoint
        assert settings["aws_access_key_id"] == credentials.access_key_id
        assert settings["aws_secret_access_key"] == credentials.secret_access_key
        passed("A01", start, len(empty.events().items), 1)

    start = time.monotonic()

    with s3_test(buckets=["photos"]) as one, s3_test(buckets=["photos"]) as two:
        first, second = one.connection, two.connection
        assert first.credentials.access_key_id != second.credentials.access_key_id
        path = "/photos/shared"

        for owner, value in ((first, b"one"), (second, b"two")):
            assert exchange(owner, owner.endpoint, "PUT", path, value)[0] == 200
            assert exchange(owner, owner.endpoint, "GET", path) == (200, value)

        assert exchange(first, second.endpoint, "HEAD", path)[0] == 403
        page = two.events()
        passed("A02", start, len(one.events().items) + len(page.items), 5)

        start = time.monotonic()
        assert one.close().closed and one.close().closed
        assert exchange(second, second.endpoint, "GET", path) == (200, b"two")
        passed("A15", start, len(two.events(after=page.through).items), 1)

    start = time.monotonic()

    with s3_test() as fresh:
        assert not fresh.events().items
        assert exchange(first, fresh.connection.endpoint, "GET", "/")[0] == 403
        passed("A16", start, len(fresh.events().items), 1)

    assert [row["case"] for row in rows] == ["A01", "A02", "A15", "A16"]

    with Path(os.environ["MIKRIO_PLATFORM_RESULTS"]).open(
        "x", encoding="ascii"
    ) as output:
        json.dump(rows, output)


if __name__ == "__main__":
    main()
