"""Run the pinned AWS CLI v2 against a fresh private controller per recipe."""

import json
import os
import subprocess
from typing import Any
from urllib.parse import urlsplit

from observations import observe, terminal_events
from test_http_stdio import ControllerTests


class CommandTests(ControllerTests):
    def exercise(self, name: str) -> int:
        rule = {
            "id": "transient",
            "match": {"operation": "PutObject", "bucket": "photos"},
            "action": {"type": "fail", "code": "SlowDown"},
        }

        settings = self.command(
            "open",
            scenario={
                "schemaVersion": 1,
                "buckets": [] if name == "s3api" else ["photos"],
                "rules": [rule],
            },
        )

        endpoint = settings["endpoint"]
        port = urlsplit(endpoint).port
        credentials = settings["credentials"]
        self.assertTrue(port and endpoint == f"http://127.0.0.1:{port}")
        self.assertEqual(settings["region"], "us-east-1")
        self.assertIs(settings["pathStyle"], True)
        self.assertTrue(credentials["accessKeyId"] and credentials["secretAccessKey"])

        directory = self.fixtures.parent
        config = directory / "config"

        config.write_text(
            "[default]\n"
            "s3 =\n"
            "    addressing_style = path\n"
            "    preferred_transfer_client = classic\n",
            encoding="ascii",
        )

        env = dict(
            os.environ,
            AWS_CONFIG_FILE=str(config),
            AWS_SHARED_CREDENTIALS_FILE=os.devnull,
            AWS_ACCESS_KEY_ID=credentials["accessKeyId"],
            AWS_SECRET_ACCESS_KEY=credentials["secretAccessKey"],
            AWS_RETRY_MODE="standard",
            AWS_MAX_ATTEMPTS="1",
            AWS_EC2_METADATA_DISABLED="true",
            AWS_CLI_AUTO_PROMPT="off",
            AWS_PAGER="",
        )

        def aws(*args: str, reject: bool = False) -> dict[str, Any]:
            result = subprocess.run(
                [
                    "aws",
                    "--endpoint-url",
                    endpoint,
                    "--region",
                    settings["region"],
                    "--output",
                    "json",
                    *args,
                ],
                cwd=directory,
                env=env,
                capture_output=True,
                timeout=15,
            )

            if reject:
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(b"SlowDown", result.stderr)
                return {}

            self.assertEqual(result.returncode, 0)
            output: dict[str, Any] = json.loads(result.stdout or b"{}")
            return output

        payload = b"private upload"
        (directory / "source").write_bytes(payload)

        if name == "s3api":
            target = ("--bucket", "photos", "--key", "cover.jpg")
            aws("s3api", "create-bucket", "--bucket", "photos")
            aws("s3api", "put-object", *target, "--body", "source", reject=True)
            aws("s3api", "put-object", *target, "--body", "source")
            head = aws("s3api", "head-object", *target)
            self.assertEqual(head["ContentLength"], len(payload))
            aws("s3api", "get-object", *target, "received")

            listing = aws("s3api", "list-objects-v2", "--bucket", "photos")
            keys = [item["Key"] for item in listing["Contents"]]
            self.assertEqual(keys, ["cover.jpg"])
            aws("s3api", "delete-object", *target)

            expected = [
                ("CreateBucket", 200),
                ("PutObject", 503),
                ("PutObject", 200),
                ("HeadObject", 200),
                ("GetObject", 200),
                ("ListObjectsV2", 200),
                ("DeleteObject", 204),
            ]
        else:
            uri = "s3://photos/cover.jpg"
            aws("s3", "cp", "source", uri, "--only-show-errors", reject=True)
            aws("s3", "cp", "source", uri, "--only-show-errors")
            aws("s3", "cp", uri, "received", "--only-show-errors")

            expected = [
                ("PutObject", 503),
                ("PutObject", 200),
                ("HeadObject", 200),
                ("GetObject", 200),
            ]

        self.assertTrue((directory / "received").read_bytes() == payload)
        events = terminal_events(self.command("events"))
        actual = [(event["operation"], event["status"]) for event in events]
        self.assertEqual(actual, expected)
        self.assertTrue(self.command("close")["closed"])
        return len(events)

    def test_s3api(self) -> None:
        version, runtime = json.loads(os.environ["PREVIEW_VERSIONS"])["aws-cli"]

        observe(
            "aws-cli", "pipe", "s3api", version, runtime, lambda: self.exercise("s3api")
        )

    def test_copy(self) -> None:
        version, runtime = json.loads(os.environ["PREVIEW_VERSIONS"])["aws-cli"]
        observe("aws-cli", "pipe", "cp", version, runtime, lambda: self.exercise("cp"))
