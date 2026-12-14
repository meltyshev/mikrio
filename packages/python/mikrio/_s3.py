"""Client-local boto3 construction and signed, in-process response delivery."""

from __future__ import annotations

import os
from collections.abc import Iterator
from importlib.util import find_spec
from typing import Any


def create_client(settings: dict[str, str], total_attempts: int | None) -> Any:
    import boto3
    from botocore.config import Config
    from botocore.session import Session

    # Keep SDK defaults, excluding environment and shared profile providers.
    # This must happen before boto3 first asks the session for its data loader.
    session = Session(
        session_vars={
            name: (None, None, default, convert)
            for name, (_, _, default, convert) in Session.SESSION_VARIABLES.items()
        }
    )

    session.set_config_variable("config_file", os.devnull)
    session.set_config_variable("credentials_file", os.devnull)
    session.get_component("config_store").set_config_variable("s3", {})
    session.get_component("config_store").set_config_variable("proxies_config", {})
    options: dict[str, Any] = {}

    if total_attempts is not None:
        options["retries"] = {"mode": "standard", "total_max_attempts": total_attempts}

    config = Config(
        signature_version="s3v4",
        s3={"addressing_style": "path"},
        proxies={},
        **options,
    )

    return boto3.Session(botocore_session=session).client(
        "s3", config=config, **settings
    )


class _Response:
    def __init__(self, body: Any) -> None:
        self._body = body
        self._position = 0

    def close(self) -> None:
        self._body.close()

    def tell(self) -> int:
        return self._position

    def read(self, amt: int | None = None) -> bytes:
        if amt is not None and amt < 0:
            amt = None

        chunks = []

        while amt is None or amt:
            limit = 65536 if amt is None else min(amt, 65536)
            chunk = self._body.read_chunk(max_bytes=limit)

            if not chunk:
                break

            self._position += len(chunk)
            chunks.append(chunk)

            if amt is not None:
                amt -= len(chunk)

        return b"".join(chunks)

    def readinto(self, buffer: bytearray) -> int:
        data = self.read(len(buffer))
        buffer[: len(data)] = data
        return len(data)

    def stream(self, amt: int = 1024, decode_content: bool = False) -> Iterator[bytes]:
        while chunk := self.read(amt):
            yield chunk


def embedded_client(
    transport: Any, endpoint: str, region: str, access_key: str, secret: str
) -> Any:
    from botocore.awsrequest import AWSResponse

    if find_spec("awscrt") is not None:
        raise RuntimeError("embedded S3 requires classic boto3 without awscrt")

    def send(request: Any, **kwargs: Any) -> Any:
        headers = [
            (key, value.decode("utf-8") if isinstance(value, bytes) else value)
            for key, value in request.headers.items()
        ]

        if request.method in ("GET", "HEAD") and request.body not in (None, b"", ""):
            raise ValueError("embedded S3 only supports bodyless reads")

        status, response_headers, body = transport.send(
            request.method,
            request.url,
            headers,
            request.body if request.body is not None else b"",
        )

        return AWSResponse(request.url, status, dict(response_headers), _Response(body))

    sdk = create_client(
        {
            "endpoint_url": endpoint,
            "region_name": region,
            "aws_access_key_id": access_key,
            "aws_secret_access_key": secret,
        },
        1,
    )

    sdk.meta.events.register_first("before-send.s3", send)
    return sdk
