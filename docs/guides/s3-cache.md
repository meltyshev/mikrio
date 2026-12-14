---
description: Read an S3 object twice, then pin a copy for offline use.
---

# Cache an S3 object with boto3

Read an S3 object twice, then pin a copy for offline use. Each read prints the
SHA-256 digest and shows how many bytes came from S3 and from disk.

## Install the packages

[Build the Python wheel](../building.md#native-distributions) for your platform.
From the repository root, install it and classic boto3 in a fresh virtual
environment without `awscrt`. Keep only the matching wheel in `dist/`.

```sh
python -m pip install dist/mikrio-*.whl boto3==1.44.18
```

For the [offline listing](#list-local-objects-with-the-cli), also
[build the CLI archive](../building.md#native-distributions) and
[install it on your PATH](../operations.md#cli).

## Prepare the download

Choose a small file you can read in an existing S3 bucket. Use a single-part
upload in S3 Standard with SSE-S3 encryption and no `Cache-Control: no-store`.
Configure your AWS credentials for the download.

Save this as [`cache_object.py`](../../examples/python/cache_object.py) in a
private working directory. For the offline listing, save
[`list_objects.py`](../../examples/python/list_objects.py) in the same
directory.

Replace the bucket, key, region, and 12-digit bucket owner account ID in
`cache_object.py`. The boto3 client sends requests through mikrio in the same
process.

```python
--8<-- "examples/python/cache_object.py"
```

## Compare two reads

Run the same command twice. The first run creates `photos-data`.

```sh
python cache_object.py read
python cache_object.py read
```

The first read downloads the file. The second uses a HEAD request to check that
the object is unchanged, then reads the bytes from disk. Compare the digests.
For an unchanged, cacheable 1 MiB file, expect these counts.

| Read             | Remote bytes | Local bytes | S3 requests |
| ---------------- | -----------: | ----------: | ----------: |
| First            |      1048576 |           0 |           1 |
| Second           |            0 |     1048576 |           1 |
| Offline with pin |            0 |     1048576 |           0 |

For repeated reads on one online connection, pass `freshness="Ttl"` and
`ttl_seconds=300` to `S3Store.open` to allow up to five minutes of
[reuse without a HEAD](../api.md#freshness-and-retention). Use this only if you
can tolerate stale data and permissions for that long.

## Read offline

Pin the object while connected. A pin keeps the snapshot through
[cache eviction](../operations.md#cache-administration).

```sh
python cache_object.py pin
```

Once the command prints the pinned key, disconnect and read the file again.

```sh
python cache_object.py offline
```

Expect the pinned file's digest and `S3 requests: 0`. Run `pin` again online to
refresh the snapshot. Offline reads need a complete object, even for a byte
range. If the copy is missing, boto3 receives HTTP 503.

Keep the directory private. A pinned copy can outlive access to the bucket.

## List local objects with the CLI

An existing boto3 program can use the same directory. `list_objects.py` uses the
standard boto3 client.

```python
--8<-- "examples/python/list_objects.py"
```

Run the script through [`mikrio s3 run`](../operations.md#s3-connections).
Substitute your bucket in both places and use the same region and owner as
before.

```sh
mikrio s3 run ./photos-data --bucket field-photos --region eu-west-1 \
  --expected-bucket-owner 123456789012 --offline -- \
  python list_objects.py field-photos
```

Expect the pinned key. The offline listing only shows locally available objects.
To save new files while disconnected, [queue an upload](offline-upload.md).
