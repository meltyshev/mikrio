"""A lost conditional PUT and a competing writer produce the same 412."""

import contextlib
import json
import os
import subprocess
import tempfile
import threading
import unittest
from collections.abc import Callable
from pathlib import Path
from typing import Any

from conditional_write import Readback, check_conflict, create, owns_write
from fixture_client import client

SCENARIO = Path(__file__).resolve().parents[2] / "examples/scenarios/lost-write.json"

FIRST = Readback("A", b"first writer")
PEER = Readback("B", b"competing writer")


def accept_any_conflict(expected: Readback, stored: Readback) -> bool:
    return True


class ControllerTests(unittest.TestCase):
    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory(prefix="mikrio-stdio-")
        self.addCleanup(directory.cleanup)
        root = Path(directory.name).resolve()
        self.fixtures = root / "fixtures"
        self.fixtures.mkdir(mode=0o700)

        env = dict(
            os.environ,
            TMPDIR=str(self.fixtures),
            TEMP=str(self.fixtures),
            TMP=str(self.fixtures),
        )

        self.sequence = 0
        self.diagnostic = False

        self.child = subprocess.Popen(
            [env["MIKRIO_CLI_TEST_BINARY"], "test", "stdio"],
            cwd=root,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

        self.addCleanup(self.finish)
        self.watchdog = threading.Timer(60, self.child.kill)
        self.watchdog.start()
        self.reader = threading.Thread(target=self.drain)
        self.reader.start()

    def drain(self) -> None:
        assert self.child.stderr is not None

        while self.child.stderr.read(4096):
            self.diagnostic = True

    def finish(self) -> None:
        with self.child:
            assert self.child.stdin is not None

            with contextlib.suppress(BrokenPipeError):
                self.child.stdin.close()

            status = self.child.wait()
            self.watchdog.cancel()
            self.watchdog.join()
            self.reader.join()
            self.assertEqual(status, 0)
            self.assertFalse(self.diagnostic)
            self.assertFalse(any(self.fixtures.iterdir()))
            assert self.child.stdout is not None
            self.assertFalse(self.child.stdout.read(1))

    def command(self, op: str, **args: Any) -> dict[str, Any]:
        self.sequence += 1
        request = {"schemaVersion": 1, "id": self.sequence, "op": op, "args": args}
        assert self.child.stdin is not None
        assert self.child.stdout is not None
        self.child.stdin.write(json.dumps(request).encode() + b"\n")
        self.child.stdin.flush()
        line = self.child.stdout.readline(512 * 1024)
        self.assertTrue(line.endswith(b"\n"))
        reply = json.loads(line)
        self.assertTrue(reply["schemaVersion"] == 1 and reply["id"] == self.sequence)
        self.assertTrue("error" not in reply and isinstance(reply["result"], dict))
        result: dict[str, Any] = reply["result"]
        return result


class ConditionalWriteTests(ControllerTests):
    def test_transport_refuses_cross_origin_before_sending(self) -> None:
        settings = self.command("open", scenario={"schemaVersion": 1})

        for endpoint in (
            "",
            "http://127.0.0.1:0",
            "http://localhost:80",
            "http://127.0.0.1:80/extra",
        ):
            with self.assertRaises(ValueError):
                client({**settings, "endpoint": endpoint})

        def redirect(request: Any, **kwargs: Any) -> None:
            request.url = "http://127.0.0.1:1/unexpected"

        with contextlib.closing(client(settings)) as sdk:
            sdk.meta.events.register("before-sign.s3", redirect)

            with self.assertRaisesRegex(ValueError, "unexpected signed request"):
                sdk.list_buckets()

        self.assertFalse(self.command("events")["items"])
        self.assertTrue(self.command("close")["closed"])

    def test_sdk_only_conflict(self) -> None:
        settings = self.command(
            "open", scenario={"schemaVersion": 1, "buckets": ["reports"]}
        )

        with contextlib.closing(client(settings)) as sdk:
            self.assertEqual(
                check_conflict(sdk, "reports", "pipe/conflict"), "conflict"
            )

        self.assertTrue(self.command("close") == {"closed": True, "rules": []})

    def exercise(
        self,
        *,
        competing: bool = False,
        query: bool = False,
        reconcile: Callable[[Readback, Readback], bool] = owns_write,
    ) -> None:
        scenario = json.loads(SCENARIO.read_bytes())

        if competing:
            del scenario["rules"]

        try:
            settings = self.command("open", scenario=scenario)
            self.assertTrue(settings["fixtureId"])

            self.assertTrue(
                settings["capabilities"] == ["events", "fail", "delay", "loseResponse"]
            )

            self.assertEqual(len(list(self.fixtures.iterdir())), 1)

            self.assertTrue(
                self.command("events")
                == {
                    "items": [],
                    "through": 0,
                    "next": 0,
                    "dropped": 0,
                    "inFlight": 0,
                }
            )

            attempts: list[str] = []

            with contextlib.ExitStack() as stack:
                writer = client(settings, query, attempts)
                stack.callback(writer.close)
                reader = client(settings, False, attempts)
                stack.callback(reader.close)

                if competing:
                    reader.put_object(
                        Bucket="reports",
                        Key="42",
                        Body=PEER.body,
                        Metadata={"write-id": PEER.write_id},
                    )

                success, lost, stored = create(
                    writer, reader, "reports", "42", FIRST, reconcile
                )

            self.assertTrue(attempts == ["PUT", "PUT", "HEAD", "GET"])
            self.assertEqual(lost, not competing)
            self.assertTrue(stored == (PEER if competing else FIRST))
            self.check_events(competing)

            rules = (
                []
                if competing
                else [
                    {"id": "lost", "times": 1, "claimed": 1, "applied": 1, "missed": 0}
                ]
            )

            self.assertTrue(self.command("verify") == {"rules": rules})
            self.assertTrue(self.command("close") == {"rules": rules, "closed": True})
        except Exception:
            # SDK errors and controller replies may contain the private handshake.
            raise AssertionError(
                f"conditional write probe failed at command {self.sequence}"
            ) from None

        self.assertEqual(success, not competing, "incorrect reconciliation verdict")

    def check_events(self, competing: bool) -> None:
        page = self.command("events", operation="PutObject", bucket="reports", key="42")
        self.assertTrue(page["next"] == page["through"] == 4)
        self.assertTrue(page["inFlight"] == page["dropped"] == 0)
        first, retry = page["items"]
        self.assertTrue(first["requestId"] != retry["requestId"])

        for item in (first, retry):
            self.assertTrue(len(item.pop("requestId")) == 32)
            self.assertTrue(item.pop("durationMs") >= 0)

        expected = {
            "seq": 1,
            "attempt": 1,
            "operation": "PutObject",
            "status": 200,
            "outcome": "Committed",
            "delivery": "response",
        }

        if not competing:
            expected.update(delivery="suppressed", ruleId="lost", effect="applied")

        self.assertTrue(first == expected)

        self.assertTrue(
            retry
            == {
                "seq": 2,
                "attempt": 2,
                "operation": "PutObject",
                "status": 412,
                "errorCode": "PreconditionFailed",
                "outcome": "NotCommitted",
                "delivery": "response",
            }
        )

    def test_lost_reply_identifies_the_successful_writer(self) -> None:
        self.exercise()

    def test_signed_operation_query_matches_the_same_key(self) -> None:
        self.exercise(query=True)

    def test_competing_writer_is_a_conflict(self) -> None:
        self.exercise(competing=True)

    def test_accepting_every_412_passes_the_lost_reply_case(self) -> None:
        self.exercise(reconcile=accept_any_conflict)

    def test_competing_writer_exposes_the_incorrect_client(self) -> None:
        with self.assertRaisesRegex(AssertionError, "incorrect reconciliation verdict"):
            self.exercise(competing=True, reconcile=accept_any_conflict)
