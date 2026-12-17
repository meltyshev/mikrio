"""One isolated measurement process. Setup and installation are external."""

import contextlib
import io
import json
import math
import os
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit


class Source(io.RawIOBase):
    def __init__(self, size: int) -> None:
        self.size = size
        self.position = 0

    def tell(self) -> int:
        return self.position

    def seekable(self) -> bool:
        return True

    def readable(self) -> bool:
        return True

    def seek(self, offset: int, whence: int = 0) -> int:
        if whence not in (os.SEEK_SET, os.SEEK_CUR, os.SEEK_END):
            raise ValueError("invalid seek origin")

        position = (0, self.position, self.size)[whence] + offset

        if not 0 <= position <= self.size:
            raise ValueError("invalid seek")

        self.position = position
        return position

    def read(self, size: int = -1) -> bytes:
        if size < 0:
            raise ValueError("unbounded read")

        count = min(self.size - self.position, size, 65536)
        self.position += count
        return bytes(count)


def resources() -> dict[str, int]:
    proc = Path("/proc/self")
    descriptors = []

    for path in (proc / "fd").iterdir():
        # The directory iterator itself may already have closed.
        with contextlib.suppress(FileNotFoundError):
            descriptors.append(os.readlink(path))

    threads = list((proc / "task").iterdir())
    children = 0

    for thread in threads:
        # A runtime thread can exit between enumeration and this read.
        with contextlib.suppress(FileNotFoundError):
            children += len((thread / "children").read_text().split())

    return {
        "fd": len(descriptors),
        "threads": len(threads),
        "sockets": sum(target.startswith("socket:") for target in descriptors),
        "children": children,
        "directories": len(list(Path(os.environ["TMPDIR"]).iterdir())),
    }


def cycles(cli: str) -> dict[str, Any]:
    import resource

    from mikrio.testing import s3_test

    warm: list[float] = []
    cold: list[float] = []
    lifetime: list[float] = []
    residual = [resources()]

    with s3_test():
        pass

    for _ in range(100):
        start = time.monotonic_ns()

        with s3_test():
            warm.append((time.monotonic_ns() - start) / 1e6)

        lifetime.append((time.monotonic_ns() - start) / 1e6)

        start = time.monotonic_ns()

        with subprocess.Popen(
            [cli, "test", "stdio"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        ) as child:
            assert child.stdin and child.stdout
            watchdog = threading.Timer(30, child.kill)
            watchdog.start()

            try:
                child.stdin.write(
                    b'{"schemaVersion":1,"id":1,"op":"open","args":{"scenario":{"schemaVersion":1}}}\n'
                )

                child.stdin.flush()
                ready = json.loads(child.stdout.readline())
                assert ready["id"] == 1 and ready["result"]["pathStyle"]
                cold.append((time.monotonic_ns() - start) / 1e6)

                rest, _ = child.communicate(
                    b'{"schemaVersion":1,"id":2,"op":"close"}\n', timeout=30
                )

                closed = json.loads(rest)
                assert closed["id"] == 2 and closed["result"]["closed"]
                assert child.returncode == 0
            finally:
                watchdog.cancel()
                watchdog.join()

                if child.poll() is None:
                    child.kill()

                child.wait()

        residual.append(resources())

    def percentiles(values: list[float]) -> dict[str, float]:
        ordered = sorted(values)

        return {
            f"p{percent}": ordered[math.ceil(percent * len(ordered) / 100) - 1]
            for percent in (50, 95)
        }

    return {
        "warm_ms": percentiles(warm),
        "cold_ms": percentiles(cold),
        "embedded_open_close_ms": percentiles(lifetime),
        "cli_peak_rss_kib": resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss,
        "residual": residual,
        "peak_rss_kib": resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,
    }


def throughput(binary: str) -> float:
    import boto3
    from botocore.config import Config

    with subprocess.Popen(
        [binary],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    ) as child:
        assert child.stdout

        try:
            endpoint, access, secret = [
                child.stdout.readline().strip() for _ in range(3)
            ]

            port = urlsplit(endpoint).port

            if not port or endpoint != f"http://127.0.0.1:{port}":
                raise ValueError("invalid listener endpoint")

            if not access or not secret:
                raise ValueError("invalid listener settings")

            def check_origin(request: Any, **kwargs: Any) -> None:
                if not request.url.startswith(endpoint + "/"):
                    raise ValueError("unexpected listener request origin")

            sdk = boto3.Session().client(
                "s3",
                endpoint_url=endpoint,
                region_name="us-east-1",
                aws_access_key_id=access,
                aws_secret_access_key=secret,
                config=Config(
                    proxies={},
                    signature_version="s3v4",
                    s3={"addressing_style": "path"},
                    retries={"total_max_attempts": 1},
                ),
            )

            with contextlib.closing(sdk):
                sdk.meta.events.register("before-send.s3", check_origin)
                target = {"Bucket": "photos", "Key": "load"}
                payload = bytes(65536)

                # Longer samples reduce the effect of brief stalls on shared runners.
                iterations = 1000
                start = time.monotonic()

                for _ in range(iterations):
                    sdk.put_object(**target, Body=payload)
                    result = sdk.get_object(**target)

                    with contextlib.closing(result["Body"]) as response:
                        if response.read() != payload:
                            raise ValueError("incorrect listener readback")

                rate = 2 * iterations / (time.monotonic() - start)

            child.communicate("\n", timeout=30)
            assert child.returncode == 0
            return rate
        finally:
            if child.poll() is None:
                child.kill()

            child.wait()


def main() -> None:
    mode, arg = sys.argv[1:]

    if mode == "versions":
        import platform
        from importlib.metadata import version

        fixture_version = version("mikrio")
        sdk_version = version("boto3")
        cli = subprocess.check_output([arg, "--version"], encoding="ascii", timeout=30)

        if cli.strip() != f"mikrio {fixture_version}":
            raise ValueError("mismatched CLI and wheel versions")

        if version("botocore") != sdk_version:
            raise ValueError("mismatched boto3 and botocore versions")

        print(json.dumps([fixture_version, sdk_version, platform.python_version()]))
    elif mode == "cycles":
        print(json.dumps(cycles(arg)))
    elif mode == "throughput":
        print(json.dumps(throughput(arg)))
    elif mode == "stream":
        import resource

        from mikrio.testing import s3_test

        size = int(arg) * 1024 * 1024

        with s3_test(buckets=["photos"]) as fixture:
            sdk = fixture.boto3_client(total_attempts=1)

            sdk.put_object(
                Bucket="photos", Key="stream", Body=Source(size), ContentLength=size
            )

            head = sdk.head_object(Bucket="photos", Key="stream")
            assert head["ContentLength"] == size

        print(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss)
    else:
        raise ValueError("unknown measurement")


if __name__ == "__main__":
    main()
