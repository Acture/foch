from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from foch_dev.contracts import (
	CargoDependency,
	CargoPackage,
	distribution_problems,
	publish_order,
	publishable_closure_problems,
	published_crates,
	release_checklist_problems,
	source_violations,
	verify_desktop_frontend_dependencies,
	verify_desktop_rust_dependencies,
	verify_desktop_version,
	verify_publishable_closure,
	verify_schema_in_package,
	workflow_jobs,
	workflow_problems,
	workflow_steps,
)
from foch_dev.schema import SCHEMA_DIR, SUPPLEMENT_DIR


def cargo_dependency(
	name: str,
	*,
	kind: str | None = None,
	target: str | None = None,
	features: list[str] | None = None,
	req: str = "*",
	path: str | None = None,
) -> CargoDependency:
	dependency = CargoDependency(
		name=name,
		kind=kind,
		target=target,
		features=[] if features is None else features,
		req=req,
	)
	if path is not None:
		dependency["path"] = path
	return dependency


def cargo_package(
	name: str,
	directory: str,
	*dependencies: CargoDependency,
	version: str = "0.0.1",
	publish: list[str] | None = None,
) -> CargoPackage:
	return CargoPackage(
		name=name,
		version=version,
		publish=publish,
		manifest_path=f"/workspace/{directory}/Cargo.toml",
		repository=None,
		targets=[],
		dependencies=list(dependencies),
	)


def desktop_package(*extra_dependencies: CargoDependency) -> CargoPackage:
	return cargo_package(
		"foch-desktop",
		"src/apps/foch-desktop/src-tauri",
		cargo_dependency("foch"),
		cargo_dependency("tauri"),
		*extra_dependencies,
		publish=[],
	)


def library_dependency(name: str, *, req: str = "=0.0.1") -> CargoDependency:
	return cargo_dependency(name, req=req, path=f"/workspace/src/packages/{name}")


# The internal libraries foch-cli links, with their workspace dependencies.
LIBRARIES: dict[str, tuple[str, ...]] = {
	"foch-annotation": ("foch",),
	"foch-test": ("foch", "foch-annotation"),
	"foch-lsp": ("foch", "foch-annotation"),
	"foch-plugin-sdk": (),
	"foch-runtime": ("foch", "foch-test", "foch-plugin-sdk"),
}
PUBLISHED: tuple[str, ...] = (
	"foch",
	"foch-annotation",
	"foch-cli",
	"foch-lsp",
	"foch-plugin-sdk",
	"foch-runtime",
	"foch-test",
)


def workspace_packages(
	*cli_dependencies: CargoDependency,
	foch_req: str = "=0.0.1",
) -> list[CargoPackage]:
	"""The workspace as `cargo metadata --no-deps` lists it."""
	return [
		cargo_package(
			"foch",
			"src/packages/foch",
			cargo_dependency(
				"tree-sitter-paradox",
				req="=0.3.0",
				path="/workspace/src/packages/tree-sitter-paradox",
			),
			cargo_dependency(
				"tree-sitter-paradox",
				kind="build",
				req="=0.3.0",
				path="/workspace/src/packages/tree-sitter-paradox",
			),
		),
		*(
			cargo_package(
				name,
				f"src/packages/{name}",
				*(library_dependency(dependency) for dependency in dependencies),
			)
			for name, dependencies in LIBRARIES.items()
		),
		cargo_package(
			"foch-cli",
			"src/apps/foch-cli",
			library_dependency("foch", req=foch_req),
			*(
				library_dependency(name)
				for name in LIBRARIES
				if name != "foch-plugin-sdk"
			),
			*cli_dependencies,
		),
		cargo_package(
			"foch-desktop",
			"src/apps/foch-desktop/src-tauri",
			cargo_dependency("foch", path="/workspace/src/packages/foch"),
			publish=[],
		),
		cargo_package(
			"tree-sitter-paradox", "src/packages/tree-sitter-paradox", version="0.3.0"
		),
	]


def package_named(packages: list[CargoPackage], name: str) -> CargoPackage:
	return next(package for package in packages if package["name"] == name)


class DesktopContractTests(unittest.TestCase):
	def test_desktop_metadata_tracks_the_workspace(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			root = Path(directory)
			(root / "src-tauri").mkdir()
			paths = (root / "package.json", root / "src-tauri/tauri.conf.json")
			for path in paths:
				path.write_text('{"version":"0.0.3"}', encoding="utf-8")
			verify_desktop_version(root, "0.0.3")
			for path in paths:
				with self.subTest(path=path):
					path.write_text('{"version":"0.0.1"}', encoding="utf-8")
					with self.assertRaisesRegex(ValueError, "workspace version"):
						verify_desktop_version(root, "0.0.3")
					path.write_text('{"version":"0.0.3"}', encoding="utf-8")

	def test_rejects_forbidden_target_specific_dev_dependency(self) -> None:
		package = desktop_package(
			cargo_dependency("foch-cli", kind="dev", target="cfg(windows)")
		)

		with self.assertRaisesRegex(ValueError, "foch-cli"):
			verify_desktop_rust_dependencies(package)

	def test_rejects_tokio_process_feature(self) -> None:
		package = desktop_package(cargo_dependency("tokio", features=["process"]))

		with self.assertRaisesRegex(ValueError, "feature=process"):
			verify_desktop_rust_dependencies(package)

	def test_rejects_frontend_plugin_from_dev_dependencies(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			desktop_root = Path(directory)
			(desktop_root / "package.json").write_text(
				json.dumps({"devDependencies": {"@tauri-apps/plugin-shell": "2.0.0"}}),
				encoding="utf-8",
			)

			with self.assertRaisesRegex(ValueError, "plugin-shell"):
				verify_desktop_frontend_dependencies(desktop_root)

	def test_source_scan_rejects_process_api_but_ignores_test_module(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			desktop_root = Path(directory)
			rust_root = desktop_root / "src-tauri" / "src"
			frontend_root = desktop_root / "src"
			rust_root.mkdir(parents=True)
			frontend_root.mkdir()
			(rust_root / "lib.rs").write_text(
				'fn launch() { std::process::Command::new("foch"); }\n',
				encoding="utf-8",
			)

			self.assertEqual(
				source_violations(desktop_root),
				[
					"src-tauri/src/lib.rs:1: process command construction",
					"src-tauri/src/lib.rs:1: standard-library process API",
				],
			)

			(rust_root / "lib.rs").write_text(
				'#[cfg(test)]\nmod tests {\n\tfn probe() { std::process::Command::new("foch"); }\n}\n',
				encoding="utf-8",
			)
			self.assertEqual(source_violations(desktop_root), [])

	def test_source_scan_allows_runtime_child_handle(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			desktop_root = Path(directory)
			rust_root = desktop_root / "src-tauri" / "src"
			rust_root.mkdir(parents=True)
			(rust_root / "plugin_backend.rs").write_text(
				"struct LivePlayer { child: std::process::Child }\n"
				"fn launch(runtime: &Path, user_dir: &Path) {\n"
				"    let child = foch_runtime::runner::runtime::spawn_player(runtime, user_dir, &[]);\n"
				"}\n",
				encoding="utf-8",
			)

			self.assertEqual(source_violations(desktop_root), [])

	def test_source_scan_still_rejects_process_imports_and_commands(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			desktop_root = Path(directory)
			rust_root = desktop_root / "src-tauri" / "src"
			rust_root.mkdir(parents=True)
			for source in (
				"use std::process;",
				"use std::{process};",
				"use std::process as child_process;",
				"use std::process::Command as Process;",
				"use std::process::{Child, Command};",
				"use std::{process::Command};",
				"use std::process::*;",
				'fn launch() { std::process::Command::new("foch"); }',
			):
				with self.subTest(source=source):
					(rust_root / "lib.rs").write_text(source, encoding="utf-8")

					self.assertIn(
						"src-tauri/src/lib.rs:1: standard-library process API",
						source_violations(desktop_root),
					)


class PublishableClosureTests(unittest.TestCase):
	def test_published_crates_are_what_foch_cli_builds_from(self) -> None:
		packages = workspace_packages(
			cargo_dependency(
				"foch-desktop",
				kind="dev",
				path="/workspace/src/apps/foch-desktop/src-tauri",
			)
		)
		# Neither a dev-dependency nor the externally released grammar joins it.
		self.assertEqual(published_crates(packages), PUBLISHED)

	def test_publish_order_puts_a_crate_after_its_dependencies(self) -> None:
		packages = workspace_packages()
		# Every crate comes after the workspace crates it depends on, so
		# crates.io holds a dependency before the crate that needs it.
		self.assertEqual(
			publish_order(packages),
			(
				"foch",
				"foch-plugin-sdk",
				"foch-annotation",
				"foch-lsp",
				"foch-test",
				"foch-runtime",
				"foch-cli",
			),
		)

	def test_published_crates_need_foch_cli(self) -> None:
		packages = [
			package for package in workspace_packages() if package["name"] != "foch-cli"
		]
		with self.assertRaisesRegex(ValueError, "no foch-cli package"):
			published_crates(packages)
		self.assertEqual(
			publishable_closure_problems(packages),
			["the workspace has no foch-cli package"],
		)

	def test_accepts_exact_path_versions_and_unversioned_dev_dependencies(
		self,
	) -> None:
		verify_publishable_closure(
			workspace_packages(
				cargo_dependency(
					"foch", kind="dev", path="/workspace/src/packages/foch"
				)
			)
		)

	def test_rejects_a_path_dependency_without_an_exact_version(self) -> None:
		with self.assertRaisesRegex(
			ValueError, r"requires '\^0.0.1', expected '=0.0.1'"
		):
			verify_publishable_closure(workspace_packages(foch_req="^0.0.1"))

	def test_rejects_a_loose_pin_between_internal_libraries(self) -> None:
		packages = workspace_packages()
		package_named(packages, "foch-runtime")["dependencies"][1]["req"] = "^0.0.1"
		self.assertEqual(
			publishable_closure_problems(packages),
			[
				"foch-runtime -> foch-test (normal): requires '^0.0.1', expected '=0.0.1'"
			],
		)

	def test_rejects_a_dependency_on_a_never_published_package(self) -> None:
		with self.assertRaisesRegex(ValueError, "foch-desktop is never published"):
			verify_publishable_closure(
				workspace_packages(
					cargo_dependency(
						"foch-desktop",
						kind="dev",
						path="/workspace/src/apps/foch-desktop/src-tauri",
					)
				)
			)

	def test_rejects_a_library_foch_cli_builds_from_that_is_never_published(
		self,
	) -> None:
		packages = workspace_packages()
		package_named(packages, "foch-test")["publish"] = []
		# One problem, however many published crates depend on it.
		self.assertEqual(
			publishable_closure_problems(packages),
			["foch-test is published, but its manifest sets publish = false"],
		)

	def test_rejects_an_unpublishable_foch_cli(self) -> None:
		# Nothing depends on the installed crate, so no edge would catch it.
		packages = workspace_packages()
		package_named(packages, "foch-cli")["publish"] = []
		self.assertEqual(
			publishable_closure_problems(packages),
			["foch-cli is published, but its manifest sets publish = false"],
		)

	def test_rejects_an_unexpected_publishable_package(self) -> None:
		packages = workspace_packages()
		package_named(packages, "foch-desktop")["publish"] = None
		with self.assertRaisesRegex(
			ValueError, "foch-desktop is publishable, but foch-cli does not build"
		):
			verify_publishable_closure(packages)


class SchemaLocationTests(unittest.TestCase):
	def schema_package(
		self,
		repo_root: Path,
		schema_dir: str,
		supplement: str
		| None = 'const SUPPLEMENT_DIR: &str = "src/game/eu4/cwt_supplement";\n',
	) -> list[CargoPackage]:
		package_root = repo_root / "src/packages/foch"
		(repo_root / SCHEMA_DIR).mkdir(parents=True)
		(repo_root / SUPPLEMENT_DIR).mkdir(parents=True)
		(package_root / "build.rs").write_text(
			f'// const SCHEMA_DIR: &str = "elsewhere";\nconst SCHEMA_DIR: &str = "{schema_dir}";\n'
			+ (supplement or ""),
			encoding="utf-8",
		)
		package = cargo_package("foch", "src/packages/foch")
		package["manifest_path"] = str(package_root / "Cargo.toml")
		return [package]

	def test_accepts_the_vendored_directory_inside_the_package(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			repo_root = Path(directory)
			packages = self.schema_package(repo_root, "vendor/cwtools-eu4-config")
			verify_schema_in_package(repo_root, packages)

	def test_rejects_a_schema_outside_the_package(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			repo_root = Path(directory)
			(repo_root / "vendor/cwtools-eu4-config").mkdir(parents=True)
			packages = self.schema_package(
				repo_root, "../../../vendor/cwtools-eu4-config"
			)
			with self.assertRaisesRegex(ValueError, "would not carry the schema"):
				verify_schema_in_package(repo_root, packages)

	def test_requires_the_supplementary_rules_foch_dev_hashes(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			repo_root = Path(directory)
			packages = self.schema_package(
				repo_root, "vendor/cwtools-eu4-config", supplement=None
			)
			with self.assertRaisesRegex(ValueError, "as SUPPLEMENT_DIR"):
				verify_schema_in_package(repo_root, packages)
		with tempfile.TemporaryDirectory() as directory:
			repo_root = Path(directory)
			(repo_root / "src/packages/foch/src/rules").mkdir(parents=True)
			packages = self.schema_package(
				repo_root,
				"vendor/cwtools-eu4-config",
				supplement='const SUPPLEMENT_DIR: &str = "src/rules";\n',
			)
			with self.assertRaisesRegex(ValueError, "but foch_dev hashes"):
				verify_schema_in_package(repo_root, packages)


LICENSE: str = "AGPL-3.0-only AND GPL-3.0-only AND MIT"


def write_checklist(repo_root: Path, commands: str) -> None:
	path = repo_root / "docs/RELEASE_CHECKLIST.md"
	path.parent.mkdir(parents=True, exist_ok=True)
	path.write_text(f"# Release runbook\n\n{commands}\n", encoding="utf-8")


DIST_WORKFLOW: str = """name: dist
jobs:
  portable:
    steps:
      - name: Package
        run: uv run python -m foch_dev portable package --out release
      - name: Upload
        uses: actions/upload-artifact@v7
        with:
          name: portable-win32-x64
          path: release/*
"""


def write_workflows(repo_root: Path, download: str) -> None:
	workflows = repo_root / ".github/workflows"
	workflows.mkdir(parents=True, exist_ok=True)
	(workflows / "dist.yml").write_text(DIST_WORKFLOW, encoding="utf-8")
	(workflows / "release.yml").write_text(
		f"""name: release
jobs:
  github-release:
    steps:
      - name: Download
        uses: actions/download-artifact@v8
        with:
          name: {download}
          path: dist
""",
		encoding="utf-8",
	)


class ReleaseChecklistTests(unittest.TestCase):
	def test_accepts_a_checklist_that_names_every_published_crate(self) -> None:
		packages = workspace_packages()
		with tempfile.TemporaryDirectory() as directory:
			repo_root = Path(directory)
			write_checklist(repo_root, " ".join(f"-p {name}" for name in PUBLISHED))
			self.assertEqual(release_checklist_problems(repo_root, packages), [])

	def test_reports_a_crate_that_left_the_checklist(self) -> None:
		packages = workspace_packages()
		with tempfile.TemporaryDirectory() as directory:
			repo_root = Path(directory)
			write_checklist(
				repo_root,
				" ".join(f"-p {name}" for name in PUBLISHED if name != "foch"),
			)
			problems = release_checklist_problems(repo_root, packages)
		self.assertEqual(
			problems,
			["docs/RELEASE_CHECKLIST.md does not name the published crate foch"],
		)

	def test_reports_a_crate_the_release_does_not_publish(self) -> None:
		packages = workspace_packages()
		with tempfile.TemporaryDirectory() as directory:
			repo_root = Path(directory)
			write_checklist(
				repo_root,
				" ".join(f"-p {name}" for name in PUBLISHED) + " -p foch-desktop",
			)
			problems = release_checklist_problems(repo_root, packages)
		self.assertEqual(
			problems,
			[
				"docs/RELEASE_CHECKLIST.md names foch-desktop, "
				"which the release does not publish"
			],
		)

	def test_reports_a_missing_checklist(self) -> None:
		packages = workspace_packages()
		with tempfile.TemporaryDirectory() as directory:
			problems = release_checklist_problems(Path(directory), packages)
		self.assertEqual(problems, ["docs/RELEASE_CHECKLIST.md is missing"])


class WorkflowContractTests(unittest.TestCase):
	def test_release_jobs_initialize_every_public_workspace_input(self) -> None:
		root = Path(__file__).resolve().parents[4]
		jobs = workflow_jobs(root / ".github/workflows/release.yml")
		for name in (
			"preflight",
			"package-vsix",
			"build-source-archive",
			"publish-crates",
		):
			with self.subTest(job=name):
				commands = [
					str(step.get("run", "")) for step in workflow_steps(jobs[name])
				]
				update = next(
					command for command in commands if "git submodule update" in command
				)
				for path in (
					"src/packages/tree-sitter-paradox",
					SCHEMA_DIR.as_posix(),
					"plugins/eu4-dynamic-trade-blackhole",
				):
					self.assertIn(path, update.split())

	def test_release_submits_all_missing_crates_in_one_cargo_plan(self) -> None:
		root = Path(__file__).resolve().parents[4]
		jobs = workflow_jobs(root / ".github/workflows/release.yml")
		commands = [
			str(step.get("run", "")) for step in workflow_steps(jobs["publish-crates"])
		]
		upload = next(command for command in commands if "cargo publish " in command)
		self.assertIn('packages+=(-p "$crate")', upload)
		self.assertIn('cargo publish --locked --allow-dirty "${packages[@]}"', upload)

	def test_accepts_workflows_that_publish_the_portable_package(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			repo_root = Path(directory)
			write_workflows(repo_root, "portable-win32-x64")
			self.assertEqual(workflow_problems(repo_root), [])

	def test_reports_a_release_workflow_that_drops_the_package(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			repo_root = Path(directory)
			write_workflows(repo_root, "cli-win32-x64")
			problems = workflow_problems(repo_root)
		self.assertEqual(
			problems,
			[
				".github/workflows/release.yml does not download the "
				"portable-win32-x64 artifact"
			],
		)

	def test_reports_a_dist_workflow_that_builds_no_package(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			repo_root = Path(directory)
			write_workflows(repo_root, "portable-win32-x64")
			(repo_root / ".github/workflows/dist.yml").write_text(
				"name: dist\njobs:\n  portable:\n    steps: []\n", encoding="utf-8"
			)
			problems = workflow_problems(repo_root)
		self.assertEqual(
			problems, [".github/workflows/dist.yml does not upload a portable package"]
		)


def write_distribution_files(
	repo_root: Path, *, name: str = "foch", ty_python: str = "3.11"
) -> None:
	files: dict[str, str] = {
		"pyproject.toml": f'[project]\nname = "{name}"\nlicense = "{LICENSE}"\n'
		f'[tool.ty.environment]\npython-version = "{ty_python}"\n',
		"Cargo.toml": '[workspace.package]\nrepository = "https://github.com/Acture/foch"\n',
		"src/packages/foch/Cargo.toml": f'[package]\nlicense = "{LICENSE}"\n',
		"src/tools/foch-dev/pyproject.toml": '[project]\nrequires-python = ">=3.11"\n',
	}
	for relative, text in files.items():
		path = repo_root / relative
		path.parent.mkdir(parents=True, exist_ok=True)
		path.write_text(text, encoding="utf-8")


class DistributionMetadataTests(unittest.TestCase):
	def test_accepts_one_identity_across_channels(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			write_distribution_files(Path(directory))
			self.assertEqual(distribution_problems(Path(directory)), [])

	def test_reports_every_drifted_spelling(self) -> None:
		with tempfile.TemporaryDirectory() as directory:
			write_distribution_files(Path(directory), name="foch-cli", ty_python="3.8")
			problems = distribution_problems(Path(directory))
		self.assertEqual(len(problems), 2)
		self.assertIn("[project] name is 'foch-cli', expected 'foch'", problems[0])
		self.assertIn("python-version is '3.8', expected '3.11'", problems[1])


if __name__ == "__main__":
	unittest.main()
