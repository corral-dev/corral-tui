#!/usr/bin/env python3
"""Append missing pure-Rust release archives and checksum the published bytes, never rebuilds."""

import argparse
import concurrent.futures
import hashlib
import json
import pathlib
import subprocess
import tempfile
import time

DOWNLOAD_ATTEMPTS = 3


def release_assets(repo: str, tag: str) -> dict[str, dict]:
    result = subprocess.run(
        ["gh", "api", f"repos/{repo}/releases/tags/{tag}"],
        check=True, capture_output=True, text=True,
    )
    return {asset["name"]: asset for asset in json.loads(result.stdout)["assets"]}


def download(repo: str, tag: str, name: str, directory: pathlib.Path) -> None:
    """GitHub asset downloads time out intermittently; retry before failing publication."""
    argv = ["gh", "release", "download", tag, "--repo", repo, "--pattern", name, "--dir", str(directory), "--clobber"]
    for attempt in range(1, DOWNLOAD_ATTEMPTS + 1):
        if subprocess.run(argv).returncode == 0:
            return
        if attempt < DOWNLOAD_ATTEMPTS:
            time.sleep(5 * attempt)
    raise RuntimeError(f"Download failed {DOWNLOAD_ATTEMPTS} times: {name}")


def is_release_archive(name: str) -> bool:
    return name.endswith(".tar.gz") or name.endswith(".zip")


def _upload_one(repo: str, tag: str, package: pathlib.Path) -> None:
    result = subprocess.run(
        ["gh", "release", "upload", tag, str(package), "--repo", repo],
        capture_output=True, text=True,
    )
    if result.returncode:
        # Another publisher can win between listing and uploading. Never delete it.
        if package.name not in release_assets(repo, tag):
            raise RuntimeError(f"Upload failed for {package.name}: {result.stderr.strip()}")
        print(f"Preserving concurrently published package: {package.name}")


def publish(repo: str, tag: str, dist: pathlib.Path, require_archives: int = 0) -> None:
    assets = release_assets(repo, tag)
    packages = sorted(p for p in dist.iterdir() if is_release_archive(p.name))
    local_packages = {p.name: p for p in packages}
    to_upload = []
    for package in packages:
        if package.name in assets:
            print(f"Preserving published package: {package.name}")
        else:
            to_upload.append(package)
    if to_upload:
        with concurrent.futures.ThreadPoolExecutor(max_workers=min(4, len(to_upload))) as pool:
            futures = [pool.submit(_upload_one, repo, tag, pkg) for pkg in to_upload]
            for fut in futures:
                fut.result()
    assets = release_assets(repo, tag)
    with tempfile.TemporaryDirectory(prefix="corral-release-sums-") as tmp:
        root = pathlib.Path(tmp)
        lines = []
        for name, asset in sorted(assets.items()):
            if not is_release_archive(name):
                continue
            if pathlib.Path(name).name != name:
                raise RuntimeError(f"Invalid release asset name: {name}")
            expected = asset.get("digest")
            local_pkg = local_packages.get(name)
            if local_pkg and expected and expected.startswith("sha256:"):
                # Verify uploaded bytes via GitHub's server-computed SHA-256 without re-downloading.
                actual = hashlib.sha256(local_pkg.read_bytes()).hexdigest()
                if expected != f"sha256:{actual}":
                    raise RuntimeError(f"Published asset digest mismatch: {name}")
            else:
                download(repo, tag, name, root)
                actual = hashlib.sha256((root / name).read_bytes()).hexdigest()
                if expected and expected != f"sha256:{actual}":
                    raise RuntimeError(f"Published asset digest mismatch: {name}")
            lines.append(f"{actual}  {name}")
        if not lines:
            raise RuntimeError("No published archives to checksum")
        if len(lines) < require_archives:
            raise RuntimeError(f"Release has {len(lines)} archives; {require_archives} required")
        sums = root / "SHA256SUMS"
        sums.write_text("\n".join(lines) + "\n", encoding="utf-8")
        subprocess.run(
            ["gh", "release", "upload", tag, str(sums), "--repo", repo, "--clobber"],
            check=True,
        )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--dist", type=pathlib.Path, required=True)
    parser.add_argument(
        "--require-archives",
        "--require-wheels",
        dest="require_archives",
        type=int,
        default=0,
        help="Fail unless the release holds this many .tar.gz archives",
    )
    args = parser.parse_args()
    publish(args.repo, args.tag, args.dist, args.require_archives)


if __name__ == "__main__":
    main()
