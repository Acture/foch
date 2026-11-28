//! Where a decision file's decisions stand in their containers.
//!
//! The game reads the decisions of a decision file as the children of a
//! decision container:
//!
//! ```text
//! country_decisions = {
//!     my_decision = {
//!         potential = { always = yes }
//!         effect = { add_prestige = 1 }
//!     }
//! }
//! ```
//!
//! A block that stands outside the container is not read as a decision, and
//! a field that stands in the container instead of in a decision belongs to
//! the decision above it, which closed before the field. Foch reads both
//! files without complaint, because its parser reads what is written rather
//! than what the game reads.
//!
//! The diagnostics locate the earliest violation that is certain: a brace
//! that closes nothing or a block that never closes is a fact about the
//! file, while a decision that stands outside a container is read against
//! the game's own model of a decision file. They never count braces, and
//! they never propose removing a closing brace: the file's structure is
//! the author's, and only the author knows which brace was meant where.

use super::encoding::{FileEncoding, classify_encoding};
use super::{FindingArgs, PrelaunchFile, finding};
use crate::game::eu4::content::eu4;
use crate::game::eu4::cwt::rule_engine;
use crate::game::eu4::script::is_decision_container_key;
use crate::game::eu4::script::parser::{
	AstStatement, AstValue, ParseDiagnosticCode, ScriptSyntax, SpanRange,
	parse_unrecovered_statements,
};
use crate::game::eu4::text::decode_paradox_bytes;
use crate::model::{Finding, FindingChannel, GamePath, GamePathBuf, Severity};
use std::collections::BTreeSet;

/// The findings a decision file holds about where its decisions stand.
pub(crate) fn decision_findings(file: &PrelaunchFile, bytes: &[u8]) -> Vec<Finding> {
	let relative = file.relative_path.as_game_path();
	if matches!(
		classify_encoding(bytes),
		FileEncoding::Utf16Le | FileEncoding::Utf16Be
	) {
		// The file's positions are not the file's bytes when it is UTF-16,
		// and its encoding is reported on its own.
		return Vec::new();
	}
	let text = decode_paradox_bytes(bytes);
	// The decoder strips a UTF-8 byte-order mark, so the parser's positions
	// are the file's positions from the mark on.
	let mark = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
		3
	} else {
		0
	};
	let parsed = parse_unrecovered_statements(ScriptSyntax::for_game_path(relative), &text);

	// A file whose braces do not balance is read against a structure that is
	// already broken, so the earliest violation is the brace itself.
	if let Some(diagnostic) = parsed
		.diagnostics
		.iter()
		.filter(|diagnostic| is_brace_violation(diagnostic.code))
		.min_by_key(|diagnostic| diagnostic.span.start.offset)
	{
		return vec![finding(
			file,
			FindingArgs {
				rule_id: "prelaunch-decision-unbalanced-structure",
				severity: Severity::Error,
				channel: FindingChannel::Strict,
				message: format!(
					"decision file's structure breaks here: {}",
					diagnostic.message
				),
				evidence: format!(
					"code={}; at_byte={}",
					diagnostic.code.name(),
					diagnostic.span.start.offset + mark
				),
				line: diagnostic.span.start.line,
				column: diagnostic.span.start.column
					+ column_shift(mark, diagnostic.span.start.line),
				confidence: 1.0,
			},
		)];
	}

	let containers = decision_container_keys(relative);
	let fields = decision_field_names(relative);
	let mut outside: Vec<(&str, &SpanRange)> = Vec::new();
	let mut misplaced: Vec<(&str, &SpanRange, &str)> = Vec::new();
	let mut container: Option<(&str, &SpanRange)> = None;

	for statement in &parsed.statements {
		let AstStatement::Assignment {
			key,
			key_span,
			value,
			..
		} = statement
		else {
			continue;
		};
		let AstValue::Block { items, .. } = value else {
			continue;
		};
		if !containers.iter().any(|name| name == key) {
			outside.push((key.as_str(), key_span));
			continue;
		}
		if container.is_none() {
			container = Some((key.as_str(), key_span));
		}
		// The container's children are the decisions. A field of a decision
		// that stands among them belongs to the decision above it, which
		// closed before the field.
		let mut decision_above: Option<&str> = None;
		for item in items {
			let AstStatement::Assignment {
				key: child_key,
				key_span: child_span,
				..
			} = item
			else {
				continue;
			};
			if fields.contains(child_key.as_str())
				&& let Some(above) = decision_above
			{
				misplaced.push((child_key.as_str(), child_span, above));
				continue;
			}
			decision_above = Some(child_key.as_str());
		}
	}

	if let Some((key, span)) = outside.first() {
		let more = outside.len() - 1;
		return vec![finding(
			file,
			FindingArgs {
				rule_id: "prelaunch-decision-outside-container",
				severity: Severity::Error,
				channel: FindingChannel::Strict,
				message: format!(
					"block `{key}` stands outside the decision container: the game's decision reader takes its decisions from the container's children, so this block is not read as a decision"
				),
				evidence: format!(
					"block={key}; container={}; more_blocks_outside={more}",
					container.map_or("none".to_string(), |(name, _)| name.to_string())
				),
				line: span.start.line,
				column: span.start.column + column_shift(mark, span.start.line),
				confidence: 0.8,
			},
		)];
	}
	if let Some((field, span, decision)) = misplaced.first() {
		return vec![finding(
			file,
			FindingArgs {
				rule_id: "prelaunch-decision-field-outside-decision",
				severity: Severity::Warning,
				channel: FindingChannel::Advisory,
				message: format!(
					"decision field `{field}` stands in the container instead of in a decision: the decision `{decision}` above it closed before the field"
				),
				evidence: format!(
					"field={field}; container={}; preceding_decision={decision}",
					container.map_or("none".to_string(), |(name, _)| name.to_string())
				),
				line: span.start.line,
				column: span.start.column + column_shift(mark, span.start.line),
				confidence: 0.6,
			},
		)];
	}
	Vec::new()
}

/// Whether the diagnostic says that a block does not close where it should.
fn is_brace_violation(code: ParseDiagnosticCode) -> bool {
	matches!(
		code,
		ParseDiagnosticCode::UnmatchedClosingBrace
			| ParseDiagnosticCode::UnmatchedOpeningBrace
			| ParseDiagnosticCode::MissingClosingBrace
			| ParseDiagnosticCode::MissingOpeningBrace
	)
}

/// The columns of the first line shift by the byte-order mark the decoder
/// strips.
fn column_shift(mark: usize, line: usize) -> usize {
	if mark > 0 && line == 1 { mark } else { 0 }
}

/// The keys of the containers a decision file holds its decisions in: the
/// ones the game's rules declare, and the ones Foch reads decisions from.
fn decision_container_keys(relative: &GamePath) -> Vec<String> {
	let mut keys: Vec<String> = Vec::new();
	if let Some(root) = rule_engine().bind_root(&schema_path(relative)) {
		keys.extend(root.skip_root_keys.iter().cloned());
	}
	keys.extend(
		[
			"country_decisions",
			"province_decisions",
			"religion_decisions",
			"government_decisions",
		]
		.into_iter()
		.filter(|key| is_decision_container_key(key))
		.map(str::to_string),
	);
	keys.sort();
	keys.dedup();
	keys
}

/// The fields a decision holds, as the schema declares them.
fn decision_field_names(relative: &GamePath) -> BTreeSet<String> {
	let Some(root) = rule_engine().bind_root(&schema_path(relative)) else {
		return BTreeSet::new();
	};
	root.rules
		.iter()
		.chain(root.localisation.iter())
		.map(|field| field.key.clone())
		.collect()
}

/// The path the schema binds the file by: the content family's own path,
/// which is where the game's rules read the file from.
fn schema_path(relative: &GamePath) -> GamePathBuf {
	eu4().classify_content_family(relative).map_or_else(
		|| relative.to_owned(),
		|descriptor| descriptor.schema_path(relative),
	)
}
