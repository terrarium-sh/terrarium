#!/usr/bin/env python3
"""Test kernel configuration and artifact validation helpers."""

from __future__ import annotations

import gzip
import hashlib
import importlib.util
import io
import os
import shutil
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path


SCRIPTS = Path(__file__).parent


def tool(name: str):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {name}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


CONFIG = tool("check-kernel-config")
ARTIFACT = tool("kernel-artifact")


class KernelSourceTests(unittest.TestCase):
    def test_cached_kernel_sources_follow_content_and_retry_from_clean_sources(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            for name in ("Makefile", "pins.mk", "kernel/terra.config", "kernel/x86_64.config",
                         "kernel/Containerfile", "scripts/kernel/kernel-container.sh",
                         "crates/terra-protocol/src/guest_image.rs", "crates/terra-protocol/src/kernel_abi.rs",
                         "crates/terra-protocol/examples/package-kernel.rs"):
                destination = directory / name
                destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(SCRIPTS.parent.parent / name, destination)
            build = directory / "build"
            build.mkdir()
            archive = build / "linux-test.tar.xz"
            with tarfile.open(archive, "w:xz") as tar:
                for name, data in (("Makefile", b"fixture\n"),
                                   ("test.txt", b"header\nbefore\nfooter\n")):
                    entry = tarfile.TarInfo(f"linux-test/{name}")
                    entry.size = len(data)
                    tar.addfile(entry, io.BytesIO(data))
            patch = directory / "kernel/patches/test.patch"
            patch.parent.mkdir()
            patch.write_text("--- a/test.txt\n+++ b/test.txt\n@@ -1,3 +1,3 @@\n header\n-before\n+after\n footer\n")
            overlay = directory / "kernel/overlay/extra.txt"
            overlay.parent.mkdir()
            overlay.write_text("overlay-v1\n")
            command = ["make", "ARCH=x86_64", "KERNEL_VERSION=test",
                       f"KERNEL_SHA256={hashlib.sha256(archive.read_bytes()).hexdigest()}",
                       "KERNEL_ARCHIVE_URL=", "KERNEL_ARCHIVE=", "build/linux-test/.terra-patches"]

            def prepare() -> None:
                result = subprocess.run(command, cwd=directory, capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

            prepare()
            source = build / "linux-test/test.txt"
            stamp = build / "linux-test/.terra-patches"
            self.assertEqual(source.read_text(), "header\nafter\nfooter\n")
            self.assertEqual((build / "linux-test/extra.txt").read_text(), "overlay-v1\n")
            original_stamp = stamp.stat().st_mtime_ns
            newer = original_stamp + 1_000_000_000
            os.utime(patch, ns=(newer, newer))
            prepare()
            self.assertEqual(stamp.stat().st_mtime_ns, original_stamp)

            patch.write_text(patch.read_text().replace("+after", "+changed"))
            prepare()
            self.assertEqual(source.read_text(), "header\nchanged\nfooter\n")

            overlay.write_text("overlay-v2\n")
            prepare()
            self.assertEqual((build / "linux-test/extra.txt").read_text(), "overlay-v2\n")

            stamp.unlink()
            prepare()
            self.assertEqual(source.read_text(), "header\nchanged\nfooter\n")

            patch.unlink()
            prepare()
            self.assertEqual(source.read_text(), "header\nbefore\nfooter\n")


class KernelConfigTests(unittest.TestCase):
    def validate(self, config: str, fragment: str) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            resolved = directory / ".config"
            requested = directory / "fragment"
            resolved.write_text(config)
            requested.write_text(fragment)
            CONFIG.validate(resolved, [requested])

    def test_valid_requested_settings_pass(self) -> None:
        self.validate("CONFIG_VIRTIO_BLK=y\n# CONFIG_DEBUG_INFO is not set\n", "CONFIG_VIRTIO_BLK=y\n# CONFIG_DEBUG_INFO is not set\n")

    def test_missing_requested_setting_is_rejected(self) -> None:
        with self.assertRaisesRegex(ValueError, "CONFIG_VIRTIO_BLK: wanted y, got n"):
            self.validate("# CONFIG_VIRTIO_BLK is not set\n", "CONFIG_VIRTIO_BLK=y\n")

    def test_unintended_enabled_setting_is_rejected(self) -> None:
        with self.assertRaisesRegex(ValueError, "CONFIG_DEBUG_INFO: wanted n, got y"):
            self.validate("CONFIG_DEBUG_INFO=y\n", "# CONFIG_DEBUG_INFO is not set\n")


class KernelArtifactTests(unittest.TestCase):
    def export(self, directory: Path) -> tuple[Path, bytes, Path]:
        kernel = directory / "vmlinux"
        config = directory / ".config"
        inputs = directory / "kernel.inputs"
        archive = directory / "kernel.tar.gz"
        image = b"minimal Terra kernel\0"
        kernel.write_bytes(gzip.compress(image, mtime=0))
        config.write_text("CONFIG_VIRTIO_BLK=y\n")
        inputs.write_text("x86_64\nsource-pin\n")
        ARTIFACT.export_kernel(kernel, config, inputs, archive)
        return archive, image, inputs

    def import_into(self, archive: Path, inputs: Path, checksum: str, directory: Path) -> tuple[Path, Path]:
        kernel = directory / "output" / "vmlinux"
        config = directory / "output" / ".config"
        ARTIFACT.import_kernel(archive, checksum, inputs, kernel, config)
        return kernel, config

    def test_round_trip_preserves_kernel_and_config(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            archive, image, inputs = self.export(directory)
            checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
            kernel, config = self.import_into(archive, inputs, checksum, directory)
            self.assertEqual(kernel.read_bytes(), image)
            self.assertEqual(config.read_text(), "CONFIG_VIRTIO_BLK=y\n")
            self.assertEqual(gzip.decompress(kernel.with_suffix(".gz").read_bytes()), image)

    def test_checksum_mismatch_leaves_destinations_unchanged(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            archive, _, inputs = self.export(directory)
            kernel = directory / "vmlinux"
            config = directory / ".config"
            kernel.write_bytes(b"old kernel")
            config.write_bytes(b"old config")
            with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
                ARTIFACT.import_kernel(archive, "wrong", inputs, kernel, config)
            self.assertEqual(kernel.read_bytes(), b"old kernel")
            self.assertEqual(config.read_bytes(), b"old config")

    def test_input_identity_mismatch_leaves_destinations_unchanged(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            archive, _, inputs = self.export(directory)
            kernel = directory / "vmlinux"
            config = directory / ".config"
            kernel.write_bytes(b"old kernel")
            config.write_bytes(b"old config")
            inputs.write_text("aarch64\nsource-pin\n")
            checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
            with self.assertRaisesRegex(ValueError, "does not match"):
                ARTIFACT.import_kernel(archive, checksum, inputs, kernel, config)
            self.assertEqual(kernel.read_bytes(), b"old kernel")
            self.assertEqual(config.read_bytes(), b"old config")

    def test_symlink_member_is_rejected_before_writing(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            archive = directory / "kernel.tar.gz"
            with archive.open("wb") as raw:
                with gzip.GzipFile(filename="", fileobj=raw, mode="wb", mtime=0) as compressed:
                    with tarfile.open(fileobj=compressed, mode="w") as tar:
                        link = tarfile.TarInfo("vmlinux.gz")
                        link.type = tarfile.SYMTYPE
                        link.linkname = "outside"
                        tar.addfile(link)
                        for name in ("kernel.config", "kernel.inputs"):
                            entry = tarfile.TarInfo(name)
                            entry.size = 0
                            tar.addfile(entry, io.BytesIO())
            inputs = directory / "kernel.inputs"
            inputs.write_bytes(b"")
            kernel = directory / "vmlinux"
            config = directory / ".config"
            kernel.write_bytes(b"old kernel")
            config.write_bytes(b"old config")
            checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
            with self.assertRaisesRegex(ValueError, "regular files"):
                ARTIFACT.import_kernel(archive, checksum, inputs, kernel, config)
            self.assertEqual(kernel.read_bytes(), b"old kernel")
            self.assertEqual(config.read_bytes(), b"old config")


if __name__ == "__main__":
    unittest.main()
