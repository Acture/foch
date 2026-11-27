//! What can be recovered when the current EU4 input is not fully analyzable.
//!
//! Foch reads the launcher's playset and the installed Workshop items. Either
//! can be missing, corrupt, unreadable, or ambiguous, and the four cases call
//! for different responses. This module classifies a failure and lists the
//! actions that are safe for it.
//!
//! The classification is evidence, not advice. A report keeps the original
//! error text, names the artifact the failure is about, and offers an action
//! only when Foch can state what that action touches. A permission error and
//! an ambiguity never offer a removal, because neither says the mod is dead.
//! A read-only analysis and a "leave it out for this run" never write, and
//! are kept apart from the one action that does.
//!
//! The Steam download paths are listed, not carried out: Foch does not verify
//! Steam's download behavior, so it names those paths together with the
//! conditions that reject them instead of running them.
//!
//! The launcher cleanup is a preview and a confirmation. The preview states
//! the exact bytes that would change and keeps the original ones; the write
//! happens only when a caller confirms the previewed digest, replaces the
//! file atomically, and leaves the original bytes in a backup that restores
//! it.

use crate::playset::steam::SteamWorkshopError;
use crate::playset::{ParseError, ParseErrorKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Why a playset mod cannot be analyzed, as far as the evidence goes.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryKind {
	/// The mod is definitively absent: the file or directory that must hold it
	/// is not there.
	MissingContent,
	/// A file that must exist does exist, but cannot be read as the format it
	/// claims: a corrupt Workshop manifest or a corrupt launcher descriptor.
	CorruptMetadata,
	/// The file or directory exists, but the operating system refuses access.
	PermissionDenied,
	/// Foch cannot tell what happened: the evidence is ambiguous, or the
	/// failure is of a kind it does not interpret.
	UnknownProvenance,
}

impl RecoveryKind {
	/// The kind as a short name, for a report a person reads.
	pub fn label(self) -> &'static str {
		match self {
			Self::MissingContent => "missing_content",
			Self::CorruptMetadata => "corrupt_metadata",
			Self::PermissionDenied => "permission_denied",
			Self::UnknownProvenance => "unknown_provenance",
		}
	}

	/// The kind of an I/O failure. A file that is not there is a definite
	/// absence, a refused file is a permission error, and anything else stays
	/// unknown rather than being guessed into a repair.
	pub fn from_io_error(error: &io::Error) -> Self {
		match error.kind() {
			io::ErrorKind::NotFound => Self::MissingContent,
			io::ErrorKind::PermissionDenied => Self::PermissionDenied,
			_ => Self::UnknownProvenance,
		}
	}

	/// Whether a launcher entry for this failure can be removed from the
	/// launcher's playset.
	///
	/// Only a failure that proves the entry is dead qualifies. A corrupt
	/// Workshop manifest does not: Steam's record is broken, but the mod may
	/// still be installed and still load, so removing the entry could drop a
	/// working mod. A corrupt launcher descriptor does: the launcher's own
	/// copy is the broken thing, and the game skips such an entry anyway.
	pub fn allows_launcher_removal(self, artifact: &RecoveryArtifact) -> bool {
		match self {
			Self::MissingContent => true,
			Self::CorruptMetadata => {
				matches!(artifact, RecoveryArtifact::LauncherDescriptor { .. })
			}
			Self::PermissionDenied | Self::UnknownProvenance => false,
		}
	}
}

/// The artifact a recovery report is about.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "artifact")]
pub enum RecoveryArtifact {
	/// The launcher's own copy of the mod descriptor, `mod/ugc_<id>.mod`.
	LauncherDescriptor { path: PathBuf },
	/// The launcher's playset file, `dlc_load.json`.
	LauncherPlayset { path: PathBuf },
	/// Steam's Workshop manifest, `appworkshop_<appid>.acf`.
	WorkshopManifest { path: PathBuf },
	/// The installed content directory of a Workshop item.
	WorkshopContent { path: PathBuf },
	/// The mod itself, where no single file carries the fault.
	Mod,
}

/// What a recovery report is about.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "subject")]
pub enum RecoverySubject {
	/// One entry of the launcher's playset.
	PlaysetEntry {
		/// The entry's position in the load order, 1-based as the inspection
		/// reports it.
		position: usize,
		/// The Workshop id the entry names, when it names one.
		workshop_id: Option<String>,
		/// The name the entry carries.
		name: String,
	},
	/// The launcher's playset file as a whole.
	LauncherPlayset {
		/// The playset file.
		path: PathBuf,
	},
	/// The Steam Workshop installation as a whole.
	WorkshopInstallation {
		/// The manifest that describes the installation, when it is known.
		manifest_path: Option<PathBuf>,
		/// The content root of the installation, when it is known.
		content_root: Option<PathBuf>,
	},
}

/// What a recovery action does.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryActionKind {
	/// Analyze the playset without this mod. Nothing is written.
	AnalyzeWithout,
	/// Keep this mod in the playset and stop treating its failure as blocking
	/// for this run. Nothing is written.
	IgnoreForThisRun,
	/// Remove the dead entry from the launcher's playset file.
	RemoveLauncherEntry,
	/// Reinstall the Workshop item through the Steam client.
	ReinstallFromWorkshopClient,
	/// Download the Workshop item with SteamCMD.
	DownloadWithSteamCmd,
}

impl RecoveryActionKind {
	/// The action as a short name, for a report a person reads.
	pub fn label(self) -> &'static str {
		match self {
			Self::AnalyzeWithout => "analyze_without",
			Self::IgnoreForThisRun => "ignore_for_this_run",
			Self::RemoveLauncherEntry => "remove_launcher_entry",
			Self::ReinstallFromWorkshopClient => "reinstall_from_workshop_client",
			Self::DownloadWithSteamCmd => "download_with_steamcmd",
		}
	}
}

/// What a recovery action acts on.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "target")]
pub enum RecoveryTarget {
	/// The analysis of the current playset, held in memory.
	Analysis {
		/// The playset positions the action covers.
		positions: Vec<usize>,
	},
	/// One entry of the launcher's playset file.
	LauncherEntry {
		/// The launcher's playset file.
		playset_path: PathBuf,
		/// The entry as `dlc_load.json` writes it.
		entry_path: String,
		/// The entry's position in the load order, 1-based.
		position: usize,
	},
	/// One Workshop item's installation.
	WorkshopItem {
		workshop_id: String,
		/// The installed content directory, when it is known.
		content_path: Option<PathBuf>,
	},
}

/// How far a recovery action reaches.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryScope {
	/// This run only. No file changes.
	ThisRun,
	/// The launcher's playset file, and only the named entry in it.
	LauncherEntry,
	/// The Workshop item's installation.
	WorkshopInstallation,
}

/// One action the recovery offers.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryAction {
	pub kind: RecoveryActionKind,
	pub target: RecoveryTarget,
	pub scope: RecoveryScope,
	/// Whether the action writes to disk. A read-only analysis and a "leave
	/// it out for this run" never write.
	pub writes: bool,
	/// Why Foch does not carry the action out itself. `None` for an action
	/// Foch performs.
	pub deferred: Option<String>,
	/// The conditions that reject the action.
	pub rejection_conditions: Vec<String>,
}

/// One classified failure, with the actions that are safe for it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryReport {
	pub subject: RecoverySubject,
	pub kind: RecoveryKind,
	pub artifact: RecoveryArtifact,
	/// The original report of the failure, kept as it was written.
	pub detail: String,
	pub actions: Vec<RecoveryAction>,
}

/// What the current input can be recovered from.
///
/// A plan holds one report per failure. It never mixes a read-only action
/// with a write: [`RecoveryPlan::write_actions`] returns the actions that
/// touch a file, and every one of them names its target.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryPlan {
	pub reports: Vec<RecoveryReport>,
}

impl RecoveryPlan {
	/// The actions that write to disk.
	pub fn write_actions(&self) -> impl Iterator<Item = &RecoveryAction> {
		self.reports
			.iter()
			.flat_map(|report| report.actions.iter())
			.filter(|action| action.writes)
	}

	/// The actions Foch names but does not carry out.
	pub fn deferred_actions(&self) -> impl Iterator<Item = &RecoveryAction> {
		self.reports
			.iter()
			.flat_map(|report| report.actions.iter())
			.filter(|action| action.deferred.is_some())
	}

	/// Whether the plan offers a launcher removal at all.
	pub fn offers_removal(&self) -> bool {
		self.write_actions()
			.any(|action| action.kind == RecoveryActionKind::RemoveLauncherEntry)
	}

	/// The report of one playset position.
	pub fn report_for_position(&self, position: usize) -> Option<&RecoveryReport> {
		self.reports.iter().find(|report| {
			matches!(
				report.subject,
				RecoverySubject::PlaysetEntry {
					position: reported, ..
				} if reported == position
			)
		})
	}
}

/// What the recovery actions of one report can name.
#[derive(Clone, Debug, Default)]
pub struct RecoveryContext {
	/// The launcher's playset file.
	pub playset_path: Option<PathBuf>,
	/// The entry as `dlc_load.json` writes it, relative to the data
	/// directory.
	pub entry_path: Option<String>,
	/// The entry's position in the load order, 1-based.
	pub position: Option<usize>,
	/// The Workshop id of the mod, when the entry names one.
	pub workshop_id: Option<String>,
	/// The installed content directory of the Workshop item.
	pub content_path: Option<PathBuf>,
}

/// The recovery kind of a Workshop installation failure.
pub fn classify_workshop_error(error: &SteamWorkshopError) -> RecoveryKind {
	match error {
		// The item is not installed: the ACF does not list it, or the
		// directory it names is gone.
		SteamWorkshopError::MissingItem { .. }
		| SteamWorkshopError::MissingItemContent { .. }
		| SteamWorkshopError::MissingWorkshopManifest { .. }
		| SteamWorkshopError::MissingContentRoot { .. } => RecoveryKind::MissingContent,
		// The manifest exists but does not parse.
		SteamWorkshopError::InvalidManifest { .. } => RecoveryKind::CorruptMetadata,
		// A read that failed for a reason the host reports.
		SteamWorkshopError::ReadManifest { source, .. }
		| SteamWorkshopError::InspectItemContent { source, .. } => RecoveryKind::from_io_error(source),
		// Steam's `manifest = -1` sentinel names no version: the item is
		// installed, but its version is unknown.
		SteamWorkshopError::UnavailableManifest { .. } => RecoveryKind::UnknownProvenance,
		// An ambiguous item, a symlinked or escaping path, a mismatched app
		// id, or a discovery failure: Foch cannot say what is installed.
		_ => RecoveryKind::UnknownProvenance,
	}
}

/// The recovery kind of a descriptor that could not be read.
pub fn classify_descriptor_error(error: &ParseError) -> RecoveryKind {
	match error.kind {
		ParseErrorKind::Io => match error.io_kind {
			Some(io::ErrorKind::PermissionDenied) => RecoveryKind::PermissionDenied,
			Some(io::ErrorKind::NotFound) => RecoveryKind::MissingContent,
			_ => RecoveryKind::UnknownProvenance,
		},
		ParseErrorKind::Format | ParseErrorKind::InvalidReplacePath => {
			RecoveryKind::CorruptMetadata
		}
	}
}

/// The artifact a Workshop installation failure is about.
pub fn workshop_error_artifact(error: &SteamWorkshopError) -> RecoveryArtifact {
	match error {
		SteamWorkshopError::InvalidManifest { manifest_path, .. }
		| SteamWorkshopError::ReadManifest { manifest_path, .. }
		| SteamWorkshopError::UnavailableManifest { manifest_path, .. }
		| SteamWorkshopError::MissingWorkshopManifest { manifest_path, .. } => {
			RecoveryArtifact::WorkshopManifest {
				path: manifest_path.clone(),
			}
		}
		SteamWorkshopError::MissingContentRoot { content_root } => {
			RecoveryArtifact::WorkshopContent {
				path: content_root.clone(),
			}
		}
		SteamWorkshopError::MissingItemContent { content_path, .. }
		| SteamWorkshopError::InspectItemContent { content_path, .. } => {
			RecoveryArtifact::WorkshopContent {
				path: content_path.clone(),
			}
		}
		SteamWorkshopError::NoWorkshopLibraries { steam_root, app_id } => {
			RecoveryArtifact::WorkshopContent {
				path: steam_root
					.join("steamapps")
					.join("workshop")
					.join("content")
					.join(app_id.to_string()),
			}
		}
		_ => RecoveryArtifact::Mod,
	}
}

/// The subject a Workshop installation failure is about.
fn workshop_error_subject(error: &SteamWorkshopError) -> RecoverySubject {
	let manifest_path = match error {
		SteamWorkshopError::InvalidManifest { manifest_path, .. }
		| SteamWorkshopError::ReadManifest { manifest_path, .. }
		| SteamWorkshopError::UnavailableManifest { manifest_path, .. }
		| SteamWorkshopError::MissingWorkshopManifest { manifest_path, .. } => {
			Some(manifest_path.clone())
		}
		_ => None,
	};
	let content_root = match error {
		SteamWorkshopError::MissingContentRoot { content_root }
		| SteamWorkshopError::MissingWorkshopManifest { content_root, .. } => Some(content_root.clone()),
		SteamWorkshopError::NoWorkshopLibraries { steam_root, app_id } => Some(
			steam_root
				.join("steamapps")
				.join("workshop")
				.join("content")
				.join(app_id.to_string()),
		),
		_ => None,
	};
	RecoverySubject::WorkshopInstallation {
		manifest_path,
		content_root,
	}
}

/// Classify a failure of the Workshop installation as a whole.
///
/// The installation is not one mod, so the report names the library rather
/// than an entry, and it offers no removal: a broken installation says
/// nothing about whether a given entry still loads.
pub fn classify_workshop_installation(error: &SteamWorkshopError) -> RecoveryReport {
	let kind = classify_workshop_error(error);
	let artifact = workshop_error_artifact(error);
	let subject = workshop_error_subject(error);
	classify_recovery(
		subject,
		kind,
		artifact,
		error.to_string(),
		&RecoveryContext::default(),
	)
}

/// Classify one failure and list the actions that are safe for it.
pub fn classify_recovery(
	subject: RecoverySubject,
	kind: RecoveryKind,
	artifact: RecoveryArtifact,
	detail: impl Into<String>,
	context: &RecoveryContext,
) -> RecoveryReport {
	let actions = actions_for(kind, &artifact, context);
	RecoveryReport {
		subject,
		kind,
		artifact,
		detail: detail.into(),
		actions,
	}
}

/// The actions a classified failure offers.
fn actions_for(
	kind: RecoveryKind,
	artifact: &RecoveryArtifact,
	context: &RecoveryContext,
) -> Vec<RecoveryAction> {
	let mut actions = Vec::new();
	// The read-only actions are about one entry; a failure of the playset
	// file itself has no entry to analyze without or to ignore.
	if let Some(position) = context.position {
		let positions = vec![position];
		// Read-only: the rest of the playset can be analyzed without this mod.
		actions.push(RecoveryAction {
			kind: RecoveryActionKind::AnalyzeWithout,
			target: RecoveryTarget::Analysis {
				positions: positions.clone(),
			},
			scope: RecoveryScope::ThisRun,
			writes: false,
			deferred: None,
			rejection_conditions: Vec::new(),
		});
		// Read-only: the entry stays in the playset, and its failure stops
		// blocking this run.
		actions.push(RecoveryAction {
			kind: RecoveryActionKind::IgnoreForThisRun,
			target: RecoveryTarget::Analysis { positions },
			scope: RecoveryScope::ThisRun,
			writes: false,
			deferred: None,
			rejection_conditions: Vec::new(),
		});
	}
	// The one write: a dead launcher entry, named exactly.
	if kind.allows_launcher_removal(artifact)
		&& let (Some(playset_path), Some(entry_path), Some(position)) = (
			context.playset_path.clone(),
			context.entry_path.clone(),
			context.position,
		) {
		actions.push(RecoveryAction {
			kind: RecoveryActionKind::RemoveLauncherEntry,
			target: RecoveryTarget::LauncherEntry {
				playset_path,
				entry_path,
				position,
			},
			scope: RecoveryScope::LauncherEntry,
			writes: true,
			deferred: None,
			rejection_conditions: vec![
				"the launcher's playset file must still hold the bytes the preview was made from"
					.to_string(),
				"the caller must confirm the exact entry to remove".to_string(),
			],
		});
	}
	// The Steam paths, named but not carried out.
	if let Some(workshop_id) = context.workshop_id.clone() {
		let target = RecoveryTarget::WorkshopItem {
			workshop_id: workshop_id.clone(),
			content_path: context.content_path.clone(),
		};
		actions.push(RecoveryAction {
			kind: RecoveryActionKind::ReinstallFromWorkshopClient,
			target: target.clone(),
			scope: RecoveryScope::WorkshopInstallation,
			writes: false,
			deferred: Some(
				"Foch does not drive the Steam client; the item is reinstalled there.".to_string(),
			),
			rejection_conditions: vec![
				"the item must still be published on the Workshop".to_string(),
				"the Steam client must be installed and signed in".to_string(),
			],
		});
		actions.push(RecoveryAction {
			kind: RecoveryActionKind::DownloadWithSteamCmd,
			target,
			scope: RecoveryScope::WorkshopInstallation,
			writes: false,
			deferred: Some(
				"Foch does not run SteamCMD: its behavior for Workshop items is not verified."
					.to_string(),
			),
			rejection_conditions: vec![
				"SteamCMD's download of this Workshop item is not verified by Foch".to_string(),
				"no command is run and no file is written by this action".to_string(),
			],
		});
	}
	actions
}

/// The change a launcher cleanup would make, before it is applied.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LauncherCleanupPreview {
	/// The launcher's playset file.
	pub target_path: PathBuf,
	/// The entry the cleanup removes, as `dlc_load.json` writes it.
	pub removed_entry: String,
	/// The index of that entry in `enabled_mods`.
	pub removed_index: usize,
	/// The entries that remain, in order.
	pub remaining_entries: Vec<String>,
	/// The digest of the bytes the target holds now.
	pub original_digest: String,
	/// The digest of the bytes the cleanup would write.
	pub result_digest: String,
	/// Where the original bytes are kept.
	pub backup_path: PathBuf,
	/// The bytes the cleanup would write.
	pub result_bytes: Vec<u8>,
}

/// What a caller must state to let a launcher cleanup write.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LauncherCleanupConfirmation {
	/// The digest of the exact bytes the caller previewed.
	pub expected_digest: String,
	/// The entry the caller confirmed removing, as the launcher writes it.
	pub confirmed_entry: String,
}

/// What a launcher cleanup did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LauncherCleanupOutcome {
	/// The launcher's playset file.
	pub target_path: PathBuf,
	/// Where the original bytes are kept.
	pub backup_path: PathBuf,
	/// The entry that was removed.
	pub removed_entry: String,
	/// The digest of the bytes the file holds now.
	pub digest: String,
}

/// Why a launcher cleanup could not be previewed or applied.
#[derive(Debug)]
pub enum LauncherCleanupError {
	/// The launcher's playset file could not be read.
	Unreadable { path: PathBuf, detail: String },
	/// The file is not a launcher playset Foch understands.
	NotAPlayset { path: PathBuf, detail: String },
	/// The entry named by the caller is not in the playset.
	UnknownEntry { path: PathBuf, entry: String },
	/// The entry appears more than once, so the target is ambiguous.
	AmbiguousEntry { path: PathBuf, entry: String },
	/// The caller did not confirm the previewed change.
	NotConfirmed { detail: String },
	/// The playset file changed since the preview.
	TargetChanged { path: PathBuf },
	/// A backup of the original bytes already exists.
	BackupExists { path: PathBuf },
	/// The write failed.
	WriteFailed { path: PathBuf, detail: String },
}

impl std::fmt::Display for LauncherCleanupError {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Unreadable { path, detail } => {
				write!(formatter, "{}: {detail}", path.display())
			}
			Self::NotAPlayset { path, detail } => {
				write!(formatter, "{}: {detail}", path.display())
			}
			Self::UnknownEntry { path, entry } => {
				write!(formatter, "{}: no entry `{entry}`", path.display())
			}
			Self::AmbiguousEntry { path, entry } => {
				write!(
					formatter,
					"{}: entry `{entry}` appears more than once",
					path.display()
				)
			}
			Self::NotConfirmed { detail } => formatter.write_str(detail),
			Self::TargetChanged { path } => {
				write!(formatter, "{}: changed since the preview", path.display())
			}
			Self::BackupExists { path } => {
				write!(
					formatter,
					"{}: a backup of the original bytes already exists",
					path.display()
				)
			}
			Self::WriteFailed { path, detail } => {
				write!(formatter, "{}: {detail}", path.display())
			}
		}
	}
}

impl std::error::Error for LauncherCleanupError {}

/// The backup file a launcher cleanup keeps next to the playset.
fn launcher_backup_path(target_path: &Path) -> PathBuf {
	let name = target_path
		.file_name()
		.map(|name| name.to_string_lossy().into_owned())
		.unwrap_or_else(|| "dlc_load.json".to_string());
	target_path.with_file_name(format!("{name}.foch-backup"))
}

/// The digest of some bytes, as lowercase hexadecimal.
fn digest_of(bytes: &[u8]) -> String {
	let mut hasher = Sha256::new();
	hasher.update(bytes);
	let digest = hasher.finalize();
	let mut text = String::with_capacity(digest.len() * 2);
	for byte in digest {
		use std::fmt::Write as _;
		let _ = write!(text, "{byte:02x}");
	}
	text
}

/// The entries of a launcher playset, and the file they came from.
fn read_launcher_entries(path: &Path, bytes: &[u8]) -> Result<Vec<String>, LauncherCleanupError> {
	let value: serde_json::Value =
		serde_json::from_slice(bytes).map_err(|error| LauncherCleanupError::NotAPlayset {
			path: path.to_path_buf(),
			detail: error.to_string(),
		})?;
	let entries = value
		.get("enabled_mods")
		.and_then(serde_json::Value::as_array)
		.ok_or_else(|| LauncherCleanupError::NotAPlayset {
			path: path.to_path_buf(),
			detail: "the playset has no `enabled_mods` list".to_string(),
		})?;
	entries
		.iter()
		.map(|entry| {
			entry
				.as_str()
				.map(str::to_string)
				.ok_or_else(|| LauncherCleanupError::NotAPlayset {
					path: path.to_path_buf(),
					detail: "an `enabled_mods` entry is not a path".to_string(),
				})
		})
		.collect()
}

/// Preview the removal of one launcher entry, without writing anything.
///
/// The preview names the entry, the bytes that would change, and the backup
/// that would keep the original ones.
pub fn preview_launcher_cleanup(
	target_path: &Path,
	entry_path: &str,
) -> Result<LauncherCleanupPreview, LauncherCleanupError> {
	let metadata = std::fs::symlink_metadata(target_path).map_err(|error| {
		LauncherCleanupError::Unreadable {
			path: target_path.to_path_buf(),
			detail: error.to_string(),
		}
	})?;
	if !metadata.file_type().is_file() {
		return Err(LauncherCleanupError::Unreadable {
			path: target_path.to_path_buf(),
			detail: "the launcher's playset is not a regular file".to_string(),
		});
	}
	let original_bytes =
		std::fs::read(target_path).map_err(|error| LauncherCleanupError::Unreadable {
			path: target_path.to_path_buf(),
			detail: error.to_string(),
		})?;
	let entries = read_launcher_entries(target_path, &original_bytes)?;
	let matching = entries
		.iter()
		.enumerate()
		.filter(|(_, entry)| entry.as_str() == entry_path)
		.map(|(index, _)| index)
		.collect::<Vec<_>>();
	match matching.as_slice() {
		[] => Err(LauncherCleanupError::UnknownEntry {
			path: target_path.to_path_buf(),
			entry: entry_path.to_string(),
		}),
		[index] => {
			let mut value: serde_json::Value =
				serde_json::from_slice(&original_bytes).map_err(|error| {
					LauncherCleanupError::NotAPlayset {
						path: target_path.to_path_buf(),
						detail: error.to_string(),
					}
				})?;
			let list = value
				.get_mut("enabled_mods")
				.and_then(serde_json::Value::as_array_mut)
				.ok_or_else(|| LauncherCleanupError::NotAPlayset {
					path: target_path.to_path_buf(),
					detail: "the playset has no `enabled_mods` list".to_string(),
				})?;
			list.remove(*index);
			let result_bytes = serde_json::to_string_pretty(&value)
				.map_err(|error| LauncherCleanupError::WriteFailed {
					path: target_path.to_path_buf(),
					detail: error.to_string(),
				})?
				.into_bytes();
			let remaining_entries = entries
				.iter()
				.enumerate()
				.filter(|(position, _)| *position != *index)
				.map(|(_, entry)| entry.clone())
				.collect::<Vec<_>>();
			Ok(LauncherCleanupPreview {
				target_path: target_path.to_path_buf(),
				removed_entry: entry_path.to_string(),
				removed_index: *index,
				remaining_entries,
				original_digest: digest_of(&original_bytes),
				result_digest: digest_of(&result_bytes),
				backup_path: launcher_backup_path(target_path),
				result_bytes,
			})
		}
		_ => Err(LauncherCleanupError::AmbiguousEntry {
			path: target_path.to_path_buf(),
			entry: entry_path.to_string(),
		}),
	}
}

/// Apply a previewed launcher cleanup.
///
/// The write happens only when the caller confirmed the previewed digest and
/// the entry, and only when the file still holds the previewed bytes. The
/// original bytes are kept in a backup, and the new bytes replace the file
/// atomically.
pub fn apply_launcher_cleanup(
	preview: &LauncherCleanupPreview,
	confirmation: &LauncherCleanupConfirmation,
) -> Result<LauncherCleanupOutcome, LauncherCleanupError> {
	if confirmation.expected_digest != preview.original_digest {
		return Err(LauncherCleanupError::NotConfirmed {
			detail: "the confirmed digest is not the digest of the previewed bytes".to_string(),
		});
	}
	if confirmation.confirmed_entry != preview.removed_entry {
		return Err(LauncherCleanupError::NotConfirmed {
			detail: format!(
				"the confirmed entry `{}` is not the entry the preview removes",
				confirmation.confirmed_entry
			),
		});
	}
	let current_bytes =
		std::fs::read(&preview.target_path).map_err(|error| LauncherCleanupError::Unreadable {
			path: preview.target_path.clone(),
			detail: error.to_string(),
		})?;
	if digest_of(&current_bytes) != preview.original_digest {
		return Err(LauncherCleanupError::TargetChanged {
			path: preview.target_path.clone(),
		});
	}
	if preview.backup_path.exists() {
		return Err(LauncherCleanupError::BackupExists {
			path: preview.backup_path.clone(),
		});
	}
	write_atomically(&preview.backup_path, &current_bytes).map_err(|error| {
		LauncherCleanupError::WriteFailed {
			path: preview.backup_path.clone(),
			detail: error.to_string(),
		}
	})?;
	write_atomically(&preview.target_path, &preview.result_bytes).map_err(|error| {
		LauncherCleanupError::WriteFailed {
			path: preview.target_path.clone(),
			detail: error.to_string(),
		}
	})?;
	Ok(LauncherCleanupOutcome {
		target_path: preview.target_path.clone(),
		backup_path: preview.backup_path.clone(),
		removed_entry: preview.removed_entry.clone(),
		digest: preview.result_digest.clone(),
	})
}

/// Put a launcher's playset back the way the backup holds it.
pub fn restore_launcher_playset(
	target_path: &Path,
	backup_path: &Path,
) -> Result<String, LauncherCleanupError> {
	let bytes = std::fs::read(backup_path).map_err(|error| LauncherCleanupError::Unreadable {
		path: backup_path.to_path_buf(),
		detail: error.to_string(),
	})?;
	// A backup that does not parse is not a playset, and writing it back would
	// replace a working file with a broken one.
	read_launcher_entries(backup_path, &bytes)?;
	write_atomically(target_path, &bytes).map_err(|error| LauncherCleanupError::WriteFailed {
		path: target_path.to_path_buf(),
		detail: error.to_string(),
	})?;
	Ok(digest_of(&bytes))
}

/// Write bytes through a temporary file in the same directory, so a reader
/// never sees a half-written file.
fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
	static COUNTER: AtomicU64 = AtomicU64::new(0);
	let directory = path.parent().unwrap_or_else(|| Path::new("."));
	let name = path
		.file_name()
		.map(|name| name.to_string_lossy().into_owned())
		.unwrap_or_else(|| "file".to_string());
	let temporary = directory.join(format!(
		".{name}.foch-tmp-{}-{}",
		std::process::id(),
		COUNTER.fetch_add(1, Ordering::Relaxed)
	));
	let write = || -> io::Result<()> {
		std::fs::write(&temporary, bytes)?;
		std::fs::rename(&temporary, path)
	};
	if let Err(error) = write() {
		let _ = std::fs::remove_file(&temporary);
		return Err(error);
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::playset::ParseErrorKind;
	use std::fs;
	use tempfile::TempDir;

	fn playset_fixture(entries: &[&str]) -> (TempDir, PathBuf) {
		let temp = TempDir::new().expect("temp dir");
		let path = temp.path().join("dlc_load.json");
		let list = entries
			.iter()
			.map(|entry| format!("\"{entry}\""))
			.collect::<Vec<_>>()
			.join(", ");
		fs::write(
			&path,
			format!("{{\"enabled_mods\":[{list}],\"disabled_dlcs\":[]}}"),
		)
		.expect("write playset");
		(temp, path)
	}

	fn entry_context() -> RecoveryContext {
		RecoveryContext {
			playset_path: Some(PathBuf::from("/playset/dlc_load.json")),
			entry_path: Some("mod/ugc_42.mod".to_string()),
			position: Some(2),
			workshop_id: Some("42".to_string()),
			content_path: Some(PathBuf::from("/workshop/content/236850/42")),
		}
	}

	fn report_for(
		kind: RecoveryKind,
		artifact: RecoveryArtifact,
		context: &RecoveryContext,
	) -> RecoveryReport {
		classify_recovery(
			RecoverySubject::PlaysetEntry {
				position: context.position.unwrap_or_default(),
				workshop_id: context.workshop_id.clone(),
				name: "A Mod".to_string(),
			},
			kind,
			artifact,
			"the original report",
			context,
		)
	}

	#[test]
	fn a_missing_item_is_a_definite_absence() {
		let error = SteamWorkshopError::MissingItem {
			app_id: 236850,
			workshop_id: "42".parse().expect("workshop id"),
		};
		assert_eq!(
			classify_workshop_error(&error),
			RecoveryKind::MissingContent
		);
	}

	#[test]
	fn a_corrupt_manifest_is_corrupt_metadata() {
		let error = SteamWorkshopError::InvalidManifest {
			manifest_path: PathBuf::from("/steam/appworkshop_236850.acf"),
			detail: "unterminated value".to_string(),
		};
		assert_eq!(
			classify_workshop_error(&error),
			RecoveryKind::CorruptMetadata
		);
		assert!(matches!(
			workshop_error_artifact(&error),
			RecoveryArtifact::WorkshopManifest { .. }
		));
	}

	#[test]
	fn a_refused_manifest_is_a_permission_error() {
		let error = SteamWorkshopError::ReadManifest {
			manifest_path: PathBuf::from("/steam/appworkshop_236850.acf"),
			source: io::Error::from(io::ErrorKind::PermissionDenied),
		};
		assert_eq!(
			classify_workshop_error(&error),
			RecoveryKind::PermissionDenied
		);
	}

	#[test]
	fn an_ambiguous_item_is_unknown_provenance() {
		let error = SteamWorkshopError::AmbiguousItem {
			app_id: 236850,
			workshop_id: "42".parse().expect("workshop id"),
			manifest_paths: vec![PathBuf::from("/a/appworkshop_236850.acf")],
		};
		assert_eq!(
			classify_workshop_error(&error),
			RecoveryKind::UnknownProvenance
		);
	}

	#[test]
	fn a_descriptor_failure_is_told_apart_by_what_it_is() {
		let missing = ParseError::io(
			PathBuf::from("/playset/mod/ugc_42.mod"),
			io::Error::from(io::ErrorKind::NotFound),
		);
		assert_eq!(
			classify_descriptor_error(&missing),
			RecoveryKind::MissingContent
		);
		let refused = ParseError::io(
			PathBuf::from("/playset/mod/ugc_42.mod"),
			io::Error::from(io::ErrorKind::PermissionDenied),
		);
		assert_eq!(
			classify_descriptor_error(&refused),
			RecoveryKind::PermissionDenied
		);
		let corrupt = ParseError::format(PathBuf::from("/playset/mod/ugc_42.mod"), "unterminated");
		assert_eq!(
			classify_descriptor_error(&corrupt),
			RecoveryKind::CorruptMetadata
		);
		assert_eq!(corrupt.kind, ParseErrorKind::Format);
	}

	#[test]
	fn permission_errors_and_ambiguity_never_offer_a_removal() {
		let context = entry_context();
		for kind in [
			RecoveryKind::PermissionDenied,
			RecoveryKind::UnknownProvenance,
		] {
			let report = report_for(
				kind,
				RecoveryArtifact::WorkshopContent {
					path: PathBuf::from("/workshop/content/236850/42"),
				},
				&context,
			);
			assert!(
				report.actions.iter().all(|action| !action.writes),
				"{kind:?} must not offer a write: {:?}",
				report.actions
			);
			assert!(
				!report
					.actions
					.iter()
					.any(|action| action.kind == RecoveryActionKind::RemoveLauncherEntry),
				"{kind:?} must not offer a removal"
			);
		}
	}

	#[test]
	fn a_definite_absence_offers_exactly_one_named_removal() {
		let context = entry_context();
		let report = report_for(
			RecoveryKind::MissingContent,
			RecoveryArtifact::WorkshopContent {
				path: PathBuf::from("/workshop/content/236850/42"),
			},
			&context,
		);
		let removals = report
			.actions
			.iter()
			.filter(|action| action.kind == RecoveryActionKind::RemoveLauncherEntry)
			.collect::<Vec<_>>();
		assert_eq!(removals.len(), 1, "{:?}", report.actions);
		let removal = removals[0];
		assert!(removal.writes);
		assert_eq!(removal.scope, RecoveryScope::LauncherEntry);
		assert!(matches!(
			&removal.target,
			RecoveryTarget::LauncherEntry {
				playset_path,
				entry_path,
				position,
			} if playset_path == &PathBuf::from("/playset/dlc_load.json")
				&& entry_path == "mod/ugc_42.mod"
				&& *position == 2
		));
	}

	#[test]
	fn a_corrupt_launcher_descriptor_may_be_removed_but_a_corrupt_manifest_may_not() {
		let context = entry_context();
		let launcher = report_for(
			RecoveryKind::CorruptMetadata,
			RecoveryArtifact::LauncherDescriptor {
				path: PathBuf::from("/playset/mod/ugc_42.mod"),
			},
			&context,
		);
		assert!(
			launcher
				.actions
				.iter()
				.any(|action| action.kind == RecoveryActionKind::RemoveLauncherEntry)
		);
		let manifest = report_for(
			RecoveryKind::CorruptMetadata,
			RecoveryArtifact::WorkshopManifest {
				path: PathBuf::from("/steam/appworkshop_236850.acf"),
			},
			&context,
		);
		assert!(
			manifest.actions.iter().all(|action| !action.writes),
			"a broken Steam record says nothing about the entry: {:?}",
			manifest.actions
		);
	}

	#[test]
	fn a_read_only_analysis_and_an_ignore_never_write() {
		let context = entry_context();
		let report = report_for(
			RecoveryKind::MissingContent,
			RecoveryArtifact::WorkshopContent {
				path: PathBuf::from("/workshop/content/236850/42"),
			},
			&context,
		);
		for kind in [
			RecoveryActionKind::AnalyzeWithout,
			RecoveryActionKind::IgnoreForThisRun,
		] {
			let action = report
				.actions
				.iter()
				.find(|action| action.kind == kind)
				.unwrap_or_else(|| panic!("{kind:?} must be offered"));
			assert!(!action.writes, "{kind:?} must not write");
			assert_eq!(action.scope, RecoveryScope::ThisRun);
			assert!(action.deferred.is_none());
		}
	}

	#[test]
	fn the_steam_paths_are_listed_but_not_carried_out() {
		let context = entry_context();
		let report = report_for(
			RecoveryKind::MissingContent,
			RecoveryArtifact::WorkshopContent {
				path: PathBuf::from("/workshop/content/236850/42"),
			},
			&context,
		);
		for kind in [
			RecoveryActionKind::ReinstallFromWorkshopClient,
			RecoveryActionKind::DownloadWithSteamCmd,
		] {
			let action = report
				.actions
				.iter()
				.find(|action| action.kind == kind)
				.unwrap_or_else(|| panic!("{kind:?} must be listed"));
			assert!(!action.writes, "{kind:?} must not write");
			assert!(
				action.deferred.is_some(),
				"{kind:?} must state why Foch does not carry it out"
			);
			assert!(
				!action.rejection_conditions.is_empty(),
				"{kind:?} must state the conditions that reject it"
			);
			assert!(matches!(action.target, RecoveryTarget::WorkshopItem { .. }));
		}
	}

	#[test]
	fn a_plan_separates_the_writes_from_the_deferred_paths() {
		let context = entry_context();
		let absence = report_for(
			RecoveryKind::MissingContent,
			RecoveryArtifact::WorkshopContent {
				path: PathBuf::from("/workshop/content/236850/42"),
			},
			&context,
		);
		let ambiguity = report_for(
			RecoveryKind::UnknownProvenance,
			RecoveryArtifact::Mod,
			&context,
		);
		let plan = RecoveryPlan {
			reports: vec![absence, ambiguity],
		};
		let writes = plan.write_actions().collect::<Vec<_>>();
		assert_eq!(writes.len(), 1);
		assert_eq!(writes[0].kind, RecoveryActionKind::RemoveLauncherEntry);
		assert!(plan.offers_removal());
		// The Steam paths are named on both reports, and none of them writes.
		assert_eq!(plan.deferred_actions().count(), 4);
		assert!(
			plan.deferred_actions().all(|action| !action.writes),
			"a deferred path never writes"
		);
	}

	#[test]
	fn a_preview_changes_nothing_on_disk() {
		let (_temp, path) = playset_fixture(&["mod/ugc_41.mod", "mod/ugc_42.mod"]);
		let before = fs::read(&path).expect("read playset");
		let preview = preview_launcher_cleanup(&path, "mod/ugc_42.mod").expect("preview");
		assert_eq!(preview.removed_index, 1);
		assert_eq!(preview.remaining_entries, vec!["mod/ugc_41.mod"]);
		assert_ne!(preview.original_digest, preview.result_digest);
		assert_eq!(fs::read(&path).expect("read playset"), before);
		assert!(!preview.backup_path.exists());
	}

	#[test]
	fn a_confirmed_cleanup_removes_the_named_entry_and_keeps_the_original() {
		let (_temp, path) = playset_fixture(&["mod/ugc_41.mod", "mod/ugc_42.mod"]);
		let before = fs::read(&path).expect("read playset");
		let preview = preview_launcher_cleanup(&path, "mod/ugc_42.mod").expect("preview");
		let outcome = apply_launcher_cleanup(
			&preview,
			&LauncherCleanupConfirmation {
				expected_digest: preview.original_digest.clone(),
				confirmed_entry: "mod/ugc_42.mod".to_string(),
			},
		)
		.expect("apply");
		assert_eq!(outcome.digest, preview.result_digest);
		let written: serde_json::Value =
			serde_json::from_slice(&fs::read(&path).expect("read playset")).expect("playset json");
		assert_eq!(
			written["enabled_mods"],
			serde_json::json!(["mod/ugc_41.mod"])
		);
		assert_eq!(
			fs::read(&outcome.backup_path).expect("read backup"),
			before,
			"the original bytes are kept"
		);
		// The backup restores the playset exactly.
		let restored = restore_launcher_playset(&path, &outcome.backup_path).expect("restore");
		assert_eq!(restored, preview.original_digest);
		assert_eq!(fs::read(&path).expect("read playset"), before);
	}

	#[test]
	fn a_cleanup_needs_the_confirmed_digest_and_entry() {
		let (_temp, path) = playset_fixture(&["mod/ugc_41.mod", "mod/ugc_42.mod"]);
		let before = fs::read(&path).expect("read playset");
		let preview = preview_launcher_cleanup(&path, "mod/ugc_42.mod").expect("preview");
		for confirmation in [
			LauncherCleanupConfirmation {
				expected_digest: "0".repeat(64),
				confirmed_entry: "mod/ugc_42.mod".to_string(),
			},
			LauncherCleanupConfirmation {
				expected_digest: preview.original_digest.clone(),
				confirmed_entry: "mod/ugc_41.mod".to_string(),
			},
		] {
			let error = apply_launcher_cleanup(&preview, &confirmation).expect_err("not confirmed");
			assert!(matches!(error, LauncherCleanupError::NotConfirmed { .. }));
		}
		assert_eq!(fs::read(&path).expect("read playset"), before);
		assert!(!preview.backup_path.exists());
	}

	#[test]
	fn a_cleanup_refuses_a_playset_that_changed_after_the_preview() {
		let (_temp, path) = playset_fixture(&["mod/ugc_41.mod", "mod/ugc_42.mod"]);
		let preview = preview_launcher_cleanup(&path, "mod/ugc_42.mod").expect("preview");
		fs::write(
			&path,
			r#"{"enabled_mods":["mod/ugc_42.mod"],"disabled_dlcs":[]}"#,
		)
		.expect("rewrite playset");
		let changed = fs::read(&path).expect("read playset");
		let error = apply_launcher_cleanup(
			&preview,
			&LauncherCleanupConfirmation {
				expected_digest: preview.original_digest.clone(),
				confirmed_entry: "mod/ugc_42.mod".to_string(),
			},
		)
		.expect_err("the playset changed");
		assert!(matches!(error, LauncherCleanupError::TargetChanged { .. }));
		assert_eq!(fs::read(&path).expect("read playset"), changed);
		assert!(!preview.backup_path.exists());
	}

	#[test]
	fn a_cleanup_refuses_to_overwrite_an_existing_backup() {
		let (_temp, path) = playset_fixture(&["mod/ugc_41.mod", "mod/ugc_42.mod"]);
		let preview = preview_launcher_cleanup(&path, "mod/ugc_42.mod").expect("preview");
		fs::write(&preview.backup_path, b"an earlier backup").expect("write backup");
		let error = apply_launcher_cleanup(
			&preview,
			&LauncherCleanupConfirmation {
				expected_digest: preview.original_digest.clone(),
				confirmed_entry: "mod/ugc_42.mod".to_string(),
			},
		)
		.expect_err("the backup exists");
		assert!(matches!(error, LauncherCleanupError::BackupExists { .. }));
		assert_eq!(
			fs::read(&preview.backup_path).expect("read backup"),
			b"an earlier backup"
		);
	}

	#[test]
	fn a_cleanup_refuses_an_entry_it_cannot_name_exactly() {
		let (_temp, path) = playset_fixture(&["mod/ugc_41.mod", "mod/ugc_42.mod"]);
		let error = preview_launcher_cleanup(&path, "mod/ugc_99.mod").expect_err("unknown entry");
		assert!(matches!(error, LauncherCleanupError::UnknownEntry { .. }));

		let (_temp, path) = playset_fixture(&["mod/ugc_41.mod", "mod/ugc_41.mod"]);
		let error = preview_launcher_cleanup(&path, "mod/ugc_41.mod").expect_err("ambiguous entry");
		assert!(matches!(error, LauncherCleanupError::AmbiguousEntry { .. }));

		let (_temp, path) = playset_fixture(&[]);
		fs::write(&path, b"not json").expect("write playset");
		let error = preview_launcher_cleanup(&path, "mod/ugc_41.mod").expect_err("not a playset");
		assert!(matches!(error, LauncherCleanupError::NotAPlayset { .. }));
	}
}
