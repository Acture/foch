//! Pre-launch diagnostics: what a file says about itself before the game
//! reads it.
//!
//! Foch reads a mod's files the way it can: it strips a byte-order mark, it
//! repairs a broken block, and it reads a windows-1252 script as text. The
//! game reads the same bytes its own way, so a file Foch reads can still be
//! a file the game does not load. These diagnostics read the file's own
//! bytes, before any decoder touches them, and report what the file says
//! about itself:
//!
//! - how it is encoded, judged by the family the game reads it in: a script
//!   file's bytes are windows-1252 to the game, a localisation file's bytes
//!   are UTF-8;
//! - how its localisation entries are written, when a separator or an escape
//!   is not one the format defines;
//! - where its decisions stand in their containers, when a decision is not a
//!   child of a decision container.
//!
//! Every finding names the mod, the file's path in that mod, and the line and
//! column the problem is at. A finding states what the file holds; the
//! engine's verdict on a file Foch reads is not verified here, so the
//! findings that depend on it are marked uncertain and stay in the advisory
//! channel.
//!
//! The diagnostics read; they never write. A file's bytes are the mod
//! author's, and the only way to change them is the explicit `foch check
//! --fix` contract, which fixes the syntax errors Foch repairs by itself.

mod decision;
mod encoding;
mod localisation;
#[cfg(test)]
mod tests;

use crate::model::{Finding, FindingChannel, GamePath, GamePathBuf, Severity};
use std::path::PathBuf;

/// One source file the pre-launch diagnostics read.
#[derive(Clone, Debug)]
pub struct PrelaunchFile {
	/// The mod that ships the file.
	pub mod_id: String,
	/// The file's path in the mod: the path that keys it in the inventory,
	/// which is what a finding names it by.
	pub relative_path: GamePathBuf,
	/// The physical file the bytes are read from.
	pub absolute_path: PathBuf,
}

/// How the game reads a file, which decides what its bytes may hold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FileScope {
	/// A script file: the game reads the bytes as windows-1252.
	Script,
	/// A localisation file: the game reads the bytes as UTF-8.
	Localisation,
}

/// How the game reads the file at `relative`, or `None` when the game does
/// not read it as text at all.
pub(crate) fn scope_for(relative: &GamePath) -> Option<FileScope> {
	if crate::game::eu4::script::localisation::is_localisation_path(relative) {
		return Some(FileScope::Localisation);
	}
	match relative.extension().map(|ext| ext.to_ascii_lowercase()) {
		Some(extension) if extension == "txt" || extension == "gui" => Some(FileScope::Script),
		_ => None,
	}
}

/// Whether the file holds decisions, whose decisions the game reads as the
/// children of a decision container.
fn is_decision_file(relative: &GamePath) -> bool {
	crate::game::eu4::content::eu4()
		.classify_content_family(relative)
		.is_some_and(|descriptor| descriptor.script_file_kind.as_str() == "decisions")
}

/// The findings a file's own bytes hold.
pub fn diagnose_file(file: &PrelaunchFile, bytes: &[u8]) -> Vec<Finding> {
	let relative = file.relative_path.as_game_path();
	let Some(scope) = scope_for(relative) else {
		return Vec::new();
	};
	let mut findings = encoding::encoding_findings(file, bytes, scope);
	if scope == FileScope::Localisation {
		findings.extend(localisation::localisation_findings(file, bytes));
	}
	if is_decision_file(relative) {
		findings.extend(decision::decision_findings(file, bytes));
	}
	findings
}

/// What the pre-launch diagnostics found in a set of files.
#[derive(Clone, Debug, Default)]
pub struct PrelaunchReport {
	/// The findings the files hold.
	pub findings: Vec<Finding>,
	/// The files whose bytes are not UTF-8, which the game reads as
	/// windows-1252. Foch keeps their bytes, and cannot tell a font patch's
	/// escape bytes from bytes that were meant to be UTF-8, so the count is
	/// how many files the playset leaves open.
	pub windows_1252_files: usize,
}

/// What the pre-launch diagnostics found in the files of a check's inputs.
pub fn diagnose_files(files: &[PrelaunchFile]) -> PrelaunchReport {
	let mut report = PrelaunchReport::default();
	for file in files {
		let Ok(bytes) = std::fs::read(&file.absolute_path) else {
			continue;
		};
		report.findings.extend(diagnose_file(file, &bytes));
		if encoding::is_windows_1252(&bytes) {
			report.windows_1252_files += 1;
		}
	}
	report
}

/// The parts of a finding about a file the check read.
struct FindingArgs<'a> {
	rule_id: &'a str,
	severity: Severity,
	channel: FindingChannel,
	message: String,
	evidence: String,
	line: usize,
	column: usize,
	confidence: f32,
}

/// A finding about a file the check read.
fn finding(file: &PrelaunchFile, args: FindingArgs<'_>) -> Finding {
	Finding {
		rule_id: args.rule_id.to_string(),
		severity: args.severity,
		channel: args.channel,
		message: args.message,
		mod_id: Some(file.mod_id.clone()),
		path: Some(file.relative_path.clone()),
		source_file: None,
		evidence: Some(args.evidence),
		line: Some(args.line),
		column: Some(args.column),
		confidence: Some(args.confidence),
	}
}

/// The line and column a byte offset is at, counting the file's lines from
/// one and its columns from one.
fn line_and_column(bytes: &[u8], offset: usize) -> (usize, usize) {
	let offset = offset.min(bytes.len());
	let mut line = 1usize;
	let mut line_start = 0usize;
	for (index, byte) in bytes[..offset].iter().enumerate() {
		if *byte == b'\n' {
			line += 1;
			line_start = index + 1;
		}
	}
	(line, offset - line_start + 1)
}

/// The bytes as hex, space separated, so a finding shows what it found.
fn hex(bytes: &[u8]) -> String {
	bytes
		.iter()
		.map(|byte| format!("{byte:02X}"))
		.collect::<Vec<_>>()
		.join(" ")
}
