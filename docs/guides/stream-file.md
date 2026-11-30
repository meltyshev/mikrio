---
description: Copy a file through an embedded store with bounded reads.
---

# Stream a large file in Python

Copy a file through an embedded store with bounded reads. Pass an open binary
file to `put_object`, then read the stored object in chunks of at most 256 KiB.
This also works for empty files.

## Copy the file

Install `mikrio` with `python -m pip install mikrio`. Save this as
[`stream_file.py`](../../examples/python/stream_file.py).

```python
--8<-- "examples/python/stream_file.py"
```

From a fresh directory containing the script, copy the script itself. You can
substitute a larger source file and a new output path.

```sh
python stream_file.py stream_file.py stream-copy.txt
```

The script prints the byte count and leaves `stream-copy.txt` on disk. Opening
the destination with `xb` protects an existing file. A failed download can leave
a partial copy. The temporary store closes when the script exits.

For an application that already speaks S3, see
[multipart file uploads with boto3](multipart.md).
