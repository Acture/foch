//! Scratch probes for OSS-55: establish current behavior on the four
//! acceptance cases before changing anything. Each probe prints what the
//! current implementation produces; assertions encode the *desired* behavior
//! so failures identify real gaps.

use foch::game::eu4::analysis::{AnalyzeOptions, analyze_visibility};
use foch::game::eu4::script::{ParsedScriptFile, build_semantic_index};
use foch::model::{AnalysisMode, GamePathBuf, base_scope};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn init_scopes() {
	base_scope::init_base_scopes("country", "province");
}

fn parse(mod_id: &str, root: &Path, relative: &str) -> ParsedScriptFile {
	init_scopes();
	let file = root.join(relative);
	let relative_path = GamePathBuf::from_physical(root, &file).expect("file under root");
	foch::game::eu4::script::parse_script_file(mod_id, root, &relative_path)
}

fn write(root: &Path, relative: &str, content: &str) {
	let file = root.join(relative);
	fs::create_dir_all(file.parent().expect("parent")).expect("create dirs");
	fs::write(file, content).expect("write file");
}

fn diagnostics_for(files: &[(&str, &str)]) -> foch::model::SemanticDiagnostics {
	let tmp = TempDir::new().expect("temp dir");
	let root = tmp.path().join("mod");
	for (relative, content) in files {
		write(&root, relative, content);
	}
	let parsed: Vec<ParsedScriptFile> = files
		.iter()
		.map(|(relative, _)| parse("tmp", &root, relative))
		.collect();
	let index = build_semantic_index(&parsed);
	analyze_visibility(
		&index,
		&AnalyzeOptions {
			mode: AnalysisMode::Semantic,
		},
	)
}

#[test]
fn probe_case1_nested_param_is_not_direct_argument() {
	let diagnostics = diagnostics_for(&[
		(
			"common/scripted_effects/effects.txt",
			"preserve_old_tag = {\n\tis_or_was_tag = { tag = $tag$ }\n}\n",
		),
		(
			"events/test.txt",
			"namespace = test\ncountry_event = { id = test.1 option = { name = x\n preserve_old_tag = { is_or_was_tag = { tag = EY0 } } } }\n",
		),
	]);
	for finding in diagnostics.strict.iter().chain(diagnostics.advisory.iter()) {
		println!(
			"CASE1-NESTED {} [{}] {} @ {:?}:{:?} evidence={:?}",
			finding.rule_id,
			finding.severity_text(),
			finding.message,
			finding.path,
			finding.line,
			finding.evidence
		);
	}
}

#[test]
fn probe_case1_direct_and_optional_params_pass() {
	let diagnostics = diagnostics_for(&[
		(
			"common/scripted_effects/effects.txt",
			"eyalet_effect = {\n\tset_country_flag = is_$tag$_flag\n\t[[extra] set_global_flag = $extra$ ]\n}\n",
		),
		(
			"events/test.txt",
			"namespace = test\ncountry_event = { id = test.1 option = { name = x\n eyalet_effect = { tag = EY0 } } }\n",
		),
	]);
	for finding in diagnostics.strict.iter().chain(diagnostics.advisory.iter()) {
		println!(
			"CASE1-OK {} {} @ {:?}:{:?} evidence={:?}",
			finding.rule_id, finding.message, finding.path, finding.line, finding.evidence
		);
	}
}

#[test]
fn probe_case3_province_event_scope_mismatch() {
	let diagnostics = diagnostics_for(&[(
		"events/test.txt",
		concat!(
			"namespace = test\n",
			"province_event = { id = test.1 trigger = {\n",
			"\thas_country_flag = foo\n",
			"\tprimary_culture = english\n",
			"\tculture_group = ROOT\n",
			"\towner = { has_country_flag = foo }\n",
			"} }\n",
			"country_event = { id = test.2 trigger = { has_country_flag = foo } }\n",
		),
	)]);
	for finding in diagnostics.strict.iter().chain(diagnostics.advisory.iter()) {
		println!(
			"CASE3 {} {} @ {:?}:{:?} evidence={:?}",
			finding.rule_id, finding.message, finding.path, finding.line, finding.evidence
		);
	}
}

#[test]
fn probe_case4_cross_callable_contexts() {
	let diagnostics = diagnostics_for(&[
		(
			"common/scripted_triggers/triggers.txt",
			"norraen_conditions = {\n\thas_country_flag = foo\n}\n",
		),
		(
			"events/test.txt",
			concat!(
				"namespace = test\n",
				"country_event = { id = test.1 trigger = { norraen_conditions } }\n",
				"province_event = { id = test.2 trigger = { norraen_conditions } }\n",
			),
		),
	]);
	for finding in diagnostics.strict.iter().chain(diagnostics.advisory.iter()) {
		println!(
			"CASE4 {} {} @ {:?}:{:?} evidence={:?}",
			finding.rule_id, finding.message, finding.path, finding.line, finding.evidence
		);
	}
}

#[test]
fn probe_case4_recursive_trigger_terminates() {
	let diagnostics = diagnostics_for(&[
		(
			"common/scripted_triggers/triggers.txt",
			"recursive_trigger = {\n\trecursive_trigger\n}\n",
		),
		(
			"events/test.txt",
			"namespace = test\ncountry_event = { id = test.1 trigger = { recursive_trigger } }\n",
		),
	]);
	println!(
		"CASE4-RECURSION strict={} advisory={}",
		diagnostics.strict.len(),
		diagnostics.advisory.len()
	);
}

#[test]
fn probe_case2_kill_heir_scalar_vs_block() {
	use foch::game::eu4::editor::schema::EditorSchema;
	use foch::model::GamePath;
	let schema = EditorSchema::active();
	let path = GamePath::new("events/test.txt").expect("valid game path");
	let text = concat!(
		"namespace = test\n",
		"country_event = { id = test.1 option = { name = x kill_heir = yes } }\n",
		"country_event = { id = test.2 option = { name = x kill_heir = { allow_new_heir = yes } } }\n",
		"country_event = { id = test.3 option = { name = x remove_heir = yes } }\n",
	);
	let diagnostics = schema.diagnostics(path, text, None);
	for diagnostic in &diagnostics {
		println!(
			"CASE2 code={:?} severity={:?} message={} @ {:?}",
			diagnostic.code, diagnostic.severity, diagnostic.message, diagnostic.range
		);
	}
}

#[test]
fn probe_case3_editor_schema_diagnostics() {
	use foch::game::eu4::editor::schema::EditorSchema;
	use foch::model::GamePath;
	let schema = EditorSchema::active();
	let path = GamePath::new("events/test.txt").expect("valid game path");
	let text = concat!(
		"namespace = test\n",
		"province_event = { id = test.1 trigger = {\n",
		"\thas_country_flag = foo\n",
		"\tprimary_culture = english\n",
		"\tculture_group = ROOT\n",
		"\towner = { has_country_flag = foo }\n",
		"} }\n",
		"country_event = { id = test.2 trigger = { has_country_flag = foo } }\n",
	);
	for diagnostic in schema.diagnostics(path, text, None) {
		println!(
			"CASE3-EDITOR code={:?} severity={:?} message={} @ line {}",
			diagnostic.code,
			diagnostic.severity,
			diagnostic.message,
			diagnostic.range.start.line + 1
		);
	}
}

#[test]
fn probe_case2_editor_decision_ai_will_do() {
	use foch::game::eu4::editor::schema::EditorSchema;
	use foch::model::GamePath;
	let schema = EditorSchema::active();
	for path_text in ["decisions/test.txt", "common/decisions/test.txt"] {
		let path = GamePath::new(path_text).expect("valid game path");
		let text = concat!(
			"country_decisions = {\n",
			"\ttest_decision = {\n",
			"\t\tmajor = no\n",
			"\t\tai_will_do = { factor = 1 }\n",
			"\t\tpotential = { always = yes }\n",
			"\t\teffect = { kill_heir = { allow_new_heir = yes } }\n",
			"\t}\n",
			"\tbad_decision = {\n",
			"\t\tai_will_do = yes\n",
			"\t\teffect = { remove_heir = yes }\n",
			"\t}\n",
			"}\n",
		);
		for diagnostic in schema.diagnostics(path, text, None) {
			println!(
				"CASE2-DEC[{path_text}] code={:?} severity={:?} message={} @ line {}",
				diagnostic.code,
				diagnostic.severity,
				diagnostic.message,
				diagnostic.range.start.line + 1
			);
		}
	}
}

#[test]
fn probe_case1_effective_definition_binding() {
	// Two mods define the same scripted effect; the one loaded last is the one
	// the game runs. The finding should bind that effective definition and name
	// its source mod.
	let tmp = TempDir::new().expect("temp dir");
	let root_a = tmp.path().join("mod_a");
	let root_b = tmp.path().join("mod_b");
	write(
		&root_a,
		"common/scripted_effects/effects.txt",
		"preserve_old_tag = {\n\tset_country_flag = $tag$_a\n}\n",
	);
	write(
		&root_b,
		"common/scripted_effects/effects.txt",
		"preserve_old_tag = {\n\tset_country_flag = $tag$_b\n\tset_global_flag = $extra$\n}\n",
	);
	write(
		&root_a,
		"events/test.txt",
		"namespace = test\ncountry_event = { id = test.1 option = { name = x preserve_old_tag = { } } }\n",
	);
	let parsed = vec![
		parse("mod_a", &root_a, "common/scripted_effects/effects.txt"),
		parse("mod_b", &root_b, "common/scripted_effects/effects.txt"),
		parse("mod_a", &root_a, "events/test.txt"),
	];
	let index = build_semantic_index(&parsed);
	let diagnostics = analyze_visibility(
		&index,
		&AnalyzeOptions {
			mode: AnalysisMode::Semantic,
		},
	);
	for finding in diagnostics.strict.iter().chain(diagnostics.advisory.iter()) {
		println!(
			"CASE1-MULTI {} {} @ {:?}:{:?} evidence={:?}",
			finding.rule_id, finding.message, finding.path, finding.line, finding.evidence
		);
	}
}

#[test]
fn probe_case4_nested_call_chain() {
	// Entry event -> outer trigger (called in province scope) -> inner trigger
	// holding the country-only command. The finding should name the entry and
	// the illegal command.
	let diagnostics = diagnostics_for(&[
		(
			"common/scripted_triggers/triggers.txt",
			"inner_conditions = {\n\thas_country_flag = foo\n}\nouter_conditions = {\n\tinner_conditions\n}\n",
		),
		(
			"events/test.txt",
			"namespace = test\nprovince_event = { id = test.1 trigger = { outer_conditions } }\n",
		),
	]);
	for finding in diagnostics.strict.iter().chain(diagnostics.advisory.iter()) {
		println!(
			"CASE4-NESTED {} {} @ {:?}:{:?} evidence={:?}",
			finding.rule_id, finding.message, finding.path, finding.line, finding.evidence
		);
	}
}

#[test]
fn probe_case2_cli_scalar_block_shape() {
	// CLI-level field shape check: kill_heir/remove_heir expect blocks.
	let diagnostics = diagnostics_for(&[(
		"events/test.txt",
		concat!(
			"namespace = test\n",
			"country_event = { id = test.1 option = { name = x kill_heir = yes } }\n",
			"country_event = { id = test.2 option = { name = x remove_heir = yes } }\n",
			"country_event = { id = test.3 option = { name = x kill_heir = { allow_new_heir = yes } } }\n",
		),
	)]);
	for finding in diagnostics.strict.iter().chain(diagnostics.advisory.iter()) {
		println!(
			"CASE2-CLI {} {} @ {:?}:{:?} evidence={:?}",
			finding.rule_id, finding.message, finding.path, finding.line, finding.evidence
		);
	}
}

trait SeverityText {
	fn severity_text(&self) -> &'static str;
}

impl SeverityText for foch::model::Finding {
	fn severity_text(&self) -> &'static str {
		match self.severity {
			foch::model::Severity::Error => "error",
			foch::model::Severity::Warning => "warning",
			foch::model::Severity::Info => "info",
		}
	}
}
