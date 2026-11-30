import unittest
from contextlib import closing
from tempfile import TemporaryDirectory

import boto3
from botocore.config import Config
from mikrio import Store


class UploadTest(unittest.TestCase):
    def test_uploaded_note_can_be_read(self) -> None:
        directory = self.enterContext(TemporaryDirectory())
        store = self.enterContext(Store.open(directory=directory))
        server = self.enterContext(store.listen())

        client = boto3.client(
            "s3",
            endpoint_url=server.endpoint,
            region_name=server.region,
            aws_access_key_id=server.credentials.access_key_id,
            aws_secret_access_key=server.credentials.secret_access_key,
            config=Config(
                signature_version="s3v4",
                s3={"addressing_style": "path"},
            ),
        )

        self.addCleanup(client.close)
        client.create_bucket(Bucket="notes")
        client.put_object(Bucket="notes", Key="hello.txt", Body=b"hello")

        result = client.get_object(Bucket="notes", Key="hello.txt")

        with closing(result["Body"]) as body:
            self.assertEqual(body.read(), b"hello")
