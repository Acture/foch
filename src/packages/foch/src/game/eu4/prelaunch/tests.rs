//! The pre-launch diagnostics: what each file says about itself.

use super::{PrelaunchFile, diagnose_file};
use crate::model::{Finding, FindingChannel, GamePathBuf, Severity};

fn file(relative: &str) -> PrelaunchFile {
	PrelaunchFile {
		mod_id: "mod-a".to_string(),
		relative_path: GamePathBuf::parse(relative).expect("valid game path"),
		absolute_path: std::path::PathBuf::from(relative),
	}
}

fn findings(relative: &str, bytes: &[u8]) -> Vec<Finding> {
	diagnose_file(&file(relative), bytes)
}

fn rule_id_list(findings: &[Finding]) -> Vec<&str> {
	findings
		.iter()
		.map(|finding| finding.rule_id.as_str())
		.collect()
}

fn finding_of<'a>(findings: &'a [Finding], rule_id: &str) -> &'a Finding {
	findings
		.iter()
		.find(|finding| finding.rule_id == rule_id)
		.unwrap_or_else(|| panic!("no {rule_id} finding in {:?}", rule_id_list(findings)))
}

/// A script file's byte-order mark joins the first token the game reads,
/// while Foch strips it before it parses. The evidence is taken from the
/// file's own bytes, before the decoder sees them.
#[test]
fn a_script_files_byte_order_mark_is_reported_on_the_first_token() {
	let bytes = b"\xEF\xBB\xBFreset_governance_difficulty = {\n\talways = yes\n}\n";

	let found = findings("common/scripted_effects/governance.txt", bytes);

	let finding = finding_of(&found, "prelaunch-script-utf8-bom");
	assert_eq!(finding.severity, Severity::Error);
	assert_eq!(finding.channel, FindingChannel::Strict);
	assert_eq!(finding.mod_id.as_deref(), Some("mod-a"));
	assert_eq!(
		finding
			.path
			.as_ref()
			.map(|path| path.as_relative_path().as_str()),
		Some("common/scripted_effects/governance.txt")
	);
	assert_eq!(finding.line, Some(1));
	assert_eq!(finding.column, Some(1));
	let evidence = finding.evidence.as_deref().expect("evidence");
	assert!(evidence.contains("bom=EF BB BF at byte 0"), "{evidence}");
	assert!(
		evidence.contains("first_token=EF BB BF 72 65 73 65 74"),
		"{evidence}"
	);
}

/// The three problems are told apart: a mark in a script's first token, a
/// localisation file without the mark, and bytes that are not UTF-8 at all.
#[test]
fn the_three_encoding_problems_are_told_apart() {
	let marked = findings(
		"common/scripted_effects/governance.txt",
		b"\xEF\xBB\xBFreset = { always = yes }\n",
	);
	let without_mark = findings(
		"localisation/english/gov_l_english.yml",
		b"l_english:\n gov_reset:0 \"Reset\"\n",
	);
	let invalid = findings(
		"localisation/english/gov_l_english.yml",
		b"l_english:\n gov_reset:0 \"\xFF\xFE\"\n",
	);

	assert_eq!(rule_id_list(&marked), vec!["prelaunch-script-utf8-bom"]);
	assert_eq!(
		rule_id_list(&without_mark),
		vec!["prelaunch-localisation-missing-bom"]
	);
	assert_eq!(
		rule_id_list(&invalid),
		vec!["prelaunch-localisation-invalid-utf8"]
	);
}

/// A localisation file that is not UTF-8 is not told to add a byte-order
/// mark: the bytes are the problem, and the finding says so.
#[test]
fn an_invalid_encoding_is_not_answered_with_a_byte_order_mark() {
	let bytes = b"l_english:\n gov_reset:0 \"\xFF\xFE\"\n";

	let found = findings("localisation/english/gov_l_english.yml", bytes);

	let finding = finding_of(&found, "prelaunch-localisation-invalid-utf8");
	assert_eq!(finding.severity, Severity::Error);
	let message = finding.message.as_str();
	assert!(message.contains("not valid UTF-8"), "{message}");
	assert!(!message.contains("BOM"), "{message}");
	assert!(!message.contains("byte-order mark"), "{message}");
	let evidence = finding.evidence.as_deref().expect("evidence");
	assert!(evidence.contains("invalid_utf8_at_byte=25"), "{evidence}");
	assert!(evidence.contains("bytes=FF"), "{evidence}");
	assert_eq!(finding.line, Some(2));
}

/// A localisation file with the mark the game needs is left alone.
#[test]
fn a_localisation_file_with_the_byte_order_mark_is_left_alone() {
	let bytes = b"\xEF\xBB\xBFl_english:\n gov_reset:0 \"Reset\"\n";

	let found = findings("localisation/english/gov_l_english.yml", bytes);

	assert!(found.is_empty(), "{:?}", rule_id_list(&found));
}

/// A script file's bytes that are not UTF-8 are windows-1252, which is what
/// the game reads: a translation mod's escape bytes for its font patch are
/// text to the game, and Foch keeps them.
#[test]
fn a_script_files_windows_1252_bytes_are_kept_and_not_reported() {
	let mut bytes = b"reset_governance_difficulty = { effect = \"".to_vec();
	bytes.extend_from_slice(&[0xB7, 0xC1, 0xD2]);
	bytes.extend_from_slice(b"\" }\n");

	let found = findings("common/scripted_effects/governance.txt", &bytes);

	assert!(found.is_empty(), "{:?}", rule_id_list(&found));
}

/// A file the game does not read as text is not read at all.
#[test]
fn a_file_outside_the_text_families_is_not_read() {
	let found = findings("map/adjacencies.csv", b"\xEF\xBB\xBFprovince,other\n");

	assert!(found.is_empty(), "{:?}", rule_id_list(&found));
}

/// A localisation entry that writes its separator twice is located at the
/// second separator.
#[test]
fn a_localisation_entry_with_a_second_separator_is_located() {
	let bytes = b"\xEF\xBB\xBFl_english:\n gov_reset::0 \"Reset\"\n";

	let found = findings("localisation/english/gov_l_english.yml", bytes);

	let finding = finding_of(&found, "prelaunch-localisation-duplicate-separator");
	assert_eq!(finding.severity, Severity::Error);
	assert_eq!(finding.line, Some(2));
	assert_eq!(finding.column, Some(12));
	let evidence = finding.evidence.as_deref().expect("evidence");
	assert!(evidence.contains("key_field=gov_reset::0"), "{evidence}");
	assert!(evidence.contains("key=gov_reset"), "{evidence}");
}

/// A header that writes its separator twice is not read as a language, so
/// the file's entries are read as having none.
#[test]
fn a_localisation_header_with_a_second_separator_is_located() {
	let bytes = b"\xEF\xBB\xBFl_english::\n gov_reset:0 \"Reset\"\n";

	let found = findings("localisation/english/gov_l_english.yml", bytes);

	let finding = finding_of(&found, "prelaunch-localisation-duplicate-separator");
	assert_eq!(finding.line, Some(1));
	// The byte-order mark takes the first three columns of the line.
	assert_eq!(finding.column, Some(14));
	let evidence = finding.evidence.as_deref().expect("evidence");
	assert!(evidence.contains("header=l_english::"), "{evidence}");
}

/// An entry that writes its version as a number, and a value that holds a
/// colon, are what a localisation file normally holds.
#[test]
fn a_well_written_localisation_entry_is_left_alone() {
	let bytes =
		b"\xEF\xBB\xBFl_english:\n gov_reset:0 \"Reset: now, with 100%\"\n gov_other: \"Other\"\n";

	let found = findings("localisation/english/gov_l_english.yml", bytes);

	assert!(found.is_empty(), "{:?}", rule_id_list(&found));
}

/// An escape the localisation format does not define is reported, and the
/// escapes it does define are not.
#[test]
fn an_undefined_escape_is_reported_and_a_defined_one_is_not() {
	let undefined = findings(
		"localisation/english/gov_l_english.yml",
		b"\xEF\xBB\xBFl_english:\n gov_reset:0 \"Reset \\q now\"\n",
	);
	let defined = findings(
		"localisation/english/gov_l_english.yml",
		b"\xEF\xBB\xBFl_english:\n gov_reset:0 \"Reset \\\" now\"\n",
	);

	let finding = finding_of(&undefined, "prelaunch-localisation-invalid-escape");
	assert_eq!(finding.severity, Severity::Warning);
	assert_eq!(finding.channel, FindingChannel::Advisory);
	assert_eq!(finding.line, Some(2));
	assert!(defined.is_empty(), "{:?}", rule_id_list(&defined));
}

/// A value whose own terminator is escaped has no terminator.
#[test]
fn a_value_whose_terminator_is_escaped_is_reported() {
	let bytes = b"\xEF\xBB\xBFl_english:\n gov_reset:0 \"Reset\\\"\n";

	let found = findings("localisation/english/gov_l_english.yml", bytes);

	let finding = finding_of(&found, "prelaunch-localisation-escaped-value-end");
	assert_eq!(finding.severity, Severity::Error);
	assert_eq!(finding.line, Some(2));
}

/// A decision that stands outside the decision container is not read as a
/// decision, and the finding names the decision and where the container
/// closed.
#[test]
fn a_decision_outside_the_container_is_located() {
	let bytes = b"country_decisions = {\n\tmy_decision = {\n\t\teffect = { add_prestige = 1 }\n\t}\n}\nSimplifiedFundingModifiers = {\n\teffect = { add_prestige = 1 }\n}\n";

	let found = findings("decisions/player.txt", bytes);

	let finding = finding_of(&found, "prelaunch-decision-outside-container");
	assert_eq!(finding.severity, Severity::Error);
	assert_eq!(finding.channel, FindingChannel::Strict);
	assert_eq!(finding.line, Some(6));
	assert_eq!(finding.column, Some(1));
	let evidence = finding.evidence.as_deref().expect("evidence");
	assert!(
		evidence.contains("block=SimplifiedFundingModifiers"),
		"{evidence}"
	);
	assert!(
		evidence.contains("container=country_decisions"),
		"{evidence}"
	);
}

/// A decision file whose decisions all stand in the container is left alone.
#[test]
fn a_decision_file_with_its_decisions_in_the_container_is_left_alone() {
	let bytes =
		b"country_decisions = {\n\tmy_decision = {\n\t\teffect = { add_prestige = 1 }\n\t}\n}\n";

	let found = findings("decisions/player.txt", bytes);

	assert!(found.is_empty(), "{:?}", rule_id_list(&found));
}

/// A decision that closed before its fields leaves them in the container,
/// where the game's decision reader does not find them.
#[test]
fn a_decision_field_left_in_the_container_is_located() {
	let bytes = b"country_decisions = {\n\tburgundy_decision = {\n\t\ticon = \"b\"\n\t}\n\teffect = { add_prestige = 1 }\n}\n";

	let found = findings("decisions/burgundy.txt", bytes);

	let finding = finding_of(&found, "prelaunch-decision-field-outside-decision");
	assert_eq!(finding.severity, Severity::Warning);
	assert_eq!(finding.channel, FindingChannel::Advisory);
	assert_eq!(finding.line, Some(5));
	let evidence = finding.evidence.as_deref().expect("evidence");
	assert!(evidence.contains("field=effect"), "{evidence}");
	assert!(
		evidence.contains("preceding_decision=burgundy_decision"),
		"{evidence}"
	);
}

/// A file whose braces do not balance is reported at the brace, and not as a
/// count of braces.
#[test]
fn an_unbalanced_decision_file_is_reported_at_the_brace() {
	let bytes =
		b"country_decisions = {\n\tmy_decision = {\n\t\teffect = { add_prestige = 1 }\n\t}\n}\n}\n";

	let found = findings("decisions/player.txt", bytes);

	let finding = finding_of(&found, "prelaunch-decision-unbalanced-structure");
	assert_eq!(finding.severity, Severity::Error);
	assert_eq!(finding.line, Some(6));
	let evidence = finding.evidence.as_deref().expect("evidence");
	assert!(evidence.contains("unmatched_closing_brace"), "{evidence}");
}

/// A script file that is not a decision file keeps its own structure: the
/// decision rules do not reach it.
#[test]
fn a_script_file_that_is_not_a_decision_file_is_left_alone() {
	let bytes = b"my_effect = {\n\teffect = { add_prestige = 1 }\n}\n";

	let found = findings("common/scripted_effects/effects.txt", bytes);

	assert!(found.is_empty(), "{:?}", rule_id_list(&found));
}
