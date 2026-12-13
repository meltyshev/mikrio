from types import TracebackType
from typing import Any, Literal, Self, final, overload

from .._native import (
    Event,
    EventPage,
    RuleCounts,
    S3Connection,
    S3Credentials,
    S3TestCleanup,
    S3TestError,
    Verification,
)

__all__ = [
    "Event",
    "EventPage",
    "RuleCounts",
    "S3Connection",
    "S3Credentials",
    "S3Test",
    "S3TestCleanup",
    "S3TestError",
    "Verification",
    "s3_test",
]

@final
class S3Test:
    @property
    def fixture_id(self) -> str: ...
    @property
    def connection(self) -> S3Connection: ...
    def client_kwargs(self) -> dict[str, str]: ...
    def boto3_client(self, *, total_attempts: int = ...) -> Any: ...
    def arm(self, rule: dict[str, Any]) -> None: ...
    def events(
        self,
        *,
        operation: str = ...,
        bucket: str = ...,
        key: str = ...,
        rule_id: str = ...,
        after: int = ...,
        limit: int = ...,
    ) -> EventPage: ...
    def verify(self) -> Verification: ...
    def close(self) -> Verification: ...
    def __enter__(self) -> Self: ...
    def __exit__(
        self,
        exception_type: type[BaseException] | None,
        exception: BaseException | None,
        traceback: TracebackType | None,
    ) -> Literal[False]: ...

@overload
def s3_test(
    *, buckets: list[str] = ..., rules: list[dict[str, Any]] = ...
) -> S3Test: ...
@overload
def s3_test(*, scenario: dict[str, Any]) -> S3Test: ...
