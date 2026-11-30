from contextlib import closing
from tempfile import TemporaryDirectory

import boto3
from botocore.config import Config
from mikrio import CorsRule, Store

with (
    TemporaryDirectory() as directory,
    Store.open(directory=directory) as store,
):
    store.create_bucket(bucket="uploads")

    rule = CorsRule(
        allowed_origins=["http://127.0.0.1:8001"],
        allowed_methods=["PUT"],
        allowed_headers=["Content-Type"],
    )

    store.put_bucket_cors(bucket="uploads", cors_rules=[rule])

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

        with closing(client):
            url = client.generate_presigned_url(
                "put_object",
                Params={
                    "Bucket": "uploads",
                    "Key": "note.txt",
                    "ContentType": "text/plain",
                },
                ExpiresIn=300,
            )

        print(url)
        input("Press Enter after the browser reports Uploaded. ")

    result = store.head_object(bucket="uploads", key="note.txt")
    print(f"Stored {result.content_length} bytes")
