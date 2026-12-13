import unittest
from contextlib import closing

from botocore.exceptions import ClientError
from mikrio.testing import s3_test


class UploadTest(unittest.TestCase):
    def test_retry(self) -> None:
        with s3_test(buckets=["photos"]) as fixture:
            client = fixture.boto3_client(total_attempts=1)
            target = {"Bucket": "photos", "Key": "cover.jpg"}

            fixture.arm(
                {
                    "id": "transient",
                    "match": {"operation": "PutObject", "bucket": "photos"},
                    "action": {"type": "fail", "code": "SlowDown"},
                }
            )

            with self.assertRaises(ClientError) as rejected:
                client.put_object(**target, Body=b"photo")

            code = rejected.exception.response["Error"]["Code"]
            self.assertEqual(code, "SlowDown")
            client.put_object(**target, Body=b"photo")

            with closing(client.get_object(**target)["Body"]) as body:
                self.assertEqual(body.read(), b"photo")

            events = fixture.events(operation="PutObject")
            self.assertEqual([item.status for item in events.items], [503, 200])
