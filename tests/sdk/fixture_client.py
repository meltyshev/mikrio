"""Build a private, origin-checked boto3 client from fixture settings."""

import os
from typing import Any
from urllib.parse import urlsplit

import boto3
import botocore
from botocore.config import Config
from botocore.session import Session


def client(
    settings: dict[str, Any],
    query: bool = False,
    attempts: list[str] | None = None,
    *,
    total: int | None = 1,
    read_timeout: float = 10,
) -> Any:
    if boto3.__version__ != botocore.__version__:
        raise ValueError("unexpected botocore version")

    endpoint = settings["endpoint"]
    origin = urlsplit(endpoint)
    credentials = settings["credentials"]

    if (
        not origin.port
        or endpoint != f"http://127.0.0.1:{origin.port}"
        or settings["region"] != "us-east-1"
        or settings["pathStyle"] is not True
        or not credentials["accessKeyId"]
        or not credentials["secretAccessKey"]
    ):
        raise ValueError("invalid connection settings")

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

    sdk = boto3.Session(botocore_session=session).client(
        "s3",
        endpoint_url=endpoint,
        region_name=settings["region"],
        aws_access_key_id=credentials["accessKeyId"],
        aws_secret_access_key=credentials["secretAccessKey"],
        config=Config(
            signature_version="s3v4",
            s3={"addressing_style": "path"},
            proxies={},
            retries={"total_max_attempts": total, "mode": "standard"}
            if total is not None
            else None,
            connect_timeout=3,
            read_timeout=read_timeout,
        ),
    )

    def add_query(request: Any, **kwargs: Any) -> None:
        request.url += "?x-id=PutObject"

    def check_request(request: Any, **kwargs: Any) -> None:
        if not request.url.startswith(f"{endpoint}/") or not request.headers.get(
            "Authorization"
        ):
            raise ValueError("unexpected signed request")

        if attempts is not None:
            suffix = "?x-id=PutObject" if query and request.method == "PUT" else ""

            if request.url != f"{endpoint}/reports/42{suffix}":
                raise ValueError("unexpected conditional write target")

            attempts.append(request.method)

    if query:
        sdk.meta.events.register("before-sign.s3.PutObject", add_query)

    sdk.meta.events.register("before-send.s3", check_request)
    return sdk
