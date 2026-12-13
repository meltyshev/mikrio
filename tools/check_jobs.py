"""Require successful CI jobs for the selected workflow run."""

import json
import os
from collections.abc import Mapping


def failed_jobs(
    results: Mapping[str, Mapping[str, object]], *, event: str, release: bool
) -> list[str]:
    required = {"dependencies", "sdk", "native"}

    if event == "schedule":
        required.add("runtimes")
    else:
        required.update({"lint", "rust"})

    if release:
        required.update({"runtimes", "sources", "assemble"})

    return sorted(
        name for name in required if results.get(name, {}).get("result") != "success"
    )


if __name__ == "__main__":
    failed = failed_jobs(
        json.loads(os.environ["CHECK_RESULTS"]),
        event=os.environ["CHECK_EVENT"],
        release=os.environ["CHECK_RELEASE"] == "true",
    )

    if failed:
        raise SystemExit("Required checks did not pass: " + ", ".join(failed))
