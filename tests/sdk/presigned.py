"""Exercise SDK-generated signatures through the supplied fixture origin."""

import contextlib
import http.client
import time
from collections.abc import Iterator
from typing import Any
from urllib.parse import parse_qs, urlsplit


@contextlib.contextmanager
def response(
    endpoint: str, signed: dict[str, Any], method: str, body: bytes | None = None
) -> Iterator[http.client.HTTPResponse]:
    target = urlsplit(signed["url"])
    origin = urlsplit(endpoint)

    if (
        not origin.port
        or endpoint != f"http://127.0.0.1:{origin.port}"
        or (target.scheme, target.netloc) != (origin.scheme, origin.netloc)
    ):
        raise ValueError("unexpected presigned request origin")

    connection = http.client.HTTPConnection("127.0.0.1", origin.port, timeout=5)

    try:
        connection.request(
            method,
            target.path + "?" + target.query,
            body=body,
            headers=signed["headers"],
        )

        with connection.getresponse() as result:
            yield result
    finally:
        connection.close()


def reject_mutations(endpoint: str, signed: dict[str, Any]) -> None:
    url = signed["url"]
    params = parse_qs(urlsplit(url).query)
    signature = params["X-Amz-Signature"][0]
    assert "x-amz-meta-write-id" in params["X-Amz-SignedHeaders"][0].split(";")
    changed = ("1" if signature[0] == "0" else "0") + signature[1:]

    for request in (
        {**signed, "url": url.replace("/photos/signed?", "/photos/changed?")},
        {**signed, "url": url.replace(signature, changed)},
        {
            **signed,
            "headers": {**signed["headers"], "x-amz-meta-write-id": "different"},
        },
    ):
        with response(endpoint, request, "PUT", b"changed") as result:
            assert result.status == 403
            result.read()


def accepted(endpoint: str, signed: dict[str, Any]) -> None:
    with response(endpoint, signed["put"], "PUT", b"signed") as put:
        assert put.status == 200
        put.read()

    with response(endpoint, signed["get"], "GET") as get:
        assert get.status == 200 and get.read() == b"signed"


def expires(endpoint: str, signed: dict[str, Any]) -> None:
    with response(endpoint, signed, "GET") as get:
        assert get.status == 200 and get.read(1) == b"s"
        time.sleep(3)
        assert get.read() == b"igned"

    with response(endpoint, signed, "GET") as late:
        assert late.status == 403
        late.read()
