from contextlib import closing
from tempfile import TemporaryDirectory

import boto3
from boto3.s3.transfer import TransferConfig
from botocore.config import Config
from mikrio import Store

part_bytes = 5 * 1024 * 1024

with (
    TemporaryDirectory() as directory,
    Store.open(directory=directory) as store,
):
    store.create_bucket(bucket="exports")

    with store.listen() as server:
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

        transfer = TransferConfig(
            multipart_threshold=part_bytes,
            multipart_chunksize=part_bytes,
            preferred_transfer_client="classic",
        )

        with closing(client):
            client.upload_file(
                "export.bin",
                "exports",
                "export.bin",
                Config=transfer,
            )

    result = store.head_object(bucket="exports", key="export.bin")
    print(f"Uploaded {result.content_length} bytes")
