"""Package the Windows x64 portable build: desktop app, CLI and DLL host.

A portable archive is what a player unpacks and runs without installing
anything: `foch-desktop.exe` starts the desktop app, `foch.exe` is the
command-line program, and `foch_runtime.dll` is the optional native plugin
host the CLI looks for beside itself. The license texts of every program in
the archive travel with it, and the archive records the SHA-256 sum of each
of its own files.

`package` writes the archive from the binaries a release build produced and
refuses to overwrite an existing one. `check` reads an archive back: it
verifies the PE images, the host's export roles and the recorded sums, then
unpacks the CLI and runs the installed-binary checks on it, so the portable
channel reports the same release identity as the others. `manifest` writes the
manifest of an archive: the sum and the size of the archive itself, and the
sum and the size of every file it carries, so a release can publish what the
package holds next to the package.

No DLL is loaded to inspect a PE image; the export roles are read from the
export directory, as `foch_dev runtime-host` does.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import stat
import subprocess
import tempfile
import zipfile
from collections.abc import Mapping
from pathlib import Path

import pefile

from .binary import FochIdentity, scratch_environment, verify_foch
from .dist import (
	ARCHIVE_LICENSES,
	EXECUTABLE_MODE,
	TEXT_MODE,
	ArchiveEntry,
	source_date_epoch,
	write_zip,
)
from .repository import find_repository
from .runtime_host import DISTRIBUTED_DLL, validate_host
from .schema import repository_schema_hash
from .versions import workspace_version

DESKTOP_EXECUTABLE: str = "foch-desktop.exe"
CLI_EXECUTABLE: str = "foch.exe"
HOST_BINARY: str = "foch_runtime_host.dll"
README_NAME: str = "README-portable.md"
SUMS_NAME: str = "SHA256SUMS.txt"
TARGET: str = "win32-x64"
AMD64: int = 0x8664
PORTABLE_LICENSES: dict[str, str] = {
	**ARCHIVE_LICENSES,
	"target/desktop-licenses.txt": "LICENSES-desktop-rust.txt",
	"src/apps/foch-desktop/dist/.vite/license.md": "LICENSES-desktop-frontend.md",
}


def readme(version: str) -> str:
	"""The portable archive's own readme: what is inside and what it needs."""
	return f"""# Foch {version} for Windows x64

Unpack this archive into a writable folder of your choice and start
`foch-desktop.exe`. Nothing is installed: the app keeps its settings, plugin
workspace and caches in your user profile, and it never writes into the game
installation.

## What is in the archive

| File | What it is |
| --- | --- |
| `foch-desktop.exe` | The player-facing desktop app (Tauri and React). |
| `foch.exe` | The `foch` command-line program: `foch merge`, `foch plugin`, `foch test`, `foch lsp`. |
| `foch_runtime.dll` | The optional native plugin host. The CLI finds it next to `foch.exe`. |
| `LICENSES-desktop-rust.txt`, `LICENSES-desktop-frontend.md` | Licenses for the desktop application and its embedded frontend. |
| `LICENSE`, `LICENSE-MERGIRAF.txt`, `NOTICE.md`, `THIRD-PARTY-LICENSES.txt`, `LICENSE-cwtools-eu4-config.txt` | The license texts of the programs in this archive. |
| `SHA256SUMS.txt` | The SHA-256 sum of every other file here. |

## What it needs

- Windows x64. The desktop app needs the Microsoft Edge WebView2 runtime.
- EU4 1.37.5 on Windows x64 for native runtime plugins. Foch loads those in
  an isolated runtime layer and leaves the game installation untouched.

Gameplay plugins are not part of this archive: the desktop app installs them
into its own plugin workspace from their own releases.
"""


def amd64(data: bytes, name: str, *, version: str | None = None) -> None:
	"""Check an x64 executable and, for the desktop app, its Windows version."""
	try:
		image = pefile.PE(data=data, fast_load=True)
	except pefile.PEFormatError as error:
		raise ValueError(f"{name} is not a PE image: {error}") from error
	try:
		if (
			image.FILE_HEADER.Machine != AMD64
			or not image.is_exe()
			or image.OPTIONAL_HEADER.Magic != 0x20B
		):
			raise ValueError(f"{name} is not an AMD64 executable")
		if version is not None:
			image.parse_data_directories(
				directories=[pefile.DIRECTORY_ENTRY["IMAGE_DIRECTORY_ENTRY_RESOURCE"]]
			)
			versions = {
				table.entries.get(key)
				for group in getattr(image, "FileInfo", [])
				for record in group
				if record.Key == b"StringFileInfo"
				for table in record.StringTable
				for key in (b"FileVersion", b"ProductVersion")
			}
			if versions != {version.encode()}:
				raise ValueError(f"{name} must report Windows version {version}")
	finally:
		image.close()


def sums(files: Mapping[str, bytes]) -> bytes:
	"""The SHA-256 sums of `files`, one `hash  name` line per file."""
	return "".join(
		f"{hashlib.sha256(files[name]).hexdigest()}  {name}\n" for name in sorted(files)
	).encode("utf-8")


def reported_version(cli: Path, version: str) -> None:
	"""Fail unless the CLI reports the release it was built for."""
	result = subprocess.run(
		[str(cli), "--version"],
		capture_output=True,
		text=True,
		encoding="utf-8",
		check=False,
	)
	if result.returncode != 0:
		raise ValueError(f"{cli.name} --version exited {result.returncode}")
	expected = f"foch-cli {version}\n"
	if not result.stdout.startswith(expected):
		raise ValueError(
			f"{cli.name} --version printed {result.stdout!r}, expected {expected!r}"
		)


def validate_payload(files: Mapping[str, bytes], version: str) -> None:
	for name in PORTABLE_LICENSES.values():
		if not files[name].strip():
			raise ValueError(f"empty license file: {name}")
	amd64(files[DESKTOP_EXECUTABLE], DESKTOP_EXECUTABLE, version=version)
	amd64(files[CLI_EXECUTABLE], CLI_EXECUTABLE)
	validate_host(files[DISTRIBUTED_DLL])


def archive_files(
	repo: Path,
	desktop: Path,
	cli: Path,
	host: Path,
	version: str,
) -> dict[str, bytes]:
	"""The files the portable archive carries, keyed by their archive name."""
	files: dict[str, bytes] = {
		archive_name: (repo / source).read_bytes()
		for source, archive_name in PORTABLE_LICENSES.items()
	}
	files[DESKTOP_EXECUTABLE] = desktop.read_bytes()
	files[CLI_EXECUTABLE] = cli.read_bytes()
	files[DISTRIBUTED_DLL] = host.read_bytes()
	validate_payload(files, version)
	reported_version(cli, version)
	files[README_NAME] = readme(version).encode("utf-8")
	files[SUMS_NAME] = sums(files)
	return files


def write_archive(files: Mapping[str, bytes], output: Path, version: str) -> Path:
	"""Write the portable archive; its bytes depend only on `files` and the epoch."""
	output.mkdir(parents=True, exist_ok=True)
	archive = output / f"foch-{version}-{TARGET}-portable.zip"
	entries = [
		ArchiveEntry(
			name, content, EXECUTABLE_MODE if name.endswith(".exe") else TEXT_MODE
		)
		for name, content in sorted(files.items())
	]
	write_zip(entries, archive, source_date_epoch(os.environ), exclusive=True)
	return archive


def read_archive(archive: Path) -> dict[str, bytes]:
	"""The regular files of the archive, keyed by their name."""
	with zipfile.ZipFile(archive) as bundle:
		names = bundle.namelist()
		if len(names) != len(set(names)):
			raise ValueError(f"{archive.name} has duplicate entries")
		if any(
			info.is_dir()
			or stat.S_IFMT(info.external_attr >> 16) not in (0, stat.S_IFREG)
			for info in bundle.infolist()
		):
			raise ValueError(f"{archive.name} has non-file entries")
		return {name: bundle.read(name) for name in names}


def manifest(archive: Path) -> bytes:
	"""The manifest of an archive: its own sum and size, and every file it carries."""
	files = read_archive(archive)
	lines = [
		f"# {archive.name}",
		f"# sha256 {hashlib.sha256(archive.read_bytes()).hexdigest()}",
		f"# bytes {archive.stat().st_size}",
	]
	lines += [
		f"{hashlib.sha256(data).hexdigest()}  {len(data)}  {name}"
		for name, data in sorted(files.items())
	]
	return ("\n".join(lines) + "\n").encode("utf-8")


def check_archive(archive: Path, repo: Path) -> None:
	"""Verify an archive's files, its PE roles and the release identity of its CLI."""
	files = read_archive(archive)
	required = {
		DESKTOP_EXECUTABLE,
		CLI_EXECUTABLE,
		DISTRIBUTED_DLL,
		README_NAME,
		SUMS_NAME,
		*PORTABLE_LICENSES.values(),
	}
	missing = sorted(required - files.keys())
	if missing:
		raise ValueError(f"{archive.name} lacks {missing}")
	unexpected = sorted(files.keys() - required)
	if unexpected:
		raise ValueError(f"{archive.name} carries unexpected files {unexpected}")
	recorded = files[SUMS_NAME].decode("utf-8").splitlines()
	expected = (
		sums({name: data for name, data in files.items() if name != SUMS_NAME})
		.decode("utf-8")
		.splitlines()
	)
	if recorded != expected:
		raise ValueError(f"{archive.name} {SUMS_NAME} does not match its files")
	version = workspace_version(repo)
	validate_payload(files, version)
	identity = FochIdentity(
		version=version,
		cwt_schema_id=repository_schema_hash(repo),
	)
	with tempfile.TemporaryDirectory(prefix="foch-portable-") as work:
		root = Path(work)
		for name, data in files.items():
			(root / name).write_bytes(data)
		verify_foch(
			[str(root / CLI_EXECUTABLE)],
			identity,
			work=root,
			environment=scratch_environment(root / "home"),
		)


def add_arguments(parser: argparse.ArgumentParser) -> None:
	commands = parser.add_subparsers(dest="portable_command", required=True)
	package = commands.add_parser(
		"package", help="Write the Windows x64 portable archive"
	)
	package.add_argument("--out", type=Path, required=True, help="Output directory")
	package.add_argument(
		"--target-dir",
		type=Path,
		help="Directory holding the release binaries (default: target/release)",
	)
	package.add_argument("--desktop", type=Path, help=f"{DESKTOP_EXECUTABLE} to pack")
	package.add_argument("--cli", type=Path, help=f"{CLI_EXECUTABLE} to pack")
	package.add_argument("--host", type=Path, help=f"{HOST_BINARY} to pack")
	package.add_argument("--repo", type=Path)
	check = commands.add_parser("check", help="Verify a portable archive")
	check.add_argument("--archive", type=Path, required=True)
	check.add_argument("--repo", type=Path)
	manifest = commands.add_parser(
		"manifest", help="Write the manifest of a portable archive"
	)
	manifest.add_argument("--archive", type=Path, required=True)
	manifest.add_argument("--out", type=Path, required=True, help="Output file")
	manifest.add_argument("--repo", type=Path)


def run(args: argparse.Namespace) -> int:
	repo = find_repository(args.repo)
	if args.portable_command == "package":
		release = args.target_dir or repo / "target" / "release"
		desktop = args.desktop or release / DESKTOP_EXECUTABLE
		cli = args.cli or release / CLI_EXECUTABLE
		host = args.host or release / HOST_BINARY
		version = workspace_version(repo)
		files = archive_files(repo, desktop, cli, host, version)
		print(write_archive(files, args.out, version))
	elif args.portable_command == "manifest":
		args.out.parent.mkdir(parents=True, exist_ok=True)
		args.out.write_bytes(manifest(args.archive))
		print(args.out)
	else:
		check_archive(args.archive, repo)
		print(f"{args.archive.name} verified")
	return 0
