import sys
from pathlib import Path
from tempfile import TemporaryDirectory

from mikrio import Store

source = Path(sys.argv[1])
destination = Path(sys.argv[2])
chunk_bytes = 256 * 1024

with (
    TemporaryDirectory() as directory,
    Store.open(directory=directory) as store,
):
    store.create_bucket(bucket="exports")

    with source.open("rb") as upload:
        store.put_object(bucket="exports", key=source.name, body=upload)

    result = store.get_object(bucket="exports", key=source.name)
    written = 0

    with result.body as body, destination.open("xb") as download:
        while (chunk := body.read_chunk(max_bytes=chunk_bytes)) is not None:
            written += download.write(chunk)

    if written != result.content_length:
        raise OSError("download length differs from the stored object")

print(f"Copied {written} bytes")
