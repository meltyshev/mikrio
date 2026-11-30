from tempfile import TemporaryDirectory

from mikrio import StorageError, Store

with (
    TemporaryDirectory() as directory,
    Store.open(directory=directory) as store,
):
    store.create_bucket(bucket="reports")

    for payload in (b"first report", b"second report"):
        try:
            store.put_object(
                bucket="reports",
                key="daily.txt",
                body=payload,
                if_none_match="*",
            )
        except StorageError as error:
            if error.code != "PreconditionFailed":
                raise

            print("daily.txt already exists")

    result = store.get_object(bucket="reports", key="daily.txt")

    with result.body as body:
        print(body.read_all(max_bytes=1024).decode("utf-8"))
