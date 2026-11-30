from mikrio import Store

with Store.open(directory="./storage", create_if_missing=False) as store:
    result = store.get_object(bucket="notes", key="hello.txt")

    with result.body as body:
        message = body.read_all(max_bytes=1024)

print(message.decode("utf-8"))
