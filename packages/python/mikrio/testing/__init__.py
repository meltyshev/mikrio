"""Experimental, synchronous S3 fixtures for local integration tests."""

from __future__ import annotations

import threading
from concurrent.futures import Future
from types import TracebackType
from typing import Any, Literal, Self
from urllib.parse import urlsplit

from .. import _native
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
from .._s3 import create_client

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


_DEFAULT = object()


class _ClientSettings(dict[str, str]):
    def __repr__(self) -> str:
        return "S3 client settings [REDACTED]"


def _client(settings: dict[str, str], total_attempts: int | None) -> Any:
    endpoint = settings["endpoint_url"]
    port = urlsplit(endpoint).port

    if not port or endpoint != f"http://127.0.0.1:{port}":
        raise ValueError("invalid fixture endpoint")

    client = create_client(settings, total_attempts)

    def check_origin(request: Any, **kwargs: Any) -> None:
        if not request.url.startswith(endpoint + "/"):
            raise ValueError("unexpected S3 request origin")

    client.meta.events.register("before-send.s3", check_origin)
    return client


class S3Test:
    """One private listener. Use a context manager or close explicitly."""

    def __init__(self, handle: S3TestCleanup) -> None:
        self._handle = handle
        self._lock = threading.Lock()
        self._clients: list[Any] | None = []
        self._released: Future[tuple[BaseException, ...]] = Future()

    def _check_ready(self) -> None:
        if self._clients is None:
            raise _error("InvalidState", closed=self._handle.closed)

    @property
    def fixture_id(self) -> str:
        return self._handle.fixture_id

    @property
    def connection(self) -> S3Connection:
        """Detached signing settings remain readable after close."""
        return self._handle.connection

    def client_kwargs(self) -> dict[str, str]:
        """Return private endpoint and credentials for a caller-owned client."""
        connection = self.connection

        return _ClientSettings(
            endpoint_url=connection.endpoint,
            region_name=connection.region,
            aws_access_key_id=connection.credentials.access_key_id,
            aws_secret_access_key=connection.credentials.secret_access_key,
        )

    def boto3_client(self, *, total_attempts: object = _DEFAULT) -> Any:
        """Create an owned boto3 client. Callers must close their response bodies."""
        attempts = None

        if total_attempts is not _DEFAULT:
            if type(total_attempts) is not int or total_attempts < 1:
                raise ValueError("total_attempts must be a positive integer")

            attempts = total_attempts

        self._check_ready()
        client = _client(self.client_kwargs(), attempts)

        with self._lock:
            if self._clients is not None:
                self._clients.append(client)
                return client

        client.close()
        raise _error("InvalidState", closed=self._handle.closed)

    def arm(self, rule: dict[str, Any]) -> None:
        """Append one expectation before starting the matching requests."""
        self._check_ready()
        self._handle.arm(rule)

    def events(self, **filters: object) -> EventPage:
        """Read a page of terminal attempts, advancing past nonmatches."""
        self._check_ready()
        return self._handle.events(filters)

    def verify(self) -> Verification:
        """Check expectations now without closing the fixture."""
        self._check_ready()
        return self._handle.verify()

    def close(self) -> Verification:
        """Release owned clients, verify and dispose. Retry unconfirmed cleanup."""
        # Reject inherited state before touching a possibly inherited lock.
        self._handle.check_process()

        with self._lock:
            clients, self._clients = self._clients, None

        # Release each client once. All waiters observe the same failures,
        # including callers arriving after a retry through the cleanup handle.
        if clients is not None:
            failures: list[BaseException] = []

            try:
                for client in clients:
                    try:
                        client.close()
                    except BaseException as error:
                        failures.append(error)
            finally:
                self._released.set_result(tuple(failures))

        errors = self._released.result()

        if not errors:
            return self._handle.close()

        try:
            self._handle.close()
        except BaseException as error:
            errors = (*errors, error)

        raise BaseExceptionGroup("S3 fixture shutdown failed", errors)

    def __enter__(self) -> Self:
        self._handle.check_process()
        self._check_ready()
        return self

    def __exit__(
        self,
        exception_type: type[BaseException] | None,
        exception: BaseException | None,
        traceback: TracebackType | None,
    ) -> Literal[False]:
        try:
            self.close()
        except BaseException as cleanup:
            if exception is None:
                raise

            _native.chain_s3_cleanup(exception, cleanup)

        return False


def _error(code: str, *, closed: bool) -> S3TestError:
    error = S3TestError(code)
    error.code = code
    error.closed = closed
    error.oldest = error.in_flight = error.rules = None
    error.open_error = error.verification_error = error.cleanup = None
    return error


def s3_test(**options: object) -> S3Test:
    """Start an empty fixture, pass buckets and rules, or pass one parsed scenario."""

    if options.keys() == {"scenario"}:
        scenario = options["scenario"]
    elif options.keys() <= {"buckets", "rules"}:
        scenario = {"schemaVersion": 1, **options}
    else:
        raise _error("InvalidScenario", closed=True)

    handle = _native.start_s3_test(scenario)

    try:
        return S3Test(handle)
    except BaseException as error:
        try:
            handle.close()
        except BaseException as cleanup:
            _native.chain_s3_cleanup(error, cleanup)

        raise
