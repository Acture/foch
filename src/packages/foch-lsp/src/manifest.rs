//! The project manifest in the editor: the problems it holds, and the
//! actions the GUI migration offers for it.
//!
//! The manifest is read by the core, which the command line reads too, so
//! the editor and the command line report the same problems. The actions
//! come from the migration's own results: the buttons it keeps in the GUI
//! are the ones a `[[gui.visibility]]` override has to name.

use std::collections::BTreeMap;
use std::ops::Range;

use foch::game::eu4::gui::{
	FeatureCatalog, GuiSources, ScriptSource, custom_gui_buttons, kept_in_gui,
};
use foch::game::eu4::script::parser::AstFile;
use foch::project::{ProblemSeverity, diagnose_manifest};
use tower_lsp::lsp_types::{
	CodeAction, CodeActionKind, CodeActionOrCommand, CodeActionParams, Diagnostic,
	DiagnosticSeverity, NumberOrString, Position, Range as LspRange, TextEdit, WorkspaceEdit,
};

/// A button of a mod's custom GUI that a visibility override may name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VisibilityCandidate {
	/// The mod that owns the button.
	pub mod_id: String,
	/// The custom button's name, as the manifest names it.
	pub button: String,
	/// Why the migration keeps the button in the GUI.
	pub reason: String,
}

/// The problems of the manifest text, as the editor's diagnostics.
pub fn diagnostics(text: &str) -> Vec<Diagnostic> {
	diagnose_manifest(text)
		.into_iter()
		.map(|problem| Diagnostic {
			range: lsp_range(text, &problem.range),
			severity: Some(match problem.severity {
				ProblemSeverity::Error => DiagnosticSeverity::ERROR,
				ProblemSeverity::Warning => DiagnosticSeverity::WARNING,
			}),
			code: Some(NumberOrString::String(
				match problem.severity {
					ProblemSeverity::Error => "manifest-error",
					ProblemSeverity::Warning => "manifest-warning",
				}
				.to_string(),
			)),
			source: Some("foch".to_string()),
			message: problem.message,
			..Diagnostic::default()
		})
		.collect()
}

/// The range of the manifest text a problem sits at, in the editor's terms.
fn lsp_range(text: &str, range: &Range<usize>) -> LspRange {
	LspRange {
		start: position_at(text, range.start),
		end: position_at(text, range.end),
	}
}

/// The position of a byte offset in the text, counted in UTF-16 units as
/// the protocol asks.
fn position_at(text: &str, offset: usize) -> Position {
	let offset = offset.min(text.len());
	let before = &text[..offset];
	Position {
		line: before.bytes().filter(|byte| *byte == b'\n').count() as u32,
		character: before
			.rsplit('\n')
			.next()
			.unwrap_or_default()
			.encode_utf16()
			.count() as u32,
	}
}

/// The actions that complete a `[[gui.visibility]]` entry with the buttons
/// the migration keeps in the GUI.
pub fn visibility_actions(
	text: &str,
	params: &CodeActionParams,
	candidates: &[VisibilityCandidate],
) -> Vec<CodeActionOrCommand> {
	if candidates.is_empty() {
		return Vec::new();
	}
	let entries = visibility_entries(text);
	let mut actions = Vec::new();
	for candidate in candidates {
		let edits = match entry_at(&entries, text, params) {
			// The entry the cursor is in is named.
			Some(entry) => complete_entry(text, entry, candidate),
			// Otherwise the override is added, with the mod and the button
			// the migration keeps.
			None => Some(vec![TextEdit {
				range: lsp_range(text, &(text.len()..text.len())),
				new_text: format!(
					"\n[[gui.visibility]]\nmod = \"{}\"\nbutton = \"{}\"\n",
					candidate.mod_id, candidate.button
				),
			}]),
		};
		let Some(edits) = edits else {
			continue;
		};
		actions.push(CodeActionOrCommand::CodeAction(CodeAction {
			title: format!(
				"Name the visibility override for `{}` of mod `{}`",
				candidate.button, candidate.mod_id
			),
			kind: Some(CodeActionKind::QUICKFIX),
			diagnostics: None,
			edit: Some(WorkspaceEdit {
				changes: Some(std::collections::HashMap::from([(
					params.text_document.uri.clone(),
					edits,
				)])),
				..WorkspaceEdit::default()
			}),
			command: None,
			is_preferred: Some(false),
			disabled: None,
			data: None,
		}));
	}
	actions
}

/// One `[[gui.visibility]]` entry of the manifest text.
#[derive(Clone, Debug)]
struct VisibilityEntry {
	/// The byte range of the entry's header line, without its line break.
	header: Range<usize>,
	/// The byte range of the whole entry, from its header to the next table.
	body: Range<usize>,
	/// The byte range of the entry's `mod` value, when it has one.
	mod_value: Option<Range<usize>>,
	/// The byte range of the entry's `button` value, when it has one.
	button_value: Option<Range<usize>>,
}

/// The `[[gui.visibility]]` entries of the manifest text.
fn visibility_entries(text: &str) -> Vec<VisibilityEntry> {
	let mut entries: Vec<VisibilityEntry> = Vec::new();
	let mut current: Option<VisibilityEntry> = None;
	let mut offset = 0;
	for line in text.split_inclusive('\n') {
		let trimmed = line.trim();
		if trimmed.starts_with('[') {
			if let Some(mut entry) = current.take() {
				entry.body.end = offset;
				entries.push(entry);
			}
			if trimmed == "[[gui.visibility]]" {
				current = Some(VisibilityEntry {
					header: offset..offset + line.trim_end().len(),
					body: offset..offset + line.len(),
					mod_value: None,
					button_value: None,
				});
			}
		} else if let Some(entry) = current.as_mut() {
			if let Some(value) = field_value(line, offset, "mod") {
				entry.mod_value = Some(value);
			}
			if let Some(value) = field_value(line, offset, "button") {
				entry.button_value = Some(value);
			}
		}
		offset += line.len();
	}
	if let Some(mut entry) = current {
		entry.body.end = offset;
		entries.push(entry);
	}
	entries
}

/// The byte range of a field's value, when the line holds the field.
fn field_value(line: &str, offset: usize, name: &str) -> Option<Range<usize>> {
	let rest = line.trim_start().strip_prefix(name)?;
	let rest = rest.trim_start().strip_prefix('=')?;
	let rest = rest.trim_start();
	let rest = rest.strip_prefix('"')?;
	let end = rest.find('"')?;
	let start = offset + line.len() - rest.len();
	Some(start..start + end)
}

/// The entry the cursor is in, when it is in one.
fn entry_at<'a>(
	entries: &'a [VisibilityEntry],
	text: &str,
	params: &CodeActionParams,
) -> Option<&'a VisibilityEntry> {
	let cursor = line_offset(text, params.range.start.line as usize);
	entries
		.iter()
		.find(|entry| cursor >= entry.body.start && cursor < entry.body.end)
}

/// The byte offset a line starts at.
fn line_offset(text: &str, line: usize) -> usize {
	let mut offset = 0;
	for (index, current) in text.split_inclusive('\n').enumerate() {
		if index == line {
			return offset;
		}
		offset += current.len();
	}
	offset
}

/// The edits that give the entry the candidate's mod and button.
fn complete_entry(
	text: &str,
	entry: &VisibilityEntry,
	candidate: &VisibilityCandidate,
) -> Option<Vec<TextEdit>> {
	let mut edits = Vec::new();
	match &entry.mod_value {
		Some(range) => {
			let current = text[range.clone()].trim_matches('"');
			if !current.is_empty() && current != candidate.mod_id {
				return None;
			}
			if current != candidate.mod_id {
				edits.push(TextEdit {
					range: lsp_range(text, range),
					new_text: format!("\"{}\"", candidate.mod_id),
				});
			}
		}
		None => edits.push(TextEdit {
			range: lsp_range(text, &(entry.header.end..entry.header.end)),
			new_text: format!("\nmod = \"{}\"", candidate.mod_id),
		}),
	}
	match &entry.button_value {
		Some(range) => {
			let current = text[range.clone()].trim_matches('"');
			if !current.is_empty() && current != candidate.button {
				return None;
			}
			if current != candidate.button {
				edits.push(TextEdit {
					range: lsp_range(text, range),
					new_text: format!("\"{}\"", candidate.button),
				});
			}
		}
		None => edits.push(TextEdit {
			range: lsp_range(text, &(entry.header.end..entry.header.end)),
			new_text: format!("\nbutton = \"{}\"", candidate.button),
		}),
	}
	(!edits.is_empty()).then_some(edits)
}

/// The GUI files of the workspace, as the migration reads them.
#[derive(Default)]
pub struct GuiWorkspace {
	/// Every mod's own interface layout.
	interface: Vec<AstFile>,
	/// The custom GUI files that win.
	custom_gui: Vec<AstFile>,
	/// The mod that owns each custom GUI button.
	owners: BTreeMap<String, String>,
	/// The scripted effects that win.
	effects: Vec<ScriptSource>,
	/// The scripted triggers that win.
	triggers: Vec<ScriptSource>,
}

impl GuiWorkspace {
	/// The buttons the migration keeps in the GUI, with the mod that owns
	/// each of them.
	pub fn visibility_candidates(&self) -> Vec<VisibilityCandidate> {
		let catalog = FeatureCatalog::new(GuiSources {
			interface: &self.interface,
			custom_gui: &self.custom_gui,
			scripted_effects: &self.effects,
			scripted_triggers: &self.triggers,
		});
		kept_in_gui(&catalog)
			.into_iter()
			.filter_map(|(button, reasons)| {
				let mod_id = self.owners.get(&button)?.clone();
				Some(VisibilityCandidate {
					mod_id,
					button,
					reason: reasons.join("; "),
				})
			})
			.collect()
	}

	/// The custom GUI file a mod's button is defined in.
	pub fn add_custom_gui(&mut self, file: AstFile, mod_id: &str) {
		for button in custom_gui_buttons(&file) {
			self.owners.insert(button, mod_id.to_string());
		}
		self.custom_gui.push(file);
	}

	/// Every mod's own interface layout, where the buttons are placed.
	pub fn add_interface(&mut self, files: Vec<AstFile>) {
		self.interface.extend(files);
	}

	/// The scripted effect a mod defines.
	pub fn add_effect(&mut self, path: foch::model::GamePathBuf, text: String) {
		self.effects.push(ScriptSource { path, text });
	}

	/// The scripted trigger a mod defines.
	pub fn add_trigger(&mut self, path: foch::model::GamePathBuf, text: String) {
		self.triggers.push(ScriptSource { path, text });
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use tower_lsp::lsp_types::{CodeActionContext, TextDocumentIdentifier, Url};

	fn candidate(mod_id: &str, button: &str) -> VisibilityCandidate {
		VisibilityCandidate {
			mod_id: mod_id.to_string(),
			button: button.to_string(),
			reason: "the migration keeps it in the GUI".to_string(),
		}
	}

	fn params(uri: &Url) -> CodeActionParams {
		CodeActionParams {
			text_document: TextDocumentIdentifier { uri: uri.clone() },
			range: LspRange::default(),
			context: CodeActionContext {
				diagnostics: Vec::new(),
				only: Some(vec![CodeActionKind::QUICKFIX]),
				trigger_kind: None,
			},
			work_done_progress_params: Default::default(),
			partial_result_params: Default::default(),
		}
	}

	#[test]
	fn an_empty_override_is_named_with_the_button_the_migration_keeps() {
		let text = "[[gui.visibility]]\nmod = \"\"\nbutton = \"\"\ntrigger = \"always = yes\"\n";
		let uri = Url::parse("file:///foch.toml").expect("uri");
		let actions = visibility_actions(text, &params(&uri), &[candidate("my_mod", "my_button")]);
		assert_eq!(actions.len(), 1, "{actions:?}");
		let tower_lsp::lsp_types::CodeActionOrCommand::CodeAction(action) = &actions[0] else {
			panic!("a code action");
		};
		let edits = action
			.edit
			.as_ref()
			.and_then(|edit| edit.changes.as_ref())
			.and_then(|changes| changes.get(&uri))
			.expect("the edits");
		assert_eq!(edits.len(), 2, "{edits:?}");
		assert_eq!(edits[0].new_text, "\"my_mod\"");
		assert_eq!(edits[0].range.start.line, 1);
		assert_eq!(edits[1].new_text, "\"my_button\"");
		assert_eq!(edits[1].range.start.line, 2);
	}

	#[test]
	fn an_override_without_a_button_gains_one() {
		let text = "[[gui.visibility]]\nmod = \"my_mod\"\ntrigger = \"always = yes\"\n";
		let uri = Url::parse("file:///foch.toml").expect("uri");
		let actions = visibility_actions(text, &params(&uri), &[candidate("my_mod", "my_button")]);
		assert_eq!(actions.len(), 1, "{actions:?}");
		let tower_lsp::lsp_types::CodeActionOrCommand::CodeAction(action) = &actions[0] else {
			panic!("a code action");
		};
		let edits = action
			.edit
			.as_ref()
			.and_then(|edit| edit.changes.as_ref())
			.and_then(|changes| changes.get(&uri))
			.expect("the edits");
		assert_eq!(edits.len(), 1, "{edits:?}");
		assert_eq!(edits[0].new_text, "\nbutton = \"my_button\"");
	}

	#[test]
	fn an_override_that_names_another_button_is_left_alone() {
		let text = "[[gui.visibility]]\nmod = \"my_mod\"\nbutton = \"other_button\"\ntrigger = \"always = yes\"\n";
		let uri = Url::parse("file:///foch.toml").expect("uri");
		let actions = visibility_actions(text, &params(&uri), &[candidate("my_mod", "my_button")]);
		assert!(actions.is_empty(), "{actions:?}");
	}
}
