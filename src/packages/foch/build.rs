//! Compiles the vendored CWTools EU4 config, followed by foch's own
//! supplementary rules, into the rule pack `foch` embeds.
//!
//! The schema decides output bytes: the merge rewrites a number into EU4's
//! representation only where the schema types its field. Loading the schema
//! from a directory at run time made the same binary write different bytes on
//! a machine without that directory, so the pack is compiled here and carried
//! inside the binary. A missing or empty vendored directory is therefore a
//! build error, never a binary without a schema.
//!
//! The supplement only adds rules the vendored config lacks for content the
//! game ships. It is compiled after the vendored files, so its rules extend
//! theirs, and both enter the embedded `cwt_schema_id`.
//!
//! The compiler is the library's own `src/game/schema`, included by path: a
//! build script cannot link the crate it builds. The same validated game-path
//! types are included so build-time compilation and runtime rule matching
//! use identical boundaries.
//!
//! The compiled pack is written below the package's own directory, not into
//! cargo's build directory. Cargo cannot tell two checkouts of this package
//! apart when they share a `CARGO_TARGET_DIR`: both use the same build
//! directory for this script, and whichever ran last leaves its pack and its
//! schema id there. A checkout would then embed the other checkout's rules.
//! A file below the package's own directory is named by the checkout that
//! wrote it, so each checkout embeds its own rules.

#![allow(dead_code)]

#[path = "src/game/schema/compile.rs"]
mod compile;
#[path = "src/data_version.rs"]
mod data_version;
#[path = "src/game/schema/error.rs"]
mod error;
#[path = "src/model/game_path.rs"]
mod model;
#[path = "src/game/schema/query.rs"]
mod query;
#[path = "src/game/schema/rule_path.rs"]
mod rule_path;
#[path = "src/game/schema/source.rs"]
mod source;
#[path = "src/game/schema/syntax.rs"]
mod syntax;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use data_version::DATA_VERSION;
use query::CompiledRulePack;
use source::SchemaPack;

/// Relative to the package root, so a packaged crate carries its own schema.
const SCHEMA_DIR: &str = "vendor/cwtools-eu4-config";
/// foch's additions to the vendored rules, compiled after them.
const SUPPLEMENT_DIR: &str = "src/game/eu4/cwt_supplement";
/// Where this checkout's compiled pack and its schema id are written.
///
/// The crate reads both files, so they live below the package's own
/// directory: cargo's build directory is shared by every checkout of this
/// package that shares a `CARGO_TARGET_DIR`, and cargo cannot tell those
/// checkouts apart.
const GENERATED_DIR: &str = "target/foch-cwt";
/// The compiled rule pack the crate embeds.
const PACK_FILE: &str = "cwt-rules.pack";
/// The `cwt_schema_id` of that pack, as hex without a newline.
const SCHEMA_ID_FILE: &str = "cwt-schema-id";
const SUBMODULE_HINT: &str = "git submodule update --init src/packages/tree-sitter-paradox src/packages/foch/vendor/cwtools-eu4-config";

fn main() {
	// The compiler modules need no entry: rustc records them as this script's
	// sources, so editing one rebuilds and reruns it.
	println!("cargo::rerun-if-changed={SCHEMA_DIR}");
	println!("cargo::rerun-if-changed={SUPPLEMENT_DIR}");
	// The crate reads these two files. A checkout whose files are gone has
	// to compile them again before the crate can be built.
	println!("cargo::rerun-if-changed={GENERATED_DIR}/{PACK_FILE}");
	println!("cargo::rerun-if-changed={GENERATED_DIR}/{SCHEMA_ID_FILE}");
	let manifest_dir =
		PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));

	let vendor = manifest_dir.join(SCHEMA_DIR);
	let supplement = manifest_dir.join(SUPPLEMENT_DIR);
	let schema = SchemaPack::load_from_dirs(&[&vendor, &supplement]).unwrap_or_else(|error| {
		panic!(
			"foch embeds the EU4 CWT rule pack compiled from `{SCHEMA_DIR}` and `{SUPPLEMENT_DIR}`, which could not be compiled: {error}\n\
			 If the submodule is not checked out, run: {SUBMODULE_HINT}"
		)
	});
	let pack = CompiledRulePack::from_schema_pack(&schema);
	let bytes = pack
		.to_bytes()
		.unwrap_or_else(|error| panic!("encode the compiled CWT rule pack: {error}"));

	let generated = manifest_dir.join(GENERATED_DIR);
	fs::create_dir_all(&generated)
		.unwrap_or_else(|error| panic!("create the directory `{GENERATED_DIR}`: {error}"));
	write_if_changed(&generated.join(PACK_FILE), &bytes);
	write_if_changed(
		&generated.join(SCHEMA_ID_FILE),
		schema.id.to_hex().as_bytes(),
	);
}

/// Writes `bytes` to `path`, and leaves the file alone when it already holds
/// them.
///
/// The crate is rebuilt when this file changes, so writing it on every build
/// would rebuild the crate on every build. Leaving it untouched keeps its
/// time, and with it cargo's judgement that nothing changed.
fn write_if_changed(path: &Path, bytes: &[u8]) {
	if fs::read(path).ok().as_deref() == Some(bytes) {
		return;
	}
	fs::write(path, bytes).unwrap_or_else(|error| panic!("write `{}`: {error}", path.display()));
}
