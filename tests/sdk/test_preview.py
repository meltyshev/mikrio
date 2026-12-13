"""Run locked application consumers and compare private-controller observations."""

import base64
import contextlib
import io
import json
import os
import subprocess
import zlib
from collections.abc import Callable
from typing import Any

from botocore.exceptions import ClientError
from conditional_write import check_conflict, check_race
from fixture_client import client
from observations import COVERAGE, EXPECTED, compare, observe, terminal_events
from presigned import accepted, expires, reject_mutations
from scenario import exercise, lost_parts
from test_http_stdio import SCENARIO, ControllerTests


class PreviewTests(ControllerTests):
    def qualify(self, language: str, name: str) -> int:
        automatic = name in {"automatic", "default"}
        scenario_name = "retry" if automatic else name
        scenario = json.loads(SCENARIO.with_name(scenario_name + ".json").read_bytes())
        settings = self.command("open", scenario=scenario)

        if language == "python":
            attempts = {"automatic": 2, "default": None}.get(name, 1)

            with (
                contextlib.closing(client(settings, total=attempts)) as writer,
                contextlib.closing(client(settings)) as reader,
            ):
                if automatic:
                    target = {"Bucket": "photos", "Key": "cover.jpg"}
                    writer.put_object(**target, Body=b"retry")

                    with contextlib.closing(
                        reader.get_object(**target)["Body"]
                    ) as body:
                        self.assertTrue(body.read() == b"retry")
                else:
                    exercise(name, writer, reader)
        else:
            self.consume([*self.application(language), name], settings)

        # Independently inspect stored state after the application has returned.
        with contextlib.closing(client(settings)) as inspector:
            if scenario_name == "multipart":
                target = {"Bucket": "photos", "Key": "video.mp4"}
                parts = (bytes([1]) * (5 << 20), bytes([2]) * (5 << 20), bytes([3]))
                expected = b"".join(parts)

                digests = b"".join(
                    zlib.crc32(part).to_bytes(4, "big") for part in parts
                )

                checksum = base64.b64encode(zlib.crc32(digests).to_bytes(4, "big"))
                head = inspector.head_object(**target, ChecksumMode="ENABLED")
                self.assertEqual(head["ChecksumCRC32"], checksum.decode("ascii") + "-3")

                self.assertFalse(
                    inspector.list_multipart_uploads(Bucket="photos").get("Uploads")
                )
            elif scenario_name == "lost-write":
                target = {"Bucket": "reports", "Key": "42"}
                expected = b"writer-A"

                self.assertTrue(
                    inspector.head_object(**target)["Metadata"]["write-id"] == "A"
                )
            else:
                target = {"Bucket": "photos", "Key": "cover.jpg"}
                expected = b"retry"

            with contextlib.closing(inspector.get_object(**target)["Body"]) as body:
                self.assertTrue(body.read() == expected)

        page = self.command("events")
        rules = self.command("verify")["rules"]
        actual = compare(scenario_name, page, rules, scenario)
        self.assertTrue(self.command("close") == {"closed": True, "rules": rules})
        return actual

    def rust_embedded(self, name: str) -> int:
        scenario = json.loads(SCENARIO.with_name(name + ".json").read_bytes())
        result = self.consume([os.environ["PREVIEW_RUST"], "embedded", name], scenario)
        snapshot = json.loads(result)
        return compare(name, snapshot, snapshot["rules"], scenario)

    def lost_parts(self, language: str) -> int:
        rules: list[dict[str, Any]] = [
            {
                "id": name,
                "match": {"operation": op, "bucket": "photos"},
                "action": {"type": "loseResponse"},
            }
            for name, op in (
                ("initiate", "CreateMultipartUpload"),
                ("part", "UploadPart"),
            )
        ]

        settings = self.command(
            "open", scenario={"schemaVersion": 1, "buckets": ["photos"], "rules": rules}
        )

        if language == "python":
            with contextlib.closing(client(settings)) as sdk:
                lost_parts(sdk)
        else:
            self.consume([*self.application(language), "lost-parts"], settings)

        events = terminal_events(self.command("events"))
        actual = 0

        for rule in rules:
            items = [
                event
                for event in events
                if event["operation"] == rule["match"]["operation"]
            ]

            actual += len(items)

            self.assertEqual(
                [
                    (
                        event["status"],
                        event["delivery"],
                        event["outcome"],
                        event.get("effect"),
                        event.get("ruleId"),
                    )
                    for event in items
                ],
                [
                    (200, "suppressed", "Committed", "applied", rule["id"]),
                    (200, "response", "Committed", None, None),
                ],
            )

        self.assertTrue(
            self.command("verify")["rules"]
            == [
                {"id": rule["id"], "times": 1, "claimed": 1, "applied": 1, "missed": 0}
                for rule in rules
            ]
        )

        self.assertTrue(self.command("close")["closed"])
        return actual

    def client_case(self, language: str, name: str) -> int:
        buckets = [] if name == "clean" else ["photos"]

        settings = self.command(
            "open", scenario={"schemaVersion": 1, "buckets": buckets}
        )

        self.assertFalse(terminal_events(self.command("events")))

        if language != "python":
            self.consume([*self.application(language), name], settings)
        else:
            with contextlib.closing(client(settings)) as sdk:
                if name == "clean":
                    self.assertEqual(sdk.list_buckets()["Buckets"], [])
                elif name == "conditions":
                    with contextlib.closing(client(settings)) as second:
                        check_race(sdk, second, "photos", "conditional")
                else:
                    body = b"uneven" * 1400000
                    sdk.upload_fileobj(io.BytesIO(body), "photos", "transfer")
                    downloaded = io.BytesIO()
                    sdk.download_fileobj("photos", "transfer", downloaded)
                    self.assertTrue(downloaded.getvalue() == body)

        events = terminal_events(self.command("events", limit=128))

        if name == "clean":
            self.assertEqual(
                [(event["operation"], event["status"]) for event in events],
                [("ListBuckets", 200)],
            )

            actual = len(events)
        elif name == "conditions":
            attempts = [event for event in events if event["operation"] == "PutObject"]

            actual = len(attempts)

            self.assertEqual(
                sorted(event["status"] for event in attempts[:2]), [200, 412]
            )

            self.assertEqual([event["status"] for event in attempts[2:]], [412, 200])

            self.assertTrue(
                all(
                    event["outcome"]
                    == ("Committed" if event["status"] == 200 else "NotCommitted")
                    for event in attempts
                )
            )
        elif language == "go":
            actual = len(
                self.command(
                    "events",
                    operation="PutObject",
                    bucket="photos",
                    key="go-nonseekable",
                )["items"]
            )

            self.assertEqual(actual, 0)
        elif language == "rust":
            actual = len(
                self.command(
                    "events", operation="PutObject", bucket="photos", key="objects/a"
                )["items"]
            )

            self.assertEqual(actual, 2)
        else:
            actual = sum(
                event["operation"] == "CompleteMultipartUpload" for event in events
            )

            self.assertEqual(actual, 1)

        self.assertTrue(self.command("close") == {"closed": True, "rules": []})
        return actual

    def framing(self, language: str) -> int:
        rules = [
            {
                "id": key,
                "match": {"operation": operation, "bucket": "photos", "key": key},
                "action": {"type": "fail", "code": code},
            }
            for key, operation, code in (
                ("retry", "PutObject", "InternalError"),
                ("head", "HeadObject", "SlowDown"),
                ("continue", "PutObject", "SlowDown"),
                ("immediate", "PutObject", "SlowDown"),
            )
        ]

        settings = self.command(
            "open", scenario={"schemaVersion": 1, "buckets": ["photos"], "rules": rules}
        )

        if language == "python":
            with contextlib.closing(client(settings)) as sdk:
                self.check_framing(sdk)
        else:
            self.consume([*self.application(language), "framing"], settings)

        events = terminal_events(self.command("events"))

        selected = [
            event
            for event in events
            if event["operation"] == "PutObject" or "ruleId" in event
        ]

        self.assertEqual(
            [
                (event.get("ruleId"), event["status"], event["delivery"])
                for event in selected
            ],
            [
                ("retry", 500, "response"),
                (None, 200, "response"),
                ("head", 503, "response"),
                ("continue", 503, "response"),
                ("immediate", 503, "response"),
            ],
        )

        self.assertEqual(len({event["requestId"] for event in selected}), len(selected))
        self.assertTrue(self.command("close")["closed"])
        return len(selected)

    def check_framing(self, sdk: Any) -> None:
        target = {"Bucket": "photos", "Key": "retry"}

        with self.assertRaises(ClientError) as rejected:
            sdk.put_object(**target, Body=b"retry")

        self.assertEqual(rejected.exception.response["Error"]["Code"], "InternalError")

        with self.assertRaises(ClientError) as missing:
            sdk.head_object(**target)

        self.assertEqual(
            missing.exception.response["ResponseMetadata"]["HTTPStatusCode"], 404
        )

        sdk.put_object(**target, Body=b"retry")

        with contextlib.closing(sdk.get_object(**target)["Body"]) as body:
            self.assertTrue(body.read() == b"retry")

        with self.assertRaises(ClientError) as head:
            sdk.head_object(Bucket="photos", Key="head")

        self.assertEqual(
            head.exception.response["ResponseMetadata"]["HTTPStatusCode"], 503
        )

        def expect(request: Any, **kwargs: Any) -> None:
            if request.url.partition("?")[0].endswith("/continue"):
                request.headers["Expect"] = b"100-continue"
            else:
                request.headers.pop("Expect", None)

        sdk.meta.events.register("before-send.s3.PutObject", expect)

        for key in ("continue", "immediate"):
            with self.assertRaises(ClientError) as failure:
                sdk.put_object(Bucket="photos", Key=key, Body=bytes(5 << 20))

            self.assertEqual(failure.exception.response["Error"]["Code"], "SlowDown")

            with self.assertRaises(ClientError) as absent:
                sdk.head_object(Bucket="photos", Key=key)

            self.assertEqual(
                absent.exception.response["ResponseMetadata"]["HTTPStatusCode"], 404
            )

    def rejected(self, language: str, name: str) -> int:
        conflict = name == "conflict"
        bucket = "reports" if conflict else "photos"

        rules = (
            []
            if conflict
            else [
                {
                    "id": "budget",
                    "match": {"operation": "PutObject", "bucket": bucket},
                    "action": {"type": "fail", "code": "InternalError"},
                    "times": 2,
                }
            ]
        )

        settings = self.command(
            "open", scenario={"schemaVersion": 1, "buckets": [bucket], "rules": rules}
        )

        if language != "python":
            self.consume([*self.application(language), name], settings)
        else:
            with contextlib.closing(
                client(settings, total=1 if conflict else 2)
            ) as sdk:
                if conflict:
                    self.assertEqual(
                        check_conflict(sdk, bucket, "pipe/conflict"), "conflict"
                    )
                else:
                    with self.assertRaises(ClientError) as failed:
                        sdk.put_object(Bucket=bucket, Key="cover.jpg", Body=b"retry")

                    self.assertEqual(
                        failed.exception.response["Error"]["Code"], "InternalError"
                    )

                    self.assertEqual(
                        failed.exception.response["ResponseMetadata"]["RetryAttempts"],
                        1,
                    )

                    with self.assertRaises(ClientError) as missing:
                        sdk.head_object(Bucket=bucket, Key="cover.jpg")

                    self.assertEqual(
                        missing.exception.response["ResponseMetadata"][
                            "HTTPStatusCode"
                        ],
                        404,
                    )

        events = terminal_events(self.command("events"))
        items = [event for event in events if event["operation"] == "PutObject"]

        if conflict:
            self.assertEqual(
                [
                    (event["status"], event["outcome"], event["delivery"])
                    for event in items
                ],
                [(200, "Committed", "response"), (412, "NotCommitted", "response")],
            )
        else:
            self.assertTrue(
                all(
                    (
                        event["status"],
                        event["errorCode"],
                        event["outcome"],
                        event["ruleId"],
                    )
                    == (500, "InternalError", "NotCommitted", "budget")
                    for event in items
                )
            )

        self.assertEqual(len(items), 2)
        self.assertTrue(self.command("close")["closed"])
        return len(items)

    def application(self, language: str) -> list[str]:
        if language in COVERAGE["additionalClients"]:
            command: list[str] = json.loads(os.environ["PREVIEW_APPLICATION"])
            return command

        return {
            "node": [os.environ["PREVIEW_NODE"], os.environ["PREVIEW_NODE_SCRIPT"]],
            "go": [os.environ["PREVIEW_GO"], "--pipe"],
            "rust": [os.environ["PREVIEW_RUST"], "pipe"],
        }[language]

    def signatures(self, language: str) -> int:
        rule = {
            "id": "signed",
            "match": {"operation": "PutObject", "bucket": "photos", "key": "signed"},
            "action": {"type": "delay", "ms": 1},
        }

        settings = self.command(
            "open",
            scenario={"schemaVersion": 1, "buckets": ["photos"], "rules": [rule]},
        )

        endpoint = settings["endpoint"]

        def sign(expiry: bool) -> dict[str, Any]:
            if language != "python":
                signed: dict[str, Any] = json.loads(
                    self.consume(
                        [
                            *self.application(language),
                            "expiry" if expiry else "presign",
                        ],
                        settings,
                    )
                )

                return signed

            with contextlib.closing(client(settings)) as sdk:
                target = {"Bucket": "photos", "Key": "signed"}

                read = {
                    "url": sdk.generate_presigned_url(
                        "get_object", Params=target, ExpiresIn=2 if expiry else 60
                    ),
                    "headers": {},
                }

                if expiry:
                    return read

                put = sdk.generate_presigned_url(
                    "put_object",
                    Params={**target, "Metadata": {"write-id": "signed"}},
                    ExpiresIn=60,
                )

                return {
                    "get": read,
                    "put": {"url": put, "headers": {"x-amz-meta-write-id": "signed"}},
                }

        signed = sign(False)
        reject_mutations(endpoint, signed["put"])
        self.assertFalse(self.command("events", ruleId="signed")["items"])

        with contextlib.closing(client(settings)) as inspector:
            self.assertFalse(inspector.list_objects_v2(Bucket="photos").get("Contents"))

        accepted(endpoint, signed)

        self.assertTrue(
            self.command("verify")["rules"]
            == [{"id": "signed", "claimed": 1, "times": 1, "applied": 1, "missed": 0}]
        )

        history = terminal_events(self.command("events"))

        signed_events = [
            event for event in history if event["operation"] != "ListObjectsV2"
        ]

        self.assertEqual(
            [event["status"] for event in signed_events], [403] * 3 + [200, 200]
        )

        if os.environ.get("MIKRIO_PREVIEW_LONG") == "1":

            def check_expiry() -> int:
                expires(endpoint, sign(True))
                additional = terminal_events(self.command("events"))[len(history) :]
                self.assertEqual([event["status"] for event in additional], [200, 403])
                return len(additional)

            sdk, runtime = json.loads(os.environ["PREVIEW_VERSIONS"])[language]
            observe(language, "pipe", "expiry", sdk, runtime, check_expiry)

        self.assertTrue(self.command("close")["closed"])
        return len(signed_events)

    def consume(self, command: list[str], input_value: dict[str, Any]) -> bytes:
        result = subprocess.run(
            command,
            input=json.dumps(input_value).encode(),
            cwd=self.fixtures.parent,
            capture_output=True,
            timeout=60,
            check=False,
        )

        self.assertTrue(result.returncode == 0, "scenario application failed")
        return result.stdout


def preview_case(language: str, name: str) -> Callable[[PreviewTests], None]:
    def pipe(case: PreviewTests) -> int:
        if name in {"conflict", "exhausted"}:
            return case.rejected(language, name)

        if name in {"conditions", "integrity", "clean"}:
            return case.client_case(language, name)

        if name == "framing":
            return case.framing(language)

        if name == "lost-parts":
            return case.lost_parts(language)

        if name == "signatures":
            return case.signatures(language)

        if name in EXPECTED or name in {"automatic", "default"}:
            return case.qualify(language, name)

        raise ValueError("unrecognized client case")

    def test(case: PreviewTests) -> None:
        sdk, runtime = json.loads(os.environ["PREVIEW_VERSIONS"])[language]
        observe(language, "pipe", name, sdk, runtime, lambda: pipe(case))

        if language == "rust" and name in EXPECTED:
            observe(
                language,
                "embedded",
                name,
                sdk,
                runtime,
                lambda: case.rust_embedded(name),
            )

    return test


selected = os.environ.get("MIKRIO_SDK_CLIENT")

for language in [selected] if selected else COVERAGE["entries"]:
    for name in (*COVERAGE["sharedScenarios"], *COVERAGE["pipe"]):
        setattr(
            PreviewTests,
            f"test_{language}_{name.replace('-', '_')}",
            preview_case(language, name),
        )
