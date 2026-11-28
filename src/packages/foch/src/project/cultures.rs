//! Reviewed culture identities and exact edits bound to original source bytes.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::problems::{ProblemAnchor, ProjectProblem};
use super::{ConfigError, SourceEdit};

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CultureConfig {
	#[serde(default)]
	pub renames: Vec<CultureRenameEntry>,
	#[serde(default)]
	pub repairs: Vec<CultureRepairEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CultureRenameEntry {
	pub from: String,
	pub to: String,
	#[serde(rename = "mod")]
	pub mod_id: String,
	pub file: String,
	pub sha256: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CultureRepairEntry {
	#[serde(rename = "mod")]
	pub mod_id: String,
	pub file: String,
	pub sha256: String,
	pub edits: Vec<SourceEdit>,
}

impl CultureConfig {
	pub fn is_empty(&self) -> bool {
		self.renames.is_empty() && self.repairs.is_empty()
	}

	/// Every problem of the culture configuration, each anchored where it
	/// sits.
	pub fn problems(&self) -> Vec<ProjectProblem> {
		let mut problems = Vec::new();
		let mut sources = BTreeMap::new();
		let mut mappings = BTreeMap::new();
		let mut targets = BTreeMap::new();
		let mut reviewed = BTreeMap::new();
		for (index, entry) in self.renames.iter().enumerate() {
			let anchor = ProblemAnchor::Entry {
				section: "cultures.renames",
				index,
			};
			read_source(
				&mut problems,
				&anchor,
				&entry.mod_id,
				&entry.file,
				&entry.sha256,
				&mut sources,
			);
			for id in [&entry.from, &entry.to] {
				if id.is_empty()
					|| !id
						.bytes()
						.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
				{
					problems.push(ProjectProblem::error(
						anchor.clone(),
						invalid_message(format!("invalid culture identity `{id}`")),
					));
				}
			}
			if entry.from == entry.to {
				problems.push(ProjectProblem::error(
					anchor.clone(),
					invalid_message("a culture rename must change its identity"),
				));
			}
			if reviewed
				.insert((&entry.mod_id, &entry.from), &entry.to)
				.is_some()
			{
				problems.push(ProjectProblem::error(
					anchor.clone(),
					invalid_message(format!(
						"duplicate or conflicting rename for {}:{}",
						entry.mod_id, entry.from
					)),
				));
			}
			if mappings
				.insert(&entry.from, &entry.to)
				.is_some_and(|previous| previous != &entry.to)
			{
				problems.push(ProjectProblem::error(
					anchor.clone(),
					invalid_message(format!("conflicting targets for culture `{}`", entry.from)),
				));
			}
			if targets
				.insert(&entry.to, &entry.from)
				.is_some_and(|previous| previous != &entry.from)
			{
				problems.push(ProjectProblem::error(
					anchor.clone(),
					invalid_message(format!("multiple cultures map to `{}`", entry.to)),
				));
			}
		}
		let mut repaired = BTreeMap::new();
		for (index, entry) in self.repairs.iter().enumerate() {
			let anchor = ProblemAnchor::Entry {
				section: "cultures.repairs",
				index,
			};
			read_source(
				&mut problems,
				&anchor,
				&entry.mod_id,
				&entry.file,
				&entry.sha256,
				&mut sources,
			);
			if repaired.insert((&entry.mod_id, &entry.file), ()).is_some() {
				problems.push(ProjectProblem::error(
					anchor.clone(),
					invalid_message(format!(
						"duplicate repair entry for {}:{}",
						entry.mod_id, entry.file
					)),
				));
			}
			if let Err(error) = super::transform::validate_edits(&entry.edits) {
				problems.push(ProjectProblem::error(
					anchor.clone(),
					invalid_message(error),
				));
			}
		}
		problems
	}

	pub fn validate(&self) -> Result<(), ConfigError> {
		match ProjectProblem::first_error(self.problems()) {
			Some(problem) => Err(ConfigError::new(problem.message)),
			None => Ok(()),
		}
	}

	/// Content identity for the decisions, independent of TOML entry order.
	pub fn identity(&self) -> String {
		let mut canonical = self.clone();
		canonical.renames.sort_by(|left, right| {
			(&left.mod_id, &left.file, &left.from, &left.to, &left.sha256).cmp(&(
				&right.mod_id,
				&right.file,
				&right.from,
				&right.to,
				&right.sha256,
			))
		});
		canonical.repairs.sort_by(|left, right| {
			(&left.mod_id, &left.file, &left.sha256).cmp(&(
				&right.mod_id,
				&right.file,
				&right.sha256,
			))
		});
		for repair in &mut canonical.repairs {
			repair.edits.sort_by_key(|edit| (edit.start, edit.end));
		}
		let bytes = serde_json::to_vec(&canonical).expect("culture decisions serialize");
		blake3::hash(&bytes).to_hex().to_string()
	}
}

/// Read the source a culture decision binds to, and report what is wrong
/// with it.
fn read_source<'a>(
	problems: &mut Vec<ProjectProblem>,
	anchor: &ProblemAnchor,
	mod_id: &'a str,
	file: &'a str,
	sha256: &'a str,
	sources: &mut BTreeMap<(&'a str, &'a str), &'a str>,
) {
	if mod_id.is_empty() || mod_id.trim() != mod_id {
		problems.push(ProjectProblem::error(
			anchor.clone(),
			invalid_message("mod must be a nonempty contributor identity"),
		));
	}
	let filename = file.strip_prefix("common/cultures/");
	if !filename.is_some_and(|name| {
		name.ends_with(".txt")
			&& name.len() > 4
			&& !name
				.chars()
				.any(|ch| ch.is_control() || "/\\:*?\"<>|".contains(ch))
			&& name.trim() == name
	}) {
		problems.push(ProjectProblem::error(
			anchor.clone(),
			invalid_message("file must be a literal common/cultures/<filename>.txt path"),
		));
	}
	if sha256.len() != 64
		|| !sha256
			.bytes()
			.all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
	{
		problems.push(ProjectProblem::error(
			anchor.clone(),
			invalid_message("sha256 must contain 64 lowercase hexadecimal digits"),
		));
	}
	if sources
		.insert((mod_id, file), sha256)
		.is_some_and(|previous| previous != sha256)
	{
		problems.push(ProjectProblem::error(
			anchor.clone(),
			invalid_message(format!(
				"conflicting source SHA256 bindings for {mod_id}:{file}"
			)),
		));
	}
}

/// The message of a culture configuration problem.
fn invalid_message(message: impl Into<String>) -> String {
	format!("invalid culture configuration: {}", message.into())
}
