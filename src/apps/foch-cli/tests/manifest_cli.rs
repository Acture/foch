//! The manifest command: the problems the editor reads, in the terminal.
//!
//! The command and the editor read the manifest through the same core call,
//! so what one reports the other reports too. The examples here are the two
//! sides of that: a manifest the tool accepts, and one it refuses.

use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

const GOOD: &str = r#"
[gui]
mode = "decisions"

[[gui.visibility]]
mod = "2164202838"
button = "transfer_occupation_from_ally_button"
trigger = "controller = { alliance_with = FROM }"
"#;

const UNKNOWN_FIELD: &str = "[gui]\ncolour = \"blue\"\n";

const DOUBT: &str = r#"
[[gui.visibility]]
mod = "2164202838"
button = "transfer_occupation_from_ally_button"
trigger = "controller = { alliance_with = ROOT }"
"#;

#[test]
fn a_manifest_the_editor_reads_clean_is_clean_in_the_terminal() {
	let scratch = TempDir::new().expect("test scratch");
	let manifest = write_manifest(scratch.path(), "foch.toml", GOOD);
	let (code, stdout, stderr) =
		run_foch(&["manifest", manifest.to_str().unwrap()], scratch.path());
	assert_eq!(code, 0, "{stdout}\n{stderr}");
	assert_eq!(stdout.trim(), "", "a clean manifest says nothing");
}

#[test]
fn a_manifest_with_an_unknown_field_is_refused_with_its_place() {
	let scratch = TempDir::new().expect("test scratch");
	let manifest = write_manifest(scratch.path(), "foch.toml", UNKNOWN_FIELD);
	let (code, stdout, stderr) =
		run_foch(&["manifest", manifest.to_str().unwrap()], scratch.path());
	assert_eq!(code, 1, "{stdout}\n{stderr}");
	assert!(stdout.contains("unknown field `colour`"), "{stdout}");
	assert!(stdout.contains(":2:1:"), "the field's place: {stdout}");
}

#[test]
fn a_manifest_with_a_doubt_is_reported_as_a_warning() {
	let scratch = TempDir::new().expect("test scratch");
	let manifest = write_manifest(scratch.path(), "foch.toml", DOUBT);
	let (code, stdout, stderr) =
		run_foch(&["manifest", manifest.to_str().unwrap()], scratch.path());
	assert_eq!(
		code, 0,
		"a doubt does not refuse the manifest: {stdout}\n{stderr}"
	);
	assert!(stdout.contains("warning:"), "{stdout}");
	assert!(stdout.contains("`FROM`"), "{stdout}");
	let (strict_code, _, _) = run_foch(
		&["manifest", manifest.to_str().unwrap(), "--strict"],
		scratch.path(),
	);
	assert_eq!(strict_code, 2, "a strict run fails on the warning");
}

#[test]
fn the_command_reports_what_the_core_reads() {
	let scratch = TempDir::new().expect("test scratch");
	let manifest = write_manifest(scratch.path(), "foch.toml", DOUBT);
	let (_, stdout, stderr) = run_foch(
		&["manifest", manifest.to_str().unwrap(), "--format", "json"],
		scratch.path(),
	);
	assert_eq!(stderr, "", "{stderr}");
	let report: Value = serde_json::from_str(&stdout).expect("json report");
	let problems = report["problems"].as_array().expect("problems");
	let core = foch::project::diagnose_manifest(DOUBT);
	assert_eq!(problems.len(), core.len(), "{stdout}");
	for (problem, expected) in problems.iter().zip(&core) {
		assert_eq!(problem["message"], expected.message);
		assert_eq!(problem["severity"], "warning");
	}
}

fn write_manifest(root: &Path, name: &str, text: &str) -> std::path::PathBuf {
	let path = root.join(name);
	fs::write(&path, text).expect("write manifest");
	path
}

fn run_foch(args: &[&str], config_dir: &Path) -> (i32, String, String) {
	let home_dir = config_dir.join(".home");
	let xdg_data_home = config_dir.join(".xdg-data");
	fs::create_dir_all(&home_dir).expect("create isolated home");
	fs::create_dir_all(&xdg_data_home).expect("create isolated xdg data");
	let output = Command::new(env!("CARGO_BIN_EXE_foch"))
		.args(args)
		.env("FOCH_CONFIG_DIR", config_dir)
		.env("FOCH_DATA_DIR", config_dir.join(".foch-data"))
		.env("FOCH_CACHE_ROOT", config_dir.join(".foch-cache"))
		.env("HOME", &home_dir)
		.env("XDG_DATA_HOME", &xdg_data_home)
		.output()
		.expect("failed to run foch");
	(
		output.status.code().unwrap_or(-1),
		String::from_utf8(output.stdout).expect("stdout utf8"),
		String::from_utf8(output.stderr).expect("stderr utf8"),
	)
}
