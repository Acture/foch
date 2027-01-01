from __future__ import annotations

import hashlib
import os
import stat
import subprocess
import tempfile
import unittest
import zipfile
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

import pefile
from test_runtime_host import dll

from foch_dev import portable
from foch_dev.binary import FochIdentity
from foch_dev.portable import manifest
from foch_dev.runtime_host import PROXY_EXPORTS


class PortableArchiveTests(unittest.TestCase):
	def setUp(self) -> None:
		self.repo = Path(self.enterContext(tempfile.TemporaryDirectory()))
		(self.repo / "Cargo.toml").write_text(
			'[workspace.package]\nversion = "0.0.3"\n', encoding="utf-8"
		)
		for source in portable.PORTABLE_LICENSES:
			path = self.repo / source
			path.parent.mkdir(parents=True, exist_ok=True)
			path.write_bytes(source.encode())
		self.desktop = self.repo / portable.DESKTOP_EXECUTABLE
		self.cli = self.repo / portable.CLI_EXECUTABLE
		self.host = self.repo / portable.HOST_BINARY
		exe = bytearray(dll([]))
		exe[0x96:0x98] = b"\x02\x00"  # executable, not a DLL
		self.desktop.write_bytes(exe)
		self.cli.write_bytes(exe)
		self.host.write_bytes(dll(list(PROXY_EXPORTS)))
		# Supply only the version resource absent from the synthetic PE fixture.
		self.versions = {b"ProductVersion": b"0.0.3", b"FileVersion": b"0.0.3"}
		record = SimpleNamespace(
			Key=b"StringFileInfo", StringTable=[SimpleNamespace(entries=self.versions)]
		)
		self.enterContext(
			mock.patch.object(pefile.PE, "FileInfo", [[record]], create=True)
		)
		self.run_cli = self.enterContext(mock.patch.object(subprocess, "run"))
		self.run_cli.return_value = subprocess.CompletedProcess(
			[], 0, "foch-cli 0.0.3\n"
		)
		self.enterContext(
			mock.patch.object(portable, "repository_schema_hash", return_value="a" * 64)
		)
		self.verify = self.enterContext(mock.patch.object(portable, "verify_foch"))

	def files(self) -> dict[str, bytes]:
		return portable.archive_files(
			self.repo, self.desktop, self.cli, self.host, "0.0.3"
		)

	def test_round_trip_and_exclusive_creation(self) -> None:
		files = self.files()
		self.assertEqual(files["foch_runtime.dll"], self.host.read_bytes())
		self.assertIn("LICENSES-desktop-rust.txt", files)
		self.assertIn("LICENSES-desktop-frontend.md", files)
		for source, name in portable.PORTABLE_LICENSES.items():
			self.assertEqual(files[name], source.encode())
		archive = portable.write_archive(files, self.repo, "0.0.3")
		self.assertEqual(archive.name, "foch-0.0.3-win32-x64-portable.zip")
		with self.assertRaises(FileExistsError):
			portable.write_archive({}, self.repo, "0.0.3")
		self.assertEqual(portable.read_archive(archive), files)
		with zipfile.ZipFile(archive) as bundle:
			self.assertEqual(bundle.namelist(), sorted(files))
			for info in bundle.infolist():
				mode = 0o755 if info.filename.endswith(".exe") else 0o644
				self.assertEqual(info.external_attr >> 16, stat.S_IFREG | mode)
		portable.check_archive(archive, self.repo)
		self.verify.assert_called_once()
		cmd, identity = self.verify.call_args.args
		self.assertEqual(Path(cmd[0]).name, "foch.exe")
		self.assertEqual(identity, FochIdentity("0.0.3", "a" * 64))

	def test_timestamp_bounds_and_reproducibility(self) -> None:
		for epoch, expected in [
			("0", (1980, 1, 1, 0, 0, 0)),
			("946684800", (2000, 1, 1, 0, 0, 0)),
			("999999999999", (2107, 12, 31, 23, 59, 58)),
		]:
			with (
				self.subTest(epoch=epoch),
				mock.patch.dict(os.environ, SOURCE_DATE_EPOCH=epoch),
			):
				output = self.repo / epoch
				archive = portable.write_archive(self.files(), output, "0.0.3")
				again = portable.write_archive(self.files(), output / "again", "0.0.3")
				self.assertEqual(archive.read_bytes(), again.read_bytes())
				with zipfile.ZipFile(archive) as bundle:
					self.assertEqual(
						{i.date_time for i in bundle.infolist()}, {expected}
					)

	def test_rejects_invalid_payloads_before_running_the_cli(self) -> None:
		for index, (name, replacement, error) in enumerate(
			[
				("LICENSES-desktop-rust.txt", None, "lacks"),
				("LICENSES-desktop-frontend.md", b"", "empty license"),
				("../other", b"x", "unexpected"),
				("foch.exe", b"invalid", "PE image"),
				("foch-desktop.exe", self.host.read_bytes(), "AMD64 executable"),
				(
					"foch_runtime.dll",
					dll(["foch_plugin_get_api"]),
					"host|plugin|VERSION",
				),
				("SHA256SUMS.txt", b"wrong", "does not match"),
			]
		):
			with self.subTest(name=name):
				files = self.files()
				del files[portable.SUMS_NAME]
				if replacement is None:
					del files[name]
				else:
					files[name] = replacement
				files.setdefault(portable.SUMS_NAME, portable.sums(files))
				archive = portable.write_archive(files, self.repo / str(index), "0.0.3")
				with self.assertRaisesRegex(ValueError, error):
					portable.check_archive(archive, self.repo)
		self.verify.assert_not_called()

	def test_rejects_stale_desktop_on_write_and_read(self) -> None:
		archive = portable.write_archive(self.files(), self.repo, "0.0.3")
		self.versions[b"ProductVersion"] = b"0.0.1"
		with self.assertRaisesRegex(ValueError, "Windows version"):
			self.files()
		with self.assertRaisesRegex(ValueError, "Windows version"):
			portable.check_archive(archive, self.repo)

	def test_rejects_wrong_cli_identity(self) -> None:
		archive = portable.write_archive(self.files(), self.repo, "0.0.3")
		self.run_cli.return_value = subprocess.CompletedProcess(
			[], 0, "foch-cli 0.0.2\n"
		)
		with self.assertRaisesRegex(ValueError, "expected"):
			self.files()
		self.verify.side_effect = ValueError("wrong schema")
		with self.assertRaisesRegex(ValueError, "wrong schema"):
			portable.check_archive(archive, self.repo)

	def test_rejects_duplicate_entries(self) -> None:
		archive = portable.write_archive(self.files(), self.repo, "0.0.3")
		with zipfile.ZipFile(archive, "a") as bundle, self.assertWarns(UserWarning):
			bundle.writestr("foch.exe", b"another")
		with self.assertRaisesRegex(ValueError, "duplicate"):
			portable.check_archive(archive, self.repo)


def write_archive(archive: Path, files: dict[str, bytes]) -> Path:
	with zipfile.ZipFile(archive, "w") as bundle:
		for name, content in files.items():
			bundle.writestr(name, content)
	return archive


class PortableManifestTests(unittest.TestCase):
	def test_lists_the_archive_and_every_file_it_carries(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			archive = write_archive(
				Path(directory) / "foch-0.0.3-win32-x64-portable.zip",
				{"foch.exe": b"binary", "readme.md": b"# readme"},
			)
			lines = manifest(archive).decode("utf-8").splitlines()
		self.assertEqual(lines[0], "# foch-0.0.3-win32-x64-portable.zip")
		self.assertTrue(lines[1].startswith("# sha256 "))
		self.assertTrue(lines[2].startswith("# bytes "))
		self.assertEqual(
			lines[3:],
			[
				f"{hashlib.sha256(b'binary').hexdigest()}  6  foch.exe",
				f"{hashlib.sha256(b'# readme').hexdigest()}  8  readme.md",
			],
		)

	def test_records_the_sum_of_the_archive_itself(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			archive = write_archive(
				Path(directory) / "foch-0.0.3-win32-x64-portable.zip",
				{"foch.exe": b"binary"},
			)
			lines = manifest(archive).decode("utf-8").splitlines()
			digest = hashlib.sha256(archive.read_bytes()).hexdigest()
			size = archive.stat().st_size
		self.assertEqual(lines[1], f"# sha256 {digest}")
		self.assertEqual(lines[2], f"# bytes {size}")

	def test_fails_on_a_missing_archive(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			with self.assertRaises(FileNotFoundError):
				manifest(Path(directory) / "absent.zip")


if __name__ == "__main__":
	unittest.main()
