from mikrio import Store

with Store.open(directory="./storage") as store:
    store.create_bucket(bucket="notes")

    store.put_object(
        bucket="notes",
        key="hello.txt",
        body=b"Hello from mikrio!",
        content_type="text/plain",
    )
