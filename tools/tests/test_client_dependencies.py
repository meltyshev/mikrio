"""Check admission of the independent Java and .NET consumer inputs."""

import datetime
import email.utils
import io
import json
import unittest
from unittest.mock import patch
from urllib.request import Request

from tools import client_dependencies


class ClientDependencyTests(unittest.TestCase):
    def test_refuses_recent_or_unlisted_releases(self) -> None:
        now = datetime.datetime.now(datetime.UTC)

        with patch("urllib.request.urlopen") as registry:
            registry.return_value.__enter__.return_value.headers = {
                "Last-Modified": email.utils.format_datetime(now)
            }

            with self.assertRaisesRegex(ValueError, "less than 72 hours"):
                client_dependencies.check_package(("Maven", "example:sdk", "1.0"))

            for listed, reason in ((True, "less than 72 hours"), (False, "unlisted")):
                metadata = dict(listed=listed, published=now.isoformat())
                registry.return_value = io.BytesIO(json.dumps(metadata).encode())

                with self.assertRaisesRegex(ValueError, reason):
                    client_dependencies.check_package(("NuGet", "Example", "1.0"))

    def test_consumer_audit_checks_both_graphs_and_reports_the_affected_release(
        self,
    ) -> None:
        def audit(request: Request, *, timeout: int) -> io.BytesIO:
            assert isinstance(request.data, bytes)
            queries = json.loads(request.data)["queries"]
            names = [item["package"]["name"] for item in queries]
            self.assertIn("software.amazon.awssdk:s3", names)
            self.assertIn("AWSSDK.S3", names)
            finding = {"vulns": [{"id": "test-advisory"}]}
            results = [finding if name == "AWSSDK.Core" else {} for name in names]
            return io.BytesIO(json.dumps({"results": results}).encode())

        with (
            patch.object(client_dependencies, "check_package"),
            patch("urllib.request.urlopen", side_effect=audit),
            self.assertRaisesRegex(SystemExit, r"AWSSDK\.Core \S+: test-advisory"),
        ):
            client_dependencies.main()
