---
description: Reject the first upload and check that the retry saved the file.
---

# Test S3 retries with boto3

Reject the first upload and check that the retry saved the file. The
experimental `mikrio.testing` module gives each test its own S3 endpoint,
credentials, and temporary store.

## Install the packages

[Build the Python wheel](../building.md#native-distributions) for your platform.
From the repository root, install it and boto3 in a fresh virtual environment.
Keep only the matching wheel in `dist/`.

```sh
python -m pip install dist/mikrio-*.whl boto3==1.44.18
```

## Test the upload

Save this as [`test_s3_fixture.py`](../../examples/python/test_s3_fixture.py).
The fixture creates the `photos` bucket. Set `total_attempts=1` so the test sees
the first `SlowDown` error and decides when to retry.

```python
--8<-- "examples/python/test_s3_fixture.py"
```

## Run the test

```sh
python -m unittest -v test_s3_fixture
```

A passing run ends with `OK`. The test checks the downloaded bytes and the two
PUT responses, 503 and 200. It closes the response body. The context manager
closes the client, verifies the rule, and removes the store.

For pytest, add `pytest_plugins = ["mikrio.testing.pytest"]` to the root
`conftest.py` and request `mikrio_s3` as a test argument. Each test starts with
an empty store, so create the bucket before writing. See the
[pytest and pytest-xdist example](../../tests/sdk/pytest/test_workers.py) and
[other failure scenarios](testing.md).
