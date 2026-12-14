import argparse
import hashlib
from contextlib import closing

from mikrio import S3Store

parser = argparse.ArgumentParser()
parser.add_argument("action", choices=["read", "pin", "offline"])
action = parser.parse_args().action

bucket = "field-photos"
key = "originals/4217.jpg"

with S3Store.open(
    directory="./photos-data",
    bucket=bucket,
    region="eu-west-1",
    expected_bucket_owner="123456789012",
    offline=action == "offline",
) as store:
    if action == "pin":
        store.pin_object(bucket=bucket, key=key)
        print(f"Pinned {key}")
    else:
        s3 = store.boto3_client()
        result = s3.get_object(Bucket=bucket, Key=key)
        digest = hashlib.sha256()

        with closing(result["Body"]) as body:
            while chunk := body.read(256 * 1024):
                digest.update(chunk)

        stats = store.get_cache_stats()
        print(digest.hexdigest())
        print(f"Remote bytes: {stats.remote_read_bytes}")
        print(f"Local bytes: {stats.local_read_bytes}")
        print(f"S3 requests: {stats.remote_requests}")
