"""Signed requests against two independently owned Rust test fixtures."""

import contextlib
import os
import unittest
from pathlib import Path
from typing import Any

from botocore.exceptions import ClientError
from fixture_client import client


def settings() -> tuple[dict[str, Any], dict[str, Any]]:
    session = Path(os.environ["mikrio_fixture_session"])
    lines = session.read_text(encoding="utf-8").splitlines()

    if len(lines) != 10:
        raise ValueError("invalid fixture session")

    def snapshot(fields: list[str]) -> dict[str, Any]:
        endpoint, region, path_style, key, secret = fields

        return {
            "endpoint": endpoint,
            "region": region,
            "pathStyle": path_style == "true",
            "credentials": {"accessKeyId": key, "secretAccessKey": secret},
        }

    return snapshot(lines[:5]), snapshot(lines[5:])


class FixtureTests(unittest.TestCase):
    def client(self, options: dict[str, Any]) -> Any:
        sdk = client(options)
        self.addCleanup(sdk.close)
        return sdk

    def check_bytes(self, client: Any, expected: bytes) -> None:
        response = client.get_object(Bucket="photos", Key="42")

        with contextlib.closing(response["Body"]) as body:
            self.assertEqual(body.read(), expected)


class IsolationTests(FixtureTests):
    def test_same_object_name_and_cross_signed_head(self) -> None:
        first, second = settings()
        self.assertNotEqual(first["endpoint"], second["endpoint"])
        derived = first.copy()
        derived["endpoint"] = second["endpoint"]
        left = self.client(first)
        right = self.client(second)
        left.put_object(Bucket="photos", Key="42", Body=b"first")
        right.put_object(Bucket="photos", Key="42", Body=b"second")
        self.check_bytes(left, b"first")
        self.check_bytes(right, b"second")

        for options in [derived, dict(second, endpoint=first["endpoint"])]:
            client = self.client(options)

            with self.assertRaises(ClientError) as denied:
                client.head_object(Bucket="photos", Key="42")

            status = denied.exception.response["ResponseMetadata"]["HTTPStatusCode"]
            self.assertEqual(status, 403)


class SurvivorTests(FixtureTests):
    def test_second_listener_after_first_closes(self) -> None:
        _, second = settings()
        self.check_bytes(self.client(second), b"second")
