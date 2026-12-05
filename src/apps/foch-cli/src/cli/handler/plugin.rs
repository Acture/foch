//! `foch plugin`: install plugins, choose them per playset, and plan a launch.
//!
//! The CLI drives the shared management module in `foch::plugin`; the desktop
//! application uses the same module. Launch stages a frozen plan into an
//! isolated game layer; only the in-game host loads DLLs.

use super::HandlerResult;
use crate::cli::arg::{
	CheckOutputFormat, PluginArgs, PluginCommand, PluginImportArgs, PluginInstallArgs,
	PluginLaunchArgs, PluginListArgs, PluginPlanArgs, PluginStatusArgs, PluginToggleArgs,
	PluginTransport,
};
use foch::game::eu4::Eu4;
use foch::game::eu4::base::snapshot::{data_root, detect_game_version, resolve_game_root};
use foch::input::Config;
use foch::plugin::manifest::Manifest;
use foch::plugin::{self, GameIdentity, Selections, planner, store};
use semver::Version;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub fn handle_plugin(args: &PluginArgs, config: Config) -> HandlerResult {
	match &args.command {
		PluginCommand::List(list) => list_plugins(list, &config),
		PluginCommand::Import(import) => import_plugin(import, &config),
		PluginCommand::Install(install) => install_plugins(install, &config),
		PluginCommand::Enable(toggle) => set_enabled(toggle, true),
		PluginCommand::Disable(toggle) => set_enabled(toggle, false),
		PluginCommand::Plan(plan) => plan_launch(plan, &config),
		PluginCommand::Launch(launch) => {
			let report = launch_plugins(launch, &config)?;
			match launch.plan.format {
				CheckOutputFormat::Json => print_json(&report.record)?,
				CheckOutputFormat::Text => {
					for line in &report.lines {
						println!("{line}");
					}
				}
			}
			Ok(0)
		}
		PluginCommand::Status(status) => show_status(status),
	}
}

/// The store catalog, including Foch's built-in adapter manifests as available
/// versions so they can be selected without a separate import step.
fn catalog_with_builtins(
	store_root: &Path,
) -> (BTreeMap<String, BTreeMap<Version, Manifest>>, Vec<String>) {
	store::catalog_with_defaults(store_root, plugin::builtin::adapters())
}

fn load_selections() -> Result<(PathBuf, Selections), Box<dyn std::error::Error>> {
	let path = plugin::paths::selections_path()?;
	let selections = Selections::load(&path)?;
	Ok((path, selections))
}

fn list_plugins(args: &PluginListArgs, _config: &Config) -> HandlerResult {
	let store_root = plugin::paths::checked_store_root(&data_root())?;
	let (catalog, problems) = catalog_with_builtins(&store_root);
	let (_, selections) = load_selections()?;
	let chosen = selections.for_playset(&args.playset);

	match args.format {
		CheckOutputFormat::Json => {
			let plugins: Vec<_> = catalog
				.iter()
				.map(|(id, versions)| {
					let choice = chosen.plugins.get(id);
					json!({
						"id": id,
						"versions": versions.keys().map(|v| v.to_string()).collect::<Vec<_>>(),
						"selected": choice.map(|c| json!({
							"version": c.version.to_string(),
							"enabled": c.enabled,
						})),
					})
				})
				.collect();
			print_json(
				&json!({ "playset": args.playset, "plugins": plugins, "problems": problems }),
			)?;
		}
		CheckOutputFormat::Text => {
			if catalog.is_empty() {
				println!("No plugins installed.");
			}
			for (id, versions) in &catalog {
				let versions: Vec<String> = versions.keys().map(|v| v.to_string()).collect();
				let mark = match chosen.plugins.get(id) {
					Some(choice) if choice.enabled => format!(" [enabled {}]", choice.version),
					Some(choice) => format!(" [disabled {}]", choice.version),
					None => String::new(),
				};
				println!("{id}  ({}){mark}", versions.join(", "));
			}
			for problem in &problems {
				eprintln!("warning: {problem}");
			}
		}
	}
	Ok(0)
}

fn import_plugin(args: &PluginImportArgs, config: &Config) -> HandlerResult {
	if !args.path.is_dir() {
		return Err(format!(
			"{} is not a directory; extract the plugin package first",
			args.path.display()
		)
		.into());
	}
	let entries = read_package_dir(&args.path)?;
	let candidate = match &args.adapter {
		Some(id) => store::adapt(
			plugin::builtin::adapter(id).ok_or_else(|| format!("unknown built-in adapter {id}"))?,
			entries,
		),
		None => plugin::validate(entries),
	};
	let validated = match candidate {
		Ok(package) => package,
		Err(problems) => {
			let mut message = String::from("package failed validation:");
			for problem in problems {
				message.push_str(&format!("\n  - {problem}"));
			}
			return Err(message.into());
		}
	};
	let data_root = data_root();
	let destination = store::version_dir(&data_root.join("plugins/store"), &validated);
	let game_root = resolve_game_root(config, &Eu4);
	for source in std::iter::once(args.path.as_path()).chain(game_root.as_deref()) {
		plugin::deployment::ensure_outside_game(source, &data_root)?;
		plugin::deployment::ensure_outside_game(source, &destination)?;
	}
	let store_root = plugin::paths::prepare_store_root(&data_root)?;
	match plugin::install(&store_root, &validated)? {
		plugin::Installed::New(path) => {
			println!(
				"Imported {} {} into {}",
				validated.manifest.plugin.id,
				validated.manifest.plugin.version,
				path.display()
			);
		}
		plugin::Installed::AlreadyPresent(path) => {
			println!(
				"{} {} is already in the store ({})",
				validated.manifest.plugin.id,
				validated.manifest.plugin.version,
				path.display()
			);
		}
	}
	Ok(0)
}

/// Read a package directory into the store's archive-entry list, with paths
/// relative to the directory root and normalized to forward slashes.
fn read_package_dir(root: &Path) -> std::io::Result<Vec<store::ArchiveEntry>> {
	let mut entries = Vec::new();
	for entry in walkdir::WalkDir::new(root).follow_links(false) {
		let entry = entry?;
		let metadata = std::fs::symlink_metadata(entry.path())?;
		let linked = metadata.file_type().is_symlink();
		#[cfg(windows)]
		let linked = {
			use std::os::windows::fs::MetadataExt;
			linked || metadata.file_attributes() & 0x400 != 0
		};
		if linked {
			return Err(std::io::Error::new(
				std::io::ErrorKind::InvalidInput,
				format!(
					"linked package entry is unsupported: {}",
					entry.path().display()
				),
			));
		}
		if !entry.file_type().is_file() {
			continue;
		}
		let relative = entry
			.path()
			.strip_prefix(root)
			.map_err(std::io::Error::other)?;
		let path = relative.to_string_lossy().replace('\\', "/");
		entries.push(store::ArchiveEntry {
			path,
			data: store::read_package_file(entry.path())?,
		});
	}
	Ok(entries)
}

fn install_plugins(args: &PluginInstallArgs, config: &Config) -> HandlerResult {
	if args.all && args.sha256.is_some() {
		return Err("--sha256 applies to one downloaded archive, not --all".into());
	}
	let saved = saved_transport_config();
	let transport_overridden =
		args.transport.is_some() || env_nonempty("FOCH_PLUGIN_TRANSPORT").is_some();
	let mirror_overridden = args.mirror.iter().any(|value| !value.trim().is_empty())
		|| env_nonempty("FOCH_PLUGIN_MIRROR").is_some();
	let transport = if transport_overridden {
		plugin::select_transport(
			args.transport.map(transport_name).as_deref(),
			env_nonempty("FOCH_PLUGIN_TRANSPORT").as_deref(),
		)?
	} else {
		saved.transport
	};
	let mirror = if mirror_overridden {
		plugin::select_mirror(&args.mirror, env_nonempty("FOCH_PLUGIN_MIRROR").as_deref())?
	} else {
		saved.mirror
	};
	let options = plugin::FetchOptions {
		transport,
		mirror,
		sha256: args.sha256.clone(),
		region: None,
		asset_origin: None,
	};
	let data_root = data_root();
	let game_root = resolve_game_root(config, &Eu4);
	match (args.spec.as_deref(), args.all) {
		(Some(spec), false) => emit(install_one_spec(spec, config, options)?),
		(None, true) => {
			let mut lines = Vec::new();
			for release in plugin::github::releases() {
				lines.extend(install_release(
					release,
					&data_root,
					game_root.as_deref(),
					&options,
				)?);
			}
			emit(lines)
		}
		(Some(_), true) => Err("pass a plugin spec or --all, not both".into()),
		(None, false) => Err("pass a plugin spec or --all".into()),
	}
}

fn emit(lines: Vec<String>) -> HandlerResult {
	for line in lines {
		println!("{line}");
	}
	Ok(0)
}

/// Install one plugin spec and return the same lines the CLI prints.
pub(crate) fn install_one_spec(
	spec: &str,
	config: &Config,
	options: plugin::FetchOptions,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
	let data_root = data_root();
	let game_root = resolve_game_root(config, &Eu4);
	if let Ok(release) = plugin::github::resolve(spec) {
		install_release(release, &data_root, game_root.as_deref(), &options)
	} else {
		let (repo, reference) = plugin::github::split_install_spec(spec)?;
		let dynamic = plugin::github::resolve_dynamic_with_transport(
			&repo,
			reference.as_deref(),
			options.transport,
			&plugin::ApiQuery::default(),
		)?;
		install_dynamic_release(&dynamic, &data_root, game_root.as_deref(), &options)
	}
}

fn install_release(
	release: &plugin::github::Release,
	data_root: &Path,
	game_root: Option<&Path>,
	options: &plugin::FetchOptions,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
	let mut options = options.clone();
	if options.sha256.is_none() {
		options.sha256.clone_from(&release.sha256);
	}
	install_from(
		&release.repo,
		&release.tag,
		&release.asset,
		data_root,
		game_root,
		&options,
		|bytes| plugin::github::package_from_zip(bytes, release),
	)
}

fn install_dynamic_release(
	release: &plugin::github::DynamicRelease,
	data_root: &Path,
	game_root: Option<&Path>,
	options: &plugin::FetchOptions,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
	install_from(
		&release.repo,
		&release.tag,
		&release.asset,
		data_root,
		game_root,
		options,
		plugin::github::package_from_own_zip,
	)
}

fn install_from(
	repo: &str,
	tag: &str,
	asset_name: &str,
	data_root: &Path,
	game_root: Option<&Path>,
	options: &plugin::FetchOptions,
	package: impl FnOnce(&[u8]) -> Result<plugin::store::ValidatedPackage, plugin::github::GithubError>,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
	let mut lines = Vec::new();
	let fetched = plugin::fetch_release_asset(repo, tag, asset_name, options)?;
	lines.push(format!(
		"Downloaded {asset_name} from {repo}@{tag} {}",
		fetched.via
	));
	let validated = package(&fetched.bytes)?;
	let destination = store::version_dir(&data_root.join("plugins/store"), &validated);
	if let Some(game_root) = game_root {
		plugin::deployment::ensure_outside_game(game_root, data_root)?;
		plugin::deployment::ensure_outside_game(game_root, &destination)?;
	}
	let store_root = plugin::paths::prepare_store_root(data_root)?;
	let id = &validated.manifest.plugin.id;
	let version = &validated.manifest.plugin.version;
	match plugin::install(&store_root, &validated)? {
		plugin::Installed::New(path) => {
			lines.push(format!(
				"Installed {id} {version} from {repo}@{tag} into {}",
				path.display()
			));
		}
		plugin::Installed::AlreadyPresent(path) => {
			lines.push(format!(
				"{id} {version} from {repo}@{tag} is already in the store ({})",
				path.display()
			));
		}
	}
	for conflict in &validated.manifest.conflicts {
		lines.push(format!(
			"Conflicts with {} ({})",
			conflict.id,
			conflict.reason.as_deref().unwrap_or("overlapping hooks")
		));
	}
	lines.push(format!(
		"Enable it with: foch plugin enable {id} --playset default --version {version}"
	));
	Ok(lines)
}

/// Saved UI settings fill in when the command line and the environment are
/// both silent. A missing settings file keeps the historical `auto` default.
fn saved_transport_config() -> plugin::TransportConfig {
	let Ok(path) = plugin::preferences_path() else {
		return plugin::TransportConfig::default();
	};
	match plugin::UserPreferences::load(&path) {
		Ok(preferences) => preferences.to_transport_config(),
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
			plugin::TransportConfig::default()
		}
		Err(_) => plugin::TransportConfig::default(),
	}
}

fn transport_name(transport: PluginTransport) -> String {
	match transport {
		PluginTransport::Auto => "auto".to_string(),
		PluginTransport::Http => "http".to_string(),
		PluginTransport::Gh => "gh".to_string(),
	}
}

fn env_nonempty(key: &str) -> Option<String> {
	std::env::var(key)
		.ok()
		.map(|value| value.trim().to_string())
		.filter(|value| !value.is_empty())
}

/// Split a `plugin[@tag-or-hash]` reference: `Acture/x@v0.1.0` pins the
/// version the tag names, `Acture/x@18304ae4` the installed version
/// whose content hash matches. A bare `--version` argument may carry
/// the same `@`-less forms.
fn resolve_requested(
	id: &str,
	version: Option<&str>,
	catalog: &BTreeMap<String, BTreeMap<Version, plugin::Manifest>>,
	store_root: &std::path::Path,
) -> Result<(String, Option<Version>), Box<dyn std::error::Error>> {
	let (id, mut reference) = match id.rsplit_once('@') {
		// Ids cannot contain '@', so any split belongs to the reference.
		Some((id, reference)) => (id.to_string(), Some(reference.to_string())),
		None => (id.to_string(), None),
	};
	if let Some(version) = version
		&& reference.is_none()
	{
		reference = Some(version.to_string());
	}
	let mut requested = None;
	if reference.as_deref().is_some_and(|r| r != "latest")
		&& let Some(reference) = reference
	{
		let versions = catalog
			.get(&id)
			.ok_or_else(|| std::io::Error::other(format!("no plugin with id {id} is installed")))?;
		let tag = reference.strip_prefix('v').unwrap_or(&reference);
		if let Ok(version) = Version::parse(tag) {
			requested = Some(version);
		} else if reference.len() >= 7 && reference.bytes().all(|b| b.is_ascii_hexdigit()) {
			// A content-hash reference: the store's version directories
			// carry `<version>+<hash>` names, and the pin is the plain
			// manifest version the matching directory installs.
			let plugin_dir = store_root.join(&id);
			let mut matched = None;
			for entry in std::fs::read_dir(&plugin_dir)
				.map_err(|_| std::io::Error::other(format!("no plugin with id {id} is installed")))?
				.flatten()
			{
				let name = entry.file_name().to_string_lossy().into_owned();
				let Some((plain, hash)) = name.split_once('+') else {
					continue;
				};
				if hash.starts_with(&reference)
					&& let Ok(version) = Version::parse(plain)
					&& versions.contains_key(&version)
					&& matched.replace(version).is_some()
				{
					return Err(std::io::Error::other(format!(
						"hash {reference} matches several installed versions of {id}"
					))
					.into());
				}
			}
			requested = Some(matched.ok_or_else(|| {
				std::io::Error::other(format!(
					"no installed version of {id} matches hash {reference}"
				))
			})?);
		} else {
			return Err(std::io::Error::other(format!(
				"reference {reference:?} is neither a version tag nor a hash"
			))
			.into());
		}
	}
	Ok((id, requested))
}

fn set_enabled(args: &PluginToggleArgs, enabled: bool) -> HandlerResult {
	let store_root = plugin::paths::checked_store_root(&data_root())?;
	let (catalog, _) = catalog_with_builtins(&store_root);

	let path = plugin::paths::selections_path()?;
	let (id, requested) =
		resolve_requested(&args.id, args.version.as_deref(), &catalog, &store_root)?;
	let args = PluginToggleArgs {
		id,
		version: None,
		playset: args.playset.clone(),
	};
	let args = &args;
	let version = Selections::update(&path, |selections| {
		let mut chosen = selections.for_playset(&args.playset);
		// Disabling an existing choice must remain possible after its installed
		// version becomes missing or ambiguous. Preserve its pin and config.
		if !enabled
			&& requested.is_none()
			&& let Some(choice) = chosen.plugins.get_mut(&args.id)
		{
			choice.enabled = false;
			let version = choice.version.clone();
			selections.set_playset(&args.playset, chosen);
			return Ok(version);
		}
		let versions = catalog.get(&args.id).ok_or_else(|| {
			std::io::Error::other(format!("no plugin with id {} is installed", args.id))
		})?;
		let version = match &requested {
			Some(version) => version.clone(),
			None => match chosen.plugins.get(&args.id) {
				// Keep the already-pinned version when only toggling state.
				Some(choice) if versions.contains_key(&choice.version) => choice.version.clone(),
				// Otherwise pin the highest installed version.
				_ => versions.keys().next_back().cloned().ok_or_else(|| {
					std::io::Error::other(format!("no installed version of {} to pin", args.id))
				})?,
			},
		};
		if !versions.contains_key(&version) {
			return Err(std::io::Error::other(format!(
				"{} {version} is not installed",
				args.id
			)));
		}

		let entry =
			chosen
				.plugins
				.entry(args.id.clone())
				.or_insert_with(|| plugin::selection::Choice {
					version: version.clone(),
					enabled,
					config: BTreeMap::new(),
				});
		entry.version = version.clone();
		entry.enabled = enabled;

		selections.set_playset(&args.playset, chosen);
		Ok(version)
	})?;
	println!(
		"{} {} {version} for playset '{}'",
		if enabled { "Enabled" } else { "Disabled" },
		args.id,
		args.playset
	);
	Ok(0)
}

fn plan_launch(args: &PluginPlanArgs, config: &Config) -> HandlerResult {
	let game_root = args
		.game_path
		.clone()
		.or_else(|| resolve_game_root(config, &Eu4))
		.ok_or("could not locate the EU4 install; pass --game-path")?;
	let raw_version = detect_game_version(&game_root)
		.ok_or("could not detect the EU4 version from the install")?;
	let version = planner::parse_game_version(&raw_version)
		.ok_or_else(|| format!("could not parse game version '{raw_version}'"))?;
	let game = GameIdentity {
		game: "eu4".into(),
		version,
		platform: planner::WINDOWS_X64.into(),
	};

	let store_root = plugin::paths::checked_store_root(&data_root())?;
	let (catalog, _) = catalog_with_builtins(&store_root);
	let (_, selections) = load_selections()?;
	let chosen = selections.for_playset(&args.playset);
	let selections = chosen.to_selections();
	let host_abi = foch_runtime::plan::SUPPORTED_ABI_MAJORS;
	let resolution = match plugin::deployment::resolve(&game, host_abi, &store_root, &selections) {
		Ok(deployment) => deployment.resolution().clone(),
		Err(reason) => {
			let mut resolution = plugin::plan(&game, host_abi, &catalog, &selections);
			resolution.errors.push(planner::Diagnostic::Incompatible {
				id: "deployment".into(),
				reason,
			});
			resolution
		}
	};

	match args.format {
		CheckOutputFormat::Json => {
			print_json(&json!({
				"playset": args.playset,
				"game_version": game.version.to_string(),
				"launchable": resolution.is_launchable(),
				"order": resolution.order.iter().map(|r| json!({
					"id": r.id,
					"version": r.version.to_string(),
					"phase": format!("{:?}", r.phase).to_lowercase(),
				})).collect::<Vec<_>>(),
				"errors": resolution.errors.iter().map(|e| format!("{e:?}")).collect::<Vec<_>>(),
				"warnings": resolution.warnings.iter().map(|w| format!("{w:?}")).collect::<Vec<_>>(),
			}))?;
		}
		CheckOutputFormat::Text => {
			println!(
				"Playset '{}' on EU4 {}: {}",
				args.playset,
				game.version,
				if resolution.is_launchable() {
					"launchable"
				} else {
					"not launchable"
				}
			);
			if !resolution.order.is_empty() {
				println!("Load order:");
				for (index, resolved) in resolution.order.iter().enumerate() {
					println!(
						"  {}. {} {} ({:?})",
						index + 1,
						resolved.id,
						resolved.version,
						resolved.phase
					);
				}
			}
			for error in &resolution.errors {
				println!("error: {error:?}");
			}
			for warning in &resolution.warnings {
				println!("warning: {warning:?}");
			}
		}
	}
	Ok(if resolution.is_launchable() { 0 } else { 1 })
}

pub(crate) struct LaunchReport {
	pub directory: PathBuf,
	pub lines: Vec<String>,
	pub record: serde_json::Value,
	pub plugin_count: usize,
	pub version_dll: bool,
}

fn print_json(value: &serde_json::Value) -> Result<(), Box<dyn std::error::Error>> {
	println!("{}", serde_json::to_string_pretty(value)?);
	Ok(())
}

pub(crate) fn launch_plugins(
	args: &PluginLaunchArgs,
	config: &Config,
) -> Result<LaunchReport, Box<dyn std::error::Error>> {
	if !cfg!(all(windows, target_arch = "x86_64")) {
		return Err("plugin launch requires Windows x64".into());
	}
	let game_root = foch_runtime::runner::locate_game(config, args.plan.game_path.as_deref())?;
	let raw_version = detect_game_version(&game_root).ok_or("could not detect the EU4 version")?;
	let game = GameIdentity {
		game: "eu4".into(),
		version: planner::parse_game_version(&raw_version).ok_or("invalid EU4 version")?,
		platform: planner::WINDOWS_X64.into(),
	};
	let (_, selections) = load_selections()?;
	let selected = selections.for_playset(&args.plan.playset).to_selections();
	let store_root = plugin::paths::checked_store_root(&data_root())?;
	let deployment = plugin::deployment::resolve(
		&game,
		foch_runtime::plan::SUPPORTED_ABI_MAJORS,
		&store_root,
		&selected,
	)?;
	let executable = std::env::current_exe()?;
	let host = foch_runtime::host::resolve(
		executable
			.parent()
			.ok_or("foch executable has no parent directory")?,
		args.host_dll.as_deref(),
	)?;
	let host_bytes = foch_runtime::host::read(&host)?;
	let runtime_base = args
		.runtime_base
		.clone()
		.unwrap_or(std::env::temp_dir().join("foch-rt"));
	let run_id = format!(
		"p{:x}",
		std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)?
			.as_nanos()
	);
	let mut layer =
		foch_runtime::runner::runtime::RuntimeLayer::prepare(&game_root, &runtime_base, &run_id)?;
	let directory = layer.directory.clone();
	write_host_dll(&directory, &host_bytes)?;
	let data_root = foch::game::eu4::base::snapshot::data_root();
	foch_runtime::runner::runtime::ensure_outside_game(&game_root, &data_root)?;
	let prepared = deployment.stage(&directory, &data_root, &run_id, &game_root)?;
	if let Some(cache) =
		deployment.prepare_font_cache(&data_root, &layer.fonts_sha256, &game_root)?
	{
		layer.redirect_unicode_cache(&cache)?;
	}
	let user_dir = args
		.user_dir
		.clone()
		.or_else(|| {
			dirs::document_dir().map(|path| path.join("Paradox Interactive/Europa Universalis IV"))
		})
		.ok_or("could not locate the EU4 user directory; pass --user-dir")?;
	foch_runtime::runner::runtime::ensure_outside_game(&game_root, &user_dir)?;
	std::fs::create_dir_all(&user_dir)?;
	let user_dir = PathBuf::from(plugin::deployment::path_text(&user_dir.canonicalize()?)?);
	plugin::store::replace_package_file(
		&directory.join("userdir.txt"),
		user_dir.to_string_lossy().as_bytes(),
	)?;
	let plugin_count = prepared.artifacts.len();
	let version_dll = directory.join("VERSION.dll").is_file();
	let mut record = json!({
		"format":1, "run_id":run_id, "playset":args.plan.playset, "runtime":directory,
		"user_dir":user_dir, "game_version":raw_version,
		"game_exe_sha256":plugin::deployment::hash(&plugin::store::read_package_file(&directory.join("eu4.exe"))?),
		"host_sha256":plugin::deployment::hash(&host_bytes), "plan_sha256":prepared.plan_sha256,
		"artifacts":prepared.artifacts, "excluded":layer.excluded,
		"events":prepared.plan.events, "pid":null, "prepared_only":args.prepare_only,
	});
	plugin::store::create_package_file(
		&directory.join("foch-host/run.json"),
		&serde_json::to_vec_pretty(&record)?,
	)?;
	let child = layer.retain_after(|directory| {
		if args.prepare_only {
			return Ok(None);
		}
		let mut child =
			foch_runtime::runner::runtime::spawn_player(directory, &user_dir, &args.game_args)?;
		record["pid"] = child.id().into();
		let recorded = serde_json::to_vec_pretty(&record)
			.map_err(std::io::Error::other)
			.and_then(|bytes| {
				plugin::store::replace_package_file(&directory.join("foch-host/run.json"), &bytes)
			});
		if let Err(error) = recorded {
			let _ = child.kill();
			let _ = child.wait();
			return Err(error);
		}
		Ok(Some(child))
	})?;
	let mut lines = vec![format!(
		"{}: {}",
		if args.prepare_only {
			"Prepared runtime"
		} else {
			"Started EU4"
		},
		directory.display()
	)];
	if let Some(child) = &child {
		lines.push(format!("PID: {}", child.id()));
	}
	lines.push(format!(
		"Read states: foch plugin status --run-dir \"{}\"",
		directory.display()
	));
	if version_dll {
		lines.push(format!("VERSION.dll staged; {plugin_count} plugins"));
	}
	Ok(LaunchReport {
		directory,
		lines,
		record,
		plugin_count,
		version_dll,
	})
}

/// Create the proxy host exclusively and write through the new handle.
fn write_host_dll(directory: &Path, bytes: &[u8]) -> std::io::Result<()> {
	plugin::store::create_package_file(&directory.join("VERSION.dll"), bytes)
}

fn show_status(args: &PluginStatusArgs) -> HandlerResult {
	let host_abi = foch_runtime::plan::SUPPORTED_ABI_MAJORS;
	let plan = plugin::deployment::read_plan(&args.run_dir, host_abi)?;
	let states = plugin::deployment::states(&plan, &args.run_dir, host_abi)?;
	match args.format {
		CheckOutputFormat::Json => print_json(&json!({"run_id":plan.run_id,"plugins":states}))?,
		CheckOutputFormat::Text => {
			for (id, state) in states {
				println!(
					"{id}: {}{}",
					state["state"].as_str().unwrap_or("unknown"),
					state["reason"]
						.as_str()
						.map(|reason| format!(" ({reason})"))
						.unwrap_or_default()
				);
			}
		}
	}
	Ok(0)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn host_staging_refuses_existing_entries_and_preserves_external_targets() {
		let scratch = tempfile::tempdir().unwrap();
		let game = scratch.path().join("game");
		std::fs::create_dir(&game).unwrap();
		let external = scratch.path().join("external.dll");
		std::fs::write(&external, b"external bytes").unwrap();
		let layer = foch_runtime::runner::runtime::RuntimeLayer::prepare(
			&game,
			&scratch.path().join("runtimes"),
			"host-staging",
		)
		.unwrap();
		let runtime = layer.directory.clone();
		let host = runtime.join("VERSION.dll");
		std::fs::hard_link(&external, &host).unwrap();
		assert_eq!(
			write_host_dll(&runtime, b"host bytes").unwrap_err().kind(),
			std::io::ErrorKind::AlreadyExists
		);
		assert_eq!(std::fs::read(&external).unwrap(), b"external bytes");
		std::fs::remove_file(&host).unwrap();
		std::fs::write(&host, b"existing bytes").unwrap();
		assert_eq!(
			write_host_dll(&runtime, b"host bytes").unwrap_err().kind(),
			std::io::ErrorKind::AlreadyExists
		);
		assert_eq!(std::fs::read(&host).unwrap(), b"existing bytes");
		std::fs::remove_file(&host).unwrap();
		write_host_dll(&runtime, b"host bytes").unwrap();
		assert_eq!(std::fs::read(&host).unwrap(), b"host bytes");
		drop(layer);
		assert!(!runtime.exists());
		assert_eq!(std::fs::read(&external).unwrap(), b"external bytes");
		assert_eq!(std::fs::read_dir(&game).unwrap().count(), 0);
	}

	#[test]
	fn package_links_are_rejected_instead_of_losing_optional_resources() {
		let scratch = tempfile::tempdir().unwrap();
		let package = scratch.path().join("package");
		std::fs::create_dir_all(package.join("fonts")).unwrap();
		std::fs::write(package.join("fonts/optional.ttf"), "font bytes").unwrap();
		assert_eq!(
			read_package_dir(&package).unwrap()[0].path,
			"fonts/optional.ttf"
		);
		// Preparing this empty fixture creates an ordinary directory link
		// (a native junction on Windows) without launching any executable.
		let layer = foch_runtime::runner::runtime::RuntimeLayer::prepare(
			&package,
			&scratch.path().join("runtimes"),
			"linked-package",
		)
		.unwrap();
		let error = read_package_dir(&layer.directory).unwrap_err();
		assert!(error.to_string().contains("linked package entry"));
		assert_eq!(
			std::fs::read(package.join("fonts/optional.ttf")).unwrap(),
			b"font bytes"
		);
	}
}
