"""Exercise S3 fault rules through the CLI with explicit retry limits."""

import base64
import contextlib
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
import zlib
from collections.abc import Iterator
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

from botocore.exceptions import ClientError, ConnectionClosedError, ReadTimeoutError
from fixture_client import client
from test_http_stdio import SCENARIO, ControllerTests

PHOTO = {"Bucket": "photos", "Key": "cover.jpg"}
VIDEO = {"Bucket": "photos", "Key": "video.mp4"}
RETRY = SCENARIO.with_name("retry.json")
MULTIPART = SCENARIO.with_name("multipart.json")


def checksum(body: bytes) -> str:
    return base64.b64encode(zlib.crc32(body).to_bytes(4, "big")).decode()


def upload_part(
    sdk: Any, upload: dict[str, str], number: int, body: bytes
) -> dict[str, Any]:
    reply = sdk.upload_part(**upload, PartNumber=number, Body=body)

    if reply["ChecksumCRC32"] != checksum(body):
        raise AssertionError("incorrect part checksum")

    if reply["ResponseMetadata"]["RetryAttempts"] != 0:
        raise AssertionError("unexpected part retry")

    return {
        "PartNumber": number,
        "ETag": reply["ETag"],
        "ChecksumCRC32": reply["ChecksumCRC32"],
    }


def create_upload(sdk: Any) -> dict[str, str]:
    created = sdk.create_multipart_upload(
        **VIDEO, ChecksumAlgorithm="CRC32", ChecksumType="COMPOSITE"
    )

    return {**VIDEO, "UploadId": created["UploadId"]}


def readback(sdk: Any, target: dict[str, str]) -> bytes:
    response = sdk.get_object(**target, ChecksumMode="ENABLED")

    with contextlib.closing(response["Body"]) as body:
        data: bytes = body.read()
        return data


def write_photo(sdk: Any) -> dict[str, Any]:
    reply = sdk.put_object(
        **PHOTO, Body=b"body-sentinel", Metadata={"note": "metadata-sentinel"}
    )

    metadata: dict[str, Any] = reply["ResponseMetadata"]
    return metadata


class ControlTests(ControllerTests):
    @contextlib.contextmanager
    def fixture(self, path: Path | None = None) -> Iterator[dict[str, Any]]:
        scenario: dict[str, Any] = (
            json.loads(path.read_bytes())
            if path
            else {"schemaVersion": 1, "buckets": ["photos"]}
        )

        try:
            settings = self.command("open", scenario=scenario)

            self.expected = {
                rule["id"]: rule.get("times", 1) for rule in scenario.get("rules", [])
            }

            yield settings

            rules = [
                {
                    "id": name,
                    "times": times,
                    "claimed": times,
                    "applied": times,
                    "missed": 0,
                }
                for name, times in self.expected.items()
            ]

            self.assertTrue(self.command("verify") == {"rules": rules})
            self.assertTrue(self.command("close") == {"closed": True, "rules": rules})
        except Exception as error:
            # Never include SDK exceptions, URLs, credentials or control frames.
            raise AssertionError(
                f"{type(error).__name__} at controller command {self.sequence}"
            ) from None

    def arm(
        self, name: str, operation: str, action: dict[str, Any], times: int = 1
    ) -> None:
        rule = {
            "id": name,
            "match": {"operation": operation, "bucket": "photos"},
            "action": action,
            "times": times,
        }

        self.assertTrue(self.command("arm", rule=rule) == {"ruleId": name})
        self.expected[name] = times

    def absent(self, sdk: Any, target: dict[str, str]) -> None:
        with self.assertRaises(ClientError) as missing:
            sdk.head_object(**target)

        self.assertEqual(
            missing.exception.response["ResponseMetadata"]["HTTPStatusCode"], 404
        )

    def rejected(self, sdk: Any, status: int, code: str, retries: int) -> str:
        with self.assertRaises(ClientError) as failure:
            write_photo(sdk)

        response = failure.exception.response
        self.assertEqual(response["Error"]["Code"], code)
        metadata = response["ResponseMetadata"]
        self.assertEqual(metadata["HTTPStatusCode"], status)
        self.assertEqual(metadata["RetryAttempts"], retries)
        request_id: str = metadata["RequestId"]
        return request_id

    def test_explicit_and_automatic_retries_with_overlapping_rules(self) -> None:
        with (
            self.fixture(RETRY) as settings,
            contextlib.closing(client(settings)) as manual,
            contextlib.closing(client(settings, total=2)) as automatic,
        ):
            first = self.rejected(manual, 503, "SlowDown", 0)
            self.absent(manual, PHOTO)
            manual_retry = write_photo(manual)
            self.assertEqual(manual_retry["RetryAttempts"], 0)
            self.assertTrue(readback(manual, PHOTO) == b"body-sentinel")

            self.arm("internal", "PutObject", {"type": "fail", "code": "InternalError"})

            self.arm("automatic", "PutObject", {"type": "fail", "code": "SlowDown"})
            internal = self.rejected(manual, 500, "InternalError", 0)
            retried = write_photo(automatic)
            self.assertEqual(retried["RetryAttempts"], 1)
            self.arm("budget", "PutObject", {"type": "fail", "code": "SlowDown"}, 2)
            exhausted = self.rejected(automatic, 503, "SlowDown", 1)

            events = self.command(
                "events", operation="PutObject", bucket="photos", key="cover.jpg"
            )["items"]

            self.assertEqual(
                [item["status"] for item in events], [503, 200, 500, 503, 200, 503, 503]
            )

            ids = [item["requestId"] for item in events]
            self.assertEqual(len(set(ids)), 7)
            self.assertTrue(ids[:3] == [first, manual_retry["RequestId"], internal])
            self.assertTrue(ids[4] == retried["RequestId"] and ids[-1] == exhausted)

            for item in events:
                if item["status"] != 200:
                    self.assertEqual(item["outcome"], "NotCommitted")
                    self.assertEqual(item["effect"], "applied")

                    self.assertEqual(
                        item["errorCode"],
                        "InternalError" if item["status"] == 500 else "SlowDown",
                    )

            self.assertFalse(
                any(
                    value in json.dumps(events)
                    for value in (
                        "sentinel",
                        "cover.jpg",
                        settings["endpoint"],
                        *settings["credentials"].values(),
                    )
                )
            )

    def test_timeout_during_delay_leaves_the_fixture_responsive(self) -> None:
        with (
            self.fixture() as settings,
            contextlib.closing(client(settings, read_timeout=0.25)) as impatient,
            contextlib.closing(client(settings)) as other,
        ):
            self.arm("slow", "HeadObject", {"type": "delay", "ms": 5000})

            with self.assertRaises(ReadTimeoutError):
                impatient.head_object(**PHOTO)

            write_photo(other)
            page = self.command("events", ruleId="slow")

            while page["inFlight"]:
                time.sleep(0.01)
                page = self.command("events", ruleId="slow")

            (event,) = page["items"]
            self.assertEqual(event["effect"], "applied")
            self.assertEqual(event["delivery"], "aborted")
            self.assertTrue(0 < event["delayMs"] <= event["durationMs"] < 5000)
            self.assertNotIn("outcome", event)

    def test_lost_initiation_and_replacement_of_a_lost_part(self) -> None:
        with self.fixture() as settings, contextlib.closing(client(settings)) as sdk:
            self.arm("initiate", "CreateMultipartUpload", {"type": "loseResponse"})

            with self.assertRaises(ConnectionClosedError):
                create_upload(sdk)

            (pending,) = sdk.list_multipart_uploads(Bucket="photos")["Uploads"]
            self.assertTrue(pending["Key"] == VIDEO["Key"])
            self.absent(sdk, VIDEO)
            sdk.abort_multipart_upload(**VIDEO, UploadId=pending["UploadId"])
            self.arm("part", "UploadPart", {"type": "loseResponse"})
            upload = create_upload(sdk)

            with self.assertRaises(ConnectionClosedError):
                upload_part(sdk, upload, 1, b"lost-part")

            (part,) = sdk.list_parts(**upload)["Parts"]
            self.assertEqual(part["PartNumber"], 1)
            self.assertTrue(part["ChecksumCRC32"] == checksum(b"lost-part"))
            replacement = upload_part(sdk, upload, 1, b"replacement")
            (part,) = sdk.list_parts(**upload)["Parts"]

            self.assertTrue(
                all(part[key] == value for key, value in replacement.items())
            )

            self.absent(sdk, VIDEO)
            sdk.abort_multipart_upload(**upload)
            self.assertFalse(sdk.list_multipart_uploads(Bucket="photos").get("Uploads"))

            for name in ("initiate", "part"):
                (event,) = self.command("events", ruleId=name)["items"]
                self.assertEqual(event["delivery"], "suppressed")
                self.assertEqual(event["outcome"], "Committed")
                self.assertEqual(event["status"], 200)
                self.assertEqual(event.get("partNumber"), 1 if name == "part" else None)

                self.assertFalse(
                    any(
                        value in json.dumps(event)
                        for value in (
                            pending["UploadId"],
                            upload["UploadId"],
                            "video.mp4",
                        )
                    )
                )

    def test_multipart_retries_and_lost_completion(self) -> None:
        with (
            self.fixture(MULTIPART) as settings,
            contextlib.closing(client(settings)) as sdk,
        ):
            upload = create_upload(sdk)
            size = 5 * 1024 * 1024
            bodies = [b"a" * size, b"b" * size, b"c"]

            with ThreadPoolExecutor(max_workers=2) as pool:
                futures = [
                    pool.submit(upload_part, sdk, upload, number, bodies[number - 1])
                    for number in (1, 2)
                ]

                parts = [future.result() for future in futures]

            for _ in range(2):
                with self.assertRaises(ClientError) as rejected:
                    upload_part(sdk, upload, 3, bodies[2])

                error = rejected.exception.response
                self.assertEqual(error["Error"]["Code"], "SlowDown")
                self.assertEqual(error["ResponseMetadata"]["HTTPStatusCode"], 503)
                self.assertEqual(error["ResponseMetadata"]["RetryAttempts"], 0)

            parts.append(upload_part(sdk, upload, 3, bodies[2]))
            stored = sdk.list_parts(**upload)["Parts"]

            for part, expected in zip(stored, parts, strict=True):
                self.assertTrue(
                    all(part[key] == value for key, value in expected.items())
                )

            with self.assertRaises(ConnectionClosedError):
                sdk.complete_multipart_upload(
                    **upload, MultipartUpload={"Parts": parts}
                )

            self.assertTrue(readback(sdk, VIDEO) == b"".join(bodies))
            self.assertFalse(sdk.list_multipart_uploads(Bucket="photos").get("Uploads"))

            with self.assertRaises(ClientError) as replay:
                sdk.complete_multipart_upload(
                    **upload, MultipartUpload={"Parts": parts}
                )

            self.assertEqual(replay.exception.response["Error"]["Code"], "NoSuchUpload")

            self.assertEqual(
                replay.exception.response["ResponseMetadata"]["HTTPStatusCode"], 404
            )

            self.assertTrue(readback(sdk, VIDEO) == b"".join(bodies))

            first = self.command("events", operation="UploadPart", limit=2)
            second = self.command("events", operation="UploadPart", after=first["next"])
            one, two = sorted(first["items"], key=lambda item: item["partNumber"])
            self.assertEqual([one["partNumber"], two["partNumber"]], [1, 2])
            self.assertEqual(one["ruleId"], "pause-first")
            self.assertTrue(250 <= one["delayMs"] <= one["durationMs"])
            self.assertNotIn("ruleId", two)
            self.assertNotIn("delayMs", two)

            self.assertEqual(
                [item["partNumber"] for item in second["items"]], [3, 3, 3]
            )

            self.assertEqual(
                [item["status"] for item in second["items"]], [503, 503, 200]
            )

            self.assertEqual(second["next"], second["through"])

            completed, repeated = self.command(
                "events", operation="CompleteMultipartUpload"
            )["items"]

            self.assertEqual(completed["delivery"], "suppressed")
            self.assertEqual(completed["outcome"], "Committed")
            self.assertEqual(repeated["errorCode"], "NoSuchUpload")
            self.assertEqual(repeated["outcome"], "NotCommitted")


def run_child() -> None:
    env = os.environ
    aws = {key: value for key, value in env.items() if key.startswith("AWS_")}

    if aws != {"AWS_EC2_METADATA_DISABLED": "true"}:
        raise ValueError("unexpected AWS environment")

    env["AWS_CONFIG_FILE"] = os.devnull
    env["AWS_SHARED_CREDENTIALS_FILE"] = os.devnull

    settings = {
        "endpoint": env["MIKRIO_S3_ENDPOINT"],
        "region": env["MIKRIO_S3_REGION"],
        "pathStyle": env["MIKRIO_S3_PATH_STYLE"] == "true",
        "credentials": {
            "accessKeyId": env["MIKRIO_S3_ACCESS_KEY_ID"],
            "secretAccessKey": env["MIKRIO_S3_SECRET_ACCESS_KEY"],
        },
    }

    with contextlib.closing(client(settings, total=2)) as sdk:
        buckets = [bucket["Name"] for bucket in sdk.list_buckets().get("Buckets", [])]

        retry = sys.argv[1:] == ["retry"]
        expected = ["photos"] if retry else sys.argv[1:]

        if sorted(buckets) != expected:
            raise ValueError("unexpected initial buckets")

        if retry:
            metadata = write_photo(sdk)
            body = readback(sdk, PHOTO)

            if metadata["RetryAttempts"] != 1 or body != b"body-sentinel":
                raise ValueError("retry did not publish the expected object")


class RunnerTests(unittest.TestCase):
    def test_run_uses_the_same_retry_scenario(self) -> None:
        self.exercise(["--scenario", str(RETRY)], ["retry"])

    def test_upload_example(self) -> None:
        script = Path(__file__).resolve().parents[2] / "examples/python/retry_upload.py"
        self.exercise(["--scenario", str(RETRY)], [], str(script))

    def test_empty_and_repeated_bucket_setup(self) -> None:
        self.exercise([], [])

        self.exercise(
            ["--bucket", "photos", "--bucket", "reports"], ["photos", "reports"]
        )

    def exercise(
        self, setup: list[str], arguments: list[str], script: str = __file__
    ) -> None:
        with tempfile.TemporaryDirectory() as root:
            env = dict(
                os.environ, TMPDIR=root, TEMP=root, TMP=root, AWS_PROFILE="sentinel"
            )

            result = subprocess.run(
                [
                    env["MIKRIO_CLI_TEST_BINARY"],
                    "test",
                    "run",
                    *setup,
                    "--",
                    sys.executable,
                    script,
                    *arguments,
                ],
                cwd=root,
                env=env,
                capture_output=True,
                timeout=60,
            )

            self.assertTrue(
                result.returncode == 0 and not result.stdout and not result.stderr
            )

            self.assertFalse(any(Path(root).iterdir()))


if __name__ == "__main__":
    try:
        run_child()
    except Exception:
        raise SystemExit(1) from None
