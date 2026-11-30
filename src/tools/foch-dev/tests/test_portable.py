from __future__ import annotations

import hashlib
import tempfile
import unittest
import zipfile
from pathlib import Path

from foch_dev.portable import manifest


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
