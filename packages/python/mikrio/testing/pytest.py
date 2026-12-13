"""Opt in with pytest_plugins = ["mikrio.testing.pytest"]."""

from collections.abc import Iterator

import pytest

from . import S3Test, s3_test


@pytest.fixture
def mikrio_s3() -> Iterator[S3Test]:
    """Start empty for each test and verify and dispose during teardown."""

    with s3_test() as fixture:
        yield fixture
