"""Publish the validated archives from a master push to GitHub Releases."""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tomllib
import zipfile


TARGETS = (
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-musl",
    "x86_64-unknown-linux-musl",
)

TTS_TARGETS = (
    "x86_64-pc-windows-msvc",
)


def release_packages():
    return [
        *[
            (f"lector-{target}.tar.gz", "lector", f"lector-{target}/lector")
            for target in TARGETS
        ],
        *[
            (
                f"lector-tts-{target}.zip",
                "lector-tts.exe",
                f"lector-tts-{target}/lector-tts.exe",
            )
            for target in TTS_TARGETS
        ],
    ]


def version_at(revision):
    manifest = subprocess.check_output(["git", "show", f"{revision}:Cargo.toml"], text=True)
    version = tomllib.loads(manifest)["package"]["version"]
    if not re.fullmatch(r"(0|[1-9][0-9]*)(\.(0|[1-9][0-9]*)){2}", version):
        raise SystemExit(f"Expected a numeric Lector version at {revision}, got {version}")
    return version


def release_tag(commit, previous, version):
    if version == previous:
        return f"build-{commit}", True
    if tuple(map(int, version.split("."))) <= tuple(map(int, previous.split("."))):
        raise SystemExit(f"Lector version must increase from {previous} to release {version}")
    return f"v{version}", False


def archive_binary_digest(archive_path, binary_name="lector"):
    if archive_path.suffix == ".zip":
        with zipfile.ZipFile(archive_path, "r") as archive:
            members = [
                info for info in archive.infolist()
                if info.filename in (binary_name, f"./{binary_name}")
            ]
            if (
                len(members) != 1
                or members[0].is_dir()
                or ((members[0].external_attr >> 16) & 0o170000) == 0o120000
            ):
                raise SystemExit(
                    f"Expected a single regular {binary_name} executable in {archive_path.name}"
                )
            with archive.open(members[0], "r") as stream:
                return hashlib.file_digest(stream, "sha256").hexdigest()
    with tarfile.open(archive_path, "r:gz") as archive:
        members = [
            member for member in archive.getmembers()
            if member.name in (binary_name, f"./{binary_name}")
        ]
        if len(members) != 1 or not members[0].isfile():
            raise SystemExit(
                f"Expected a single regular {binary_name} executable in {archive_path.name}"
            )
        stream = archive.extractfile(members[0])
        if stream is None:
            raise SystemExit(f"Could not read {binary_name} executable from {archive_path.name}")
        with stream:
            return hashlib.file_digest(stream, "sha256").hexdigest()


def release_assets(directory):
    names = [archive_name for archive_name, _, _ in release_packages()]
    found = {
        path.name for path in directory.iterdir()
        if path.name.endswith((".tar.gz", ".zip"))
    }
    if set(names) != found:
        raise SystemExit("Expected one release archive for each supported target")
    with (directory / "SHA256SUMS").open("w", encoding="utf-8") as checksums:
        for name in names:
            with (directory / name).open("rb") as archive:
                digest = hashlib.file_digest(archive, "sha256").hexdigest()
            checksums.write(f"{digest}  {name}\n")
    return [directory / name for name in [*names, "SHA256SUMS"]]


def write_attestation_subjects(directory, output_path):
    assets = release_assets(directory)
    lines = []
    for archive_name, binary_name, subject_binary in release_packages():
        archive_path = directory / archive_name
        with archive_path.open("rb") as archive:
            archive_digest = hashlib.file_digest(archive, "sha256").hexdigest()
        binary_digest = archive_binary_digest(archive_path, binary_name)
        lines.append(f"{archive_digest}  {archive_name}\n")
        lines.append(f"{binary_digest}  {subject_binary}\n")
    checksums_path = directory / "SHA256SUMS"
    with checksums_path.open("rb") as checksums:
        checksums_digest = hashlib.file_digest(checksums, "sha256").hexdigest()
    lines.append(f"{checksums_digest}  SHA256SUMS\n")
    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.write_text("".join(lines), encoding="utf-8")
    return assets


def tag_commit(tag):
    result = subprocess.run(
        ["git", "rev-parse", "--verify", "--quiet", f"refs/tags/{tag}^{{commit}}"],
        capture_output=True, text=True,
    )
    return result.stdout.strip()


def validate_release(commit, previous, version):
    tag, prerelease = release_tag(commit, previous, version)
    tagged_commit = tag_commit(tag)
    if tagged_commit and tagged_commit != commit:
        raise SystemExit(f"Tag {tag} already points to {tagged_commit}, expected {commit}")
    return tag, prerelease, tagged_commit


def publish(commit, previous, version, assets):
    tag, prerelease, tagged_commit = validate_release(commit, previous, version)

    result = subprocess.run(
        ["gh", "release", "view", tag, "--json", "assets,isDraft,isPrerelease,targetCommitish"],
        capture_output=True, text=True,
    )
    if result.returncode == 0:
        release = json.loads(result.stdout)
        target = tagged_commit or release["targetCommitish"]
        if target != commit or release["isPrerelease"] != prerelease:
            raise SystemExit(f"Existing release {tag} does not match the commit or release type")
        if not release["isDraft"]:
            if not tagged_commit or {asset.name for asset in assets} != {
                asset["name"] for asset in release["assets"]
            }:
                raise SystemExit(f"Published release {tag} is missing the expected tag or assets")
            print(f"Release {tag} is already published")
            return
    elif result.stderr.strip() == "release not found":
        flags = ["--target", commit, "--title", tag]
        if tagged_commit:
            flags.append("--verify-tag")
        if prerelease:
            flags += ["--prerelease", "--latest=false", "--notes", f"Lector {version} build from {commit}."]
        else:
            flags.append("--generate-notes")
            previous_tag = f"v{previous}"
            if tag_commit(previous_tag):
                flags += ["--notes-start-tag", previous_tag]
        subprocess.run(["gh", "release", "create", tag, "--draft", *flags], check=True)
    else:
        raise SystemExit(result.stderr.strip() or f"Could not look up release {tag}")

    # Reruns can replace assets from an interrupted draft upload.
    subprocess.run(["gh", "release", "upload", tag, *assets, "--clobber"], check=True)
    flags = ["--latest=false"] if prerelease else []
    subprocess.run(["gh", "release", "edit", tag, "--draft=false", *flags], check=True)


def main(argv=None):
    args = sys.argv[1:] if argv is None else argv
    commit = os.environ["GITHUB_SHA"]
    previous = version_at(os.environ["BASE_SHA"])
    version = version_at(commit)
    match args:
        case ["prepare", directory, subjects_path]:
            validate_release(commit, previous, version)
            write_attestation_subjects(Path(directory), Path(subjects_path))
        case ["publish", directory]:
            publish(commit, previous, version, release_assets(Path(directory)))
        case []:
            publish(commit, previous, version, release_assets(Path("dist")))
        case _:
            raise SystemExit(
                "usage: publish_release.py [prepare <dist-dir> <subjects-file> | publish <dist-dir>]"
            )


if __name__ == "__main__":
    main()
