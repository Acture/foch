//! What a localisation file says about the way it writes its entries.
//!
//! A localisation entry names its key, its version and its text:
//!
//! ```text
//! l_english:
//!  some_key:0 "Some text"
//! ```
//!
//! The separator between the key and the version is written once, and the
//! version is a number. A file that writes the separator twice, or writes an
//! escape the format does not define, says something else than it means to,
//! and Foch reads it as the key before the first separator and nothing else.

use super::encoding::{FileEncoding, classify_encoding};
use super::{FindingArgs, PrelaunchFile, finding, line_and_column};
use crate::game::eu4::script::localisation::scan_localisation_bytes;
use crate::model::{Finding, FindingChannel, Severity};

/// The findings a localisation file holds about the way it writes its
/// entries.
pub(crate) fn localisation_findings(file: &PrelaunchFile, bytes: &[u8]) -> Vec<Finding> {
	if matches!(
		classify_encoding(bytes),
		FileEncoding::Utf16Le | FileEncoding::Utf16Be
	) {
		// The file's byte ranges are not the file's bytes when it is UTF-16,
		// and its encoding is reported on its own.
		return Vec::new();
	}
	let scan = scan_localisation_bytes(bytes);
	let mut findings = Vec::new();
	for header in &scan.headers {
		let Some(offset) = header.extra_separator else {
			continue;
		};
		let (line, column) = line_and_column(bytes, offset);
		findings.push(finding(
			file,
			FindingArgs {
				rule_id: "prelaunch-localisation-duplicate-separator",
				severity: Severity::Error,
				channel: FindingChannel::Strict,
				message: "localisation header writes its separator twice: the reader does not recognize it as a language, so the file's entries are read as having no language".to_string(),
				evidence: format!(
					"header={}; separator_at_byte={offset}",
					text(&bytes[header.range.clone()])
				),
				line,
				column,
				confidence: 0.9,
			},
		));
	}
	for entry in &scan.entries {
		if let Some(offset) = entry.extra_separator {
			let (line, column) = line_and_column(bytes, offset);
			let key_field = text(&bytes[entry.key_field.clone()]);
			findings.push(finding(
				file,
				FindingArgs {
					rule_id: "prelaunch-localisation-duplicate-separator",
					severity: Severity::Error,
					channel: FindingChannel::Strict,
					message: format!(
						"localisation entry writes its key separator twice: Foch reads the key as `{}` and no version, while the file writes `{key_field}`",
						entry.key
					),
					evidence: format!(
						"key_field={key_field}; key={}; separator_at_byte={offset}",
						entry.key
					),
					line,
					column,
					confidence: 0.8,
				},
			));
		}
		for escape in &entry.undefined_escapes {
			let (line, column) = line_and_column(bytes, escape.start);
			let escape_text = text(&bytes[escape.clone()]);
			let value = text(&bytes[entry.value.clone()]);
			if escape.end - escape.start == 1 {
				// A lone backslash at the value's end escapes the value's own
				// terminator, so the value has none.
				findings.push(finding(
					file,
					FindingArgs {
						rule_id: "prelaunch-localisation-escaped-value-end",
						severity: Severity::Error,
						channel: FindingChannel::Strict,
						message: "localisation value ends with a backslash, which escapes the value's own terminator".to_string(),
						evidence: format!("escape={escape_text}; value={value}"),
						line,
						column,
						confidence: 0.7,
					},
				));
			} else {
				findings.push(finding(
					file,
					FindingArgs {
						rule_id: "prelaunch-localisation-invalid-escape",
						severity: Severity::Warning,
						channel: FindingChannel::Advisory,
						message: format!(
							"localisation value writes the escape `{escape_text}`, which the localisation format does not define: only a quote and a backslash are escaped"
						),
						evidence: format!("escape={escape_text}; value={value}"),
						line,
						column,
						confidence: 0.5,
					},
				));
			}
		}
	}
	findings
}

/// The bytes as text, capped so a finding's evidence stays readable.
fn text(bytes: &[u8]) -> String {
	let text = String::from_utf8_lossy(bytes);
	if text.chars().count() > 80 {
		let head: String = text.chars().take(80).collect();
		format!("{head}...")
	} else {
		text.into_owned()
	}
}
