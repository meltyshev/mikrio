"""Disposable S3 ownership through the installed wheel without optional imports."""

import http.client
import importlib.util
import json
import os
import socket
import subprocess
import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

from mikrio import Store
from mikrio.testing import S3TestError, s3_test


def scenario(name: str) -> dict[str, Any]:
    value: dict[str, Any] = json.loads(Path(f"scenarios/{name}.json").read_bytes())
    return value


def head(endpoint: str, path: str = "/photos") -> int:
    origin = urlsplit(endpoint)
    assert origin.hostname is not None
    connection = http.client.HTTPConnection(origin.hostname, origin.port, timeout=5)

    try:
        connection.request("HEAD", path)
        response = connection.getresponse()
        response.read()
        return response.status
    finally:
        connection.close()


class TestingTests(unittest.TestCase):
    def test_empty_fixture_needs_no_sdk_or_test_framework(self) -> None:
        for name in ("boto3", "botocore", "pytest"):
            self.assertIsNone(importlib.util.find_spec(name))

        with s3_test() as fixture:
            self.assertEqual(fixture.verify().rules, [])
            self.assertFalse(fixture.verify().closed)
            self.assertEqual(fixture.events().items, [])

            with self.assertRaisesRegex(ModuleNotFoundError, "boto3"):
                fixture.boto3_client()

            for attempts in (None, False, 0, -1, 1.5, "1"):
                with self.assertRaises(ValueError):
                    fixture.boto3_client(total_attempts=attempts)  # type: ignore[arg-type]

        self.assertTrue(fixture.close().closed)

        for use in (
            fixture.verify,
            fixture.boto3_client,
            lambda: fixture.arm({}),
            lambda: fixture.events(limit=0),
        ):
            with self.assertRaises(S3TestError) as closed:
                use()

            self.assertEqual(closed.exception.code, "InvalidState")
            self.assertTrue(closed.exception.closed)

    def test_independent_listeners_and_detached_settings(self) -> None:
        with (
            tempfile.TemporaryDirectory() as path,
            Store.open(directory=path) as store,
            store.listen() as listener,
            s3_test(buckets=["photos"]) as fixture,
            s3_test() as peer,
        ):
            connection = fixture.connection
            credentials = connection.credentials
            settings = fixture.client_kwargs()
            self.assertRegex(connection.endpoint, r"^http://127\.0\.0\.1:[1-9]\d*$")
            self.assertTrue(connection.path_style)
            self.assertEqual(connection.region, "us-east-1")
            self.assertNotEqual(fixture.fixture_id, peer.fixture_id)

            self.assertTrue(
                credentials.access_key_id != peer.connection.credentials.access_key_id
            )

            self.assertTrue(settings["aws_access_key_id"] == credentials.access_key_id)

            self.assertTrue(
                settings["aws_secret_access_key"] == credentials.secret_access_key
            )

            display = repr((fixture, connection, credentials, settings))

            for private in (
                credentials.access_key_id,
                credentials.secret_access_key,
                connection.endpoint,
            ):
                self.assertFalse(private in display)

            settings.clear()

            self.assertTrue(
                fixture.client_kwargs()["endpoint_url"] == connection.endpoint
            )

            self.assertEqual(head(listener.endpoint), 404)
            self.assertEqual(fixture.events().through, 0)

            for _ in range(3):
                self.assertEqual(head(connection.endpoint), 403)

            page = fixture.events(limit=1)

            self.assertEqual(
                (page.next, page.through, page.dropped, page.in_flight), (1, 3, 0, 0)
            )

            (item,) = page.items

            self.assertEqual(
                (item.seq, item.attempt, item.status, item.delivery),
                (1, 1, 403, "response"),
            )

            self.assertIsNotNone(item.request_id)
            self.assertIsNone(item.rule_id)
            self.assertEqual(fixture.events(after=1, operation=item.operation).next, 3)
            self.assertEqual(fixture.events(rule_id="unused").next, 3)

            for filters in (
                {"after": 4},
                {"key": "alone"},
                {"operation": "typo"},
                {"limit": True},
            ):
                with self.assertRaises(S3TestError) as invalid:
                    fixture.events(**filters)

                self.assertEqual(invalid.exception.code, "InvalidRequest")

            path = "/photos/key-sentinel?uploadId=upload-sentinel&X-Amz-Signature=presigned-sentinel"
            head(connection.endpoint, path)
            (record,) = fixture.events(after=3).items

            fields = {
                name: getattr(record, name)
                for name in dir(record)
                if not name.startswith("_")
            }

            for value in (
                "key-sentinel",
                "upload-sentinel",
                "presigned-sentinel",
                connection.endpoint,
                credentials.access_key_id,
                credentials.secret_access_key,
            ):
                self.assertFalse(value in repr(fields))

            with ThreadPoolExecutor(max_workers=4) as pool:
                results = list(pool.map(lambda _: fixture.close(), range(4)))

            self.assertTrue(all(result == fixture.close() for result in results))
            self.assertTrue(fixture.connection.endpoint == connection.endpoint)
            self.assertEqual(peer.events().items, [])
            self.assertEqual(head(peer.connection.endpoint), 404)
            self.assertEqual(head(listener.endpoint), 404)

    def test_eviction_and_in_flight_verification(self) -> None:
        with s3_test(buckets=["photos"]) as fixture:
            origin = urlsplit(fixture.connection.endpoint)
            assert origin.hostname and origin.port

            http_client = http.client.HTTPConnection(
                origin.hostname, origin.port, timeout=5
            )

            try:
                for _ in range(1025):
                    http_client.request("HEAD", "/photos")
                    http_client.getresponse().read()
            finally:
                http_client.close()

            with self.assertRaises(S3TestError) as gap:
                fixture.events(rule_id="unused")

            self.assertEqual(
                (gap.exception.code, gap.exception.oldest), ("TraceGap", 2)
            )

            page = fixture.events(after=1, limit=1)
            self.assertEqual((page.dropped, page.next, page.through), (1, 2, 1025))

            with socket.create_connection(
                (origin.hostname, origin.port), timeout=5
            ) as stream:
                # The interim response proves the listener is waiting on this body.
                stream.sendall(
                    b"OPTIONS /photos/key-sentinel HTTP/1.1\r\nHost: localhost\r\n"
                    b"Origin: http://localhost\r\nAccess-Control-Request-Method: GET\r\n"
                    b"Expect: 100-continue\r\nContent-Length: 1\r\n\r\n"
                )

                with stream.makefile("rb") as reader:
                    self.assertEqual(reader.read(25), b"HTTP/1.1 100 Continue\r\n\r\n")

                self.assertEqual(fixture.events(after=1025).in_flight, 1)

                with self.assertRaises(S3TestError) as busy:
                    fixture.verify()

                self.assertEqual(busy.exception.code, "Busy")
                self.assertEqual(busy.exception.in_flight, 1)
                self.assertFalse(busy.exception.closed)
                self.assertTrue(fixture.close().closed)

    def test_registration_order_limits_and_frozen_failure(self) -> None:
        rule = scenario("retry")["rules"][0]
        fixture = s3_test(rules=[rule])
        rules = None

        try:
            for index in range(127):
                fixture.arm({**rule, "id": f"rule-{index}", "times": 1.0})

            for name, code in (
                ("transient", "DuplicateRule"),
                ("extra", "InvalidScenario"),
            ):
                with self.assertRaises(S3TestError) as failure:
                    fixture.arm({**rule, "id": name})

                self.assertEqual(failure.exception.code, code)
                self.assertFalse(failure.exception.closed)

            for _ in range(2):
                with self.assertRaises(S3TestError) as failure:
                    fixture.verify()

                self.assertEqual(failure.exception.code, "UnmetRules")
                self.assertFalse(failure.exception.closed)
                rules = failure.exception.rules
                assert rules is not None

                self.assertEqual(
                    [item.id for item in rules],
                    ["transient", *(f"rule-{i}" for i in range(127))],
                )

                self.assertTrue(
                    all(
                        (item.times, item.claimed, item.applied, item.missed)
                        == (1, 0, 0, 0)
                        for item in rules
                    )
                )
        finally:
            for _ in range(2):
                with self.assertRaises(S3TestError) as final:
                    fixture.close()

                self.assertEqual(final.exception.code, "UnmetRules")
                self.assertTrue(final.exception.closed)
                self.assertEqual(final.exception.rules, rules)

    def test_scenario_rejections_and_non_json_values(self) -> None:
        root = scenario("retry")
        rule = root["rules"][0]
        cycle: list[Any] = []
        cycle.append(cycle)
        sentinel = "scenario-input-sentinel"
        shared: list[Any] = []

        for _ in range(10):
            shared = [shared] * 8

        for invalid in (
            None,
            True,
            1.0000000000000002,
            float("nan"),
            float("inf"),
            2**128,
            sentinel,
            "\ud800",
            cycle,
            shared,
            {1: "not-string"},
            object(),
        ):
            with self.assertRaises(S3TestError) as failure:
                s3_test(scenario={"schemaVersion": invalid})

            self.assertEqual(failure.exception.code, "InvalidScenario")
            self.assertTrue(failure.exception.closed)
            self.assertNotIn(sentinel, repr(failure.exception))

        class Alias(str):
            def __hash__(self) -> int:
                return super().__hash__() ^ 1

        cases: list[dict[str, Any]] = [
            {"scenario": {"schemaVersion": 0, Alias("schemaVersion"): 1}},
            {"scenario": root, "buckets": []},
            {"scenario": root, "rules": []},
            {"scenario": {**root, "unknown": None}},
            {"buckets": ["photos"] * 2},
            {"buckets": ["xn--photos"]},
            {"rules": [rule] * 129},
        ]

        for options in cases:
            with self.assertRaises(S3TestError) as failure:
                s3_test(**options)

            self.assertEqual(failure.exception.code, "InvalidScenario")

        with s3_test(scenario={"schemaVersion": 1.0}) as fixture:
            for change in (
                {"action": {"type": "delay", "ms": 0.5}},
                {"match": {**rule["match"], "key": "é" * 513}},
                {"match": {**rule["match"], "partNumber": 1}},
                {"times": True},
                {"extra": None},
                {"times": None},
            ):
                with self.assertRaises(S3TestError) as rejected:
                    fixture.arm({**rule, **change})

                self.assertEqual(rejected.exception.code, "InvalidScenario")
                self.assertFalse(rejected.exception.closed)

            self.assertEqual(fixture.verify().rules, [])

    def test_application_exception_preserves_verification_and_cleanup(self) -> None:
        primary = KeyboardInterrupt("application")

        with self.assertRaises(KeyboardInterrupt) as raised:
            with s3_test():
                raise primary

        self.assertIs(raised.exception, primary)

        for name in ("retry", "multipart", "lost-write"):
            with self.assertRaises(ValueError) as caught:
                with s3_test(scenario=scenario(name)):
                    raise ValueError("application")

            failure = caught.exception.__context__
            assert isinstance(failure, S3TestError)
            self.assertEqual(failure.code, "UnmetRules")
            self.assertTrue(failure.closed)

    def test_interrupt_during_acquisition_preserves_unconfirmed_cleanup(self) -> None:
        self.run_child("""
import _thread
import os
import threading
import time
from pathlib import Path

from mikrio.testing import S3TestError, s3_test

root = Path(os.environ["TMPDIR"])


def interrupt():
    while not (directory := next(root.iterdir(), None)):
        time.sleep(0.001)

    (directory / "preserve").touch()
    _thread.interrupt_main()


thread = threading.Thread(target=interrupt, daemon=True)
thread.start()

try:
    fixture = s3_test(buckets=["photos", "reports"])
except KeyboardInterrupt as signal:
    failure = signal.__context__
    assert isinstance(failure, S3TestError)
    assert failure.code == "CleanupFailed" and not failure.closed
    (directory,) = root.iterdir()
    (directory / "preserve").unlink()
    assert failure.cleanup.close().closed
else:
    fixture.close()
    raise AssertionError("startup interruption disappeared")

thread.join()
""")

    def test_interrupt_during_shutdown_preserves_final_verification(self) -> None:
        self.run_child("""
import _thread
import sys
import threading

from mikrio.testing import S3TestError, s3_test

fixture = s3_test(
    rules=[
        {
            "id": "unused",
            "match": {"operation": "PutObject", "bucket": "photos"},
            "action": {"type": "loseResponse"},
        }
    ]
)

start = threading.Event()
ready = threading.Event()


def interrupt():
    ready.set()
    start.wait()
    _thread.interrupt_main()


thread = threading.Thread(target=interrupt)
thread.start()
ready.wait()
# Let the waiting thread acquire the GIL when native close detaches.
sys.setswitchinterval(60)

try:
    start.set()
    fixture.close()
except KeyboardInterrupt as signal:
    failure = signal.__context__
    assert isinstance(failure, S3TestError)
    assert failure.code == "UnmetRules" and failure.closed

thread.join()

try:
    fixture.boto3_client()
except S3TestError as error:
    assert error.code == "InvalidState" and error.closed
else:
    raise AssertionError("closed fixture created a client")

try:
    fixture.close()
except S3TestError as final:
    assert final.code == "UnmetRules" and final.closed
    assert final.rules == failure.rules
else:
    raise AssertionError("verification disappeared")
""")

    def test_failed_removal_retains_retry_handle_and_verification(self) -> None:
        self.run_child("""
import os
from pathlib import Path

from mikrio.testing import S3TestError, s3_test

root = Path(os.environ["TMPDIR"])

try:
    with s3_test(
        scenario={
            "schemaVersion": 1,
            "rules": [
                {
                    "id": "unused",
                    "match": {"operation": "PutObject", "bucket": "photos"},
                    "action": {"type": "loseResponse"},
                }
            ],
        }
    ) as fixture:
        (directory,) = root.iterdir()
        marker = directory / "private-path-sentinel"
        marker.touch()
        raise LookupError("application")
except LookupError as primary:
    failure = primary.__context__
    assert isinstance(failure, S3TestError)
    assert failure.code == "CleanupFailed" and not failure.closed
    assert failure.verification_error == "UnmetRules"
    assert failure.rules[0].claimed == 0
    assert str(directory) not in repr(failure)
    assert marker.exists()
    marker.unlink()

    for _ in range(2):
        try:
            failure.cleanup.close()
        except S3TestError as final:
            assert final.code == "UnmetRules" and final.closed
            assert final.rules == failure.rules
        else:
            raise AssertionError("verification disappeared")

    try:
        fixture.boto3_client()
    except S3TestError as error:
        assert error.code == "InvalidState" and error.closed
    else:
        raise AssertionError("disposed fixture created a client")
else:
    raise AssertionError("application exception disappeared")
""")

    def run_child(self, script: str) -> None:
        with tempfile.TemporaryDirectory() as root:
            subprocess.run(
                [sys.executable, "-I", "-c", script],
                env=dict(os.environ, TMPDIR=root, TMP=root, TEMP=root),
                timeout=60,
                check=True,
            )

            self.assertFalse(list(Path(root).iterdir()))
