"""Exercise service endpoint discovery without dispatching to an AWS bucket."""

import io
import os
import sys
from contextlib import closing

import boto3
from botocore.exceptions import ClientError

with closing(boto3.client("s3")) as client:
    assert client.meta.endpoint_url == os.environ["AWS_ENDPOINT_URL_S3"]
    assert client.meta.endpoint_url.startswith("http://127.0.0.1:")

    try:
        client.get_object(Bucket="another-bucket", Key="probe")
    except ClientError as error:
        assert error.response["Error"]["Code"] == "AccessDenied"
        response = error.response["ResponseMetadata"]
        assert response["RetryAttempts"] == 0
        headers = response["HTTPHeaders"]
        assert ("x-mikrio-offline" in headers) == ("--offline" in sys.argv)
    else:
        raise AssertionError("cross-bucket read reached the origin")

    if "--write-mode" in sys.argv:
        bucket = "field-photos"
        key = "python/large"
        data = b"x" * (9 << 20)

        if "--no-worker" in sys.argv:
            client.upload_fileobj(io.BytesIO(data), bucket, key)

        result = client.get_object(Bucket=bucket, Key=key)
        headers = result["ResponseMetadata"]["HTTPHeaders"]
        assert headers["x-mikrio-delivery-state"] == "Pending"
        assert ("x-mikrio-offline" in headers) == ("--offline" in sys.argv)

        with result["Body"] as body:
            assert body.read() == data
