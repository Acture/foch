//! Reviewed syntax repairs of mod script files, bound to the exact source.

use super::problems::{ProblemAnchor, ProjectProblem};
use super::transform::{SourceEdit, validate_edits};
use crate::game::eu4::script::documents::classify_document_family;
use crate::model::{DocumentFamily, GamePath};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// One reviewed repair: exact edits to a mod's script file, applied to Foch's
/// parsed copy only while the file still has the reviewed SHA256.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRepairEntry {
	#[serde(rename = "mod")]
	pub mod_id: String,
	/// The game path of the file in the mod.
	pub file: String,
	pub sha256: String,
	pub edits: Vec<SourceEdit>,
}

/// Every problem of the repair configuration, each anchored where it sits.
pub(super) fn repairs_problems(entries: &[SourceRepairEntry]) -> Vec<ProjectProblem> {
	let mut problems = Vec::new();
	let mut files = BTreeSet::new();
	for (index, entry) in entries.iter().enumerate() {
		let anchor = ProblemAnchor::Entry {
			section: "repairs",
			index,
		};
		if entry.mod_id.is_empty() || entry.mod_id.trim() != entry.mod_id {
			problems.push(ProjectProblem::error(
				anchor.clone(),
				invalid_message("mod must be a nonempty contributor identity"),
			));
		}
		let path = match GamePath::new(&entry.file) {
			Ok(path) => path,
			Err(error) => {
				problems.push(ProjectProblem::error(
					anchor.clone(),
					invalid_message(format!("file `{}`: {error}", entry.file)),
				));
				continue;
			}
		};
		// Only a Clausewitz script is read through the script cache the
		// repair is laid over; localisation, CSV and JSON are not, and a
		// Lua defines file is read by a Lua interpreter, never repaired.
		if classify_document_family(path) != Some(DocumentFamily::Clausewitz)
			|| path
				.extension()
				.is_some_and(|extension| extension.eq_ignore_ascii_case("lua"))
		{
			problems.push(ProjectProblem::error(
				anchor.clone(),
				invalid_message(format!(
					"file `{}` must be a Clausewitz script: not Lua, localisation, CSV or JSON",
					entry.file
				)),
			));
		}
		if entry.sha256.len() != 64
			|| !entry
				.sha256
				.bytes()
				.all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
		{
			problems.push(ProjectProblem::error(
				anchor.clone(),
				invalid_message("sha256 must contain 64 lowercase hexadecimal digits"),
			));
		}
		if !files.insert((&entry.mod_id, &entry.file)) {
			problems.push(ProjectProblem::error(
				anchor.clone(),
				invalid_message(format!(
					"duplicate repair entry for {}:{}",
					entry.mod_id, entry.file
				)),
			));
		}
		if let Err(error) = validate_edits(&entry.edits) {
			problems.push(ProjectProblem::error(
				anchor.clone(),
				invalid_message(error),
			));
		}
	}
	problems
}

/// The message of a repair configuration problem.
fn invalid_message(message: impl Into<String>) -> String {
	format!("invalid repair configuration: {}", message.into())
}

/// Content identity of the repairs, independent of entry and edit order.
pub(crate) fn repairs_identity(entries: &[SourceRepairEntry]) -> String {
	let mut canonical = entries.to_vec();
	canonical.sort_by(|left, right| {
		(&left.mod_id, &left.file, &left.sha256).cmp(&(&right.mod_id, &right.file, &right.sha256))
	});
	for entry in &mut canonical {
		entry.edits.sort_by_key(|edit| (edit.start, edit.end));
	}
	let bytes = serde_json::to_vec(&canonical).expect("repairs serialize");
	blake3::hash(&bytes).to_hex().to_string()
}

/// The entry that would apply `proposal` to `bytes`, the mod's file at
/// `file`, bound to their SHA256. `None` when the text does not have what the
/// proposal expects.
pub fn proposed_repair_entry(
	mod_id: &str,
	file: &GamePath,
	bytes: &[u8],
	proposal: crate::model::RepairProposal,
) -> Option<SourceRepairEntry> {
	use sha2::{Digest, Sha256};

	let content = crate::game::eu4::text::decode_paradox_bytes(bytes);
	let edit = crate::game::eu4::script::parser::repair_text_edit(
		&content,
		proposal.edit,
		proposal.offset,
	)?;
	let end = edit.offset + edit.remove;
	Some(SourceRepairEntry {
		mod_id: mod_id.to_owned(),
		file: file.as_str().to_owned(),
		sha256: format!("{:x}", Sha256::digest(bytes)),
		edits: vec![SourceEdit {
			start: edit.offset,
			end,
			expected: content.get(edit.offset..end)?.to_owned(),
			replacement: edit.insert.to_owned(),
		}],
	})
}

/// `entries` as the `[[repairs]]` tables of a `foch.toml`.
pub fn render_repairs_toml(entries: &[SourceRepairEntry]) -> String {
	#[derive(Serialize)]
	struct Repairs<'a> {
		repairs: &'a [SourceRepairEntry],
	}
	toml::to_string(&Repairs { repairs: entries }).expect("repairs serialize as TOML")
}

#[cfg(test)]
mod tests {
	use super::repairs_problems;
	use crate::project::Project;

	fn config(file: &str, sha256: &str) -> String {
		format!(
			"[[repairs]]\nmod = 'b'\nfile = '{file}'\nsha256 = '{sha256}'\nedits = [{{ start = 3, end = 4, expected = '}}', replacement = '' }}]\n"
		)
	}

	#[test]
	fn a_reviewed_repair_binds_only_a_clausewitz_script() {
		let sha = "a".repeat(64);
		let project: Project = toml::from_str(&config("events/b.txt", &sha)).unwrap();
		assert_eq!(project.repairs.len(), 1);
		assert!(repairs_problems(&project.repairs).is_empty());
		for (file, sha256) in [
			("common/defines/b.lua", sha.as_str()),
			("localisation/b_l_english.yml", sha.as_str()),
			("map/b.csv", sha.as_str()),
			("b.json", sha.as_str()),
			("events/b", sha.as_str()),
			(r"events\b.txt", sha.as_str()),
			("events/b.txt", "ABC"),
		] {
			assert!(
				toml::from_str::<Project>(&config(file, sha256)).is_err(),
				"{file} {sha256}"
			);
		}
		let twice = format!(
			"{}{}",
			config("events/b.txt", &sha),
			config("events/b.txt", &sha)
		);
		assert!(toml::from_str::<Project>(&twice).is_err());
	}
}
