use foch::check::{run_checks, run_checks_with_options};
use foch::input::{CheckOptions, Config, InputRequest, resolve_input_summary};
use foch::merge::{
	CancellationToken, MergeAnalysisOptions, NoopProgressObserver, OversizedUnitPolicy,
	analyze_merge,
};
use foch::model::{
	CheckResult, Finding, GamePath, GamePathBuf, MergePlanEntry, MergePlanResult,
	MergePlanStrategy, MergePlanTarget, MergeReport, MergeReportStatus, MergeReportValidation,
	Severity,
};
use serde_json::json;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

/// The text between the quotes of a descriptor `path` value, written by the
/// descriptor format's own encoder.
fn descriptor_path_value(path: &Path) -> String {
	foch::playset::descriptor::descriptor_path_text(path)
		.expect("a fixture directory has descriptor text")
}

fn vdf_path_value(path: &Path) -> String {
	path.to_str()
		.expect("UTF-8 fixture path")
		.replace('\\', "\\\\")
}

fn write_dlc_load(path: &Path, mods: &[(&str, &str)]) {
	let parent = path.parent().expect("playset path has parent");
	fs::create_dir_all(parent.join("mod")).expect("create mod metadata dir");
	let enabled_mods: Vec<String> = mods
		.iter()
		.map(|(steam_id, _)| format!("mod/ugc_{steam_id}.mod"))
		.collect();
	let dlc_load = json!({
		"enabled_mods": enabled_mods,
		"disabled_dlcs": Vec::<String>::new(),
	});
	fs::write(
		path,
		serde_json::to_string_pretty(&dlc_load).expect("serialize dlc_load"),
	)
	.expect("write dlc_load.json");
	for (steam_id, display_name) in mods {
		let mod_root = parent.join(steam_id);
		let body = format!(
			"name=\"{display_name}\"\npath=\"{}\"\nremote_file_id=\"{steam_id}\"\n",
			descriptor_path_value(&mod_root)
		);
		fs::write(parent.join("mod").join(format!("ugc_{steam_id}.mod")), body)
			.expect("write ugc descriptor");
	}
}

fn write_descriptor(mod_root: &Path, name: &str, dependencies: &[&str]) {
	fs::create_dir_all(mod_root).expect("create mod root");
	let mut descriptor = format!("name=\"{name}\"\nversion=\"1.0.0\"\n");
	if !dependencies.is_empty() {
		descriptor.push_str("dependencies={\n");
		for dependency in dependencies {
			descriptor.push_str(&format!("\t\"{dependency}\"\n"));
		}
		descriptor.push_str("}\n");
	}
	fs::write(mod_root.join("descriptor.mod"), descriptor).expect("write descriptor");
}

fn write_script_file(mod_root: &Path, relative: &str, content: &str) {
	let script_path = mod_root.join(relative);
	if let Some(parent) = script_path.parent() {
		fs::create_dir_all(parent).expect("create script parent");
	}
	fs::write(script_path, content).expect("write script file");
}

/// A file written as the bytes it holds, for a file whose encoding is part
/// of what the test is about.
fn write_script_file_bytes(mod_root: &Path, relative: &str, content: &[u8]) {
	let script_path = mod_root.join(relative);
	if let Some(parent) = script_path.parent() {
		fs::create_dir_all(parent).expect("create script parent");
	}
	fs::write(script_path, content).expect("write script file");
}

fn write_ugc_metadata(paradox_game_dir: &Path, steam_id: &str, target_path: &Path) {
	let mod_dir = paradox_game_dir.join("mod");
	fs::create_dir_all(&mod_dir).expect("create mod metadata dir");
	let content = format!(
		"name=\"ugc-{steam_id}\"\npath=\"{}\"\nremote_file_id=\"{steam_id}\"\n",
		descriptor_path_value(target_path)
	);
	fs::write(mod_dir.join(format!("ugc_{steam_id}.mod")), content).expect("write ugc metadata");
}

fn request_for(playlist_path: &Path) -> InputRequest {
	let game_root = playlist_path
		.parent()
		.expect("playlist parent")
		.join("eu4-game");
	fs::create_dir_all(&game_root).expect("create default game root");
	let mut game_path = std::collections::HashMap::new();
	game_path.insert("eu4".to_string(), game_root);
	InputRequest::from_playset_path(
		playlist_path.to_path_buf(),
		Config {
			steam_root_path: None,
			paradox_data_path: None,
			game_path,
			extra_ignore_patterns: Vec::new(),
		},
	)
}

fn request_with_config(playlist_path: &Path, config: Config) -> InputRequest {
	InputRequest::from_playset_path(playlist_path.to_path_buf(), config)
}

fn plan_entry_for<'a>(result: &'a MergePlanResult, path: &str) -> &'a MergePlanEntry {
	result
		.paths
		.iter()
		.find(|entry| entry.output_path().as_str() == path)
		.expect("merge plan entry exists")
}

fn game_path(text: &str) -> GamePathBuf {
	GamePathBuf::parse(text).expect("valid game path")
}

fn finding<'a>(result: &'a CheckResult, rule_id: &str) -> &'a Finding {
	result
		.findings
		.iter()
		.find(|finding| finding.rule_id == rule_id)
		.unwrap_or_else(|| panic!("no {rule_id} finding in {:?}", result.findings))
}

/// A finding about an input file names it physically in `source_file` and
/// has no game path.
fn assert_names_input_file(finding: &Finding, expected: &Path) {
	assert_eq!(finding.path, None, "{finding:?}");
	let source_file = finding.source_file.as_deref().expect("an input file");
	assert_eq!(
		fs::canonicalize(source_file.parent().expect("parent")).expect("canonical parent"),
		fs::canonicalize(expected.parent().expect("parent")).expect("canonical parent"),
		"{finding:?}"
	);
	assert_eq!(source_file.file_name(), expected.file_name(), "{finding:?}");
}

fn run_checks_no_base(request: InputRequest) -> CheckResult {
	run_checks_with_options(
		request,
		CheckOptions {
			include_game_base: false,
			..CheckOptions::default()
		},
	)
}

fn run_merge_plan_no_base(request: InputRequest) -> MergePlanResult {
	let out_dir = request
		.source_path()
		.parent()
		.expect("input path has parent")
		.join("merged-output");
	analyze_merge(
		request,
		MergeAnalysisOptions {
			out_dir,
			include_game_base: false,
			include_base: false,
			gui_scroll_merge: false,
			force: false,
			strict: true,
			ignore_replace_path: false,
			dep_overrides: Vec::new(),
			resolution_config_path: None,
			interactive_conflict_handler: None,
			interactive_resolution_config_path: None,
			playset_fingerprint: None,
			provenance: false,
			merge_workers: std::num::NonZeroUsize::new(2).unwrap(),
			retained_paths: None,
			memory_budget: None,
			oversized_unit_policy: OversizedUnitPolicy::default(),
		},
		&NoopProgressObserver,
		&CancellationToken::new(),
	)
	.expect("analyze merge")
	.analysis()
	.plan()
	.clone()
}

#[test]
fn invalid_json_creates_playset_parse_error() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");
	fs::write(&playlist_path, "{broken").expect("write broken json");

	let result = run_checks_no_base(request_for(&playlist_path));
	assert_names_input_file(finding(&result, "playset-parse-error"), &playlist_path);
}

#[test]
fn duplicate_steam_id_creates_duplicate_playset_entry() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("1001", "A"), ("1001", "B")]);

	write_descriptor(&temp.path().join("1001"), "mod-a", &[]);

	let result = run_checks_no_base(request_for(&playlist_path));
	assert_names_input_file(finding(&result, "duplicate-playset-entry"), &playlist_path);
}

#[test]
fn missing_descriptor_creates_mod_descriptor_error() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("1002", "A")]);
	fs::create_dir_all(temp.path().join("1002")).expect("create mod dir");

	let result = run_checks_no_base(request_for(&playlist_path));
	assert_names_input_file(
		finding(&result, "mod-descriptor-error"),
		&temp.path().join("1002").join("descriptor.mod"),
	);
}

#[test]
fn file_conflict_creates_file_overwrite_conflict() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("2001", "A"), ("2002", "B")]);

	let mod_a = temp.path().join("2001");
	write_descriptor(&mod_a, "mod-a", &[]);
	fs::create_dir_all(mod_a.join("common")).expect("create dir");
	fs::write(mod_a.join("common").join("shared.txt"), "from-a").expect("write file");

	let mod_b = temp.path().join("2002");
	write_descriptor(&mod_b, "mod-b", &[]);
	fs::create_dir_all(mod_b.join("common")).expect("create dir");
	fs::write(mod_b.join("common").join("shared.txt"), "from-b").expect("write file");

	let result = run_checks_no_base(request_for(&playlist_path));
	let conflict = finding(&result, "file-overwrite-conflict");
	assert_eq!(
		conflict.path.as_deref().map(GamePath::as_str),
		Some("common/shared.txt")
	);
	assert_eq!(conflict.source_file, None);
}

#[test]
fn missing_dependency_creates_missing_mod_dependency() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("3001", "A")]);

	let mod_a = temp.path().join("3001");
	write_descriptor(&mod_a, "mod-a", &["mod-b"]);

	let result = run_checks_no_base(request_for(&playlist_path));
	assert_names_input_file(
		finding(&result, "missing-mod-dependency"),
		&mod_a.join("descriptor.mod"),
	);
}

#[test]
fn duplicate_scripted_effect_creates_duplicate_scripted_effect() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("7001", "A"), ("7002", "B")]);

	let mod_a = temp.path().join("7001");
	write_descriptor(&mod_a, "mod-a", &[]);
	write_script_file(
		&mod_a,
		"common/scripted_effects/effects.txt",
		"shared_effect = {\n\tif = { limit = { always = yes } }\n}\n",
	);

	let mod_b = temp.path().join("7002");
	write_descriptor(&mod_b, "mod-b", &[]);
	write_script_file(
		&mod_b,
		"common/scripted_effects/effects.txt",
		"shared_effect = {\n\thidden_effect = { }\n}\n",
	);

	// In semantic mode the overlap module owns scripted-effect duplicates
	// (`mergeable-overlap` for `common/scripted_effects/`), so
	// `duplicate-scripted-effect` is suppressed to avoid duplicate emissions.
	let semantic = run_checks_no_base(request_for(&playlist_path));
	assert!(
		semantic
			.findings
			.iter()
			.any(|f| f.rule_id == "mergeable-overlap" && f.message.contains("shared_effect"))
	);
	assert!(
		!semantic
			.findings
			.iter()
			.any(|f| f.rule_id == "duplicate-scripted-effect")
	);

	// In basic mode the overlap module is disabled, so
	// `duplicate-scripted-effect` still surfaces the duplicate as a heuristic duplicate check.
	let basic = run_checks_with_options(
		request_for(&playlist_path),
		CheckOptions {
			include_game_base: false,
			analysis_mode: foch::model::AnalysisMode::Basic,
			..CheckOptions::default()
		},
	);
	assert!(
		basic
			.findings
			.iter()
			.any(|f| f.rule_id == "duplicate-scripted-effect")
	);
}

#[test]
fn namespace_conflict_reports_sibling_scripted_effects() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("7101", "A"), ("7102", "B")]);

	let mod_a = temp.path().join("7101");
	write_descriptor(&mod_a, "mod-a", &[]);
	write_script_file(
		&mod_a,
		"common/scripted_effects/a_effects.txt",
		"my_effect = { log = a }\n",
	);

	let mod_b = temp.path().join("7102");
	write_descriptor(&mod_b, "mod-b", &[]);
	write_script_file(
		&mod_b,
		"common/scripted_effects/b_effects.txt",
		"my_effect = { log = b }\n",
	);

	let result = run_checks_no_base(request_for(&playlist_path));
	let namespace_findings: Vec<_> = result
		.findings
		.iter()
		.filter(|finding| finding.rule_id == "cross-file-duplicate-symbol")
		.collect();
	assert_eq!(namespace_findings.len(), 1);
	assert!(namespace_findings[0].message.contains("2 sibling mods"));
	let evidence = namespace_findings[0]
		.evidence
		.as_deref()
		.expect("cross-file-duplicate-symbol evidence");
	assert!(evidence.contains("7101:"));
	assert!(evidence.contains("7102:"));
}

#[test]
fn namespace_conflict_ignores_dependency_chain_override() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("7111", "A"), ("7112", "B")]);

	let mod_a = temp.path().join("7111");
	write_descriptor(&mod_a, "mod-a", &[]);
	write_script_file(
		&mod_a,
		"common/scripted_effects/a_effects.txt",
		"my_effect = { log = a }\n",
	);

	let mod_b = temp.path().join("7112");
	write_descriptor(&mod_b, "mod-b", &["mod-a"]);
	write_script_file(
		&mod_b,
		"common/scripted_effects/b_effects.txt",
		"my_effect = { log = b }\n",
	);

	let result = run_checks_no_base(request_for(&playlist_path));
	assert!(!result.findings.iter().any(|finding| {
		finding.rule_id == "cross-file-duplicate-symbol"
			&& finding
				.evidence
				.as_deref()
				.is_some_and(|evidence| evidence.contains("key=my_effect;"))
	}));
}

#[test]
fn namespace_conflict_reports_only_diamond_leaf_siblings() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(
		&playlist_path,
		&[("7121", "A"), ("7122", "B"), ("7123", "C")],
	);

	let mod_a = temp.path().join("7121");
	write_descriptor(&mod_a, "mod-a", &[]);
	write_script_file(
		&mod_a,
		"common/scripted_effects/a_effects.txt",
		"my_effect = { log = a }\n",
	);

	let mod_b = temp.path().join("7122");
	write_descriptor(&mod_b, "mod-b", &["mod-a"]);
	write_script_file(
		&mod_b,
		"common/scripted_effects/b_effects.txt",
		"my_effect = { log = b }\n",
	);

	let mod_c = temp.path().join("7123");
	write_descriptor(&mod_c, "mod-c", &["mod-a"]);
	write_script_file(
		&mod_c,
		"common/scripted_effects/c_effects.txt",
		"my_effect = { log = c }\n",
	);

	let result = run_checks_no_base(request_for(&playlist_path));
	let namespace_findings: Vec<_> = result
		.findings
		.iter()
		.filter(|finding| finding.rule_id == "cross-file-duplicate-symbol")
		.collect();
	assert_eq!(namespace_findings.len(), 1);
	let message = &namespace_findings[0].message;
	assert!(message.contains("2 sibling mods"));
	let evidence = namespace_findings[0]
		.evidence
		.as_deref()
		.expect("cross-file-duplicate-symbol evidence");
	assert!(!evidence.contains("7121:"));
	assert!(evidence.contains("7122:"));
	assert!(evidence.contains("7123:"));
}

#[test]
fn mergeable_cross_mod_overlap_reports_mergeable_overlap_without_overshadow() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("7011", "A"), ("7012", "B")]);

	let mod_a = temp.path().join("7011");
	write_descriptor(&mod_a, "mod-a", &[]);
	write_script_file(
		&mod_a,
		"common/scripted_effects/effects.txt",
		"shared_effect = { log = a }\n",
	);

	let mod_b = temp.path().join("7012");
	write_descriptor(&mod_b, "mod-b", &[]);
	write_script_file(
		&mod_b,
		"common/scripted_effects/effects.txt",
		"shared_effect = { log = b }\n",
	);

	let result = run_checks_no_base(request_for(&playlist_path));
	assert!(result.findings.iter().any(|f| {
		f.rule_id == "mergeable-overlap"
			&& f.severity == Severity::Info
			&& f.message.contains("can be auto-merged")
	}));
	assert!(
		!result
			.findings
			.iter()
			.any(|f| f.rule_id == "cross-mod-overshadow")
	);
}

#[test]
fn non_mergeable_cross_mod_overlap_reports_cross_mod_overshadow() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("7021", "A"), ("7022", "B")]);

	let mod_a = temp.path().join("7021");
	write_descriptor(&mod_a, "mod-a", &[]);
	write_script_file(
		&mod_a,
		"common/scripted_triggers/triggers.txt",
		"shared_trigger = { always = yes }\n",
	);

	let mod_b = temp.path().join("7022");
	write_descriptor(&mod_b, "mod-b", &[]);
	write_script_file(
		&mod_b,
		"common/scripted_triggers/triggers.txt",
		"shared_trigger = { always = no }\n",
	);

	let result = run_checks_no_base(request_for(&playlist_path));
	assert!(result.findings.iter().any(|f| {
		f.rule_id == "cross-mod-overshadow"
			&& f.message.contains("cross-mod overlapping definition")
	}));
}

#[test]
fn intra_mod_overlap_does_not_emit_mergeable_overlap() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("7031", "A")]);

	// One mod defines the same scripted_effect twice (e.g. duplicated under
	// two file names that both classify into the same content family). mergeable-overlap
	// only describes cross-mod overlaps, so it must not fire here.
	let mod_a = temp.path().join("7031");
	write_descriptor(&mod_a, "mod-a", &[]);
	write_script_file(
		&mod_a,
		"common/scripted_effects/effects_one.txt",
		"shared_effect = { log = a }\n",
	);
	write_script_file(
		&mod_a,
		"common/scripted_effects/effects_two.txt",
		"shared_effect = { log = b }\n",
	);

	let result = run_checks_no_base(request_for(&playlist_path));
	assert!(
		!result
			.findings
			.iter()
			.any(|f| f.rule_id == "mergeable-overlap")
	);
}

/// Two mods shipping the same file with the same unresolved call at the same
/// position are two findings: the later mod's copy is the one the game loads,
/// so keeping only the first would hide it.
#[test]
fn identical_findings_in_two_mods_are_reported_for_each_mod() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("8011", "A"), ("8012", "B")]);
	for id in ["8011", "8012"] {
		let root = temp.path().join(id);
		write_descriptor(&root, id, &[]);
		write_script_file(
			&root,
			"events/x.txt",
			"country_event = {\n\tid = test.1\n\timmediate = {\n\t\tmissing_effect = { FLAG = TEST }\n\t}\n}\n",
		);
	}

	let result = run_checks_no_base(request_for(&playlist_path));
	let mut mods = result
		.findings
		.iter()
		.filter(|f| f.rule_id == "unresolved-call-target")
		.filter_map(|f| f.mod_id.as_deref())
		.collect::<Vec<_>>();
	mods.sort();
	assert_eq!(mods, ["8011", "8012"]);
}

/// `Common/ideas/x.txt` and `common/ideas/x.txt` stay separate game paths,
/// but check names the pair instead of silently treating them as unrelated.
#[test]
fn paths_differing_only_in_case_are_reported() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("8021", "A"), ("8022", "B")]);
	for (id, relative) in [
		("8021", "Common/ideas/x.txt"),
		("8022", "common/ideas/x.txt"),
	] {
		let root = temp.path().join(id);
		write_descriptor(&root, id, &[]);
		write_script_file(&root, relative, "x_ideas = { }\n");
	}

	let result = run_checks_no_base(request_for(&playlist_path));
	let findings = result
		.findings
		.iter()
		.filter(|f| f.rule_id == "case-only-path-collision")
		.collect::<Vec<_>>();
	assert_eq!(findings.len(), 1, "{findings:?}");
	assert_eq!(
		findings[0].evidence.as_deref(),
		Some("Common/ideas/x.txt [8021]; common/ideas/x.txt [8022]")
	);
}

#[test]
fn unresolved_scripted_effect_reports_unresolved_call_target() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("8001", "A")]);

	let mod_a = temp.path().join("8001");
	write_descriptor(&mod_a, "mod-a", &[]);
	write_script_file(
		&mod_a,
		"events/events.txt",
		"country_event = {\n\tid = test.1\n\timmediate = {\n\t\tmissing_effect = { FLAG = TEST }\n\t}\n}\n",
	);

	let result = run_checks_no_base(request_for(&playlist_path));
	assert!(
		result
			.findings
			.iter()
			.any(|f| f.rule_id == "unresolved-call-target")
	);
}

#[test]
fn resolves_mod_root_from_ugc_metadata_when_paradox_root_is_configured() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("9101", "A")]);

	let paradox_root = temp.path().join("Paradox Interactive");
	let paradox_game_dir = paradox_root.join("Europa Universalis IV");
	let mod_root = temp.path().join("real-mod-9101");
	write_descriptor(&mod_root, "mod-a", &[]);
	write_ugc_metadata(&paradox_game_dir, "9101", &mod_root);

	let config = Config {
		steam_root_path: None,
		paradox_data_path: Some(paradox_root),
		game_path: std::collections::HashMap::new(),
		extra_ignore_patterns: Vec::new(),
	};

	let result = run_checks_no_base(request_with_config(&playlist_path, config));
	assert!(
		!result
			.findings
			.iter()
			.any(|f| f.rule_id == "mod-descriptor-error"),
		"should resolve descriptor.mod through ugc metadata"
	);
}

#[test]
fn resolves_mod_root_from_non_default_steam_library_folder() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("9201", "A")]);

	let steam_root = temp.path().join("Steam");
	let lib2 = temp.path().join("SteamLibrary2");
	fs::create_dir_all(steam_root.join("steamapps")).expect("create steamapps");
	fs::write(
		steam_root.join("steamapps").join("libraryfolders.vdf"),
		format!(
			r#""libraryfolders"
{{
	"0"
	{{
		"path"		"{}"
	}}
	"1"
	{{
		"path"		"{}"
	}}
}}"#,
			vdf_path_value(&steam_root),
			vdf_path_value(&lib2)
		),
	)
	.expect("write libraryfolders");

	let workshop_mod_root = lib2
		.join("steamapps")
		.join("workshop")
		.join("content")
		.join("236850")
		.join("9201");
	write_descriptor(&workshop_mod_root, "mod-a", &[]);

	let config = Config {
		steam_root_path: Some(steam_root),
		paradox_data_path: None,
		game_path: std::collections::HashMap::new(),
		extra_ignore_patterns: Vec::new(),
	};

	let result = run_checks_no_base(request_with_config(&playlist_path, config));
	assert!(
		!result
			.findings
			.iter()
			.any(|f| f.rule_id == "mod-descriptor-error"),
		"should resolve descriptor.mod from steam libraryfolders path"
	);
}

#[test]
fn merge_plan_marks_single_contributor_path_as_copy_through() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");
	let mod_root = temp.path().join("9401");

	write_dlc_load(&playlist_path, &[("9401", "A")]);
	write_descriptor(&mod_root, "mod-a", &[]);
	write_script_file(
		&mod_root,
		"events/a.txt",
		"namespace = test\ncountry_event = { id = test.1 }\n",
	);

	let result = run_merge_plan_no_base(request_for(&playlist_path));
	let entry = plan_entry_for(&result, "events/a.txt");
	assert!(!result.generated_at.is_empty());
	assert_eq!(result.strategies.total_paths, 1);
	assert_eq!(result.strategies.copy_through, 1);
	assert_eq!(entry.strategy, MergePlanStrategy::CopyThrough);
	assert!(entry.notes.is_empty());
}

#[test]
fn merge_plan_keeps_an_empty_structural_mod_layer() {
	// An empty file at a path replaces the files it overrides, so it is a
	// contributor like any other, not a no-op to prune.
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");
	let mod_a = temp.path().join("9451");
	let mod_b = temp.path().join("9452");

	write_dlc_load(&playlist_path, &[("9451", "A"), ("9452", "B")]);
	write_descriptor(&mod_a, "mod-a", &[]);
	write_descriptor(&mod_b, "mod-b", &[]);
	write_script_file(&mod_a, "events/shared.txt", "# intentionally empty\n");
	write_script_file(
		&mod_b,
		"events/shared.txt",
		"namespace = test\ncountry_event = { id = test.1 }\n",
	);

	let result = run_merge_plan_no_base(request_for(&playlist_path));
	let entry = plan_entry_for(&result, "events/shared.txt");
	assert_eq!(entry.strategy, MergePlanStrategy::StructuralMerge);
	assert_eq!(entry.contributors.len(), 3, "{:?}", entry.contributors);
	assert_eq!(
		entry
			.contributors
			.iter()
			.filter(|contributor| contributor.mod_id == "9451")
			.count(),
		2,
		"the empty mod keeps its own layer beside the synthetic base derived from it"
	);
}

#[test]
fn merge_plan_marks_valid_scripted_effect_overlap_as_structural_merge() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");
	let mod_a = temp.path().join("9501");
	let mod_b = temp.path().join("9502");

	write_dlc_load(&playlist_path, &[("9501", "A"), ("9502", "B")]);
	write_descriptor(&mod_a, "mod-a", &[]);
	write_descriptor(&mod_b, "mod-b", &[]);
	write_script_file(
		&mod_a,
		"common/scripted_effects/effects.txt",
		"shared_effect = {\n\tif = { limit = { always = yes } }\n}\n",
	);
	write_script_file(
		&mod_b,
		"common/scripted_effects/effects.txt",
		"shared_effect = {\n\thidden_effect = { }\n}\n",
	);

	let result = run_merge_plan_no_base(request_for(&playlist_path));
	let entry = plan_entry_for(
		&result,
		"common/scripted_effects/zzz_foch_scripted_effects.txt",
	);
	assert_eq!(result.strategies.structural_merge, 1);
	assert_eq!(entry.strategy, MergePlanStrategy::StructuralMerge);
	assert!(matches!(
		&entry.target,
		MergePlanTarget::Module {
			input_paths,
			outputs,
			..
		} if input_paths == &[game_path("common/scripted_effects/effects.txt")]
			&& outputs[0].replace_prefix().is_none()
	));
	assert_eq!(
		entry.winner.as_ref().expect("winner").mod_id,
		"9502",
		"highest-precedence mod should win ties"
	);
	assert!(entry.notes.is_empty());
}

#[test]
fn merge_plan_groups_opted_in_governments_module_across_filenames() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");
	let expanded_europa = temp.path().join("9511");
	let governments_expanded = temp.path().join("9512");

	write_dlc_load(
		&playlist_path,
		&[
			("9511", "Expanded Europa"),
			("9512", "Governments Expanded"),
		],
	);
	write_descriptor(&expanded_europa, "Expanded Europa", &[]);
	write_descriptor(&governments_expanded, "Governments Expanded", &[]);
	write_script_file(
		&expanded_europa,
		"common/governments/00_governments.txt",
		"expanded_europa_government = { basic_reform = ee_reform }\n",
	);
	write_script_file(
		&governments_expanded,
		"common/governments/zzz_00_governments.txt",
		"governments_expanded_government = { basic_reform = ge_reform }\n",
	);

	let result = run_merge_plan_no_base(request_for(&playlist_path));
	assert_eq!(result.strategies.total_paths, 1, "plan: {result:#?}");
	assert_eq!(result.strategies.structural_merge, 1, "plan: {result:#?}");
	assert_eq!(result.paths.len(), 1, "plan: {result:#?}");
	assert_eq!(
		result.paths[0].output_path().as_str(),
		"common/governments/zzz_foch_governments.txt"
	);
	let MergePlanTarget::Module {
		input_paths,
		outputs,
		..
	} = &result.paths[0].target
	else {
		panic!("governments must be planned as a module target");
	};
	assert_eq!(input_paths.len(), 2);
	assert_eq!(
		outputs[0].replace_prefix().map(GamePath::as_str),
		Some("common/governments")
	);
}

#[test]
fn merge_plan_keeps_single_governments_file_as_a_complete_module_target() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");
	let mod_root = temp.path().join("9513");
	write_dlc_load(&playlist_path, &[("9513", "Governments")]);
	write_descriptor(&mod_root, "Governments", &[]);
	write_script_file(
		&mod_root,
		"common/governments/only.txt",
		"only_government = { basic_reform = only_reform }\n",
	);

	let result = run_merge_plan_no_base(request_for(&playlist_path));
	assert_eq!(result.paths.len(), 1, "plan: {result:#?}");
	assert!(matches!(
		&result.paths[0].target,
		MergePlanTarget::Module {
			input_paths,
			outputs,
			..
		} if input_paths == &[game_path("common/governments/only.txt")]
			&& outputs[0].output_path().as_str() == "common/governments/zzz_foch_governments.txt"
			&& outputs[0].replace_prefix().map(GamePath::as_str) == Some("common/governments")
	));
}

#[test]
fn merge_plan_closes_common_institutions_across_filenames_without_replace_path() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");
	let mod_a = temp.path().join("9521");
	let mod_b = temp.path().join("9522");
	write_dlc_load(&playlist_path, &[("9521", "A"), ("9522", "B")]);
	write_descriptor(&mod_a, "A", &[]);
	write_descriptor(&mod_b, "B", &[]);
	write_script_file(
		&mod_a,
		"common/institutions/00_ME_Override.txt",
		"renaissance = { bonus = 1 }\n",
	);
	write_script_file(
		&mod_b,
		"common/institutions/00_Core.txt",
		"renaissance = { penalty = 1 }\n",
	);

	let result = run_merge_plan_no_base(request_for(&playlist_path));
	assert_eq!(result.paths.len(), 1, "plan: {result:#?}");
	assert!(matches!(
		&result.paths[0].target,
		MergePlanTarget::Module {
			input_paths,
			outputs,
			..
		} if input_paths == &[
			game_path("common/institutions/00_Core.txt"),
			game_path("common/institutions/00_ME_Override.txt"),
		]
			&& outputs[0].output_path().as_str() == "common/institutions/zzz_foch_institutions.txt"
			&& outputs[0].replace_prefix().is_none()
	));
}

#[test]
fn merge_plan_marks_non_normalizable_defines_overlap_as_manual_conflict() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");
	let mod_a = temp.path().join("9551");
	let mod_b = temp.path().join("9552");

	write_dlc_load(&playlist_path, &[("9551", "A"), ("9552", "B")]);
	write_descriptor(&mod_a, "mod-a", &[]);
	write_descriptor(&mod_b, "mod-b", &[]);
	write_script_file(
		&mod_a,
		"common/defines/test.txt",
		"NGame = {\n\tSTART_YEAR = 1444\n}\n",
	);
	write_script_file(&mod_b, "common/defines/test.txt", "NGame = {\n\t1445\n}\n");

	let result = run_merge_plan_no_base(request_for(&playlist_path));
	let entry = plan_entry_for(&result, "common/defines/test.txt");
	assert_eq!(result.strategies.manual_conflict, 1);
	assert_eq!(entry.strategy, MergePlanStrategy::ManualConflict);
	assert!(entry.winner.is_none());
	assert!(
		entry
			.notes
			.iter()
			.any(|note| note.contains("non-normalizable defines"))
	);
}

#[test]
fn merge_plan_marks_invalid_structural_overlap_as_manual_conflict() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");
	let mod_a = temp.path().join("9601");
	let mod_b = temp.path().join("9602");

	write_dlc_load(&playlist_path, &[("9601", "A"), ("9602", "B")]);
	write_descriptor(&mod_a, "mod-a", &[]);
	write_descriptor(&mod_b, "mod-b", &[]);
	write_script_file(
		&mod_a,
		"events/shared.txt",
		"namespace = test\ncountry_event = { id = test.1 }\n",
	);
	write_script_file(
		&mod_b,
		"events/shared.txt",
		// Text that names no definition cannot be isolated.
		"}\nnamespace = broken\ncountry_event = =\n",
	);

	let result = run_merge_plan_no_base(request_for(&playlist_path));
	let entry = plan_entry_for(&result, "events/shared.txt");
	assert_eq!(result.strategies.manual_conflict, 1);
	assert_eq!(entry.strategy, MergePlanStrategy::ManualConflict);
	assert!(entry.winner.is_none());
	assert!(!entry.notes.is_empty());
}

#[test]
fn merge_plan_routes_ui_overlap_through_structural_merge() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");
	let mod_a = temp.path().join("9701");
	let mod_b = temp.path().join("9702");

	write_dlc_load(&playlist_path, &[("9701", "A"), ("9702", "B")]);
	write_descriptor(&mod_a, "mod-a", &[]);
	write_descriptor(&mod_b, "mod-b", &[]);
	write_script_file(&mod_a, "interface/main.gui", "windowType = { name = x }\n");
	write_script_file(&mod_b, "interface/main.gui", "windowType = { name = y }\n");

	let result = run_merge_plan_no_base(request_for(&playlist_path));
	let entry = plan_entry_for(&result, "interface/main.gui");
	// interface/ descriptors now have merge_key_source → structural merge
	assert_eq!(entry.strategy, MergePlanStrategy::StructuralMerge);
	assert!(entry.winner.is_some());
}

#[test]
fn merge_plan_marks_binary_overlap_as_last_writer_overlay() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");
	let mod_a = temp.path().join("9801");
	let mod_b = temp.path().join("9802");

	write_dlc_load(&playlist_path, &[("9801", "A"), ("9802", "B")]);
	write_descriptor(&mod_a, "mod-a", &[]);
	write_descriptor(&mod_b, "mod-b", &[]);
	// Binary overlap → LastWriterOverlay (last mod wins, mirroring runtime
	// load order for non-text content the engine cannot structurally merge).
	write_script_file(&mod_a, "pdx_browser/overlap.bin", "binary-a");
	write_script_file(&mod_b, "pdx_browser/overlap.bin", "binary-b");

	let result = run_merge_plan_no_base(request_for(&playlist_path));
	let entry = plan_entry_for(&result, "pdx_browser/overlap.bin");
	assert_eq!(entry.strategy, MergePlanStrategy::LastWriterOverlay);
	assert_eq!(entry.winner.as_ref().expect("winner").mod_id, "9802");
	assert!(!entry.notes.is_empty());
}

#[test]
fn merge_plan_marks_localisation_yaml_overlap_as_localisation_merge() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");
	let mod_a = temp.path().join("9901");
	let mod_b = temp.path().join("9902");

	write_dlc_load(&playlist_path, &[("9901", "A"), ("9902", "B")]);
	write_descriptor(&mod_a, "mod-a", &[]);
	write_descriptor(&mod_b, "mod-b", &[]);
	write_script_file(
		&mod_a,
		"localisation/english/test_l_english.yml",
		"l_english:\n test:0 \"A\"\n",
	);
	write_script_file(
		&mod_b,
		"localisation/english/test_l_english.yml",
		"l_english:\n test:0 \"B\"\n",
	);

	let result = run_merge_plan_no_base(request_for(&playlist_path));
	let entry = plan_entry_for(&result, "localisation/english/test_l_english.yml");
	assert_eq!(result.strategies.localisation_merge, 1);
	assert_eq!(entry.strategy, MergePlanStrategy::LocalisationMerge);
	assert_eq!(entry.winner.as_ref().expect("winner").mod_id, "9902");
	assert!(entry.notes.is_empty());
}

#[test]
fn merge_report_serializes_frozen_contract_buckets() {
	let report = MergeReport {
		status: MergeReportStatus::Blocked,
		execution: None,
		input: None,
		cache_source: None,
		fatal_reason: None,
		manual_conflict_count: 2,
		unsupported_input_count: 1,
		engine_failure_count: 3,
		generated_file_count: 0,
		copied_file_count: 3,
		overlay_file_count: 1,
		base_passthrough_skipped_file_count: 0,
		noop_skipped_file_count: 0,
		cross_file_noop_skipped_file_count: 0,
		per_entry_noop_skipped_count: 0,
		definition_module_count: 0,
		definition_module_generated_count: 0,
		definition_module_blocked_count: 0,
		definition_module_elapsed_ms: 0,
		validation: MergeReportValidation {
			fatal_errors: 0,
			strict_findings: 4,
			advisory_findings: 7,
			parse_errors: 1,
			unresolved_references: 2,
			missing_localisation: 5,
		},
		renames: Vec::new(),
		conflict_resolutions: Vec::new(),
		handler_resolutions: Vec::new(),
		dep_misuse: Vec::new(),
		version_mismatch: Vec::new(),
		stale_vanilla_targets: Vec::new(),
		warnings: Vec::new(),
		source_repairs: Vec::new(),
		isolated_definitions: Vec::new(),
		dep_overrides_applied: Vec::new(),
		playset_fingerprint: None,
		definition_provenance: std::collections::BTreeMap::new(),
		provenance_mod_names: std::collections::BTreeMap::new(),
		merge_trace: std::collections::BTreeMap::new(),
		translation_adoptions: Vec::new(),
	};

	let value = serde_json::to_value(&report).expect("serialize merge report");
	assert_eq!(value["status"], "blocked");
	// `fatal_reason` is skipped when `None`, so a non-fatal report's JSON
	// stays byte-identical to the pre-field contract.
	assert!(value.get("fatal_reason").is_none());
	assert!(value.get("definition_provenance").is_none());
	assert!(value.get("provenance_mod_names").is_none());
	assert!(value.get("translation_adoptions").is_none());
	assert_eq!(value["manual_conflict_count"], 2);
	assert_eq!(value["unsupported_input_count"], 1);
	assert_eq!(value["engine_failure_count"], 3);
	assert_eq!(value["generated_file_count"], 0);
	assert_eq!(value["copied_file_count"], 3);
	assert_eq!(value["overlay_file_count"], 1);
	assert_eq!(value["base_passthrough_skipped_file_count"], 0);
	assert_eq!(value["noop_skipped_file_count"], 0);
	assert_eq!(value["cross_file_noop_skipped_file_count"], 0);
	assert_eq!(value["per_entry_noop_skipped_count"], 0);
	assert_eq!(value["definition_module_count"], 0);
	assert_eq!(value["definition_module_generated_count"], 0);
	assert_eq!(value["definition_module_blocked_count"], 0);
	assert_eq!(value["definition_module_elapsed_ms"], 0);
	assert_eq!(value["conflict_resolutions"].as_array().unwrap().len(), 0);
	assert_eq!(value["handler_resolutions"].as_array().unwrap().len(), 0);
	assert_eq!(value["dep_misuse"].as_array().unwrap().len(), 0);
	assert_eq!(value["version_mismatch"].as_array().unwrap().len(), 0);
	assert_eq!(value["stale_vanilla_targets"].as_array().unwrap().len(), 0);
	assert_eq!(value["dep_overrides_applied"].as_array().unwrap().len(), 0);
	assert_eq!(value["validation"]["fatal_errors"], 0);
	assert_eq!(value["validation"]["strict_findings"], 4);
	assert_eq!(value["validation"]["advisory_findings"], 7);
	assert_eq!(value["validation"]["parse_errors"], 1);
	assert_eq!(value["validation"]["unresolved_references"], 2);
	assert_eq!(value["validation"]["missing_localisation"], 5);
}

#[test]
fn check_defaults_to_base_game_and_fails_when_missing() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("9921", "A")]);
	write_descriptor(&temp.path().join("9921"), "mod-a", &[]);

	let result = run_checks(request_with_config(&playlist_path, Config::default()));
	assert!(result.has_fatal_errors());
	assert!(
		result
			.fatal_errors
			.iter()
			.any(|message| message.contains("base game directory"))
	);
}

#[test]
fn whole_tree_documents_feed_ui_localisation_csv_and_json_analysis() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");
	let mod_root = temp.path().join("9931");

	write_dlc_load(&playlist_path, &[("9931", "A")]);
	write_descriptor(&mod_root, "mod-a", &[]);
	write_script_file(
		&mod_root,
		"interface/main.gui",
		"windowType = { name = TEST_WINDOW tooltip = TEST_WINDOW_TT texturefile = \"gfx/interface/main.dds\" }\n",
	);
	write_script_file(
		&mod_root,
		"localisation/english/test_l_english.yml",
		"l_english:\n TEST_WINDOW_TT:0 \"Tooltip\"\n TEST_WINDOW_TT:0 \"Duplicate\"\n",
	);
	write_script_file(
		&mod_root,
		"common/data/table.csv",
		"key,value\nalpha,1\nbeta\n",
	);
	write_script_file(&mod_root, "common/data/settings.json", "{ invalid json }\n");

	let result = run_checks_no_base(request_for(&playlist_path));
	assert!(result.analysis_meta.text_documents >= 4);
	assert_eq!(result.analysis_meta.parse_errors, 0);
	assert_eq!(
		result
			.analysis_meta
			.parse_stats
			.localisation
			.parse_issue_count,
		0
	);
	assert!(result.analysis_meta.parse_stats.csv.parse_issue_count >= 1);
	assert!(result.analysis_meta.parse_stats.json.parse_issue_count >= 1);
	assert!(
		result
			.findings
			.iter()
			.any(|finding| finding.rule_id == "duplicate-localisation"
				&& finding.message.contains("TEST_WINDOW_TT"))
	);
	assert!(
		!result
			.findings
			.iter()
			.any(|finding| finding.rule_id == "missing-localisation"
				&& finding.message.contains("TEST_WINDOW_TT"))
	);
}

#[test]
fn check_reads_a_mod_directory_that_holds_descriptor_mod() {
	let tmp = TempDir::new().expect("temp dir");
	let root = tmp.path().join("companion");
	fs::create_dir_all(root.join("events")).expect("create events");
	fs::write(
		root.join("descriptor.mod"),
		"name=\"Dynamic Trade Blackhole (Foch Companion)\"\nsupported_version=\"1.37.*\"\npicture=\"thumbnail.png\"\ntags={\n\t\"Balance\"\n\t\"Gameplay\"\n\t\"Trade\"\n\t\"Utilities\"\n}\n",
	)
	.expect("write descriptor");
	fs::write(
		root.join("events").join("companion.txt"),
		"namespace = sample_ns\n",
	)
	.expect("write event");

	let result = run_checks_no_base(request_for(&root));
	assert!(result.fatal_errors.is_empty(), "{:?}", result.fatal_errors);
	assert!(
		result.analysis_meta.text_documents >= 1,
		"{:?}",
		result.analysis_meta
	);
	assert!(result.findings.is_empty(), "{:?}", result.findings);
	assert!(
		result.advisory_findings.is_empty(),
		"{:?}",
		result.advisory_findings
	);
}

/// A Workshop companion may ship `descriptor.mod` and a `foch.toml` that only
/// declares `[[plugins]]`. That is still a mod directory: check and inspect
/// must not treat the missing `[project]` table as an error.
#[test]
fn check_and_inspect_a_companion_mod_with_plugins_only_foch_toml() {
	let tmp = TempDir::new().expect("temp dir");
	let root = tmp.path().join("companion");
	fs::create_dir_all(root.join("events")).expect("create events");
	fs::write(
		root.join("descriptor.mod"),
		"name=\"Dynamic Trade Blackhole (Foch Companion)\"\nsupported_version=\"1.37.*\"\npicture=\"thumbnail.png\"\ntags={\n\t\"Balance\"\n\t\"Gameplay\"\n\t\"Trade\"\n\t\"Utilities\"\n}\n",
	)
	.expect("write descriptor");
	fs::write(
		root.join("events").join("companion.txt"),
		"namespace = sample_ns\n",
	)
	.expect("write event");
	fs::write(
		root.join("foch.toml"),
		"[[plugins]]\nid = \"dev.foch.eu4-dynamic-trade-blackhole\"\nrepo = \"Acture/eu4-dynamic-trade-blackhole\"\ngame_versions = \"=1.37.5\"\nrequired = true\nmin_version = \"0.1.0\"\n",
	)
	.expect("write plugin declaration");

	let request = request_for(&root);
	let result = run_checks_no_base(request.clone());
	assert!(result.fatal_errors.is_empty(), "{:?}", result.fatal_errors);
	assert!(result.findings.is_empty(), "{:?}", result.findings);
	assert!(
		result.advisory_findings.is_empty(),
		"{:?}",
		result.advisory_findings
	);
	let summary = resolve_input_summary(&request).expect("inspect companion mod");
	assert_eq!(summary.mods.len(), 1, "{summary:?}");
	assert!(
		summary.mods[0].descriptor_error.is_none(),
		"{:?}",
		summary.mods[0].descriptor_error
	);
}

#[test]
fn check_rejects_a_directory_without_descriptor_mod() {
	let tmp = TempDir::new().expect("temp dir");
	let root = tmp.path().join("empty");
	fs::create_dir(&root).expect("create dir");
	let result = run_checks_no_base(request_for(&root));
	assert!(
		result
			.fatal_errors
			.iter()
			.any(|error| error.contains("descriptor.mod")),
		"{:?}",
		result.fatal_errors
	);
}

/// The pre-launch diagnostics read the mod's own files and say what they
/// hold: the encoding of a script file, the encoding of a localisation file,
/// and where a decision stands in its container. Every finding names the mod
/// and the file's path in it, and the source files are left as they are.
#[test]
fn prelaunch_diagnostics_name_the_mod_the_file_and_the_line() {
	let temp = TempDir::new().expect("temp dir");
	let playlist_path = temp.path().join("playlist.json");

	write_dlc_load(&playlist_path, &[("7201", "A")]);

	let mod_a = temp.path().join("7201");
	write_descriptor(&mod_a, "mod-a", &[]);
	let script_path = mod_a.join("common/scripted_effects/effects.txt");
	write_script_file_bytes(
		&mod_a,
		"common/scripted_effects/effects.txt",
		b"\xEF\xBB\xBFreset_governance_difficulty = {\n\talways = yes\n}\n",
	);
	let localisation_path = mod_a.join("localisation/english/gov_l_english.yml");
	write_script_file_bytes(
		&mod_a,
		"localisation/english/gov_l_english.yml",
		b"l_english:\n gov_reset:0 \"Reset\"\n",
	);
	let decision_path = mod_a.join("decisions/player.txt");
	write_script_file_bytes(
		&mod_a,
		"decisions/player.txt",
		b"country_decisions = {\n\tmy_decision = {\n\t\teffect = { add_prestige = 1 }\n\t}\n}\nSimplifiedFundingModifiers = {\n\teffect = { add_prestige = 1 }\n}\n",
	);
	// A translation mod writes its CJK text as escape bytes for its font
	// patch. The game reads them as windows-1252, and Foch keeps them.
	let translated_path = mod_a.join("common/scripted_effects/translated.txt");
	write_script_file_bytes(
		&mod_a,
		"common/scripted_effects/translated.txt",
		b"translated_effect = { effect = \"\xB7\xC1\xD2\" }\n",
	);

	let result = run_checks_no_base(request_for(&playlist_path));

	let bom = finding(&result, "prelaunch-script-utf8-bom");
	assert_eq!(bom.mod_id.as_deref(), Some("7201"), "{bom:?}");
	assert_eq!(
		bom.path
			.as_ref()
			.map(|path| path.as_relative_path().as_str()),
		Some("common/scripted_effects/effects.txt"),
		"{bom:?}"
	);
	assert_eq!(bom.line, Some(1), "{bom:?}");

	let missing_bom = finding(&result, "prelaunch-localisation-missing-bom");
	assert_eq!(
		missing_bom
			.path
			.as_ref()
			.map(|path| path.as_relative_path().as_str()),
		Some("localisation/english/gov_l_english.yml"),
		"{missing_bom:?}"
	);
	assert_eq!(missing_bom.line, Some(1), "{missing_bom:?}");

	let outside = finding(&result, "prelaunch-decision-outside-container");
	assert_eq!(
		outside
			.path
			.as_ref()
			.map(|path| path.as_relative_path().as_str()),
		Some("decisions/player.txt"),
		"{outside:?}"
	);
	assert_eq!(outside.line, Some(6), "{outside:?}");

	// The diagnostics read: the mod's files are the author's, and the
	// check does not change them.
	assert_eq!(
		fs::read(&script_path).expect("read script"),
		b"\xEF\xBB\xBFreset_governance_difficulty = {\n\talways = yes\n}\n"
	);
	assert_eq!(
		fs::read(&localisation_path).expect("read localisation"),
		b"l_english:\n gov_reset:0 \"Reset\"\n"
	);
	assert_eq!(
		fs::read(&decision_path).expect("read decision"),
		b"country_decisions = {\n\tmy_decision = {\n\t\teffect = { add_prestige = 1 }\n\t}\n}\nSimplifiedFundingModifiers = {\n\teffect = { add_prestige = 1 }\n}\n"
	);
	assert_eq!(
		fs::read(&translated_path).expect("read translated script"),
		b"translated_effect = { effect = \"\xB7\xC1\xD2\" }\n"
	);

	// The font patch's escape bytes are windows-1252 to the game, so they
	// are not a finding: the check says how many files it leaves open
	// instead.
	assert_eq!(result.analysis_meta.windows_1252_files, 1);
	assert!(
		!result
			.findings
			.iter()
			.any(|finding| finding.rule_id.starts_with("prelaunch-script")
				&& finding.path.as_ref().is_some_and(|path| path
					.as_relative_path()
					.as_str()
					.ends_with("translated.txt"))),
		"{:?}",
		result.findings
	);
}
