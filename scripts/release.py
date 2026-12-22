#!/usr/bin/env python3
"""Validate and publish the explicitly supported crates, in dependency order."""
import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
import time
import urllib.error
import urllib.request

PACKAGES = (
    "tapestry-protocol", "tapestry-core", "tapestry-agent-codex",
    "tapestry-sandbox", "tapestry-adapter-agui", "tapestry-adapter-a2a",
    "tapestry-adapter-cli", "tapestry-cli", "tapestry-server",
)
REPOSITORY = "https://github.com/TapestryWorks/tapestry"
VERSION_RE = re.compile(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")


def validate(metadata, tag):
    packages = {p["name"]: p for p in metadata["packages"]}
    if set(packages) != set(PACKAGES):
        raise ValueError("workspace package allowlist differs")
    version = packages[PACKAGES[0]]["version"]
    if not VERSION_RE.fullmatch(version) or tag != "v" + version:
        raise ValueError("tag must equal v<workspace stable semver>")
    graph = {}
    for name, package in packages.items():
        if (package["version"] != version or package["publish"] != ["crates-io"]
                or package["repository"] != REPOSITORY):
            raise ValueError(f"{name}: unexpected version, registry or repository")
        bins = {t["name"] for t in package.get("targets", []) if "bin" in t["kind"]}
        if bins - ({"tapestry-cli"} if name == "tapestry-cli" else
                   {"tapestry-server"} if name == "tapestry-server" else set()):
            raise ValueError(f"{name}: unexpected binary target")
        graph[name] = set()
        for dep in package["dependencies"]:
            if dep["name"] in packages:
                if dep["req"] != "=" + version or not dep.get("path"):
                    raise ValueError(f"{name}: internal dependency must be exact version and path")
                if dep["kind"] != "dev":
                    graph[name].add(dep["name"])
    result = []
    while graph:
        ready = [name for name in PACKAGES if name in graph and not graph[name]]
        if not ready:
            raise ValueError("cyclic release dependencies")
        for name in ready:
            del graph[name]
        for deps in graph.values():
            deps.difference_update(ready)
        result.extend(ready)
    return version, result


def get(url, *, missing=False):
    req = urllib.request.Request(url, headers={"User-Agent": "TapestryWorks release verification"})
    try:
        with urllib.request.urlopen(req, timeout=30) as response:
            data = response.read(20 * 1024 * 1024 + 1)
            if len(data) > 20 * 1024 * 1024:
                raise ValueError("registry response too large")
            return data
    except urllib.error.HTTPError as exc:
        if missing and exc.code == 404:
            return None
        raise


def entries(name):
    data = get(f"https://index.crates.io/{name[:2]}/{name[2:4]}/{name}", missing=True)
    return [] if data is None else [json.loads(line) for line in data.splitlines()]


def file_map(data, name, version):
    """Compare archived source, not generated lockfile (resolution may evolve)."""
    prefix = f"{name}-{version}/"
    files = {}
    seen = set()
    expanded = 0
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        for member in archive:
            if member.isdir():
                continue
            if not member.isfile() or not member.name.startswith(prefix):
                raise ValueError("unexpected archive entry")
            path = member.name[len(prefix):]
            if path in seen or path.startswith("/") or ".." in path.split("/"):
                raise ValueError("duplicate or invalid archive entry")
            seen.add(path)
            expanded += member.size
            if expanded > 64 * 1024 * 1024:
                raise ValueError("package expanded size exceeds release verification limit")
            if path != "Cargo.lock":
                files[path] = hashlib.sha256(archive.extractfile(member).read()).hexdigest()
    return files


def remote_archive(name, row):
    version = row["vers"]
    content = get(f"https://static.crates.io/crates/{name}/{name}-{version}.crate")
    if hashlib.sha256(content).hexdigest() != row["cksum"]:
        raise ValueError(f"{name}: registry checksum mismatch")
    return content


def verify_existing(name, row, local):
    if row["yanked"]:
        raise ValueError(f"{name}: version already exists but is yanked")
    if file_map(remote_archive(name, row), name, row["vers"]) != file_map(
            local.read_bytes(), name, row["vers"]):
        raise ValueError(f"{name}: version exists with different content; never overwrite")
    print(f"{name}: identical source already published; skipping", flush=True)


def verify_name(name, rows):
    # Before first upload of a new version on an existing package name,
    # require its registry metadata to identify this project's repository.
    # Ownership authorization is enforced by crates.io at upload.
    if rows:
        record = json.loads(get(f"https://crates.io/api/v1/crates/{name}"))
        if record["crate"]["repository"] != REPOSITORY:
            raise ValueError(f"{name}: existing registry name is associated with a different repository")


def inspect_registry(version, names, package_dir):
    pending = []
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    for name in names:
        local = package_dir / f"{name}-{version}.crate"
        if not local.is_file() or local.stat().st_size > 10 * 1024 * 1024:
            raise ValueError(f"{name}: missing or oversized verified crate")
        files = file_map(local.read_bytes(), name, version)
        if files.get("LICENSE") != hashlib.sha256(Path("LICENSE").read_bytes()).hexdigest():
            raise ValueError(f"{name}: verified archive missing the project license")
        if ".cargo_vcs_info.json" not in files:
            raise ValueError(f"{name}: verified archive missing Git source metadata")
        with tarfile.open(local, mode="r:gz") as archive:
            vcs = json.load(archive.extractfile(f"{name}-{version}/.cargo_vcs_info.json"))
        if (vcs["git"]["sha1"] != head or vcs["git"].get("dirty", False)
                or vcs["path_in_vcs"] != "crates/" + name):
            raise ValueError(f"{name}: archive must be from clean current commit")
        rows = entries(name)
        if not rows and entries(name.replace("-", "_")):
            raise ValueError(f"{name}: underscore-equivalent registry name already exists")
        verify_name(name, rows)
        row = next((r for r in rows if r["vers"] == version), None)
        if row:
            verify_existing(name, row, local)
        else:
            pending.append(name)
    return pending


def publish(version, names, package_dir):
    pending = inspect_registry(version, names, package_dir)
    for name in pending:
        # Recheck before upload (another run or visibility delay).
        row = next((r for r in entries(name) if r["vers"] == version), None)
        if row is None:
            # Packages were built and verified without the token. Cargo still
            # performs all registry/publish checks, but do not rerun build scripts
            # while the publishing token is exposed.
            subprocess.run(["cargo", "publish", "--registry", "crates-io", "-p", name,
                            "--all-features", "--no-verify"], check=True)
        for attempt in range(20):
            row = next((r for r in entries(name) if r["vers"] == version), None)
            if row:
                verify_existing(name, row, package_dir / f"{name}-{version}.crate")
                break
            time.sleep(15)
        else:
            raise ValueError(f"{name}: publication not confirmed; rerun after verifying registry state")


def validate_publish_context(env, tag):
    if (env.get("GITHUB_ACTIONS") != "true"
            or env.get("GITHUB_REF") != "refs/tags/" + tag
            or env.get("GITHUB_REF_PROTECTED") != "true"
            or env.get("GITHUB_REPOSITORY") != "TapestryWorks/tapestry"):
        raise ValueError("publishing requires the protected release tag workflow")
    if not env.get("CARGO_REGISTRY_TOKEN"):
        raise ValueError("Missing CARGO_REGISTRY_TOKEN in crates-io environment; no upload attempted")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=["plan", "inspect", "publish"])
    parser.add_argument("--tag", required=True)
    parser.add_argument("--package-dir", type=Path, default=Path("target/package"))
    args = parser.parse_args()
    metadata = json.loads(subprocess.check_output(["cargo", "metadata", "--no-deps", "--format-version=1"]))
    version, names = validate(metadata, args.tag)
    for package in metadata["packages"]:
        crate_root = Path(package["manifest_path"]).parent
        if (crate_root / "LICENSE").read_bytes() != Path("LICENSE").read_bytes():
            raise ValueError(f'{package["name"]}: packaged license differs from root')
    print("Release order:", ", ".join(names), flush=True)
    if args.mode == "inspect":
        print("Pending:", ", ".join(inspect_registry(version, names, args.package_dir)))
    elif args.mode == "publish":
        validate_publish_context(os.environ, args.tag)
        publish(version, names, args.package_dir)


if __name__ == "__main__":
    main()
