import os
from contextlib import closing
from urllib.parse import urlsplit

import boto3
from botocore.config import Config
from botocore.exceptions import ClientError

endpoint = os.environ["MIKRIO_S3_ENDPOINT"]
port = urlsplit(endpoint).port
region = os.environ["MIKRIO_S3_REGION"]
access = os.environ["MIKRIO_S3_ACCESS_KEY_ID"]
secret = os.environ["MIKRIO_S3_SECRET_ACCESS_KEY"]

if (
    not port
    or endpoint != f"http://127.0.0.1:{port}"
    or region != "us-east-1"
    or os.environ["MIKRIO_S3_PATH_STYLE"] != "true"
    or not access
    or not secret
):
    raise ValueError("Invalid fixture settings")

os.environ["AWS_CONFIG_FILE"] = os.devnull
os.environ["AWS_SHARED_CREDENTIALS_FILE"] = os.devnull

client = boto3.Session().client(
    "s3",
    endpoint_url=endpoint,
    region_name=region,
    aws_access_key_id=access,
    aws_secret_access_key=secret,
    config=Config(
        s3={"addressing_style": "path"},
        retries={"total_max_attempts": 1},
        proxies={},
    ),
)

with closing(client):
    target = {"Bucket": "photos", "Key": "cover.jpg"}

    try:
        client.put_object(**target, Body=b"photo")
    except ClientError as error:
        if error.response["Error"]["Code"] != "SlowDown":
            raise
    else:
        raise AssertionError("Expected a transient failure")

    client.put_object(**target, Body=b"photo")

    with closing(client.get_object(**target)["Body"]) as body:
        assert body.read() == b"photo"
