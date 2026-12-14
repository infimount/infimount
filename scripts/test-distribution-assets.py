#!/usr/bin/env python3
"""Network-free release inventory rejection tests. Native execution is a CI gate."""
import importlib.util
import io
import json
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

spec = importlib.util.spec_from_file_location("distribution", Path(__file__).with_name("check-distribution-assets.py"))
distribution = importlib.util.module_from_spec(spec)
spec.loader.exec_module(distribution)


class DistributionTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.directory = Path(self.temporary.name)
        self.version = "0.8.2-rc.1"
        self.metadata = "Metadata-Version: 2.4\nName: infimount\nVersion: 0.8.2rc1\nRequires-Python: >=3.10\n\n"
        self.tags = ["manylinux_2_28_x86_64", "manylinux_2_28_aarch64", "macosx_11_0_x86_64", "macosx_11_0_arm64", "win_amd64"]
        for tag in self.tags:
            self.write_wheel(tag)
        with tarfile.open(self.directory / "infimount-0.8.2rc1.tar.gz", "w:gz") as archive:
            for name, data in [("PKG-INFO", self.metadata.encode()), ("Cargo.lock", b"version = 4\n")]:
                member = tarfile.TarInfo(f"infimount-0.8.2rc1/{name}")
                member.size = len(data)
                archive.addfile(member, io.BytesIO(data))
        self.image = {"schema_version": 1, "tag": "v0.8.2-rc.1", "source_commit": "a" * 40, "image": "ghcr.io/infimount/infimount-hosted", "digest": "sha256:" + "b" * 64, "platforms": [{"platform": "linux/" + arch, "digest": "sha256:" + str(number) * 64, "config_digest": "sha256:" + str(number + 2) * 64} for number, arch in enumerate(["amd64", "arm64"], 1)]}
        self.write_image()

    def selected_fixture(self):
        directory = self.directory / "selected"
        directory.mkdir()
        manifest = {"schema_version": 1, "tag": "v" + self.version, "source_commit": "a" * 40,
                    "files": distribution.check_python(self.directory, self.version)}
        row = next(row for row in manifest["files"] if row["platform"] == "linux-x86_64")
        shutil.copy2(self.directory / row["file"], directory / row["file"])
        self.write_inventory(directory, manifest)
        return directory, manifest, row

    def write_inventory(self, directory, manifest):
        (directory / "python-distribution.json").write_text(json.dumps(manifest))

    def verify_selected(self, directory, **changes):
        arguments = {"tag": "v" + self.version, "revision": "a" * 40, "platform": "linux-x86_64"}
        arguments.update(changes)
        return distribution.check_selected_python(directory, **arguments)

    def write_image(self):
        (self.directory / "hosted-image.json").write_text(json.dumps(self.image))

    def write_wheel(self, tag, metadata=None, extra=None):
        path = self.directory / f"infimount-0.8.2rc1-cp310-abi3-{tag}.whl"
        with zipfile.ZipFile(path, "w") as archive:
            archive.writestr("infimount/__init__.py", "# test fixture\n")
            archive.writestr("infimount/_native.abi3.so", b"fixture, never executed")
            archive.writestr("infimount-0.8.2rc1.dist-info/METADATA", metadata or self.metadata)
            archive.writestr("infimount-0.8.2rc1.dist-info/WHEEL", f"Wheel-Version: 1.0\nTag: cp310-abi3-{tag}\n\n")
            if extra:
                archive.writestr(extra, "unsafe")
        return path

    def test_complete_inventory_and_prerelease_normalization(self):
        files = distribution.check_python(self.directory, self.version)
        self.assertEqual(len(files), 6)
        self.assertEqual({item["platform"] for item in files}, distribution.PLATFORMS | {"source"})
        distribution.check_image(self.directory, "v" + self.version, "a" * 40)

    def test_missing_architecture_fails(self):
        next(self.directory.glob("*aarch64.whl")).unlink()
        with self.assertRaisesRegex(ValueError, "five native wheels"):
            distribution.check_python(self.directory, self.version)

    def test_filename_cannot_hide_wrong_metadata_version(self):
        self.write_wheel(self.tags[0], self.metadata.replace("0.8.2rc1", "0.8.2"))
        with self.assertRaisesRegex(ValueError, "metadata disagrees"):
            distribution.check_python(self.directory, self.version)

    def test_wrong_abi_and_unsafe_archive_names_fail(self):
        path = next(self.directory.glob("*win_amd64.whl"))
        path.rename(path.with_name(path.name.replace("cp310-abi3", "cp314-cp314t")))
        with self.assertRaisesRegex(ValueError, "wheel name or ABI"):
            distribution.check_python(self.directory, self.version)
        next(self.directory.glob("*cp314t*.whl")).unlink()
        self.write_wheel("win_amd64", extra="../escape")
        with self.assertRaisesRegex(ValueError, "unsafe wheel"):
            distribution.check_python(self.directory, self.version)

    def test_wrong_source_commit_image_repo_and_architecture_fail(self):
        for field, wrong, expected in [("source_commit", "c" * 40, "source mismatch"), ("image", "ghcr.io/unrelated/image", "repository mismatch"), ("platforms", self.image["platforms"][:1], "architecture coverage")]:
            original = self.image[field]
            self.image[field] = wrong
            self.write_image()
            with self.assertRaisesRegex(ValueError, expected):
                distribution.check_image(self.directory, "v" + self.version, "a" * 40)
            self.image[field] = original

    def test_producer_inventory_cli_and_selected_wheel_preserve_release_validation(self):
        command = [sys.executable, str(Path(distribution.__file__)), str(self.directory),
                   "v" + self.version, "--revision", "a" * 40]
        produced = subprocess.run(command + ["--python-only", "--write-inventory"], capture_output=True, text=True)
        self.assertEqual(produced.returncode, 0, produced.stdout + produced.stderr)
        released = subprocess.run(command, capture_output=True, text=True)
        self.assertEqual(released.returncode, 0, released.stdout + released.stderr)
        directory = self.directory / "downloaded"
        directory.mkdir()
        manifest = json.loads((self.directory / "python-distribution.json").read_text())
        row = next(row for row in manifest["files"] if row["platform"] == "linux-x86_64")
        shutil.copy2(self.directory / row["file"], directory / row["file"])
        shutil.copy2(self.directory / "python-distribution.json", directory / "python-distribution.json")
        selected = subprocess.run([sys.executable, str(Path(distribution.__file__)), str(directory),
                                   "v" + self.version, "--revision", "a" * 40,
                                   "--python-platform", "linux-x86_64"], capture_output=True, text=True)
        self.assertEqual(selected.returncode, 0, selected.stdout + selected.stderr)
        self.assertEqual(self.verify_selected(directory), row)

    def test_selected_wheel_requires_producer_inventory_and_exact_identity(self):
        directory, manifest, _ = self.selected_fixture()
        (directory / "python-distribution.json").unlink()
        with self.assertRaisesRegex(ValueError, "missing Python producer inventory"):
            self.verify_selected(directory)
        self.write_inventory(directory, manifest)
        for changes, message in [
            ({"revision": ""}, "exact source revision"),
            ({"revision": "b" * 40}, "inventory source mismatch"),
            ({"tag": "v0.8.2-rc.2"}, "inventory tag mismatch"),
            ({"platform": "macos-arm64"}, "selected platform file"),
        ]:
            with self.subTest(changes=changes), self.assertRaisesRegex(ValueError, message):
                self.verify_selected(directory, **changes)

    def test_selected_wheel_rejects_manifest_size_hash_and_platform_mismatch(self):
        directory, manifest, row = self.selected_fixture()
        for field, value, message in [
            ("bytes", row["bytes"] + 1, "size disagrees"),
            ("sha256", "0" * 64, "checksum disagrees"),
            ("file", "infimount-0.8.2rc1-cp310-abi3-win_amd64.whl", "filename and platform disagree"),
            ("file", "infimount-0.8.2rc2-cp310-abi3-manylinux_2_28_x86_64.whl", "wheel version mismatch"),
        ]:
            original = row[field]
            row[field] = value
            self.write_inventory(directory, manifest)
            with self.subTest(field=field, value=value), self.assertRaisesRegex(ValueError, message):
                self.verify_selected(directory)
            row[field] = original

    def test_selected_wheel_rejects_unsafe_and_ambiguous_manifest_names(self):
        directory, manifest, row = self.selected_fixture()
        original = row["file"]
        for value in ("../outside.whl", "/tmp/outside.whl", "..\\outside.whl"):
            row["file"] = value
            self.write_inventory(directory, manifest)
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, "unsafe Python inventory filename"):
                self.verify_selected(directory)
        row["file"] = original
        manifest["files"][-1] = dict(row)
        self.write_inventory(directory, manifest)
        with self.assertRaisesRegex(ValueError, "ambiguous Python inventory entry"):
            self.verify_selected(directory)

    def test_selected_wheel_rejects_missing_ambiguous_and_tampered_payloads(self):
        directory, _, row = self.selected_fixture()
        wheel = directory / row["file"]
        original = wheel.read_bytes()
        wheel.unlink()
        with self.assertRaisesRegex(ValueError, "exactly one downloaded wheel"):
            self.verify_selected(directory)
        wheel.write_bytes(original)
        extra = directory / "unverified.whl"
        extra.write_bytes(original)
        with self.assertRaisesRegex(ValueError, "exactly one downloaded wheel"):
            self.verify_selected(directory)
        extra.unlink()
        wheel.write_bytes(original[:-1] + bytes([original[-1] ^ 1]))
        with self.assertRaisesRegex(ValueError, "checksum disagrees"):
            self.verify_selected(directory)

    def test_selected_wheel_still_checks_metadata_after_matching_inventory(self):
        directory, manifest, row = self.selected_fixture()
        changed = self.write_wheel(self.tags[0], self.metadata.replace("0.8.2rc1", "0.8.2"))
        wheel = directory / row["file"]
        shutil.copy2(changed, wheel)
        row.update(sha256=distribution.file_hash(wheel), bytes=wheel.stat().st_size)
        self.write_inventory(directory, manifest)
        with self.assertRaisesRegex(ValueError, "metadata disagrees"):
            self.verify_selected(directory)

    def test_selected_verification_cannot_rewrite_producer_inventory(self):
        directory, _, _ = self.selected_fixture()
        before = (directory / "python-distribution.json").read_bytes()
        result = subprocess.run([sys.executable, str(Path(distribution.__file__)), str(directory),
                                 "v" + self.version, "--revision", "a" * 40,
                                 "--python-platform", "linux-x86_64", "--write-inventory"],
                                capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot rewrite the producer inventory", result.stderr)
        self.assertEqual((directory / "python-distribution.json").read_bytes(), before)


if __name__ == "__main__":
    unittest.main()
