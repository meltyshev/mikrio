"""Installed Python fixture with the locked SDK, independent of the CLI."""

import contextlib
import json
import os
import platform
import subprocess
import sys
import tempfile
import threading
import unittest
from concurrent.futures import ThreadPoolExecutor
from functools import partial
from pathlib import Path
from typing import Any
from unittest.mock import Mock, patch

import boto3
import botocore
from botocore.config import Config
from botocore.exceptions import ClientError
from conditional_write import Readback, check_conflict, create
from mikrio import S3Store
from mikrio.testing import S3TestError, s3_test
from observations import EXPECTED, compare, observe
from scenario import exercise, multipart


def read_scenario(name: str) -> dict[str, Any]:
    value: dict[str, Any] = json.loads(Path(f"scenarios/{name}.json").read_bytes())
    return value


class EmbeddedTests(unittest.TestCase):
    def test_s3_client_rejects_a_foreign_bucket_before_origin_dispatch(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            with S3Store.open(
                directory=directory,
                bucket="field-photos",
                region="eu-west-1",
                expected_bucket_owner="012345678901",
            ) as store:
                client = store.boto3_client()
                self.assertTrue(client.meta.endpoint_url.endswith(".invalid"))

                with self.assertRaises(ClientError) as failure:
                    client.get_object(Bucket="another-bucket", Key="originals/4217.jpg")

                self.assertEqual(
                    failure.exception.response["Error"]["Code"], "AccessDenied"
                )

                self.assertEqual(store.get_cache_stats().remote_requests, 0)

    def test_shared_scenarios(self) -> None:
        self.assertEqual(boto3.__version__, botocore.__version__)

        for name in EXPECTED:
            with self.subTest(scenario=name):
                observe(
                    "python",
                    "embedded",
                    name,
                    boto3.__version__,
                    platform.python_version(),
                    partial(self.check_scenario, name),
                )

    def check_scenario(self, name: str) -> int:
        scenario = read_scenario(name)

        with s3_test(scenario=scenario) as fixture:
            exercise(
                name,
                fixture.boto3_client(total_attempts=1),
                fixture.boto3_client(total_attempts=1),
            )

            fields = {
                "seq": "seq",
                "attempt": "attempt",
                "requestId": "request_id",
                "operation": "operation",
                "status": "status",
                "errorCode": "error_code",
                "partNumber": "part_number",
                "delivery": "delivery",
                "ruleId": "rule_id",
                "outcome": "outcome",
                "effect": "effect",
                "delayMs": "delay_ms",
                "durationMs": "duration_ms",
            }

            page = fixture.events()

            events = [
                {key: getattr(event, field) for key, field in fields.items()}
                for event in page.items
            ]

            rules = [
                {
                    key: getattr(rule, key)
                    for key in ("id", "times", "claimed", "applied", "missed")
                }
                for rule in fixture.verify().rules
            ]

            snapshot = {
                "items": events,
                "next": page.next,
                "through": page.through,
                "dropped": page.dropped,
                "inFlight": page.in_flight,
            }

            return compare(name, snapshot, rules, scenario)

    def test_sdk_only_conflict(self) -> None:
        with s3_test(buckets=["reports"]) as fixture:
            client = fixture.boto3_client(total_attempts=1)

            self.assertEqual(
                check_conflict(client, "reports", "embedded/conflict"), "conflict"
            )

    def test_explicit_and_automatic_retry_budgets(self) -> None:
        target = {"Bucket": "photos", "Key": "cover.jpg"}
        scenario = read_scenario("retry")

        with s3_test(scenario=scenario) as fixture:
            client = fixture.boto3_client(total_attempts=1)
            self.assertEqual(client.meta.config.signature_version, "s3v4")
            self.assertEqual(client.meta.config.s3["addressing_style"], "path")
            self.assertEqual(client.meta.config.retries["total_max_attempts"], 1)

            with self.assertRaises(S3TestError) as unmet:
                fixture.verify()

            self.assertEqual(unmet.exception.code, "UnmetRules")

            with self.assertRaises(ClientError) as rejected:
                client.put_object(
                    **target,
                    Body=b"body-sentinel",
                    Metadata={"note": "metadata-sentinel"},
                )

            self.assertEqual(rejected.exception.response["Error"]["Code"], "SlowDown")
            metadata = rejected.exception.response["ResponseMetadata"]
            self.assertEqual(metadata["HTTPStatusCode"], 503)
            self.assertEqual(metadata["RetryAttempts"], 0)

            with self.assertRaises(ClientError) as missing:
                client.head_object(**target)

            self.assertEqual(
                missing.exception.response["ResponseMetadata"]["HTTPStatusCode"], 404
            )

            client.put_object(**target, Body=b"retry")

            with contextlib.closing(client.get_object(**target)["Body"]) as body:
                self.assertEqual(body.read(), b"retry")

            page = fixture.events(
                operation="PutObject", bucket="photos", key="cover.jpg", limit=1
            )

            (first,) = page.items
            self.assertEqual(first.request_id, metadata["RequestId"])

            fields = [
                getattr(first, name) for name in dir(first) if not name.startswith("_")
            ]

            for private in ("body-sentinel", "metadata-sentinel", "cover.jpg"):
                self.assertFalse(private in repr(fields))

            self.assertEqual(
                (first.status, first.error_code, first.effect, first.outcome),
                (503, "SlowDown", "applied", "NotCommitted"),
            )

            rest = fixture.events(operation="PutObject", after=page.next)
            self.assertEqual(rest.next, rest.through)
            self.assertEqual([item.status for item in rest.items], [200])
            self.assertEqual(fixture.verify().rules[0].applied, 1)
            fixture.arm({**scenario["rules"][0], "id": "automatic"})
            sdk = fixture.boto3_client(total_attempts=2)
            result = sdk.put_object(**target, Body=b"automatic")
            self.assertEqual(result["ResponseMetadata"]["RetryAttempts"], 1)

            self.assertEqual(
                [event.status for event in fixture.events(operation="PutObject").items],
                [503, 200, 503, 200],
            )

        self.assertEqual([rule.applied for rule in fixture.close().rules], [1, 1])

    def test_reconcile_the_same_conflict_after_loss_or_a_competing_write(self) -> None:
        for conflict in (False, True):
            scenario = read_scenario("lost-write")

            if conflict:
                del scenario["rules"]

            with s3_test(scenario=scenario) as fixture:
                writer = fixture.boto3_client(total_attempts=1)
                reader = fixture.boto3_client(total_attempts=1)
                first = Readback("A", b"first writer")
                peer = Readback("B", b"competing writer")

                if conflict:
                    self.assertTrue(create(reader, reader, "reports", "42", peer)[0])

                ours, lost, stored = create(writer, reader, "reports", "42", first)
                self.assertEqual((ours, lost), (not conflict, not conflict))
                self.assertEqual(stored, peer if conflict else first)
                put, retry = fixture.events(operation="PutObject").items
                self.assertEqual((put.status, put.outcome), (200, "Committed"))
                self.assertEqual(put.delivery, "response" if conflict else "suppressed")

                self.assertEqual(
                    (retry.status, retry.error_code, retry.outcome),
                    (412, "PreconditionFailed", "NotCommitted"),
                )

    def test_multipart_delays_rejections_and_suppressed_success(self) -> None:
        with s3_test(scenario=read_scenario("multipart")) as fixture:
            upload_id = multipart(fixture.boto3_client(total_attempts=1))

            page = fixture.events(
                operation="UploadPart", bucket="photos", key="video.mp4"
            )

            (delayed,) = fixture.events(rule_id="pause-first").items
            self.assertEqual(delayed.part_number, 1)
            assert delayed.delay_ms is not None
            self.assertGreaterEqual(delayed.delay_ms, 250)
            self.assertGreaterEqual(delayed.duration_ms, delayed.delay_ms)

            self.assertEqual(
                [event.status for event in page.items if event.part_number == 3],
                [503, 503, 200],
            )

            complete, replay = fixture.events(operation="CompleteMultipartUpload").items

            self.assertEqual(
                (complete.status, complete.delivery, complete.outcome),
                (200, "suppressed", "Committed"),
            )

            self.assertEqual((replay.status, replay.error_code), (404, "NoSuchUpload"))
            self.assertFalse(upload_id in repr((page, complete, fixture.verify())))

            self.assertEqual(
                [rule.applied for rule in fixture.verify().rules], [1, 2, 1]
            )

    def test_client_ownership_and_default_retry_settings(self) -> None:
        with s3_test() as fixture:
            owned = fixture.boto3_client()
            other = fixture.boto3_client()

            caller = boto3.Session().client(
                "s3", **fixture.client_kwargs(), config=Config(proxies={})
            )

            self.addCleanup(caller.close)
            self.assertEqual(owned.meta.config.retries, caller.meta.config.retries)
            self.assertEqual(caller.list_buckets()["Buckets"], [])

            with (
                patch.object(owned, "close", wraps=owned.close) as first,
                patch.object(other, "close", wraps=other.close) as second,
                patch.object(caller, "close", wraps=caller.close) as external,
            ):
                fixture.close()
                fixture.close()
                first.assert_called_once_with()
                second.assert_called_once_with()
                external.assert_not_called()

    def test_client_failure_does_not_skip_other_clients_or_verification(self) -> None:
        closing = threading.Event()
        release = threading.Event()

        def fail() -> None:
            closing.set()
            self.assertTrue(release.wait(5))
            raise RuntimeError("owned client failed")

        fixture = s3_test(scenario=read_scenario("retry"))
        first = fixture.boto3_client()
        second = fixture.boto3_client()
        first.close = Mock(side_effect=fail)
        second.close = Mock(wraps=second.close)

        with ThreadPoolExecutor(max_workers=2) as pool:
            original = pool.submit(fixture.close)

            try:
                self.assertTrue(closing.wait(5))
                joined = pool.submit(fixture.close)

                with self.assertRaises(S3TestError) as rejected:
                    fixture.verify()

                self.assertEqual(rejected.exception.code, "InvalidState")
                self.assertFalse(rejected.exception.closed)
            finally:
                release.set()

            for attempt in (original, joined):
                with self.assertRaises(ExceptionGroup) as raised:
                    attempt.result(timeout=30)

                client_error, verification = raised.exception.exceptions
                self.assertIsInstance(client_error, RuntimeError)
                assert isinstance(verification, S3TestError)
                self.assertTrue(verification.closed)
                self.assertEqual(verification.code, "UnmetRules")

        first.close.assert_called_once_with()
        second.close.assert_called_once_with()

    def test_private_session_ignores_profiles_files_metadata_and_proxies(self) -> None:
        script = """
import os
import sys

from mikrio.testing import s3_test

assert "boto3" not in sys.modules and "botocore" not in sys.modules
before = dict(os.environ)

with s3_test() as fixture:
    import boto3

    assert boto3.DEFAULT_SESSION is None
    client = fixture.boto3_client()
    assert client.list_buckets()["Buckets"] == []
    assert boto3.DEFAULT_SESSION is None

assert before == dict(os.environ)
"""

        with tempfile.TemporaryDirectory() as root:
            poison = Path(root) / "config"
            poison.write_text("invalid-profile-sentinel", encoding="ascii")

            env = dict(
                os.environ,
                AWS_PROFILE="missing",
                AWS_DEFAULT_PROFILE="missing",
                AWS_ACCESS_KEY_ID="access-sentinel",
                AWS_SECRET_ACCESS_KEY="secret-sentinel",
                AWS_CONFIG_FILE=str(poison),
                AWS_SHARED_CREDENTIALS_FILE=str(poison),
                AWS_EC2_METADATA_DISABLED="false",
                AWS_EC2_METADATA_SERVICE_ENDPOINT="http://127.0.0.1:1",
                AWS_ENDPOINT_URL="http://127.0.0.1:1",
                AWS_MAX_ATTEMPTS="invalid",
                HTTP_PROXY="http://127.0.0.1:1",
                NO_PROXY="",
            )

            child = subprocess.run(
                [sys.executable, "-I", "-c", script],
                env=env,
                capture_output=True,
                timeout=60,
            )

            self.assertEqual(child.returncode, 0)
            self.assertEqual(child.stdout + child.stderr, b"")
