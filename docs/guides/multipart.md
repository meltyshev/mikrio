---
description:
  Use boto3's transfer manager to split a file into parts and publish the
  finished object.
---

# Upload a large file in parts with boto3

Use boto3's transfer manager to split a file into parts and publish the finished
object. This example uses 5 MiB parts and a 6 MiB input, so the upload includes
one full part and a shorter final part.

## Prepare a file

Use a fresh directory and install the packages.

```sh
python -m pip install mikrio boto3
```

Create a 6 MiB sample file in a Python session. Open it with `xb` so an existing
file is preserved.

```python
with open("export.bin", "xb") as sample:
    sample.truncate(6 * 1024 * 1024)
```

## Upload and check the size

Save this as [`upload_multipart.py`](../../examples/python/upload_multipart.py).
The client uses boto3's classic transfer manager. After the listener closes, the
native API can inspect the completed object in the same store.

```python
--8<-- "examples/python/upload_multipart.py"
```

```sh
python upload_multipart.py
```

Expect `Uploaded 6291456 bytes`. Files below the threshold use a single PUT. For
interrupted multipart uploads, configure a prefix lifecycle rule that
[expires incomplete uploads](../compatibility.md#listings-tags-and-retention).
