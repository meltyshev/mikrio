---
description: Run a real S3 PUT and GET in a Python test.
---

# Test S3 uploads locally with boto3

Run a real S3 PUT and GET in a Python test. Each test gets its own empty store
and a loopback listener on an available port. The listener supplies its own
credentials, so the test can run without an AWS account or a shared test bucket.

## Install the packages

Use a supported [CPython environment](../../SUPPORT.md#platforms).

```sh
python -m pip install mikrio boto3
```

## Test the upload

Save this as [`test_upload.py`](../../examples/python/test_upload.py). If your
application already accepts an S3 client, pass this client to its upload
function in place of the call to `put_object`.

```python
--8<-- "examples/python/test_upload.py"
```

## Run the test

```sh
python -m unittest -v test_upload
```

A passing run ends with `OK`. The test closes the response body and client
before shutting down the listener and removing the temporary store.

Keep the endpoint, region, and both credential fields together when moving this
setup into a fixture. The endpoint sends requests to mikrio, the region and keys
sign them, and path-style addressing places the bucket in the URL path. See
[S3 compatibility](../compatibility.md) for the operations you can test. To
reject the first PUT and check the next attempt,
[test S3 retries with boto3](testing-python.md).
