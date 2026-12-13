"""Check the locked Maven Central and NuGet test inputs before compilation."""

import concurrent.futures
import datetime
import email.utils
import json
import urllib.request
from xml.etree import ElementTree

from tools.artifacts import ROOT
from tools.dependencies import MINIMUM_RELEASE_AGE

SDK = ROOT / "tests/sdk"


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

    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as executor:
        list(executor.map(check_package, packages))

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
