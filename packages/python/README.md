# mikrio

Embedded object storage for Python, with an optional S3-compatible HTTP
listener.

```python
from mikrio import Store

with Store.open(directory="./storage") as store:
    store.create_bucket(bucket="photos")
    store.put_object(bucket="photos", key="hello.txt", body=b"Hello, world!")
```

Operations are synchronous and use keyword-only arguments. Use context managers
or explicitly close stores, listeners, and response bodies. The wheel includes
type stubs, `py.typed`, and the matching SQLite companion; keep the package
intact.

For an existing AWS S3 bucket, use `S3Store` to
[cache reads](https://meltyshev.github.io/mikrio/guides/s3-cache/), pin files
for offline use, and queue uploads. Call `store.boto3_client()` to use classic
boto3 in the same process.

## Experimental S3 tests

`mikrio.testing` starts a disposable S3 endpoint in the current process. Install
boto3 separately to use the client helper.

```python
from mikrio.testing import s3_test

with s3_test(buckets=["photos"]) as s3:
    client = s3.boto3_client(total_attempts=1)
    client.put_object(Bucket="photos", Key="cover.jpg", Body=b"picture")
    page = s3.events(operation="PutObject", bucket="photos", key="cover.jpg")
    assert [event.status for event in page.items] == [200]
```

Pass `buckets` and `rules`, or a parsed `scenario` with `schemaVersion: 1`. Use
the original JSON field names in scenarios and in `s3.arm(rule)`. `events` also
accepts `rule_id`, `after`, and `limit`. Pass `page.next` as `after` to
continue. `verify()` checks expectations without closing. Context exit calls
`close()`, which returns final rule counts on success. Close manually if you
skip the context manager. Create a fresh fixture in each process.

`boto3_client()` uses a private session, explicit credentials, SigV4, and
path-style addressing. It keeps SDK retry defaults unless you set
`total_attempts`, which includes the initial request and selects standard mode.
The fixture closes these clients. You own response bodies and clients you
construct from the detached endpoint, region, and credentials in
`client_kwargs()`. Keep these settings and `connection` private.

`S3TestError` includes `code`, `closed`, and, when available, `rules`. On
`CleanupFailed`, retry `error.cleanup.close()`. Inspect `open_error` and
`verification_error` for the underlying failures. A context body exception
remains primary, with teardown errors in its exception context.

To opt in to an empty fixture per test, install pytest and put
`pytest_plugins = ["mikrio.testing.pytest"]` in your root `conftest.py`. Request
`mikrio_s3` as a test argument. Teardown verifies and closes it. See the
[retry example](https://meltyshev.github.io/mikrio/guides/testing-python/).

See the [project documentation](https://meltyshev.github.io/mikrio/) for the
API, compatibility, platform limits, and backup and recovery.

Licensed under Apache-2.0. Native dependencies have separate bundled notices.
