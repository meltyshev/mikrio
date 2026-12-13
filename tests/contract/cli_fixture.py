"""Signed request from a child of the extracted CLI, using only the stdlib."""

import os
import socket
from http.client import HTTPResponse
from urllib.parse import urlsplit

from http_sigv4 import request


def main() -> None:
    env = os.environ
    endpoint = env["MIKRIO_S3_ENDPOINT"]
    port = urlsplit(endpoint).port

    if not port or endpoint != f"http://127.0.0.1:{port}":
        raise ValueError("unexpected fixture endpoint")

    if env["MIKRIO_S3_PATH_STYLE"] != "true" or env["MIKRIO_S3_REGION"] != "us-east-1":
        raise ValueError("unexpected fixture settings")

    put = request(
        "PUT",
        "/photos/cover.jpg",
        "header",
        env["MIKRIO_S3_ACCESS_KEY_ID"],
        env["MIKRIO_S3_SECRET_ACCESS_KEY"],
        env["MIKRIO_S3_REGION"],
        "s3",
        b"installed",
    )

    for expected in (503, 200):
        with socket.create_connection(("127.0.0.1", port), timeout=10) as connection:
            connection.sendall(put)

            with HTTPResponse(connection) as response:
                response.begin()
                body = response.read()

                if response.status != expected or (
                    expected == 503 and b"<Code>SlowDown</Code>" not in body
                ):
                    raise ValueError("unexpected fixture response")


if __name__ == "__main__":
    try:
        main()
    except Exception:
        raise SystemExit(1) from None
