use semver::Version;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub(crate) mod generation;
mod layer;

pub use layer::{CacheLayerEntryInfo, EvictionStats, FileCacheLayer};

#[derive(Debug)]
pub enum CacheError {
	Io(io::Error),
	Encode(String),
}

impl CacheError {
	pub(crate) fn encode(error: impl fmt::Display) -> Self {
		Self::Encode(error.to_string())
	}
}

impl fmt::Display for CacheError {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Io(error) => write!(formatter, "{error}"),
			Self::Encode(error) => write!(formatter, "{error}"),
		}
	}
}

impl std::error::Error for CacheError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Io(error) => Some(error),
			Self::Encode(_) => None,
		}
	}
}

impl From<io::Error> for CacheError {
	fn from(error: io::Error) -> Self {
		Self::Io(error)
	}
}

const DEFAULT_CACHE_CAP_BYTES: u64 = 1 << 30;

static TEMPORARY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Publish `bytes` at `path` through a temporary sibling that no other writer
/// shares, then rename it into place. Merge workers store cache entries
/// concurrently, and two writers of the same entry must not truncate or rename
/// one temporary file under each other. Writers of one entry write equivalent
/// bytes, so whichever complete file is published last stands.
pub(crate) fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
	let (temporary, mut file) = loop {
		let sequence: u64 = TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
		let temporary: PathBuf = temporary_sibling(path, sequence);
		match OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(&temporary)
		{
			Ok(file) => break (temporary, file),
			Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
			Err(error) => return Err(error),
		}
	};
	let written: io::Result<()> = file.write_all(bytes).and_then(|()| {
		drop(file);
		rename_replacing(&temporary, path, ReplacePolicy::Equivalent)
	});
	if written.is_err() {
		let _ = fs::remove_file(&temporary);
	}
	written
}

/// What a publisher may do after Windows keeps denying the replace.
#[derive(Clone, Copy)]
pub(crate) enum ReplacePolicy {
	/// Writers of one entry publish equivalent bytes. After the denial window,
	/// a complete file already at `to` is enough, and this copy is discarded.
	Equivalent,
	/// The new bytes must replace whatever is there. After the denial window
	/// the error is returned and the caller removes the temporary file.
	Distinct,
}

/// Rename `from` over `to`. Windows refuses (access denied) to replace a
/// file while another writer is replacing it or a handle holds it without
/// delete sharing. Those last moments, so the rename is retried with backoff
/// for a bounded time. The deadline is not a correctness bound: an
/// [`ReplacePolicy::Equivalent`] writer that keeps losing gives way only when
/// a complete file is already published.
pub(crate) fn rename_replacing(from: &Path, to: &Path, policy: ReplacePolicy) -> io::Result<()> {
	const RETRY_FOR: Duration = Duration::from_secs(2);
	const MAX_BACKOFF: Duration = Duration::from_millis(50);
	let deadline = Instant::now() + RETRY_FOR;
	let mut backoff = Duration::from_millis(1);
	loop {
		match fs::rename(from, to) {
			Err(error)
				if cfg!(windows)
					&& error.kind() == io::ErrorKind::PermissionDenied
					&& Instant::now() < deadline =>
			{
				#[cfg(all(test, windows))]
				if let Some(callback) = take_rename_denied_hook() {
					callback();
				}
				std::thread::sleep(backoff);
				backoff = (backoff * 2).min(MAX_BACKOFF);
			}
			Err(error)
				if cfg!(windows)
					&& error.kind() == io::ErrorKind::PermissionDenied
					&& matches!(policy, ReplacePolicy::Equivalent)
					&& to.is_file() =>
			{
				let _ = fs::remove_file(from);
				return Ok(());
			}
			result => return result,
		}
	}
}

/// Runs once, on the writer thread, the first time a Windows replace is denied.
/// The callback must not lock this hook. Tests use it to drop an exclusive
/// handle instead of sleeping until a wall clock expires.
#[cfg(all(test, windows))]
static RENAME_DENIED_HOOK: std::sync::Mutex<Option<Box<dyn Fn() + Send>>> =
	std::sync::Mutex::new(None);

#[cfg(all(test, windows))]
fn take_rename_denied_hook() -> Option<Box<dyn Fn() + Send>> {
	RENAME_DENIED_HOOK
		.lock()
		.expect("rename denial hook")
		.take()
}

#[cfg(all(test, windows))]
fn set_rename_denied_hook(hook: Option<Box<dyn Fn() + Send>>) {
	*RENAME_DENIED_HOOK.lock().expect("rename denial hook") = hook;
}

/// `path` with `.<pid>.<sequence>.tmp` appended to its extension. The
/// extension is extended as it is, never re-spelled as text.
fn temporary_sibling(path: &Path, sequence: u64) -> PathBuf {
	let mut extension: OsString = path.extension().unwrap_or_default().to_os_string();
	extension.push(format!(".{}.{sequence}.tmp", std::process::id()));
	path.with_extension(extension)
}

pub fn cache_cap_bytes() -> u64 {
	std::env::var("FOCH_CACHE_MAX_BYTES")
		.ok()
		.and_then(|value| value.trim().parse().ok())
		.unwrap_or(DEFAULT_CACHE_CAP_BYTES)
}

pub const CACHE_ROOT_ENV: &str = "FOCH_CACHE_ROOT";

pub fn cache_version_namespace(version: &str) -> io::Result<String> {
	Version::parse(version).map_err(|error| {
		io::Error::new(
			io::ErrorKind::InvalidInput,
			format!("cache format version must be SemVer, got {version:?}: {error}"),
		)
	})?;
	Ok(format!("v{version}"))
}

pub fn default_foch_cache_dir() -> PathBuf {
	if let Ok(override_dir) = std::env::var(CACHE_ROOT_ENV) {
		return PathBuf::from(override_dir);
	}
	if let Some(cache_dir) = dirs::cache_dir() {
		let candidate = cache_dir.join("foch");
		if ensure_writable_dir(&candidate) {
			return candidate;
		}
	}

	fallback_cache_root_dir()
}

fn ensure_writable_dir(path: &Path) -> bool {
	// A shared probe name can be unavailable while another reader creates or
	// removes it, changing the cache root despite the directory being writable.
	fs::create_dir_all(path).is_ok() && tempfile::NamedTempFile::new_in(path).is_ok()
}

fn fallback_cache_root_dir() -> PathBuf {
	// An unwritable user cache must not fall back into this checkout's
	// `target/`. That path duplicated multi-gigabyte caches per worktree.
	crate::platform::artifacts::shared_artifact_root().join("foch-cache")
}

#[cfg(test)]
mod tests {
	use super::{cache_version_namespace, ensure_writable_dir, fallback_cache_root_dir};

	#[test]
	fn a_probe_name_collision_does_not_hide_a_writable_directory() {
		let root: tempfile::TempDir = tempfile::tempdir().expect("cache root");
		// An existing entry can make one fixed probe name unavailable even
		// though other files can still be created in the directory.
		let existing: std::path::PathBuf = root.path().join(".foch-write-test");
		std::fs::create_dir(&existing).expect("occupy the former probe name");
		assert!(ensure_writable_dir(root.path()));
		assert!(
			existing.is_dir(),
			"the probe must preserve existing entries"
		);
	}

	#[test]
	fn concurrent_writability_checks_preserve_one_cache_directory() {
		let root: tempfile::TempDir = tempfile::tempdir().expect("cache root");
		let barrier: std::sync::Barrier = std::sync::Barrier::new(8);
		std::thread::scope(|scope| {
			for _ in 0..8 {
				let directory: &std::path::Path = root.path();
				let barrier: &std::sync::Barrier = &barrier;
				scope.spawn(move || {
					barrier.wait();
					for _ in 0..32 {
						assert!(ensure_writable_dir(directory));
					}
				});
			}
		});
		assert_eq!(
			std::fs::read_dir(root.path())
				.expect("list cache root")
				.count(),
			0,
			"writability checks must clean up their temporary files"
		);
	}

	#[test]
	fn cache_namespaces_require_semver() {
		assert_eq!(
			cache_version_namespace("10.2.3").expect("valid SemVer"),
			"v10.2.3"
		);
		assert!(cache_version_namespace("10").is_err());
		assert!(cache_version_namespace("01.2.3").is_err());
		assert!(cache_version_namespace("1.2.3_bad").is_err());
		assert_eq!(
			cache_version_namespace("1.2.3-rc.1+build.7").expect("full SemVer"),
			"v1.2.3-rc.1+build.7"
		);
	}

	#[test]
	fn cache_fallback_is_outside_this_checkout() {
		if std::env::var_os(crate::platform::artifacts::ARTIFACT_DIR_ENV).is_some() {
			return;
		}
		let fallback = fallback_cache_root_dir();
		let repo = crate::platform::artifacts::repository_root();
		assert!(
			!crate::platform::artifacts::is_within(&repo, &fallback),
			"{fallback} must not live under {repo}",
			fallback = fallback.display(),
			repo = repo.display()
		);
	}

	#[test]
	fn a_temporary_sibling_extends_the_extension_it_replaces() {
		let pid: u32 = std::process::id();
		for (path, expected) in [
			("cache/entry.bin", format!("cache/entry.bin.{pid}.7.tmp")),
			("cache/entry", format!("cache/entry..{pid}.7.tmp")),
		] {
			assert_eq!(
				super::temporary_sibling(std::path::Path::new(path), 7),
				std::path::PathBuf::from(expected),
				"{path}"
			);
		}
	}

	/// In memory: some filesystems refuse names that are not UTF-8.
	#[cfg(unix)]
	#[test]
	fn a_temporary_sibling_keeps_an_extension_that_is_not_utf8() {
		use std::ffi::OsStr;
		use std::os::unix::ffi::OsStrExt;

		let path = std::path::Path::new(OsStr::from_bytes(b"cache/entry.\xff"));
		let expected = format!(".{}.7.tmp", std::process::id());
		let mut bytes: Vec<u8> = b"cache/entry.\xff".to_vec();
		bytes.extend_from_slice(expected.as_bytes());
		assert_eq!(
			super::temporary_sibling(path, 7).as_os_str(),
			OsStr::from_bytes(&bytes)
		);
	}

	/// Windows refuses to replace a file while another handle holds it
	/// without delete sharing, as a concurrent writer or reader briefly
	/// does. The write waits for the handle instead of failing.
	#[cfg(windows)]
	#[test]
	fn a_write_waits_for_a_brief_exclusive_hold_on_the_entry() {
		use std::os::windows::fs::OpenOptionsExt;

		let root: tempfile::TempDir = tempfile::tempdir().expect("cache root");
		let entry: std::path::PathBuf = root.path().join("entry.bin");
		std::fs::write(&entry, b"old").expect("seed entry");
		let held = std::sync::Arc::new(std::sync::Mutex::new(Some(
			std::fs::OpenOptions::new()
				.read(true)
				.share_mode(0)
				.open(&entry)
				.expect("hold entry exclusively"),
		)));
		let release = std::sync::Arc::clone(&held);
		super::set_rename_denied_hook(Some(Box::new(move || {
			release.lock().expect("held file").take();
		})));
		struct ClearHook;
		impl Drop for ClearHook {
			fn drop(&mut self) {
				super::set_rename_denied_hook(None);
			}
		}
		let _clear_hook = ClearHook;

		super::write_atomically(&entry, b"new").expect("write after the hold ends");
		drop(held);
		assert_eq!(std::fs::read(&entry).expect("read entry"), b"new");
	}

	#[test]
	fn concurrent_writers_of_one_entry_each_publish_a_complete_file() {
		let root: tempfile::TempDir = tempfile::tempdir().expect("cache root");
		let entry: std::path::PathBuf = root.path().join("entry.bin");
		// Each payload is recognisable in full, so a torn or mixed file fails.
		let payloads: Vec<Vec<u8>> = (0..4u8).map(|writer| vec![writer; 256 * 1024]).collect();
		std::thread::scope(|scope| {
			for payload in &payloads {
				let entry: &std::path::Path = &entry;
				scope.spawn(move || {
					for _ in 0..25 {
						super::write_atomically(entry, payload).expect("write entry");
					}
				});
			}
		});
		let published: Vec<u8> = std::fs::read(&entry).expect("read entry");
		assert!(payloads.contains(&published), "the entry mixes writers");
		let leftovers: Vec<std::ffi::OsString> = std::fs::read_dir(root.path())
			.expect("list cache root")
			.map(|item| item.expect("cache entry").file_name())
			.filter(|name| name != "entry.bin")
			.collect();
		assert!(leftovers.is_empty(), "{leftovers:?}");
	}
}
