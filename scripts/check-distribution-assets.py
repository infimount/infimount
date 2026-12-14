#!/usr/bin/env python3
"""Validate native distributions or one source-pinned development wheel."""
from __future__ import annotations

import argparse
import email.parser
import hashlib
import json
import re
import tarfile
import zipfile
from pathlib import Path, PurePosixPath

PLATFORMS = {"linux-x86_64", "linux-aarch64", "macos-x86_64", "macos-arm64", "windows-amd64"}
DIGEST = re.compile(r"sha256:[0-9a-f]{64}\Z")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def python_version(version):
    match = re.fullmatch(r"(\d+\.\d+\.\d+)(?:-(alpha|a|beta|b|rc|dev)\.(\d+))?", version)
    require(match is not None, "Python distribution requires a stable, alpha.N, beta.N, rc.N or dev.N version")
    core, pre, number = match.groups()
    return core if pre is None else core + {"alpha": "a", "a": "a", "beta": "b", "b": "b", "rc": "rc", "dev": ".dev"}[pre] + number


def safe_member(name):
    path = PurePosixPath(name)
    return not path.is_absolute() and ".." not in path.parts and "\\" not in name


def file_hash(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def wheel_platform(tag):
    if re.fullmatch(r"manylinux_2_28_x86_64(?:\.manylinux_2_\d+_x86_64)*", tag):
        return "linux-x86_64"
    if re.fullmatch(r"manylinux_2_28_aarch64(?:\.manylinux_2_\d+_aarch64)*", tag):
        return "linux-aarch64"
    if re.fullmatch(r"macosx_\d+_\d+_x86_64", tag):
        return "macos-x86_64"
    if re.fullmatch(r"macosx_\d+_\d+_arm64", tag):
        return "macos-arm64"
    if tag == "win_amd64":
        return "windows-amd64"
    raise ValueError(f"unqualified wheel platform: {tag}")


def wheel_identity(name, expected_version):
    match = re.fullmatch(r"infimount-([^-]+)-cp310-abi3-(.+)\.whl", name)
    require(match is not None, f"unexpected wheel name or ABI: {name}")
    require(match[1] == expected_version, f"wheel version mismatch: {name}")
    return wheel_platform(match[2]), match[2]


def check_wheel(path, expected_version):
    platform, filename_tags = wheel_identity(path.name, expected_version)
    with zipfile.ZipFile(path) as archive:
        members = archive.infolist()
        require(all(safe_member(item.filename) for item in members), "unsafe wheel member")
        require(sum(item.file_size for item in members) <= 256 * 1024 * 1024, "wheel uncompressed size exceeds limit")
        metadata_names = [item.filename for item in members if item.filename.endswith(".dist-info/METADATA")]
        wheel_names = [item.filename for item in members if item.filename.endswith(".dist-info/WHEEL")]
        require(len(metadata_names) == len(wheel_names) == 1, "wheel metadata is ambiguous")
        require(archive.getinfo(metadata_names[0]).file_size <= 1024 * 1024, "wheel metadata exceeds limit")
        metadata = email.parser.BytesParser().parsebytes(archive.read(metadata_names[0]))
        require(metadata["Name"] == "infimount" and metadata["Version"] == expected_version, "wheel metadata disagrees with release")
        require(metadata["Requires-Python"] == ">=3.10", "wheel Python version contract mismatch")
        wheel_metadata = email.parser.BytesParser().parsebytes(archive.read(wheel_names[0]))
        tags = wheel_metadata.get_all("Tag") or []
        require(tags and all(tag.startswith("cp310-abi3-") for tag in tags), "wheel lacks the qualified ABI3 tag")
        require(set(tags) == {f"cp310-abi3-{tag}" for tag in filename_tags.split(".")}, "wheel filename and metadata platform disagree")
        require(any(item.filename.startswith("infimount/_native") and item.filename.endswith((".so", ".pyd")) for item in members), "wheel is missing the native extension")
        require("infimount/__init__.py" in archive.namelist(), "wheel is missing the public package")
    return {"file": path.name, "platform": platform, "sha256": file_hash(path), "bytes": path.stat().st_size}


def check_python(directory, version):
    expected_version = python_version(version)
    wheels = sorted(directory.glob("*.whl"))
    require(len(wheels) == len(PLATFORMS), "exactly five native wheels are required")
    seen = set()
    inventory = []
    for path in wheels:
        row = check_wheel(path, expected_version)
        platform = row["platform"]
        require(platform not in seen, f"duplicate wheel platform: {platform}")
        seen.add(platform)
        inventory.append(row)
    require(seen == PLATFORMS, "wheel platform coverage is incomplete")
    sources = sorted(directory.glob("infimount-*.tar.gz"))
    require(len(sources) == 1, "exactly one Python source archive is required")
    require(sources[0].name == f"infimount-{expected_version}.tar.gz", "source archive filename disagrees with release")
    with tarfile.open(sources[0], "r:gz") as archive:
        members = archive.getmembers()
        require(all(safe_member(item.name) and not (item.issym() or item.islnk()) for item in members), "unsafe source archive member")
        metadata_names = [item for item in members if item.name.endswith("/PKG-INFO")]
        require(len(metadata_names) == 1, "source archive metadata is ambiguous")
        require(metadata_names[0].size <= 1024 * 1024, "source metadata exceeds limit")
        metadata = email.parser.BytesParser().parsebytes(archive.extractfile(metadata_names[0]).read())
        require(metadata["Name"] == "infimount" and metadata["Version"] == expected_version, "source archive version disagrees with release")
        require(any(item.name.endswith("/Cargo.lock") for item in members), "source archive lacks the qualified dependency lock")
    source = sources[0]
    inventory.append({"file": source.name, "platform": "source", "sha256": file_hash(source), "bytes": source.stat().st_size})
    return inventory


def check_selected_python(directory, tag, revision, platform):
    require(platform in PLATFORMS, "unqualified Python platform")
    require(tag.startswith("v"), "candidate tag must start with v")
    expected_version = python_version(tag[1:])
    require(re.fullmatch(r"[0-9a-f]{40}", revision), "selected wheel requires the exact source revision")
    manifest_path = directory / "python-distribution.json"
    require(manifest_path.is_file(), "missing Python producer inventory")
    manifest = json.loads(manifest_path.read_text())
    require(isinstance(manifest, dict) and manifest.get("schema_version") == 1, "Python inventory schema mismatch")
    require(manifest.get("tag") == tag, "Python inventory tag mismatch")
    require(manifest.get("source_commit") == revision, "Python inventory source mismatch")
    rows = manifest.get("files")
    require(isinstance(rows, list) and len(rows) == len(PLATFORMS) + 1, "Python inventory coverage is incomplete")
    by_platform = {}
    names = set()
    for row in rows:
        require(isinstance(row, dict) and set(row) == {"file", "platform", "sha256", "bytes"}, "invalid Python inventory entry")
        name = row["file"]
        require(isinstance(name, str) and name not in ("", ".", "..") and "/" not in name and "\\" not in name,
                "unsafe Python inventory filename")
        row_platform = row["platform"]
        require(isinstance(row_platform, str) and row_platform in PLATFORMS | {"source"}, "unqualified Python inventory platform")
        require(row_platform not in by_platform and name not in names, "ambiguous Python inventory entry")
        if row_platform == "source":
            require(name == f"infimount-{expected_version}.tar.gz", "source inventory filename disagrees with candidate")
        else:
            actual_platform, _ = wheel_identity(name, expected_version)
            require(actual_platform == row_platform, "wheel inventory filename and platform disagree")
        require(isinstance(row["sha256"], str) and re.fullmatch(r"[0-9a-f]{64}", row["sha256"]), "invalid Python inventory checksum")
        require(type(row["bytes"]) is int and row["bytes"] >= 0, "invalid Python inventory size")
        by_platform[row_platform] = row
        names.add(name)
    require(set(by_platform) == PLATFORMS | {"source"}, "Python inventory platform coverage is incomplete")
    expected = by_platform[platform]
    wheels = sorted(directory.glob("*.whl"))
    require(len(wheels) == 1, "exactly one downloaded wheel is required for selected-platform verification")
    wheel = wheels[0]
    require(wheel.name == expected["file"], "downloaded wheel does not match the selected platform file")
    require(wheel.stat().st_size == expected["bytes"], "downloaded wheel size disagrees with producer inventory")
    require(file_hash(wheel) == expected["sha256"], "downloaded wheel checksum disagrees with producer inventory")
    actual = check_wheel(wheel, expected_version)
    require(actual == expected, "downloaded wheel disagrees with producer inventory")
    return actual


def check_image(directory, tag, revision):
    manifest = json.loads((directory / "hosted-image.json").read_text())
    require(manifest.get("schema_version") == 1, "hosted image schema mismatch")
    require(manifest.get("tag") == tag, "hosted image tag mismatch")
    require(manifest.get("source_commit") == revision and re.fullmatch(r"[0-9a-f]{40}", revision), "hosted image source mismatch")
    require(manifest.get("image") == "ghcr.io/infimount/infimount-hosted", "hosted image repository mismatch")
    require(DIGEST.fullmatch(manifest.get("digest", "")), "invalid hosted image digest")
    platforms = manifest.get("platforms", [])
    require(len(platforms) == 2 and {row.get("platform") for row in platforms} == {"linux/amd64", "linux/arm64"}, "hosted image architecture coverage mismatch")
    for row in platforms:
        require(DIGEST.fullmatch(row.get("digest", "")) and DIGEST.fullmatch(row.get("config_digest", "")), "invalid platform digest")
    return manifest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("tag")
    parser.add_argument("--revision", default="")
    parser.add_argument("--python-only", action="store_true")
    parser.add_argument("--python-platform", choices=sorted(PLATFORMS),
                        help="verify one downloaded wheel against the producer inventory and exact source revision")
    parser.add_argument("--write-inventory", action="store_true")
    args = parser.parse_args()
    require(args.tag.startswith("v"), "release tag must start with v")
    if args.python_platform:
        require(not args.write_inventory, "selected-platform verification cannot rewrite the producer inventory")
        wheel = check_selected_python(args.directory, args.tag, args.revision, args.python_platform)
        print(f"Selected wheel verified: {wheel['file']} from {args.revision} ({args.tag})")
        return
    files = check_python(args.directory, args.tag[1:])
    if not args.python_only:
        check_image(args.directory, args.tag, args.revision)
        if not args.write_inventory:
            inventory = json.loads((args.directory / "python-distribution.json").read_text())
            require(inventory == {"schema_version": 1, "tag": args.tag, "source_commit": args.revision, "files": files}, "published Python inventory disagrees with actual payloads")
    if args.write_inventory:
        require(re.fullmatch(r"[0-9a-f]{40}", args.revision), "inventory requires the exact source revision")
        (args.directory / "python-distribution.json").write_text(json.dumps({"schema_version": 1, "tag": args.tag, "source_commit": args.revision, "files": files}, indent=2) + "\n")
    print(f"Distribution check passed: five native ABI3 wheels and one isolated-build source archive ({args.tag})")


if __name__ == "__main__":
    main()
