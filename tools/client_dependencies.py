"""Check the locked Maven Central and NuGet test inputs before compilation."""

import datetime
import email.utils
import json
import time
import urllib.error
import urllib.request
from xml.etree import ElementTree

from tools.artifacts import ROOT
from tools.dependencies import MINIMUM_RELEASE_AGE

SDK = ROOT / "tests/sdk"
RETRY_BUDGET_SECONDS = 120.0


def retry_delay(value: str | None, fallback: int) -> float:
    """Retry-After can be a number of seconds or an HTTP date."""
    if not value:
        return fallback

    try:
        if value.isdecimal():
            return int(value)
        return email.utils.parsedate_to_datetime(value).timestamp() - time.time()
    except (ValueError, OverflowError):
        return fallback


def check_releases(packages: list[tuple[str, str, str]]) -> None:
    # Keep one request in flight and bound the wait across the entire audit.
    remaining = RETRY_BUDGET_SECONDS
    for package in packages:
        for backoff in (5, 10, 20, None):
            try:
                check_package(package)
                break
            except (ConnectionResetError, urllib.error.HTTPError) as error:
                retry_after = None
                if isinstance(error, urllib.error.HTTPError):
                    error.close()
                    if error.code != 429:
                        raise
                    retry_after = error.headers.get("Retry-After")

                if backoff is None:
                    raise

                delay = max(1, retry_delay(retry_after, backoff))
                if delay > remaining:
                    raise

                remaining -= delay
                print(
                    f"Retrying {package[0]} metadata for {package[1]} in {delay:g}s",
                    flush=True,
                )
                time.sleep(delay)


def check_package(package: tuple[str, str, str]) -> None:
    ecosystem, name, version = package

    if ecosystem == "NuGet":
        url = f"https://api.nuget.org/v3/registration5-semver1/{name.lower()}/{version}.json"

        with urllib.request.urlopen(url, timeout=45) as response:
            metadata = json.load(response)

        if not metadata["listed"]:
            raise ValueError(f"{name} {version} is unlisted")

        published = datetime.datetime.fromisoformat(metadata["published"])
    else:
        group, artifact = name.split(":")

        path = (
            f"{group.replace('.', '/')}/{artifact}/{version}/{artifact}-{version}.pom"
        )

        request = urllib.request.Request(
            f"https://repo.maven.apache.org/maven2/{path}", method="HEAD"
        )

        with urllib.request.urlopen(request, timeout=45) as response:
            published = email.utils.parsedate_to_datetime(
                response.headers["Last-Modified"]
            )

    if datetime.datetime.now(datetime.UTC) - published < MINIMUM_RELEASE_AGE:
        raise ValueError(f"{name} {version} is less than 72 hours old")


def main() -> None:
    lock = json.loads((SDK / "dotnet/packages.lock.json").read_bytes())

    packages = [
        ("NuGet", name, item["resolved"])
        for name, item in lock["dependencies"]["net10.0"].items()
    ]

    metadata = ElementTree.parse(SDK / "java/gradle/verification-metadata.xml")

    for component in metadata.findall(".//{*}component"):
        name = f"{component.attrib['group']}:{component.attrib['name']}"
        packages.append(("Maven", name, component.attrib["version"]))

    check_releases(packages)

    queries = [
        {"package": {"ecosystem": ecosystem, "name": name}, "version": version}
        for ecosystem, name, version in packages
    ]

    request = urllib.request.Request(
        "https://api.osv.dev/v1/querybatch",
        data=json.dumps({"queries": queries}).encode(),
        headers={"Content-Type": "application/json"},
    )

    with urllib.request.urlopen(request, timeout=45) as response:
        results = json.load(response)["results"]

    findings = [
        f"{name} {version}: {advisory['id']}"
        for (_, name, version), result in zip(packages, results, strict=True)
        for advisory in result.get("vulns", [])
    ]

    if findings:
        raise SystemExit("\n".join(findings))

    print(f"Checked {len(packages)} locked client inputs.")


if __name__ == "__main__":
    main()
