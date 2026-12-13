"""Isolation and lifecycle through the installed Python fixture and pinned SDK."""

import contextlib
import multiprocessing
import unittest
from concurrent.futures import ProcessPoolExecutor, ThreadPoolExecutor

from botocore.exceptions import ClientError
from conditional_write import check_race
from fixture_client import client
from mikrio.testing import s3_test


def process_write(value: int) -> bool:
    with s3_test(buckets=["photos"]) as fixture:
        sdk = fixture.boto3_client(total_attempts=1)
        target = {"Bucket": "photos", "Key": "shared"}
        sdk.put_object(**target, Body=bytes([value]))

        with contextlib.closing(sdk.get_object(**target)["Body"]) as body:
            return bool(body.read() == bytes([value]))


class LifecycleTests(unittest.TestCase):
    def test_spawned_processes_own_their_fixtures(self) -> None:
        with ProcessPoolExecutor(
            max_workers=2, mp_context=multiprocessing.get_context("spawn")
        ) as workers:
            self.assertEqual(list(workers.map(process_write, (1, 2))), [True, True])

    def test_concurrent_conditional_writers(self) -> None:
        with s3_test(buckets=["photos"]) as fixture:
            clients = [fixture.boto3_client(total_attempts=1) for _ in range(2)]
            check_race(clients[0], clients[1], "photos", "shared")
            events = fixture.events(operation="PutObject").items

            self.assertEqual(
                sorted(event.status for event in events if event.status is not None),
                [200, 200, 412, 412],
            )

    def test_independent_simultaneous_and_sequential_owners(self) -> None:
        target = {"Bucket": "photos", "Key": "shared"}

        with contextlib.ExitStack() as owners:
            fixtures = [
                owners.enter_context(s3_test(buckets=["photos"])) for _ in range(16)
            ]

            clients = [fixture.boto3_client(total_attempts=1) for fixture in fixtures]

            access = [
                fixture.connection.credentials.access_key_id for fixture in fixtures
            ]

            self.assertTrue(len(set(access)) == 16)

            def write(index: int) -> str:
                fixtures[index].arm(
                    {
                        "id": "local",
                        "match": {"operation": "PutObject", "bucket": "photos"},
                        "action": {"type": "fail", "code": "SlowDown"},
                    }
                )

                with self.assertRaises(ClientError) as rejected:
                    clients[index].put_object(**target, Body=b"rejected")

                self.assertEqual(
                    rejected.exception.response["Error"]["Code"], "SlowDown"
                )

                clients[index].put_object(**target, Body=bytes([index]))
                response = clients[index].create_multipart_upload(**target)
                return str(response["UploadId"])

            with ThreadPoolExecutor(16) as pool:
                uploads = list(pool.map(write, range(16)))

            for index, fixture in enumerate(fixtures):
                self.assertEqual(
                    [
                        event.status
                        for event in fixture.events(operation="PutObject").items
                    ],
                    [503, 200],
                )

                self.assertEqual(fixture.verify().rules[0].applied, 1)
                response = clients[index].get_object(**target)

                with contextlib.closing(response["Body"]) as body:
                    self.assertEqual(body.read(), bytes([index]))

                listed = clients[index].list_multipart_uploads(Bucket="photos")

                self.assertTrue(
                    [item["UploadId"] for item in listed["Uploads"]] == [uploads[index]]
                )

            stale = fixtures[0].connection
            clients[0].put_object(Bucket="photos", Key="another", Body=b"second")

            token = clients[0].list_objects_v2(Bucket="photos", MaxKeys=1)[
                "NextContinuationToken"
            ]

            def wrong_credentials(endpoint: str) -> None:
                sdk = client(
                    {
                        "endpoint": endpoint,
                        "region": stale.region,
                        "pathStyle": stale.path_style,
                        "credentials": {
                            "accessKeyId": stale.credentials.access_key_id,
                            "secretAccessKey": stale.credentials.secret_access_key,
                        },
                    }
                )

                with contextlib.closing(sdk), self.assertRaises(ClientError) as denied:
                    sdk.head_object(**target)

                self.assertEqual(
                    denied.exception.response["ResponseMetadata"]["HTTPStatusCode"], 403
                )

            wrong_credentials(fixtures[1].connection.endpoint)

            for fixture in fixtures[:8]:
                fixture.close()

            for sdk in clients[8:]:
                sdk.head_object(**target)

        for cycle in range(100):
            with s3_test(buckets=["photos"]) as fresh:
                self.assertFalse(fresh.events().items or fresh.verify().rules)
                sdk = fresh.boto3_client(total_attempts=1)
                self.assertFalse(sdk.list_objects_v2(Bucket="photos").get("Contents"))

                self.assertFalse(
                    sdk.list_multipart_uploads(Bucket="photos").get("Uploads")
                )

                with self.assertRaises(ClientError) as stale_upload:
                    sdk.list_parts(**target, UploadId=uploads[0])

                self.assertEqual(
                    stale_upload.exception.response["Error"]["Code"], "NoSuchUpload"
                )

                sdk.put_object(**target, Body=bytes([cycle]))

                with contextlib.closing(sdk.get_object(**target)["Body"]) as body:
                    self.assertEqual(body.read(), bytes([cycle]))

                if cycle == 0:
                    wrong_credentials(fresh.connection.endpoint)

                    with self.assertRaises(ClientError) as invalid:
                        sdk.list_objects_v2(
                            Bucket="photos", MaxKeys=1, ContinuationToken=token
                        )

                    self.assertEqual(
                        invalid.exception.response["ResponseMetadata"][
                            "HTTPStatusCode"
                        ],
                        400,
                    )
