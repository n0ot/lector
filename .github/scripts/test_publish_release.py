import hashlib
from io import BytesIO
from pathlib import Path
import subprocess
import tarfile
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
import zipfile

from publish_release import (
    TARGETS,
    TTS_TARGETS,
    archive_binary_digest,
    main,
    publish,
    release_assets,
    release_tag,
    write_attestation_subjects,
)


def write_zip(path, members):
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        for name, content in members:
            info = zipfile.ZipInfo(name)
            if isinstance(content, bytes):
                archive.writestr(info, content)
            else:
                info.external_attr = (0o120777 << 16)
                archive.writestr(info, content.encode())


def write_tarball(path, members):
    with tarfile.open(path, "w:gz") as archive:
        for name, content in members:
            info = tarfile.TarInfo(name)
            if isinstance(content, bytes):
                info.size = len(content)
                archive.addfile(info, BytesIO(content))
            else:
                info.type = tarfile.SYMTYPE
                info.linkname = content
                archive.addfile(info)


class ReleaseTests(unittest.TestCase):
    def test_unchanged_version_uses_commit_prerelease(self):
        self.assertEqual(release_tag("abcd", "0.4.1", "0.4.1"), ("build-abcd", True))

    def test_increased_version_uses_stable_tag(self):
        self.assertEqual(release_tag("abcd", "0.4.9", "0.4.10"), ("v0.4.10", False))

    def test_downgrade_does_not_publish(self):
        with self.assertRaises(SystemExit):
            release_tag("abcd", "0.5.0", "0.4.99")

    def test_release_requires_every_target_and_hashes_archives(self):
        with TemporaryDirectory() as tmp:
            directory = Path(tmp)
            with self.assertRaises(SystemExit):
                release_assets(directory)
            for target in TARGETS:
                (directory / f"lector-{target}.tar.gz").write_bytes(target.encode())
            with self.assertRaises(SystemExit):
                release_assets(directory)
            for target in TTS_TARGETS:
                (directory / f"lector-tts-{target}.zip").write_bytes(target.encode())
            assets = release_assets(directory)
            checksums = [
                f"{hashlib.sha256(asset.read_bytes()).hexdigest()}  {asset.name}"
                for asset in assets[:-1]
            ]
            self.assertEqual(assets[-1].read_text().splitlines(), checksums)

    @patch("publish_release.subprocess.run")
    @patch("publish_release.tag_commit", return_value="other")
    def test_existing_tag_for_another_commit_stops_before_upload(self, _tag_commit, run):
        with self.assertRaisesRegex(SystemExit, "already points"):
            publish("abcd", "0.4.1", "0.4.2", [])
        run.assert_not_called()

    @patch("publish_release.subprocess.run")
    @patch("publish_release.tag_commit", side_effect=["", "previous"])
    def test_new_stable_draft_targets_the_built_commit(self, _tag_commit, run):
        run.return_value = subprocess.CompletedProcess([], 1, "", "release not found\n")
        publish("abcd", "0.4.1", "0.4.2", [Path("dist/lector.tar.gz")])
        self.assertEqual(
            run.call_args_list[1].args[0],
            [
                "gh", "release", "create", "v0.4.2", "--draft", "--target", "abcd",
                "--title", "v0.4.2", "--generate-notes", "--notes-start-tag", "v0.4.1",
            ],
        )
        self.assertEqual(run.call_args.args[0], ["gh", "release", "edit", "v0.4.2", "--draft=false"])

    @patch("publish_release.subprocess.run")
    @patch("publish_release.tag_commit", return_value="")
    def test_interrupted_draft_is_uploaded_before_publishing(self, _tag_commit, run):
        run.return_value = subprocess.CompletedProcess(
            [], 0, '{"isDraft":true,"isPrerelease":true,"targetCommitish":"abcd"}',
        )
        archive = Path("dist/lector.tar.gz")
        publish("abcd", "0.4.1", "0.4.1", [archive])
        self.assertEqual(
            [call.args[0] for call in run.call_args_list[1:]],
            [
                ["gh", "release", "upload", "build-abcd", archive, "--clobber"],
                ["gh", "release", "edit", "build-abcd", "--draft=false", "--latest=false"],
            ],
        )

    def test_attestation_subjects_include_archives_executables_and_checksums(self):
        with TemporaryDirectory() as tmp:
            directory = Path(tmp) / "dist"
            directory.mkdir()
            binaries = {}
            for target in TARGETS:
                binary = f"binary-{target}".encode()
                binaries[target] = binary
                write_tarball(
                    directory / f"lector-{target}.tar.gz",
                    [("lector", binary), ("LICENSE", b"MIT\n")],
                )
            for target in TTS_TARGETS:
                binary = f"tts-binary-{target}".encode()
                binaries[target] = binary
                write_zip(
                    directory / f"lector-tts-{target}.zip",
                    [("lector-tts.exe", binary), ("LICENSE", b"MIT\n")],
                )
            subjects_path = Path(tmp) / "subjects" / "attestation.sha256"
            write_attestation_subjects(directory, subjects_path)
            expected = []
            for target in TARGETS:
                archive_name = f"lector-{target}.tar.gz"
                archive_digest = hashlib.sha256((directory / archive_name).read_bytes()).hexdigest()
                binary_digest = hashlib.sha256(binaries[target]).hexdigest()
                expected.append(f"{archive_digest}  {archive_name}")
                expected.append(f"{binary_digest}  lector-{target}/lector")
            for target in TTS_TARGETS:
                archive_name = f"lector-tts-{target}.zip"
                archive_digest = hashlib.sha256((directory / archive_name).read_bytes()).hexdigest()
                binary_digest = hashlib.sha256(binaries[target]).hexdigest()
                expected.append(f"{archive_digest}  {archive_name}")
                expected.append(f"{binary_digest}  lector-tts-{target}/lector-tts.exe")
            checksums_digest = hashlib.sha256((directory / "SHA256SUMS").read_bytes()).hexdigest()
            expected.append(f"{checksums_digest}  SHA256SUMS")
            self.assertEqual(subjects_path.read_text().splitlines(), expected)

    def test_archive_binary_digest_requires_single_regular_lector_file(self):
        with TemporaryDirectory() as tmp:
            missing = Path(tmp) / "missing.tar.gz"
            write_tarball(missing, [("LICENSE", b"MIT\n")])
            with self.assertRaisesRegex(SystemExit, "single regular lector executable"):
                archive_binary_digest(missing)

            symlink = Path(tmp) / "symlink.tar.gz"
            write_tarball(symlink, [("lector", "/bin/sh")])
            with self.assertRaisesRegex(SystemExit, "single regular lector executable"):
                archive_binary_digest(symlink)

            duplicate = Path(tmp) / "duplicate.tar.gz"
            write_tarball(duplicate, [("lector", b"a"), ("./lector", b"b")])
            with self.assertRaisesRegex(SystemExit, "single regular lector executable"):
                archive_binary_digest(duplicate)

    def test_zip_binary_digest_requires_single_regular_executable(self):
        with TemporaryDirectory() as tmp:
            missing = Path(tmp) / "missing.zip"
            write_zip(missing, [("LICENSE", b"MIT\n")])
            with self.assertRaisesRegex(SystemExit, "single regular lector-tts.exe executable"):
                archive_binary_digest(missing, "lector-tts.exe")

            symlink = Path(tmp) / "symlink.zip"
            write_zip(symlink, [("lector-tts.exe", "target.exe")])
            with self.assertRaisesRegex(SystemExit, "single regular lector-tts.exe executable"):
                archive_binary_digest(symlink, "lector-tts.exe")

            duplicate = Path(tmp) / "duplicate.zip"
            write_zip(duplicate, [("lector-tts.exe", b"a"), ("./lector-tts.exe", b"b")])
            with self.assertRaisesRegex(SystemExit, "single regular lector-tts.exe executable"):
                archive_binary_digest(duplicate, "lector-tts.exe")

    @patch("publish_release.write_attestation_subjects")
    @patch("publish_release.tag_commit", return_value="other")
    @patch("publish_release.version_at", side_effect=["0.5.2", "0.5.3"])
    def test_prepare_stops_before_writing_subjects_when_tag_conflicts(
        self, _version_at, _tag_commit, write_subjects,
    ):
        with patch.dict("os.environ", {"GITHUB_SHA": "abcd", "BASE_SHA": "base"}):
            with self.assertRaisesRegex(SystemExit, "already points"):
                main(["prepare", "dist", "subjects.sha256"])
        write_subjects.assert_not_called()
