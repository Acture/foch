//! What a file's bytes say about their encoding.
//!
//! The encoding a file is read as depends on the family the game reads it
//! in, and the two families differ:
//!
//! - a script file's bytes are windows-1252 to the game. A byte-order mark
//!   is therefore not a mark there: it is three characters that join the
//!   first token. Foch strips a UTF-8 mark before it parses, so a file with
//!   one reads cleanly here and not in the game.
//! - a localisation file's bytes are UTF-8 to the game, and the mark is what
//!   tells it that. A file without the mark is read as windows-1252, and a
//!   file whose bytes are not UTF-8 at all cannot be read as the text it
//!   looks like.
//!
//! Bytes that are not UTF-8 are not a defect in a script file: the game
//! reads windows-1252, a translation mod's escape bytes for its font patch
//! are text to the game, and Foch keeps the bytes as they are. The
//! uncertainty is left where it is: Foch cannot tell such a file's bytes
//! from a font patch's escapes, so it does not claim that they are wrong.

use super::{FileScope, FindingArgs, PrelaunchFile, finding, hex, line_and_column};
use crate::model::{Finding, FindingChannel, Severity};

/// How the bytes of a file are encoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileEncoding {
	/// UTF-8 with a byte-order mark at the start.
	Utf8Bom,
	/// UTF-8 without a byte-order mark.
	Utf8,
	/// UTF-16, little endian, with a byte-order mark.
	Utf16Le,
	/// UTF-16, big endian, with a byte-order mark.
	Utf16Be,
	/// Not UTF-8: the bytes are windows-1252, which is what the game reads a
	/// script file's bytes as.
	Windows1252,
}

const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];
const UTF16_LE_BOM: [u8; 2] = [0xFF, 0xFE];
const UTF16_BE_BOM: [u8; 2] = [0xFE, 0xFF];

/// How the bytes of a file are encoded.
pub fn classify_encoding(bytes: &[u8]) -> FileEncoding {
	if bytes.starts_with(&UTF8_BOM) {
		return FileEncoding::Utf8Bom;
	}
	if bytes.starts_with(&UTF16_LE_BOM) {
		return FileEncoding::Utf16Le;
	}
	if bytes.starts_with(&UTF16_BE_BOM) {
		return FileEncoding::Utf16Be;
	}
	if std::str::from_utf8(bytes).is_ok() {
		return FileEncoding::Utf8;
	}
	FileEncoding::Windows1252
}

/// The findings a file's bytes hold about their encoding.
pub(crate) fn encoding_findings(
	file: &PrelaunchFile,
	bytes: &[u8],
	scope: FileScope,
) -> Vec<Finding> {
	match scope {
		FileScope::Script => script_findings(file, bytes),
		FileScope::Localisation => localisation_findings(file, bytes),
	}
}

/// The findings of a script file, whose bytes the game reads as windows-1252.
fn script_findings(file: &PrelaunchFile, bytes: &[u8]) -> Vec<Finding> {
	match classify_encoding(bytes) {
		FileEncoding::Utf8Bom => vec![finding(
			file,
			FindingArgs {
				rule_id: "prelaunch-script-utf8-bom",
				severity: Severity::Error,
				channel: FindingChannel::Strict,
				message: "script file starts with a UTF-8 BOM: EU4 reads script .txt as windows-1252, where the mark's three bytes are not a byte-order mark".to_string(),
				evidence: format!(
					"bom=EF BB BF at byte 0; first_token={}",
					hex(first_token(bytes))
				),
				line: 1,
				column: 1,
				confidence: 0.8,
			},
		)],
		FileEncoding::Utf16Le | FileEncoding::Utf16Be => vec![finding(
			file,
			FindingArgs {
				rule_id: "prelaunch-script-utf16",
				severity: Severity::Error,
				channel: FindingChannel::Strict,
				message: "script file is UTF-16: EU4 reads script .txt as windows-1252, so its text is not the text Foch reads".to_string(),
				evidence: format!("bom={} at byte 0", hex(&bytes[..2])),
				line: 1,
				column: 1,
				confidence: 0.9,
			},
		)],
		// Bytes that are not UTF-8 are windows-1252, which is what the game
		// reads a script file's bytes as. A translation mod's escape bytes
		// for its font patch are text to the game, and Foch keeps them.
		FileEncoding::Utf8 | FileEncoding::Windows1252 => Vec::new(),
	}
}

/// The findings of a localisation file, whose bytes the game reads as UTF-8.
fn localisation_findings(file: &PrelaunchFile, bytes: &[u8]) -> Vec<Finding> {
	match classify_encoding(bytes) {
		FileEncoding::Utf8Bom => Vec::new(),
		FileEncoding::Utf8 => vec![finding(
			file,
			FindingArgs {
				rule_id: "prelaunch-localisation-missing-bom",
				severity: Severity::Error,
				channel: FindingChannel::Strict,
				message: "localisation file has no UTF-8 byte-order mark: EU4 reads localisation as UTF-8, and the mark is what tells it the encoding".to_string(),
				evidence: format!("first_bytes={}", hex(&bytes[..bytes.len().min(16)])),
				line: 1,
				column: 1,
				confidence: 0.9,
			},
		)],
		FileEncoding::Utf16Le | FileEncoding::Utf16Be => vec![finding(
			file,
			FindingArgs {
				rule_id: "prelaunch-localisation-utf16",
				severity: Severity::Error,
				channel: FindingChannel::Strict,
				message: "localisation file is UTF-16, not UTF-8: EU4 reads localisation as UTF-8".to_string(),
				evidence: format!("bom={} at byte 0", hex(&bytes[..2])),
				line: 1,
				column: 1,
				confidence: 0.9,
			},
		)],
		FileEncoding::Windows1252 => {
			let (offset, length) = first_invalid_utf8(bytes);
			let (line, column) = line_and_column(bytes, offset);
			vec![finding(
				file,
				FindingArgs {
					rule_id: "prelaunch-localisation-invalid-utf8",
					severity: Severity::Error,
					channel: FindingChannel::Strict,
					message: "localisation file holds bytes that are not valid UTF-8: EU4 reads localisation as UTF-8, so this text is not the text Foch reads".to_string(),
					evidence: format!(
						"invalid_utf8_at_byte={offset}; bytes={}",
						hex(&bytes[offset..offset + length])
					),
					line,
					column,
					confidence: 1.0,
				},
			)]
		}
	}
}

/// Whether the bytes of a file are the ones the game reads as windows-1252:
/// not UTF-8, and not UTF-16 either.
pub(crate) fn is_windows_1252(bytes: &[u8]) -> bool {
	classify_encoding(bytes) == FileEncoding::Windows1252
}

/// The first byte range of `bytes` that is not valid UTF-8, and how long it
/// is.
fn first_invalid_utf8(bytes: &[u8]) -> (usize, usize) {
	let Err(error) = std::str::from_utf8(bytes) else {
		return (0, 0);
	};
	let offset = error.valid_up_to();
	let length = error.error_len().unwrap_or(bytes.len() - offset).max(1);
	(offset, length)
}

/// The first token of a script file, as the game reads it: the bytes up to
/// the first space, so a finding shows the token a byte-order mark joins.
fn first_token(bytes: &[u8]) -> &[u8] {
	let end = bytes
		.iter()
		.position(|byte| byte.is_ascii_whitespace())
		.unwrap_or(bytes.len())
		.min(32);
	&bytes[..end]
}
