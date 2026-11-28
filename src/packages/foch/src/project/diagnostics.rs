//! Located problems in a project manifest.
//!
//! A manifest is read twice: once as the parser reads it, to know what it
//! says, and once as the schema reads it, to know what it may say. A field
//! the schema does not know, a value it cannot read and a configuration it
//! refuses are all reported here, each with the range of the text it sits
//! at, so that an editor can point at it.

use std::ops::Range;

use serde::Deserialize;
use toml_edit::{ArrayOfTables, Document, InlineTable, Item, Table};

use super::cultures::{CultureConfig, CultureRenameEntry, CultureRepairEntry};
use super::gui::{GuiConfig, GuiTextOverride, GuiVisibilityOverride};
use super::problems::{ProblemAnchor, ProblemSeverity, ProjectProblem};
use super::repairs::SourceRepairEntry;
use super::{
	DepOverride, EmitConfig, PluginDeclaration, ProjectConfig, ProjectImport, ProjectMod,
	RawProject, ResolutionEntry,
};

/// One problem of a manifest, with the range of the text it sits at.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManifestProblem {
	pub message: String,
	pub severity: ProblemSeverity,
	/// The byte range of the manifest text the problem sits at.
	pub range: Range<usize>,
}

/// Every problem of the manifest text, each with the range it sits at.
///
/// The findings are the ones the manifest loader refuses the text for, plus
/// the doubts the configuration raises about itself. A manifest that loads
/// may still have problems: a resolution that another one replaces, or a
/// visibility override that names the wrong object.
pub fn diagnose_manifest(text: &str) -> Vec<ManifestProblem> {
	let mut problems = Vec::new();
	let document = match Document::parse(text.to_string()) {
		Ok(document) => document,
		Err(error) => {
			problems.push(ManifestProblem {
				message: error.message().to_string(),
				severity: ProblemSeverity::Error,
				range: error.span().unwrap_or(0..text.len()),
			});
			return problems;
		}
	};
	let value: toml::Value = match toml::from_str(text) {
		Ok(value) => value,
		Err(error) => {
			problems.push(ManifestProblem {
				message: error.message().to_string(),
				severity: ProblemSeverity::Error,
				range: error.span().unwrap_or(0..text.len()),
			});
			return problems;
		}
	};
	let mut value = value;
	read_structure(&document, &mut value, &mut problems);
	read_configuration(&value, &document, &mut problems);
	problems.sort_by_key(|problem| (problem.range.start, problem.range.end));
	problems
}

/// What the manifest's sections hold, as the types their entries read.
#[derive(Clone, Copy, Debug)]
enum NodeType {
	Root,
	Project,
	ProjectImport,
	ProjectMod,
	Override,
	Resolution,
	Emit,
	Cultures,
	CultureRename,
	CultureRepair,
	Gui,
	GuiText,
	GuiVisibility,
	Repair,
	Plugin,
}

impl NodeType {
	/// Read a value as the type the manifest declares for it.
	fn read(self, value: &toml::Value) -> Result<(), toml::de::Error> {
		match self {
			Self::Root => RawProject::deserialize(value.clone()).map(|_| ()),
			Self::Project => ProjectConfig::deserialize(value.clone()).map(|_| ()),
			Self::ProjectImport => ProjectImport::deserialize(value.clone()).map(|_| ()),
			Self::ProjectMod => ProjectMod::deserialize(value.clone()).map(|_| ()),
			Self::Override => DepOverride::deserialize(value.clone()).map(|_| ()),
			Self::Resolution => ResolutionEntry::deserialize(value.clone()).map(|_| ()),
			Self::Emit => EmitConfig::deserialize(value.clone()).map(|_| ()),
			Self::Cultures => CultureConfig::deserialize(value.clone()).map(|_| ()),
			Self::CultureRename => CultureRenameEntry::deserialize(value.clone()).map(|_| ()),
			Self::CultureRepair => CultureRepairEntry::deserialize(value.clone()).map(|_| ()),
			Self::Gui => GuiConfig::deserialize(value.clone()).map(|_| ()),
			Self::GuiText => GuiTextOverride::deserialize(value.clone()).map(|_| ()),
			Self::GuiVisibility => GuiVisibilityOverride::deserialize(value.clone()).map(|_| ()),
			Self::Repair => SourceRepairEntry::deserialize(value.clone()).map(|_| ()),
			Self::Plugin => PluginDeclaration::deserialize(value.clone()).map(|_| ()),
		}
	}
}

/// A section of the manifest, and the sections it holds.
#[derive(Clone, Copy, Debug)]
enum Node {
	/// A table read as one type, holding the sections it names.
	Table {
		ty: NodeType,
		children: &'static [(&'static str, Node)],
	},
	/// An array of tables, each entry read as one type.
	Array(NodeType),
}

static PROJECT_CHILDREN: &[(&str, Node)] = &[
	("imports", Node::Array(NodeType::ProjectImport)),
	("mods", Node::Array(NodeType::ProjectMod)),
];
static CULTURES_CHILDREN: &[(&str, Node)] = &[
	("renames", Node::Array(NodeType::CultureRename)),
	("repairs", Node::Array(NodeType::CultureRepair)),
];
static GUI_CHILDREN: &[(&str, Node)] = &[
	("text", Node::Array(NodeType::GuiText)),
	("visibility", Node::Array(NodeType::GuiVisibility)),
];
static MANIFEST_CHILDREN: &[(&str, Node)] = &[
	(
		"project",
		Node::Table {
			ty: NodeType::Project,
			children: PROJECT_CHILDREN,
		},
	),
	("overrides", Node::Array(NodeType::Override)),
	("resolutions", Node::Array(NodeType::Resolution)),
	(
		"emit",
		Node::Table {
			ty: NodeType::Emit,
			children: &[],
		},
	),
	(
		"cultures",
		Node::Table {
			ty: NodeType::Cultures,
			children: CULTURES_CHILDREN,
		},
	),
	(
		"gui",
		Node::Table {
			ty: NodeType::Gui,
			children: GUI_CHILDREN,
		},
	),
	("repairs", Node::Array(NodeType::Repair)),
	("plugins", Node::Array(NodeType::Plugin)),
];

/// A place in the manifest text, with the ranges it covers.
#[derive(Clone, Copy)]
enum Place<'a> {
	Table(&'a Table),
	Entries(&'a ArrayOfTables),
	Inline(&'a InlineTable),
}

impl<'a> Place<'a> {
	/// The range the place covers in the manifest text.
	fn span(&self) -> Option<Range<usize>> {
		match self {
			Self::Table(table) => table.span(),
			Self::Entries(entries) => entries.span(),
			Self::Inline(table) => table.span(),
		}
	}

	/// The range of one key of the place.
	fn key_span(&self, key: &str) -> Option<Range<usize>> {
		match self {
			Self::Table(table) => table.get_key_value(key).and_then(|(key, _)| key.span()),
			Self::Inline(table) => table.get_key_value(key).and_then(|(key, _)| key.span()),
			Self::Entries(_) => None,
		}
	}

	/// The range of the value of one key of the place.
	fn value_span(&self, key: &str) -> Option<Range<usize>> {
		match self {
			Self::Table(table) => table.get(key).and_then(Item::span),
			Self::Inline(table) => table.get(key).and_then(|value| value.span()),
			Self::Entries(_) => None,
		}
	}

	/// The place of one key of the place.
	fn child(&self, key: &str) -> Option<Place<'a>> {
		match self {
			Self::Table(table) => place_of_item(table.get(key)?),
			Self::Inline(table) => place_of_value(table.get(key)?),
			Self::Entries(_) => None,
		}
	}
}

/// The place an item of the manifest text holds.
fn place_of_item(item: &Item) -> Option<Place<'_>> {
	match item {
		Item::Table(table) => Some(Place::Table(table)),
		Item::ArrayOfTables(entries) => Some(Place::Entries(entries)),
		Item::Value(value) => place_of_value(value),
		Item::None => None,
	}
}

/// The place a value of the manifest text holds.
fn place_of_value(value: &toml_edit::Value) -> Option<Place<'_>> {
	match value {
		toml_edit::Value::InlineTable(table) => Some(Place::Inline(table)),
		_ => None,
	}
}

/// Read the manifest as the schema declares it, and report what it does not
/// allow: a field no type knows, or a value of the wrong type.
fn read_structure(
	document: &Document<String>,
	value: &mut toml::Value,
	problems: &mut Vec<ManifestProblem>,
) {
	let Some(root) = document.as_item().as_table() else {
		return;
	};
	let toml::Value::Table(table) = value else {
		return;
	};
	read_table(
		NodeType::Root,
		&Place::Table(root),
		table,
		MANIFEST_CHILDREN,
		"",
		problems,
	);
}

/// Read one table of the manifest, its sections first.
fn read_table(
	ty: NodeType,
	place: &Place<'_>,
	table: &mut toml::value::Table,
	children: &'static [(&'static str, Node)],
	path: &str,
	problems: &mut Vec<ManifestProblem>,
) {
	// The sections the table holds are read first, so that a field one of
	// them does not know is not reported as the table's own.
	for (name, child) in children.iter() {
		if !table.contains_key(*name) {
			continue;
		}
		let child_path = join(path, name);
		// A section that is not the shape the manifest declares is read by
		// the table's own reading, which says what is wrong with it.
		let Some(child_place) = place.child(name) else {
			read_key(ty, place, table, name, false, path, problems);
			continue;
		};
		let shape = match child {
			Node::Table { .. } => matches!(table.get(*name), Some(toml::Value::Table(_))),
			Node::Array(_) => matches!(table.get(*name), Some(toml::Value::Array(_))),
		};
		if !shape {
			read_key(ty, place, table, name, false, path, problems);
			continue;
		}
		let Some(child_value) = table.get_mut(*name) else {
			continue;
		};
		match child {
			Node::Table {
				ty: child_ty,
				children: child_children,
			} => {
				let toml::Value::Table(child_table) = child_value else {
					continue;
				};
				read_table(
					*child_ty,
					&child_place,
					child_table,
					child_children,
					&child_path,
					problems,
				);
			}
			Node::Array(entry_ty) => {
				read_entries(*entry_ty, &child_place, child_value, &child_path, problems);
			}
		}
	}
	// What the table itself declares.
	let keys = table.iter().map(|(key, _)| key.clone()).collect::<Vec<_>>();
	for key in keys {
		let is_child = children.iter().any(|(name, _)| *name == key);
		read_key(ty, place, table, &key, is_child, path, problems);
	}
}

/// Read the entries of an array section, each as the type it declares.
fn read_entries(
	ty: NodeType,
	place: &Place<'_>,
	value: &mut toml::Value,
	path: &str,
	problems: &mut Vec<ManifestProblem>,
) {
	let toml::Value::Array(array) = value else {
		return;
	};
	let Place::Entries(entries) = place else {
		return;
	};
	for (index, entry) in array.iter_mut().enumerate() {
		let Some(entry_place) = entries.get(index) else {
			continue;
		};
		let toml::Value::Table(entry_table) = entry else {
			continue;
		};
		read_table(
			ty,
			&Place::Table(entry_place),
			entry_table,
			&[],
			&format!("{path}[{index}]"),
			problems,
		);
	}
}

/// Read one field of a table, and report what the table's type does not
/// allow of it.
fn read_key(
	ty: NodeType,
	place: &Place<'_>,
	table: &mut toml::value::Table,
	key: &str,
	is_child: bool,
	path: &str,
	problems: &mut Vec<ManifestProblem>,
) {
	let Some(value) = table.get(key) else {
		return;
	};
	let mut single = toml::value::Table::new();
	single.insert(key.to_string(), value.clone());
	let Err(error) = ty.read(&toml::Value::Table(single)) else {
		return;
	};
	let message = error.message().to_string();
	// A field the table's own type does not know. A field of a section the
	// table holds is named by the section's own reading.
	if unknown_field(&message).as_deref() == Some(key) {
		problems.push(ManifestProblem {
			message: describe(path, &message),
			severity: ProblemSeverity::Error,
			range: place
				.key_span(key)
				.or_else(|| place.value_span(key))
				.or_else(|| place.span())
				.unwrap_or(0..0),
		});
		table.remove(key);
		return;
	}
	// A value of the wrong type. The sections the table holds are read by
	// their own reading, which knows the field that is wrong.
	if is_child || !is_type_error(&message) {
		return;
	}
	problems.push(ManifestProblem {
		message: describe(path, &message),
		severity: ProblemSeverity::Error,
		range: place
			.value_span(key)
			.or_else(|| place.key_span(key))
			.or_else(|| place.span())
			.unwrap_or(0..0),
	});
}

/// Read the configuration the manifest asks for, and report what is wrong
/// with it.
fn read_configuration(
	value: &toml::Value,
	document: &Document<String>,
	problems: &mut Vec<ManifestProblem>,
) {
	if let Some(gui) = value
		.get("gui")
		.cloned()
		.and_then(|value| GuiConfig::deserialize(value).ok())
	{
		locate(gui.problems(), document, problems);
	}
	if let Some(cultures) = value
		.get("cultures")
		.cloned()
		.and_then(|value| CultureConfig::deserialize(value).ok())
	{
		locate(cultures.problems(), document, problems);
	}
	if let Some(repairs) = value
		.get("repairs")
		.cloned()
		.and_then(|value| Vec::<SourceRepairEntry>::deserialize(value).ok())
	{
		locate(
			super::repairs::repairs_problems(&repairs),
			document,
			problems,
		);
	}
	if let Some(plugins) = value
		.get("plugins")
		.cloned()
		.and_then(|value| Vec::<PluginDeclaration>::deserialize(value).ok())
	{
		locate(super::plugins_problems(&plugins), document, problems);
	}
	if let Some(resolutions) = value
		.get("resolutions")
		.cloned()
		.and_then(|value| Vec::<ResolutionEntry>::deserialize(value).ok())
	{
		locate(
			super::resolutions_problems(&resolutions),
			document,
			problems,
		);
	}
}

/// Put every problem at the range of the text it sits at.
fn locate(
	problems: Vec<ProjectProblem>,
	document: &Document<String>,
	out: &mut Vec<ManifestProblem>,
) {
	for problem in problems {
		let range = anchor_range(document, &problem.anchor).unwrap_or(0..0);
		out.push(ManifestProblem {
			message: problem.message,
			severity: problem.severity,
			range,
		});
	}
}

/// The range of the text a problem's anchor sits at.
fn anchor_range(document: &Document<String>, anchor: &ProblemAnchor) -> Option<Range<usize>> {
	let root = document.as_item().as_table()?;
	match anchor {
		ProblemAnchor::Document => Some(0..0),
		ProblemAnchor::Section(path) => section_table(root, path).and_then(Table::span),
		ProblemAnchor::Field { section, field } => section_table(root, section)?
			.get_key_value(field)
			.and_then(|(key, _)| key.span()),
		ProblemAnchor::Entry { section, index } => section_entries(root, section)?
			.get(*index)
			.and_then(Table::span),
		ProblemAnchor::EntryField {
			section,
			index,
			field,
		} => section_entries(root, section)?
			.get(*index)?
			.get_key_value(field)
			.and_then(|(key, _)| key.span()),
	}
}

/// The table a section path names.
fn section_table<'a>(root: &'a Table, path: &str) -> Option<&'a Table> {
	let mut table = root;
	for name in path.split('.') {
		table = table.get(name)?.as_table()?;
	}
	Some(table)
}

/// The entries of an array section, by its path.
fn section_entries<'a>(root: &'a Table, path: &str) -> Option<&'a ArrayOfTables> {
	let mut names = path.split('.').peekable();
	let mut table = root;
	while let Some(name) = names.next() {
		let item = table.get(name)?;
		if names.peek().is_none() {
			return item.as_array_of_tables();
		}
		table = item.as_table()?;
	}
	None
}

/// The field a serde error names, when it names one the type does not know.
fn unknown_field(message: &str) -> Option<String> {
	let rest = message.strip_prefix("unknown field `")?;
	let end = rest.find('`')?;
	Some(rest[..end].to_string())
}

/// Whether a serde error reads a value of the wrong type.
fn is_type_error(message: &str) -> bool {
	message.starts_with("invalid type")
		|| message.starts_with("invalid value")
		|| message.starts_with("invalid length")
}

/// The message of a problem, with the place it sits at.
fn describe(path: &str, message: &str) -> String {
	if path.is_empty() {
		message.to_string()
	} else {
		format!("{path}: {message}")
	}
}

/// The path of a section of the section it sits in.
fn join(path: &str, name: &str) -> String {
	if path.is_empty() {
		name.to_string()
	} else {
		format!("{path}.{name}")
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn text_at<'a>(text: &'a str, range: &Range<usize>) -> &'a str {
		&text[range.start..range.end]
	}

	#[test]
	fn an_unknown_field_is_reported_where_it_sits() {
		let text = "[gui]\ncolour = \"blue\"\n";
		let problems = diagnose_manifest(text);
		assert_eq!(problems.len(), 1, "{problems:?}");
		assert_eq!(problems[0].severity, ProblemSeverity::Error);
		assert!(problems[0].message.contains("unknown field `colour`"));
		assert_eq!(text_at(text, &problems[0].range), "colour");
	}

	#[test]
	fn an_unknown_field_of_an_entry_is_reported_where_it_sits() {
		let text = "[[gui.visibility]]\nmod = \"1\"\nbutton = \"b\"\ntrigger = \"always = yes\"\ncolour = 5\n";
		let problems = diagnose_manifest(text);
		assert_eq!(problems.len(), 1, "{problems:?}");
		assert!(problems[0].message.contains("unknown field `colour`"));
		assert_eq!(text_at(text, &problems[0].range), "colour");
	}

	#[test]
	fn a_section_of_the_wrong_shape_is_reported_where_it_sits() {
		let text = "[gui]\nvisibility = \"nope\"\n";
		let problems = diagnose_manifest(text);
		assert_eq!(problems.len(), 1, "{problems:?}");
		assert_eq!(problems[0].severity, ProblemSeverity::Error);
		assert_eq!(text_at(text, &problems[0].range), "\"nope\"");
	}

	#[test]
	fn a_duplicate_override_is_reported_where_it_sits() {
		let text = "[[gui.visibility]]\nmod = \"1\"\nbutton = \"b\"\ntrigger = \"always = yes\"\n\n[[gui.visibility]]\nmod = \"1\"\nbutton = \"b\"\ntrigger = \"always = yes\"\n";
		let problems = diagnose_manifest(text);
		assert_eq!(problems.len(), 1, "{problems:?}");
		assert!(problems[0].message.contains("given twice"));
		assert!(text_at(text, &problems[0].range).contains("gui.visibility"));
	}

	#[test]
	fn a_visibility_trigger_is_read_in_the_buttons_own_context() {
		let ok = "[[gui.visibility]]\nmod = \"1\"\nbutton = \"b\"\ntrigger = \"controller = { alliance_with = FROM }\"\n";
		assert_eq!(
			diagnose_manifest(ok),
			Vec::new(),
			"{:?}",
			diagnose_manifest(ok)
		);

		let rebound = "[[gui.visibility]]\nmod = \"1\"\nbutton = \"b\"\ntrigger = \"controller = { alliance_with = ROOT }\"\n";
		let problems = diagnose_manifest(rebound);
		assert_eq!(problems.len(), 1, "{problems:?}");
		assert_eq!(problems[0].severity, ProblemSeverity::Warning);
		assert!(
			problems[0].message.contains("`FROM`"),
			"{:?}",
			problems[0].message
		);
	}

	#[test]
	fn a_resolution_that_another_one_replaces_is_reported_as_a_doubt() {
		let text = "[[resolutions]]\nfile = \"common/ideas/a.txt\"\nkeep_existing = true\n\n[[resolutions]]\nfile = \"common/ideas/a.txt\"\nprefer_mod = \"other\"\n";
		let problems = diagnose_manifest(text);
		assert_eq!(problems.len(), 1, "{problems:?}");
		assert_eq!(problems[0].severity, ProblemSeverity::Warning);
		assert!(
			problems[0].message.contains("already resolves"),
			"{:?}",
			problems[0].message
		);
	}

	#[test]
	fn an_invalid_condition_is_reported_where_it_sits() {
		let text = "[[resolutions]]\nfile = \"common/ideas/a.txt\"\n";
		let problems = diagnose_manifest(text);
		assert_eq!(problems.len(), 1, "{problems:?}");
		assert_eq!(problems[0].severity, ProblemSeverity::Error);
		assert!(
			problems[0].message.contains("exactly one action"),
			"{:?}",
			problems[0].message
		);
	}

	#[test]
	fn a_country_trigger_is_read_in_the_scope_it_needs() {
		let text =
			"[[gui.visibility]]\nmod = \"1\"\nbutton = \"b\"\ntrigger = \"alliance_with = FROM\"\n";
		let problems = diagnose_manifest(text);
		assert_eq!(problems.len(), 1, "{problems:?}");
		assert_eq!(problems[0].severity, ProblemSeverity::Warning);
		assert!(
			problems[0].message.contains("country trigger"),
			"{:?}",
			problems[0].message
		);
	}
}
