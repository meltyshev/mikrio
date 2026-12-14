import sys
from contextlib import closing

import boto3

with closing(boto3.client("s3")) as s3:
    pages = s3.get_paginator("list_objects_v2")

    for page in pages.paginate(Bucket=sys.argv[1]):
        for item in page.get("Contents", []):
            print(item["Key"])
