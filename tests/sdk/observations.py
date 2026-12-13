"""Compare fixture observations independently of application assertions."""

import json
import os
import platform
import re
import subprocess
import sys
import time
import unittest
from collections.abc import Callable, Mapping
from functools import partial
from pathlib import Path
from typing import Any

MANIFEST = json.loads(Path(__file__).with_name("qualification.json").read_bytes())
COVERAGE = MANIFEST["coverage"]

# Operation, part, status, code, rule, delivery, outcome.
EXPECTED: dict[
    str, list[tuple[str, int | None, int, str | None, str | None, str, str]]
] = {
    "retry": [
        ("PutObject", None, 503, "SlowDown", "transient", "response", "NotCommitted"),
        ("PutObject", None, 200, None, None, "response", "Committed"),
    ],
    "lost-write": [
        ("PutObject", None, 200, None, "lost", "suppressed", "Committed"),
        (
            "PutObject",
            None,
            412,
            "PreconditionFailed",
            None,
            "response",
            "NotCommitted",
        ),
    ],
    "multipart": [
        ("UploadPart", 1, 200, None, "pause-first", "response", "Committed"),
        ("UploadPart", 2, 200, None, None, "response", "Committed"),
        (
            "UploadPart",
            3,
            503,
            "SlowDown",
            "retry-third-part",
            "response",
            "NotCommitted",
        ),
        (
            "UploadPart",
            3,
            503,
            "SlowDown",
            "retry-third-part",
            "response",
            "NotCommitted",
        ),
        ("UploadPart", 3, 200, None, None, "response", "Committed"),
        (
            "CompleteMultipartUpload",
            None,
            200,
            None,
            "lost-completion",
            "suppressed",
            "Committed",
        ),
        (
            "CompleteMultipartUpload",
            None,
            404,
            "NoSuchUpload",
            None,
            "response",
            "NotCommitted",
        ),
    ],
}


def terminal_events(page: dict[str, Any]) -> list[dict[str, Any]]:
    """Require the complete, unfiltered history of a bounded client case."""
    events: list[dict[str, Any]] = page["items"]

    for field in ("next", "through", "dropped", "inFlight"):
        assert type(page[field]) is int

    assert page["dropped"] == page["inFlight"] == 0
    assert page["next"] == page["through"] == len(events)
    attempts = set()
    request_ids = set()

    for seq, event in enumerate(events, 1):
        assert type(event["seq"]) is int and event["seq"] == seq
        attempt = event["attempt"]
        assert type(attempt) is int and 1 <= attempt <= len(events)
        assert attempt not in attempts
        attempts.add(attempt)
        request_id = event.get("requestId")

        if request_id is not None:
            assert isinstance(request_id, str) and re.fullmatch(
                "[0-9a-f]{32}", request_id
            )

            assert request_id not in request_ids
            request_ids.add(request_id)

    return sorted(events, key=lambda event: event["attempt"])


def compare(
    name: str,
    page: dict[str, Any],
    rules: list[dict[str, Any]],
    scenario: dict[str, Any],
) -> int:
    expected = EXPECTED[name]
    operations = {row[0] for row in expected}

    selected = [
        event for event in terminal_events(page) if event["operation"] in operations
    ]

    if name == "multipart":
        # Only the first two parts race. Completion must follow the final part.
        selected[:2] = sorted(selected[:2], key=lambda event: event["partNumber"])

    fields = (
        "operation",
        "partNumber",
        "status",
        "errorCode",
        "ruleId",
        "delivery",
        "outcome",
    )

    assert [tuple(event.get(key) for key in fields) for event in selected] == expected

    for event in selected:
        assert event.get("requestId") is not None
        assert type(event["status"]) is int
        assert event.get("partNumber") is None or type(event["partNumber"]) is int
        assert type(event["durationMs"]) is int and event["durationMs"] >= 0
        assert event.get("effect") == ("applied" if event.get("ruleId") else None)

        if event.get("ruleId") == "pause-first":
            assert type(event["delayMs"]) is int
            assert 250 <= event["delayMs"] <= event["durationMs"]
        else:
            assert event.get("delayMs") is None

    for rule, registration in zip(rules, scenario["rules"], strict=True):
        count = registration.get("times", 1)

        assert rule == dict(
            id=registration["id"], times=count, claimed=count, applied=count, missed=0
        )

        assert all(
            type(rule[key]) is int for key in ("times", "claimed", "applied", "missed")
        )

    return len(selected)


def observe(
    client: str,
    entry: str,
    scenario: str,
    sdk: str,
    runtime: str,
    check: Callable[[], int],
    *,
    env: Mapping[str, str] = os.environ,
    framework: str | None = None,
) -> dict[str, Any]:
    """Record the same controlled outcomes for installed and pipe consumers."""
    started = time.monotonic()

    try:
        actual = check()
    except Exception as error:
        result, failure = "fail", "check-failed"

        if isinstance(error, unittest.SkipTest):
            result, failure = "unsupported", "unexpected-skip"
        elif isinstance(error, subprocess.TimeoutExpired):
            failure = "timeout"

        _record(
            client,
            entry,
            scenario,
            None,
            started,
            sdk,
            runtime,
            env,
            framework,
            result,
            failure,
        )

        raise

    return _record(
        client, entry, scenario, actual, started, sdk, runtime, env, framework
    )


def _record(
    client: str,
    entry: str,
    scenario: str,
    actual: int | None,
    started: float,
    sdk: str,
    runtime: str,
    env: Mapping[str, str],
    framework: str | None,
    result: str = "pass",
    failure: str | None = None,
) -> dict[str, Any]:
    spec = MANIFEST[scenario]
    attempts = spec["attempts"]
    transfer = spec["transfer"]

    row = {
        "client": client,
        "entry": entry,
        "scenario": scenario,
        "actual": actual,
        "duration_ms": round((time.monotonic() - started) * 1000),
        "result": result,
        "case": spec["case"],
        "suite": "long" if env.get("MIKRIO_PREVIEW_LONG") == "1" else "fast",
        "fixture": env.get("MIKRIO_PREVIEW_VERSION"),
        "protocol": 1 if entry in {"pipe", "junit", "xunit"} else None,
        "os": platform.system(),
        "arch": platform.machine(),
        "sdk": sdk,
        "runtime": runtime,
        "retry": spec["retries"],
        "transport": "http",
        "transfer": transfer[client] if isinstance(transfer, dict) else transfer,
        "expected": attempts[client] if isinstance(attempts, dict) else attempts,
        "failure": failure,
    }

    if framework is not None:
        row["framework"] = framework

    if "MIKRIO_PREVIEW_RESULTS" in env:
        directory = Path(env["MIKRIO_PREVIEW_RESULTS"])
        path = directory / f"{client}-{entry}-{scenario}.json"

        with path.open("x", encoding="ascii") as output:
            json.dump(row, output)

    return row


def check_node(node: str, script: str, name: str) -> int:
    scenario = json.loads(Path(f"scenarios/{name}.json").read_bytes())

    result = subprocess.run(
        [node, script, name, "embedded"],
        input=json.dumps(scenario).encode(),
        capture_output=True,
        timeout=60,
    )

    if result.returncode:
        raise RuntimeError("installed Node scenario failed")

    snapshot = json.loads(result.stdout)
    return compare(name, snapshot, snapshot["rules"], scenario)


if __name__ == "__main__":
    node, script, sdk, runtime = sys.argv[1:]

    for name in EXPECTED:
        check = partial(check_node, node, script, name)
        observe("node", "embedded", name, sdk, runtime, check)
