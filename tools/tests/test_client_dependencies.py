"""Check admission of the independent Java and .NET consumer inputs."""

import datetime
import email.utils
import io
import json
import unittest
from email.message import Message
from unittest.mock import DEFAULT, call, patch
from urllib.error import HTTPError
from urllib.request import Request

from tools import client_dependencies


def registry_error(status: int, retry_after: str | None = None) -> HTTPError:
    headers = Message()
    if retry_after is not None:
        headers["Retry-After"] = retry_after

    return HTTPError("https://repo.maven.apache.org", status, "", headers, None)


class ClientDependencyTests(unittest.TestCase):
    def test_retried_release_still_has_to_pass_the_age_check(self) -> None:
        for error, delay in (
            (registry_error(429, "12"), 12),
            (ConnectionResetError(), 5),
        ):
            with (
                self.subTest(error=error),
                patch("urllib.request.urlopen") as registry,
                patch("time.sleep") as sleep,
            ):
                registry.side_effect = [error, DEFAULT]
                registry.return_value.__enter__.return_value.headers = {
                    "Last-Modified": email.utils.formatdate(usegmt=True)
                }

                with self.assertRaisesRegex(ValueError, "less than 72 hours"):
                    client_dependencies.check_releases(
                        [("Maven", "example:sdk", "1.0")]
                    )

                sleep.assert_called_once_with(delay)
                self.assertEqual(registry.call_count, 2)

    def test_retry_budget_is_shared_across_releases(self) -> None:
        first = ("Maven", "example:sdk", "1.0")
        second = ("Maven", "example:other", "2.0")
        throttled = registry_error(429, "Thu, 01 Jan 1970 00:03:00 GMT")
        with (
            patch("time.time", return_value=100),
            patch("time.sleep") as sleep,
            patch.object(
                client_dependencies,
                "check_package",
                side_effect=[throttled, None, registry_error(429, "60")],
            ) as check,
            self.assertRaises(HTTPError),
        ):
            client_dependencies.check_releases([first, second])

        sleep.assert_called_once_with(80)
        self.assertEqual(check.call_args_list, [call(first), call(first), call(second)])

    def test_http_retries_are_bounded_and_only_apply_to_429(self) -> None:
        for status, retry_after, delays in (
            (429, None, [5, 10, 20]),
            (429, "invalid", [5, 10, 20]),
            (429, "3600", []),
            (404, "1", []),
        ):
            error = registry_error(status, retry_after)
            with (
                self.subTest(status=status, retry_after=retry_after),
                patch("urllib.request.urlopen", side_effect=error) as registry,
                patch("time.sleep") as sleep,
                self.assertRaises(HTTPError),
            ):
                client_dependencies.check_releases([("Maven", "example:sdk", "1.0")])

            self.assertEqual(registry.call_count, len(delays) + 1)
            self.assertEqual(sleep.call_args_list, [call(delay) for delay in delays])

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
