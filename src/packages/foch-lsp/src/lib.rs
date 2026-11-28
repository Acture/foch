mod manifest;

use foch::game::eu4::analysis::{AnalyzeOptions, analyze_visibility};
use foch::game::eu4::base::builtin::{alias_keywords, contextual_keywords, reserved_keywords};
use foch::game::eu4::editor::schema::{
	EditorPosition, EditorRange, EditorSchema, SchemaCompletion, SchemaCompletionKind,
	SchemaDiagnostic as EditorSchemaDiagnostic, SchemaDocument, SchemaHover, SchemaLoadStatus,
	SchemaWorkspace,
};
use foch::game::eu4::editor::workspace::{WorkspaceFiles, WorkspaceSession};
use foch::game::eu4::editor::{
	hover::document_hover as eu4_document_hover,
	position::{byte_offset, position_at},
};
use foch::game::eu4::script::localisation::{
	localisation_definitions_in_files, walk_localisation_files,
};
use foch::game::eu4::script::parser::{
	AstFile, AstStatement, AstValue, ScalarValue, ScriptSyntax, parse_clausewitz_statements,
};
use foch::game::eu4::script::{
	ParsedScriptFile, build_semantic_index, parse_script_file, resolve_symbol_reference_targets,
};
use foch::game::eu4::{schema_effect_names, schema_trigger_names};
use foch::input::{
	Config, InputRequest, InputSource, InputTargetRole, load_or_init_config, resolve_input_targets,
};
use foch::model::{
	AnalysisMode, DocumentFamily, DocumentRecord, Finding, GamePath, GamePathBuf, GamePathError,
	LocalisationDefinition, SemanticIndex, Severity, SymbolDefinition,
	SymbolKind as FochSymbolKind,
};
use foch_annotation::builtin::REGISTRY as ANNOTATIONS;
use foch_annotation::source::RelPath;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tower_lsp::jsonrpc::{self, Result};
use tower_lsp::lsp_types::{
	CodeAction, CodeActionKind, CodeActionOptions, CodeActionOrCommand, CodeActionParams,
	CodeActionProviderCapability, CodeActionResponse, Command, CompletionItem, CompletionItemKind,
	CompletionOptions, CompletionParams, CompletionResponse, Diagnostic, DiagnosticSeverity,
	DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
	DidSaveTextDocumentParams, DocumentSymbolParams, DocumentSymbolResponse, GotoDefinitionParams,
	GotoDefinitionResponse, Hover, HoverContents, HoverParams, InitializeParams, InitializeResult,
	InitializedParams, Location, MarkupContent, MarkupKind, MessageType, NumberOrString, OneOf,
	Position, PrepareRenameResponse, Range, ReferenceParams, RenameOptions, RenameParams,
	ServerCapabilities, SymbolInformation, SymbolKind as LspSymbolKind,
	TextDocumentContentChangeEvent, TextDocumentPositionParams, TextDocumentSyncCapability,
	TextDocumentSyncKind, TextEdit as LspTextEdit, Url, WorkspaceEdit,
};
use tower_lsp::{Client, LanguageServer, LspService, Server};
use walkdir::WalkDir;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum CandidateSource {
	Keyword,
	Literal,
	Schema,
	Builtin,
	Workspace,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CompletionContext {
	Default,
	FlagValue,
}

#[derive(Clone, Debug)]
struct CompletionCandidate {
	label: String,
	insert_text: String,
	kind: CompletionItemKind,
	detail: String,
	source: CandidateSource,
}

#[derive(Clone, Debug, Default)]
struct WorkspaceSnapshot {
	candidates: Vec<CompletionCandidate>,
	schema_workspace: SchemaWorkspace,
	session: Option<WorkspaceSession>,
	/// Diagnostics by the physical file they belong to.
	diagnostics_by_path: HashMap<PathBuf, Vec<Diagnostic>>,
	/// Cross-file findings are valid only for the text the scan analyzed.
	semantic_diagnostics_by_path: HashMap<PathBuf, Vec<Diagnostic>>,
	source_hashes: HashMap<PathBuf, blake3::Hash>,
	/// Diagnostics of the game's own files by game path: what a mod file
	/// replacing one of them inherits rather than introduces. The scan fills
	/// it for the files it reads; [`game_file_diagnostics`] adds the rest.
	game_diagnostics: Arc<Mutex<HashMap<GamePathBuf, Vec<Diagnostic>>>>,
	/// What the scan could not index, for the client's log.
	warnings: Vec<String>,
	/// The buttons the GUI migration keeps in the GUI, with the mod that
	/// owns each of them.
	visibility_candidates: Vec<manifest::VisibilityCandidate>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum TargetRole {
	Game,
	Mod,
}

#[derive(Clone, Debug)]
struct ScanTarget {
	path: PathBuf,
	role: TargetRole,
	/// The contributor identity the playset knows the root by, when the
	/// scan roots come from a project manifest.
	mod_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct EnvScanTarget {
	path: String,
	role: TargetRole,
}

/// What the client may pass as `initializationOptions`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct InitializationOptions {
	/// Show the problems the game's own files already have. On by default;
	/// `false` hides them, see [`visible_diagnostics`].
	show_game_diagnostics: bool,
}

impl Default for InitializationOptions {
	fn default() -> Self {
		Self {
			show_game_diagnostics: true,
		}
	}
}

#[derive(Default)]
struct ServerState {
	docs: HashMap<Url, OpenDocument>,
	targets: Vec<ScanTarget>,
	show_game_diagnostics: bool,
	static_candidates: Vec<CompletionCandidate>,
	workspace: Option<Arc<WorkspaceSnapshot>>,
	/// The project manifest the client plays with, when it named one.
	manifest_path: Option<PathBuf>,
}

#[derive(Clone)]
struct OpenDocument {
	// Invalid incremental ranges leave the document unsynchronized until a full
	// replacement arrives. Retaining stale text could invent source attribution.
	text: Option<String>,
	version: i32,
}

impl OpenDocument {
	fn apply_changes(&mut self, version: i32, changes: Vec<TextDocumentContentChangeEvent>) {
		if version <= self.version {
			return;
		}
		self.version = version;
		for change in changes {
			let Some(range) = change.range else {
				self.text = Some(change.text);
				continue;
			};
			let offsets = self.text.as_deref().and_then(|text| {
				Some((
					byte_offset(text, editor_position(range.start))?,
					byte_offset(text, editor_position(range.end))?,
				))
			});
			match (self.text.as_mut(), offsets) {
				(Some(text), Some((start, end))) if start <= end => {
					text.replace_range(start..end, &change.text)
				}
				_ => self.text = None,
			}
		}
	}
}

struct Backend {
	client: Client,
	state: Arc<RwLock<ServerState>>,
	schema: Arc<RwLock<Option<EditorSchema>>>,
}

impl Backend {
	fn new(client: Client) -> Self {
		let state = ServerState {
			static_candidates: build_static_candidates(),
			show_game_diagnostics: InitializationOptions::default().show_game_diagnostics,
			..ServerState::default()
		};
		Self {
			client,
			state: Arc::new(RwLock::new(state)),
			schema: Arc::new(RwLock::new(None)),
		}
	}

	async fn refresh_workspace_snapshot(&self) {
		let targets = { self.state.read().await.targets.clone() };
		let schema = self.schema.read().await.clone();
		let client = self.client.clone();
		let built = tokio::task::spawn_blocking(move || {
			build_workspace_snapshot_with_schema(&targets, schema)
		})
		.await;
		match built {
			Ok(snapshot) => {
				let candidate_count = snapshot.candidates.len();
				let finding_count: usize =
					snapshot.diagnostics_by_path.values().map(Vec::len).sum();
				let snapshot = Arc::new(snapshot);
				let mut state = self.state.write().await;
				state.workspace = Some(snapshot.clone());
				drop(state);
				for warning in &snapshot.warnings {
					client
						.log_message(MessageType::WARNING, warning.clone())
						.await;
				}
				self.publish_workspace_diagnostics(snapshot.as_ref()).await;
				client
					.log_message(
						MessageType::INFO,
						format!(
							"foch lsp workspace snapshot loaded: {candidate_count} candidates, {finding_count} diagnostics"
						),
					)
					.await;
			}
			Err(err) => {
				self.client
					.log_message(
						MessageType::ERROR,
						format!("foch lsp failed to build workspace candidates: {err}"),
					)
					.await;
			}
		}
	}

	async fn publish_workspace_diagnostics(&self, snapshot: &WorkspaceSnapshot) {
		let (targets, show_game_diagnostics) = {
			let state = self.state.read().await;
			(state.targets.clone(), state.show_game_diagnostics)
		};
		let file_paths = snapshot
			.session
			.as_ref()
			.map(|s| s.file_paths.as_slice())
			.unwrap_or(&[]);
		for path in file_paths {
			let Some(uri) = Url::from_file_path(path).ok() else {
				continue;
			};
			let open_text = self
				.state
				.read()
				.await
				.docs
				.get(&uri)
				.and_then(|doc| doc.text.clone());
			if let Some(text) = open_text {
				self.publish_document_diagnostics(&uri, &text).await;
				continue;
			}
			let diagnostics = visible_diagnostics(
				path,
				snapshot
					.diagnostics_by_path
					.get(path)
					.cloned()
					.unwrap_or_default(),
				&targets,
				show_game_diagnostics,
				// The scan reads the same folders under every root, so it
				// read the game's file at a scanned mod file's path, if any.
				|relative_path| {
					snapshot
						.game_diagnostics
						.lock()
						.unwrap_or_else(PoisonError::into_inner)
						.get(relative_path)
						.cloned()
						.unwrap_or_default()
				},
			);
			self.client
				.publish_diagnostics(uri, diagnostics, None)
				.await;
		}
	}

	async fn publish_document_diagnostics(&self, uri: &Url, text: &str) {
		let path = match uri.to_file_path() {
			Ok(path) => path,
			Err(_) => return,
		};
		let (snapshot, targets, show_game_diagnostics, version, manifest_path) = {
			let state = self.state.read().await;
			let Some(document) = state
				.docs
				.get(uri)
				.filter(|doc| doc.text.as_deref() == Some(text))
			else {
				return;
			};
			(
				state.workspace.clone(),
				state.targets.clone(),
				state.show_game_diagnostics,
				document.version,
				state.manifest_path.clone(),
			)
		};
		let schema = self.schema.read().await.clone();
		let snapshot = snapshot.as_deref();
		// A manifest is read as a manifest, not as a mod's script.
		let diagnostics = if is_manifest_document(&path, manifest_path.as_deref()) {
			manifest::diagnostics(text)
		} else {
			visible_diagnostics(
				&path,
				document_diagnostics(&path, text, snapshot, &targets, schema.as_ref()),
				&targets,
				show_game_diagnostics,
				|relative_path| {
					game_file_diagnostics(relative_path, snapshot, &targets, schema.as_ref())
				},
			)
		};
		if !self
			.state
			.read()
			.await
			.docs
			.get(uri)
			.is_some_and(|doc| doc.version == version && doc.text.as_deref() == Some(text))
		{
			return;
		}
		self.client
			.publish_diagnostics(uri.clone(), diagnostics, Some(version))
			.await;
	}
}

/// What the client is shown of the `diagnostics` of the physical file
/// `path`. Unless asked to show them, the problems the game's own files
/// already have are left out, since a modder cannot fix them: everything in
/// a file under a game root, and in a mod file the problems
/// `game_file_diagnostics` reports for the game's file at the same game
/// path. Those match by what they say rather than where, as a mod's copy of
/// a game file moves its lines, and each problem of the game's file accounts
/// for one in the mod's, so a repeat the mod adds is still shown.
fn visible_diagnostics(
	path: &Path,
	mut diagnostics: Vec<Diagnostic>,
	targets: &[ScanTarget],
	show_game_diagnostics: bool,
	game_file_diagnostics: impl FnOnce(&GamePath) -> Vec<Diagnostic>,
) -> Vec<Diagnostic> {
	if show_game_diagnostics || diagnostics.is_empty() {
		return diagnostics;
	}
	let relative_path = match match_scan_target(targets, path) {
		Some((target, _)) if target.role == TargetRole::Game => return Vec::new(),
		Some((_, Ok(relative_path))) => relative_path,
		Some((_, Err(_))) | None => return diagnostics,
	};
	let inherited = game_file_diagnostics(&relative_path);
	let mut inherited = inherited.iter().collect::<Vec<_>>();
	diagnostics.retain(|diagnostic| {
		match inherited
			.iter()
			.position(|game| same_problem(game, diagnostic))
		{
			Some(index) => {
				inherited.swap_remove(index);
				false
			}
			None => true,
		}
	});
	diagnostics
}

fn same_problem(lhs: &Diagnostic, rhs: &Diagnostic) -> bool {
	lhs.code == rhs.code
		&& lhs.severity == rhs.severity
		&& lhs.source == rhs.source
		&& lhs.message == rhs.message
}

/// The diagnostics a document of the game's own file at `relative_path`
/// would have, or none when no game root has that file. The snapshot keeps
/// them, so a mod document re-checked on every edit reads the game's file
/// once per scan.
fn game_file_diagnostics(
	relative_path: &GamePath,
	snapshot: Option<&WorkspaceSnapshot>,
	targets: &[ScanTarget],
	schema: Option<&EditorSchema>,
) -> Vec<Diagnostic> {
	let Some(snapshot) = snapshot else {
		return read_game_file_diagnostics(relative_path, None, targets, schema);
	};
	if let Some(found) = snapshot
		.game_diagnostics
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
		.get(relative_path)
	{
		return found.clone();
	}
	let read = read_game_file_diagnostics(relative_path, Some(snapshot), targets, schema);
	snapshot
		.game_diagnostics
		.lock()
		.unwrap_or_else(PoisonError::into_inner)
		.insert(relative_path.to_owned(), read.clone());
	read
}

fn read_game_file_diagnostics(
	relative_path: &GamePath,
	snapshot: Option<&WorkspaceSnapshot>,
	targets: &[ScanTarget],
	schema: Option<&EditorSchema>,
) -> Vec<Diagnostic> {
	for (ordinal, target) in targets.iter().enumerate() {
		if target.role != TargetRole::Game {
			continue;
		}
		let physical = relative_path.to_path(&target.path);
		// A mod root nested in the game root owns the files under it.
		let owned = match_scan_target(targets, &physical)
			.is_some_and(|(owner, _)| std::ptr::eq(owner, target));
		if !owned || !physical.is_file() {
			continue;
		}
		let file = parse_script_file(
			&scan_target_mod_id(ordinal, target),
			&target.path,
			relative_path,
		);
		return document_diagnostics(&physical, &file.source, snapshot, targets, schema);
	}
	Vec::new()
}

/// Parse, annotation and schema diagnostics use the current buffer. Cross-file
/// findings remain valid only while it matches the text the workspace scanned.
/// [`visible_diagnostics`] chooses which of them the client is shown.
fn document_diagnostics(
	path: &Path,
	text: &str,
	snapshot: Option<&WorkspaceSnapshot>,
	targets: &[ScanTarget],
	schema: Option<&EditorSchema>,
) -> Vec<Diagnostic> {
	let mut diagnostics = snapshot
		.filter(|snapshot| snapshot.source_hashes.get(path) == Some(&blake3::hash(text.as_bytes())))
		.and_then(|snapshot| snapshot.semantic_diagnostics_by_path.get(path).cloned())
		.unwrap_or_default();
	// Schema features need the document's game path. A document under a
	// scan root whose name has none is told so instead of silently
	// losing them.
	let relative_path = match match_scan_target(targets, path) {
		Some((_, Ok(relative_path))) => Some(relative_path),
		Some((_, Err(error))) => {
			diagnostics.push(unportable_path_diagnostic(&error));
			None
		}
		None => None,
	};
	diagnostics.extend(parse_diagnostics_for_text(
		path,
		relative_path.as_deref(),
		text,
	));
	if let (Some(schema), Some(relative_path)) = (schema, relative_path.as_ref()) {
		diagnostics.extend(schema_diagnostics_for_text_with_index(
			schema,
			relative_path,
			text,
			snapshot.map(|snapshot| &snapshot.schema_workspace),
		));
		if let Some(session) = snapshot.and_then(|snapshot| snapshot.session.as_ref()) {
			diagnostics.extend(schema_localisation_diagnostics_for_text(
				schema,
				relative_path,
				text,
				&session.index.localisation_definitions,
			));
		}
	}
	sort_and_dedup_diagnostics(&mut diagnostics);
	diagnostics
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
	async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
		let targets = match resolve_scan_targets(&params) {
			Ok(targets) => targets,
			Err(error) => {
				self.client
					.log_message(
						MessageType::ERROR,
						format!("foch lsp could not read the workspace: {error}"),
					)
					.await;
				Vec::new()
			}
		};
		let options = match params.initialization_options.clone() {
			Some(value) => match serde_json::from_value::<InitializationOptions>(value) {
				Ok(options) => options,
				Err(err) => {
					self.client
						.log_message(
							MessageType::WARNING,
							format!("foch lsp ignored unreadable initializationOptions: {err}"),
						)
						.await;
					InitializationOptions::default()
				}
			},
			None => InitializationOptions::default(),
		};
		let started = Instant::now();
		let load_result = tokio::task::spawn_blocking(EditorSchema::active).await;
		let elapsed = started.elapsed();
		let schema = match load_result {
			Ok(schema) => {
				let info = schema.info();
				self.client
					.log_message(
						MessageType::INFO,
						format!(
							"foch lsp loaded compiled CWT rule pack: {} roots, {} aliases, {}, source {}, hash {}, cache {}, compile {}, total {:.1} ms, task {:.1} ms",
							info.root_count,
							info.alias_count,
							schema_load_status_label(info.status),
							short_source_id(&info.source_id),
							optional_duration_ms(info.timings.source_hash),
							optional_duration_ms(info.timings.cache_read),
							optional_duration_ms(info.timings.source_compile),
							duration_ms(info.timings.total),
							elapsed.as_secs_f64() * 1000.0
						),
					)
					.await;
				schema
			}
			// Only a broken FOCH_CWTOOLS_SCHEMA_DIR override fails to load. Refuse to
			// start rather than serve without the schema the user asked for.
			Err(err) => {
				return Err(jsonrpc::Error {
					code: jsonrpc::ErrorCode::InternalError,
					message: format!("foch lsp could not load its CWT schema: {err}").into(),
					data: None,
				});
			}
		};

		{
			let mut state = self.state.write().await;
			state.targets = targets;
			state.show_game_diagnostics = options.show_game_diagnostics;
			state.manifest_path = project_manifest_path();
		}
		*self.schema.write().await = Some(schema);

		Ok(InitializeResult {
			server_info: None,
			capabilities: ServerCapabilities {
				text_document_sync: Some(TextDocumentSyncCapability::Kind(
					TextDocumentSyncKind::INCREMENTAL,
				)),
				completion_provider: Some(CompletionOptions {
					resolve_provider: Some(false),
					trigger_characters: Some(vec![
						".".to_string(),
						"_".to_string(),
						":".to_string(),
					]),
					all_commit_characters: None,
					work_done_progress_options: Default::default(),
					completion_item: None,
				}),
				definition_provider: Some(OneOf::Left(true)),
				hover_provider: Some(tower_lsp::lsp_types::HoverProviderCapability::Simple(true)),
				references_provider: Some(OneOf::Left(true)),
				document_symbol_provider: Some(OneOf::Left(true)),
				workspace_symbol_provider: Some(OneOf::Left(true)),
				code_action_provider: Some(CodeActionProviderCapability::Options(
					CodeActionOptions {
						code_action_kinds: Some(vec![CodeActionKind::QUICKFIX]),
						resolve_provider: Some(false),
						work_done_progress_options: Default::default(),
					},
				)),
				rename_provider: Some(OneOf::Right(RenameOptions {
					prepare_provider: Some(true),
					work_done_progress_options: Default::default(),
				})),
				..ServerCapabilities::default()
			},
		})
	}

	async fn initialized(&self, _: InitializedParams) {
		self.client
			.log_message(MessageType::INFO, "foch lsp initialized")
			.await;
		self.refresh_workspace_snapshot().await;
	}

	async fn did_open(&self, params: DidOpenTextDocumentParams) {
		let uri = params.text_document.uri;
		let text = params.text_document.text;
		{
			let mut state = self.state.write().await;
			state.docs.insert(
				uri.clone(),
				OpenDocument {
					text: Some(text.clone()),
					version: params.text_document.version,
				},
			);
		}
		self.publish_document_diagnostics(&uri, &text).await;
	}

	async fn did_change(&self, params: DidChangeTextDocumentParams) {
		let text = {
			let mut state = self.state.write().await;
			let Some(document) = state.docs.get_mut(&params.text_document.uri) else {
				return;
			};
			document.apply_changes(params.text_document.version, params.content_changes);
			document.text.clone()
		};
		if let Some(text) = text {
			self.publish_document_diagnostics(&params.text_document.uri, &text)
				.await;
		}
	}

	async fn did_save(&self, params: DidSaveTextDocumentParams) {
		if let Some(text) = params.text {
			let mut state = self.state.write().await;
			if let Some(document) = state.docs.get_mut(&params.text_document.uri) {
				document.text = Some(text);
			}
		}
		self.refresh_workspace_snapshot().await;
	}

	async fn did_close(&self, params: DidCloseTextDocumentParams) {
		self.state
			.write()
			.await
			.docs
			.remove(&params.text_document.uri);
	}

	async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
		let uri = &params.text_document_position_params.text_document.uri;
		let position = params.text_document_position_params.position;
		let path = match uri.to_file_path() {
			Ok(path) => path,
			Err(_) => return Ok(None),
		};
		let (document, schema_workspace, relative_path) = {
			let state = self.state.read().await;
			(
				state.docs.get(uri).cloned(),
				state
					.workspace
					.as_ref()
					.map(|snapshot| snapshot.schema_workspace.clone()),
				match_scan_target(&state.targets, &path).and_then(|(_, relative)| relative.ok()),
			)
		};
		let Some(OpenDocument {
			text: Some(text),
			version,
		}) = document
		else {
			return Ok(None);
		};
		let schema = self.schema.read().await.clone();
		let snapshot_text = text.clone();
		let result = tokio::task::spawn_blocking(move || {
			document_hover(
				&path,
				relative_path.as_deref(),
				&text,
				editor_position(position),
				schema.as_ref(),
				schema_workspace.as_ref(),
			)
		})
		.await
		.map_err(|_| jsonrpc::Error::internal_error())?;
		let state = self.state.read().await;
		let unchanged = state.docs.get(uri).is_some_and(|document| {
			document.version == version && document.text.as_deref() == Some(snapshot_text.as_str())
		});
		Ok(if unchanged {
			result.map(schema_hover_view)
		} else {
			None
		})
	}

	async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
		let schema = self.schema.read().await.clone();
		let state = self.state.read().await;
		let uri = &params.text_document_position.text_document.uri;
		let position = params.text_document_position.position;
		let text = state
			.docs
			.get(uri)
			.and_then(|document| document.text.as_deref())
			.unwrap_or_default();
		let prefix = extract_completion_prefix(text, position);
		let context = detect_completion_context(text, position);
		let prefix_lower = prefix.to_ascii_lowercase();

		let mut candidates = if let Some(items) = annotation_completions(text, position) {
			items.into_iter().map(schema_completion_candidate).collect()
		} else if let Some(schema) = schema.as_ref()
			&& let Ok(path) = uri.to_file_path()
			&& let Some((_, Ok(relative_path))) = match_scan_target(&state.targets, &path)
			&& let Some(candidates) = schema_completion_candidates_with_index(
				schema,
				&relative_path,
				text,
				position,
				&prefix_lower,
				state
					.workspace
					.as_ref()
					.map(|snapshot| &snapshot.schema_workspace),
			) {
			candidates
		} else {
			select_completion_candidates(
				&state.static_candidates,
				state
					.workspace
					.as_ref()
					.map(|snapshot| snapshot.candidates.as_slice())
					.unwrap_or(&[]),
				context,
				&prefix_lower,
			)
		};

		candidates.sort_by(|a, b| a.source.cmp(&b.source).then_with(|| a.label.cmp(&b.label)));
		candidates.truncate(200);

		let items: Vec<CompletionItem> = candidates
			.into_iter()
			.map(|item| CompletionItem {
				label: item.label,
				kind: Some(item.kind),
				detail: Some(item.detail),
				insert_text: Some(item.insert_text),
				..CompletionItem::default()
			})
			.collect();

		Ok(Some(CompletionResponse::Array(items)))
	}

	async fn goto_definition(
		&self,
		params: GotoDefinitionParams,
	) -> Result<Option<GotoDefinitionResponse>> {
		let state = self.state.read().await;
		let Some(snapshot) = state.workspace.as_ref() else {
			return Ok(None);
		};
		let uri = &params.text_document_position_params.text_document.uri;
		let position = params.text_document_position_params.position;
		let text = state
			.docs
			.get(uri)
			.and_then(|document| document.text.as_deref())
			.unwrap_or_default();
		let Some(locations) =
			resolve_definition_locations(snapshot, &state.targets, uri, text, position)
		else {
			return Ok(None);
		};
		Ok(Some(GotoDefinitionResponse::Array(locations)))
	}

	async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
		let state = self.state.read().await;
		let Some(snapshot) = state.workspace.as_ref() else {
			return Ok(None);
		};
		let uri = &params.text_document_position.text_document.uri;
		let position = params.text_document_position.position;
		let text = state
			.docs
			.get(uri)
			.and_then(|document| document.text.as_deref())
			.unwrap_or_default();
		let Some(locations) = resolve_reference_locations(
			snapshot,
			&state.targets,
			uri,
			text,
			position,
			params.context.include_declaration,
		) else {
			return Ok(None);
		};
		Ok(Some(locations))
	}

	async fn document_symbol(
		&self,
		params: DocumentSymbolParams,
	) -> Result<Option<DocumentSymbolResponse>> {
		let state = self.state.read().await;
		let Some(snapshot) = state.workspace.as_ref() else {
			return Ok(None);
		};
		let Some(symbols) = document_symbols(snapshot, &state.targets, &params.text_document.uri)
		else {
			return Ok(None);
		};
		Ok(Some(DocumentSymbolResponse::Flat(symbols)))
	}

	async fn symbol(
		&self,
		params: tower_lsp::lsp_types::WorkspaceSymbolParams,
	) -> Result<Option<Vec<SymbolInformation>>> {
		let state = self.state.read().await;
		let Some(snapshot) = state.workspace.as_ref() else {
			return Ok(None);
		};
		let symbols = workspace_symbols(snapshot, &params.query);
		Ok(Some(symbols))
	}

	async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
		if !code_action_context_allows_quickfix(&params) {
			return Ok(None);
		}
		let state = self.state.read().await;
		let mut actions = localisation_stub_code_actions(&state.targets, &params);
		if let Some(text) = state
			.docs
			.get(&params.text_document.uri)
			.and_then(|document| document.text.as_deref())
		{
			actions.extend(syntax_fix_code_actions(&state.targets, text, &params));
			if let Ok(path) = params.text_document.uri.to_file_path()
				&& is_manifest_document(&path, state.manifest_path.as_deref())
			{
				let candidates = state
					.workspace
					.as_ref()
					.map(|snapshot| snapshot.visibility_candidates.clone())
					.unwrap_or_default();
				actions.extend(manifest::visibility_actions(text, &params, &candidates));
			}
		}
		if actions.is_empty() {
			Ok(None)
		} else {
			Ok(Some(actions))
		}
	}

	async fn prepare_rename(
		&self,
		params: TextDocumentPositionParams,
	) -> Result<Option<PrepareRenameResponse>> {
		let state = self.state.read().await;
		let Some(snapshot) = state.workspace.clone() else {
			return Ok(None);
		};
		let Ok(path) = params.text_document.uri.to_file_path() else {
			return Ok(None);
		};
		let opens = rename::open_buffers(&state.docs);
		let targets = state.targets.clone();
		drop(state);
		match rename::plan_symbol_rename(&snapshot, &targets, &opens, &path, params.position, None)
		{
			Ok(plan) => Ok(Some(PrepareRenameResponse::RangeWithPlaceholder {
				range: plan.cursor,
				placeholder: plan.old_name,
			})),
			Err(rename::RenameBlock::Stale) => {
				Err(rename::rename_error(rename::RenameBlock::Stale, ""))
			}
			Err(_) => Ok(None),
		}
	}

	async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
		let state = self.state.read().await;
		let Some(snapshot) = state.workspace.clone() else {
			return Err(rename::rename_error(rename::RenameBlock::NoWorkspace, ""));
		};
		let uri = params.text_document_position.text_document.uri;
		let position = params.text_document_position.position;
		let Ok(path) = uri.to_file_path() else {
			return Err(rename::rename_error(rename::RenameBlock::NotRenameable, ""));
		};
		let opens = rename::open_buffers(&state.docs);
		let targets = state.targets.clone();
		drop(state);
		rename::plan_symbol_rename(
			&snapshot,
			&targets,
			&opens,
			&path,
			position,
			Some(params.new_name.as_str()),
		)
		.map(|plan| Some(plan.edit))
		.map_err(|block| rename::rename_error(block, &params.new_name))
	}

	async fn shutdown(&self) -> Result<()> {
		Ok(())
	}
}

/// Run the foch LSP server on stdio. Wrapper around the `tower_lsp` server
/// loop that spins up its own tokio runtime so the synchronous CLI dispatch
/// in `cli::handler::lsp` can call into it without becoming async itself.
pub fn run() -> i32 {
	let runtime = match tokio::runtime::Runtime::new() {
		Ok(rt) => rt,
		Err(err) => {
			eprintln!("foch lsp: failed to start tokio runtime: {err}");
			return 1;
		}
	};
	runtime.block_on(async {
		let stdin = tokio::io::stdin();
		let stdout = tokio::io::stdout();
		let (service, socket) = LspService::new(Backend::new);
		Server::new(stdin, stdout, socket).serve(service).await;
	});
	0
}

fn schema_load_status_label(status: SchemaLoadStatus) -> &'static str {
	match status {
		SchemaLoadStatus::Embedded => "embedded",
		SchemaLoadStatus::CacheHit => "cache hit",
		SchemaLoadStatus::CompiledFromSource => "compiled from source",
	}
}

fn short_source_id(source_id: &str) -> &str {
	source_id.get(..12).unwrap_or(source_id)
}

fn duration_ms(duration: Duration) -> f64 {
	duration.as_secs_f64() * 1000.0
}

fn optional_duration_ms(duration: Option<Duration>) -> String {
	duration
		.map(|duration| format!("{:.1} ms", duration_ms(duration)))
		.unwrap_or_else(|| "n/a".to_string())
}

fn editor_position(position: Position) -> EditorPosition {
	EditorPosition {
		line: position.line,
		character: position.character,
	}
}

fn lsp_range_from_editor(range: EditorRange) -> Range {
	Range {
		start: Position {
			line: range.start.line,
			character: range.start.character,
		},
		end: Position {
			line: range.end.line,
			character: range.end.character,
		},
	}
}

fn document_hover(
	file_path: &Path,
	schema_path: Option<&GamePath>,
	text: &str,
	position: EditorPosition,
	schema: Option<&EditorSchema>,
	workspace: Option<&SchemaWorkspace>,
) -> Option<SchemaHover> {
	annotation_hover(text, position)
		.or_else(|| eu4_document_hover(file_path, schema_path, text, position, schema, workspace))
}

fn schema_hover_view(hover: SchemaHover) -> Hover {
	Hover {
		contents: HoverContents::Markup(MarkupContent {
			kind: MarkupKind::Markdown,
			value: hover.markdown,
		}),
		range: Some(lsp_range_from_editor(hover.range)),
	}
}

fn schema_completion_candidates_with_index(
	schema: &EditorSchema,
	file_path: &GamePath,
	text: &str,
	position: Position,
	prefix_lower: &str,
	workspace: Option<&SchemaWorkspace>,
) -> Option<Vec<CompletionCandidate>> {
	if let Some(items) = annotation_completions(text, position) {
		return Some(items.into_iter().map(schema_completion_candidate).collect());
	}
	schema
		.completions(
			file_path,
			text,
			editor_position(position),
			prefix_lower,
			workspace,
		)
		.map(|items| items.into_iter().map(schema_completion_candidate).collect())
}

fn schema_completion_candidate(completion: SchemaCompletion) -> CompletionCandidate {
	CompletionCandidate {
		label: completion.label,
		insert_text: completion.insert_text,
		kind: match completion.kind {
			SchemaCompletionKind::Field => CompletionItemKind::FIELD,
			SchemaCompletionKind::Function => CompletionItemKind::FUNCTION,
			SchemaCompletionKind::EnumMember => CompletionItemKind::ENUM_MEMBER,
			SchemaCompletionKind::Value => CompletionItemKind::VALUE,
			SchemaCompletionKind::Reference => CompletionItemKind::REFERENCE,
		},
		detail: completion.detail,
		source: CandidateSource::Schema,
	}
}

fn schema_diagnostics_for_text_with_index(
	schema: &EditorSchema,
	file_path: &GamePath,
	text: &str,
	workspace: Option<&SchemaWorkspace>,
) -> Vec<Diagnostic> {
	schema
		.diagnostics(file_path, text, workspace)
		.into_iter()
		.map(schema_diagnostic)
		.collect()
}

fn schema_localisation_diagnostics_for_text(
	schema: &EditorSchema,
	file_path: &GamePath,
	text: &str,
	definitions: &[LocalisationDefinition],
) -> Vec<Diagnostic> {
	schema
		.localisation_diagnostics(file_path, text, definitions)
		.into_iter()
		.map(schema_diagnostic)
		.collect()
}

fn schema_diagnostic(diagnostic: EditorSchemaDiagnostic) -> Diagnostic {
	Diagnostic {
		range: lsp_range_from_editor(diagnostic.range),
		severity: diagnostic.severity.map(|severity| match severity {
			Severity::Error => DiagnosticSeverity::ERROR,
			Severity::Warning => DiagnosticSeverity::WARNING,
			Severity::Info => DiagnosticSeverity::INFORMATION,
		}),
		code: diagnostic.code.map(NumberOrString::String),
		source: diagnostic.source,
		message: diagnostic.message,
		..Diagnostic::default()
	}
}

fn build_static_candidates() -> Vec<CompletionCandidate> {
	let mut out = Vec::new();

	for key in reserved_keywords() {
		out.push(CompletionCandidate {
			label: key.clone(),
			insert_text: key.clone(),
			kind: CompletionItemKind::KEYWORD,
			detail: "reserved keyword".to_string(),
			source: CandidateSource::Keyword,
		});
	}
	for key in contextual_keywords() {
		out.push(CompletionCandidate {
			label: key.clone(),
			insert_text: key.clone(),
			kind: CompletionItemKind::KEYWORD,
			detail: "contextual keyword".to_string(),
			source: CandidateSource::Keyword,
		});
	}
	for key in alias_keywords() {
		out.push(CompletionCandidate {
			label: key.clone(),
			insert_text: key.clone(),
			kind: CompletionItemKind::VARIABLE,
			detail: "scope alias".to_string(),
			source: CandidateSource::Keyword,
		});
	}
	for key in ["yes", "no", "true", "false"] {
		out.push(CompletionCandidate {
			label: key.to_string(),
			insert_text: key.to_string(),
			kind: CompletionItemKind::VALUE,
			detail: "boolean literal".to_string(),
			source: CandidateSource::Literal,
		});
	}
	for snippet in ["always = yes", "always = no"] {
		out.push(CompletionCandidate {
			label: snippet.to_string(),
			insert_text: snippet.to_string(),
			kind: CompletionItemKind::SNIPPET,
			detail: "common trigger pattern".to_string(),
			source: CandidateSource::Literal,
		});
	}
	for key in schema_trigger_names() {
		out.push(CompletionCandidate {
			label: key.clone(),
			insert_text: key.clone(),
			kind: CompletionItemKind::FUNCTION,
			detail: "builtin trigger".to_string(),
			source: CandidateSource::Builtin,
		});
	}
	for key in schema_effect_names() {
		out.push(CompletionCandidate {
			label: key.clone(),
			insert_text: key.clone(),
			kind: CompletionItemKind::FUNCTION,
			detail: "builtin effect".to_string(),
			source: CandidateSource::Builtin,
		});
	}

	out.sort_by(|a, b| a.source.cmp(&b.source).then_with(|| a.label.cmp(&b.label)));
	out.dedup_by(|a, b| a.label == b.label && a.source == b.source);
	out
}

#[cfg(test)]
fn build_workspace_snapshot(roots: &[ScanTarget]) -> WorkspaceSnapshot {
	build_workspace_snapshot_with_schema(roots, None)
}

fn build_workspace_snapshot_with_schema(
	roots: &[ScanTarget],
	schema: Option<EditorSchema>,
) -> WorkspaceSnapshot {
	let mut parsed = Vec::new();
	let mut file_paths = Vec::new();
	let mut files = WorkspaceFiles::default();
	let mut localisation_definitions = Vec::new();
	let mut unportable = Vec::<(PathBuf, GamePathError)>::new();
	let mut warnings = Vec::new();
	let mut gui_roots = Vec::new();
	for (ordinal, target) in roots.iter().enumerate() {
		let mod_id = scan_target_mod_id(ordinal, target);
		let mut target_files = Vec::new();
		for file in collect_semantic_script_files(&target.path, &mut warnings) {
			// A file whose name has no game path cannot be indexed; its
			// document carries a diagnostic saying why.
			let relative = match GamePathBuf::from_physical(&target.path, &file) {
				Ok(relative) => relative,
				Err(error) => {
					warnings.push(format!(
						"foch lsp: not indexing {}: {error}",
						file.display()
					));
					file_paths.push(file.clone());
					unportable.push((file, error));
					continue;
				}
			};
			let item = parse_script_file(&mod_id, &target.path, &relative);
			file_paths.push(file.clone());
			if let Err(conflict) = files.insert(&item.mod_id, item.relative_path.clone(), file) {
				warnings.push(format!("foch lsp: {conflict}"));
			}
			target_files.push(item);
		}
		// The GUI files of this mod, as the migration reads them.
		gui_roots.push(gui_root_files(
			&target_files,
			target,
			ordinal,
			&mut warnings,
		));
		parsed.extend(target_files);
		// As for scripts, an entry the walk cannot read or a file without a
		// game path costs only that entry, never the root's localisation.
		let mut localisation_files = Vec::new();
		for file in walk_localisation_files(&target.path) {
			let file = match file {
				Ok(file) => file,
				Err(error) => {
					warnings.push(format!(
						"foch lsp: not indexing localisation under {}: {error}",
						target.path.display()
					));
					continue;
				}
			};
			match GamePathBuf::from_physical(&target.path, &file) {
				Ok(relative) => localisation_files.push(relative),
				Err(error) => {
					warnings.push(format!(
						"foch lsp: not indexing {}: {error}",
						file.display()
					));
					file_paths.push(file.clone());
					unportable.push((file, error));
				}
			}
		}
		let definitions =
			localisation_definitions_in_files(&mod_id, &target.path, &localisation_files);
		for definition in &definitions {
			let path = definition.path.to_path(&target.path);
			file_paths.push(path.clone());
			if let Err(conflict) = files.insert(&definition.mod_id, definition.path.clone(), path) {
				warnings.push(format!("foch lsp: {conflict}"));
			}
		}
		localisation_definitions.extend(definitions);
	}

	let mut index = build_semantic_index(&parsed);
	let mut localisation_documents = HashSet::new();
	for definition in &localisation_definitions {
		if localisation_documents.insert((definition.mod_id.clone(), definition.path.clone())) {
			index.documents.push(DocumentRecord {
				mod_id: definition.mod_id.clone(),
				path: definition.path.clone(),
				family: DocumentFamily::Localisation,
				parse_ok: true,
			});
		}
	}
	index
		.localisation_definitions
		.extend(localisation_definitions);
	let diagnostics = analyze_visibility(
		&index,
		&AnalyzeOptions {
			mode: AnalysisMode::Semantic,
		},
	);
	let mut seen = HashMap::<String, CompletionCandidate>::new();
	for def in &index.definitions {
		let (label, kind, detail) =
			completion_from_definition(&def.kind, &def.local_name, &def.name);
		if label.is_empty() {
			continue;
		}
		seen.entry(format!("{}::{label}", detail))
			.or_insert(CompletionCandidate {
				label: label.clone(),
				insert_text: label,
				kind,
				detail,
				source: CandidateSource::Workspace,
			});
	}
	for usage in &index.key_usages {
		if !is_workspace_key_candidate(&usage.key) {
			continue;
		}
		let label = usage.key.clone();
		seen.entry(format!("workspace-key::{label}"))
			.or_insert(CompletionCandidate {
				label: label.clone(),
				insert_text: label,
				kind: CompletionItemKind::KEYWORD,
				detail: "workspace key".to_string(),
				source: CandidateSource::Workspace,
			});
	}
	for scalar in collect_workspace_scalars(&parsed) {
		seen.entry(format!("workspace-scalar::{scalar}"))
			.or_insert(CompletionCandidate {
				label: scalar.clone(),
				insert_text: scalar,
				kind: CompletionItemKind::CONSTANT,
				detail: "workspace scalar value".to_string(),
				source: CandidateSource::Workspace,
			});
	}
	for (flag_kind, flag_value) in collect_workspace_flag_values(&index) {
		seen.entry(format!("workspace-flag::{flag_kind}::{flag_value}"))
			.or_insert(CompletionCandidate {
				label: flag_value.clone(),
				insert_text: flag_value,
				kind: CompletionItemKind::VARIABLE,
				detail: format!("workspace {flag_kind} flag"),
				source: CandidateSource::Workspace,
			});
	}

	let mut candidates: Vec<CompletionCandidate> = seen.into_values().collect();
	candidates.sort_by(|a, b| a.label.cmp(&b.label));
	file_paths.sort();
	file_paths.dedup();

	let findings: Vec<Finding> = diagnostics
		.strict
		.into_iter()
		.chain(diagnostics.advisory)
		.collect();
	let schema_workspace = schema
		.as_ref()
		.map(|schema| {
			let documents = parsed
				.iter()
				.map(|file| SchemaDocument::new(&file.relative_path, &file.source))
				.collect::<Vec<_>>();
			schema.workspace(&documents)
		})
		.unwrap_or_default();
	let semantic_diagnostics_by_path = build_semantic_diagnostics(&files, &findings);
	let mut diagnostics_by_path = semantic_diagnostics_by_path.clone();
	let mut source_hashes = HashMap::new();
	for (file, error) in &unportable {
		diagnostics_by_path
			.entry(file.clone())
			.or_default()
			.push(unportable_path_diagnostic(error));
	}
	for file in &parsed {
		let Some(physical) = file.path.as_deref() else {
			continue;
		};
		// A failed disk read has no source to re-parse. Keep that I/O failure
		// visible; an empty, successfully read script has no parse issues.
		if file.source.is_empty() && !file.parse_issues.is_empty() {
			diagnostics_by_path
				.entry(physical.to_path_buf())
				.or_default()
				.extend(file.parse_issues.iter().map(|issue| Diagnostic {
					range: lsp_range(issue.line, issue.column),
					severity: Some(DiagnosticSeverity::ERROR),
					code: Some(NumberOrString::String("read_failure".into())),
					source: Some("foch".into()),
					message: issue.message.clone(),
					..Diagnostic::default()
				}));
			continue;
		}
		source_hashes.insert(physical.to_path_buf(), blake3::hash(file.source.as_bytes()));
		let diagnostics =
			parse_diagnostics_for_text(physical, Some(&file.relative_path), &file.source);
		if !diagnostics.is_empty() {
			diagnostics_by_path
				.entry(physical.to_path_buf())
				.or_default()
				.extend(diagnostics);
		}
	}
	if let Some(schema) = schema.as_ref() {
		for file in &parsed {
			let schema_path = &file.relative_path;
			// Every workspace script was read from disk.
			let Some(physical) = file.path.as_deref() else {
				continue;
			};
			let schema_diagnostics = schema_diagnostics_for_text_with_index(
				schema,
				schema_path,
				&file.source,
				Some(&schema_workspace),
			);
			let localisation_diagnostics = schema_localisation_diagnostics_for_text(
				schema,
				schema_path,
				&file.source,
				&index.localisation_definitions,
			);
			if schema_diagnostics.is_empty() && localisation_diagnostics.is_empty() {
				continue;
			}
			let diagnostics = schema_diagnostics
				.into_iter()
				.chain(localisation_diagnostics)
				.collect::<Vec<_>>();
			diagnostics_by_path
				.entry(physical.to_path_buf())
				.or_default()
				.extend(diagnostics);
		}
		for diagnostics in diagnostics_by_path.values_mut() {
			sort_and_dedup_diagnostics(diagnostics);
		}
	}
	let mut game_diagnostics = HashMap::<GamePathBuf, Vec<Diagnostic>>::new();
	for (physical, diagnostics) in &diagnostics_by_path {
		if let Some((target, Ok(relative_path))) = match_scan_target(roots, physical)
			&& target.role == TargetRole::Game
		{
			game_diagnostics
				.entry(relative_path)
				.or_default()
				.extend(diagnostics.iter().cloned());
		}
	}

	let session = WorkspaceSession::from_analysis(index, file_paths, files, findings);

	WorkspaceSnapshot {
		candidates,
		schema_workspace,
		diagnostics_by_path,
		semantic_diagnostics_by_path,
		source_hashes,
		game_diagnostics: Arc::new(Mutex::new(game_diagnostics)),
		warnings,
		session: Some(session),
		visibility_candidates: gui_visibility_candidates(&gui_roots),
	}
}

/// The GUI files of one mod, as the migration reads them.
#[derive(Default)]
struct GuiRootFiles {
	/// The mod's own interface layout.
	interface: Vec<AstFile>,
	/// The mod's custom GUI files, by game path.
	custom_gui: Vec<(GamePathBuf, AstFile, String)>,
	/// The mod's scripted effects, by game path.
	effects: Vec<(GamePathBuf, String)>,
	/// The mod's scripted triggers, by game path.
	triggers: Vec<(GamePathBuf, String)>,
}

/// The GUI files of one mod: the interface layout it places its buttons in,
/// and the scripts the migration reads.
fn gui_root_files(
	files: &[ParsedScriptFile],
	target: &ScanTarget,
	ordinal: usize,
	warnings: &mut Vec<String>,
) -> GuiRootFiles {
	let mut root = GuiRootFiles::default();
	let mod_id = scan_target_mod_id(ordinal, target);
	for file in files {
		let path = file.relative_path.as_str();
		if path.starts_with("common/scripted_effects/") {
			root.effects
				.push((file.relative_path.clone(), file.source.clone()));
		} else if path.starts_with("common/scripted_triggers/") {
			root.triggers
				.push((file.relative_path.clone(), file.source.clone()));
		}
	}
	for file in collect_gui_layout_files(&target.path) {
		let Ok(relative) = GamePathBuf::from_physical(&target.path, &file) else {
			continue;
		};
		let parsed = parse_script_file(&mod_id, &target.path, &relative);
		root.interface.push(parsed.ast);
	}
	for file in collect_custom_gui_files(&target.path) {
		let Ok(relative) = GamePathBuf::from_physical(&target.path, &file) else {
			warnings.push(format!(
				"foch lsp: not indexing the custom GUI file {}",
				file.display()
			));
			continue;
		};
		let parsed = parse_script_file(&mod_id, &target.path, &relative);
		let owner = target.mod_id.clone().unwrap_or_default();
		root.custom_gui.push((relative, parsed.ast, owner));
	}
	root
}

/// The interface files of a mod root, where its buttons are placed.
fn collect_gui_layout_files(root: &Path) -> Vec<PathBuf> {
	let mut files = Vec::new();
	for directory in ["interface", "common/interface"] {
		let path = root.join(directory);
		if !path.is_dir() {
			continue;
		}
		for entry in WalkDir::new(path)
			.into_iter()
			.filter_map(|entry| entry.ok())
		{
			let path = entry.path();
			if !entry.file_type().is_file() {
				continue;
			}
			if path
				.extension()
				.and_then(|extension| extension.to_str())
				.is_some_and(|extension| extension.eq_ignore_ascii_case("gui"))
			{
				files.push(path.to_path_buf());
			}
		}
	}
	files.sort();
	files.dedup();
	files
}

/// The custom GUI files of a mod root, where its buttons are defined.
fn collect_custom_gui_files(root: &Path) -> Vec<PathBuf> {
	let path = root.join("common/custom_gui");
	if !path.is_dir() {
		return Vec::new();
	}
	let mut files = WalkDir::new(path)
		.into_iter()
		.filter_map(|entry| entry.ok())
		.filter(|entry| entry.file_type().is_file())
		.map(|entry| entry.path().to_path_buf())
		.collect::<Vec<_>>();
	files.sort();
	files.dedup();
	files
}

/// The buttons the migration keeps in the GUI, with the mod that owns each
/// of them.
///
/// The files that win are the ones the playset loads last, and every mod's
/// own interface layout is read, as the migration reads them.
fn gui_visibility_candidates(roots: &[GuiRootFiles]) -> Vec<manifest::VisibilityCandidate> {
	let mut interface = Vec::new();
	let mut custom_gui = Vec::new();
	let mut effects = Vec::new();
	let mut triggers = Vec::new();
	for root in roots {
		interface.extend(root.interface.iter().cloned());
		custom_gui.extend(root.custom_gui.iter().cloned());
		effects.extend(root.effects.iter().cloned());
		triggers.extend(root.triggers.iter().cloned());
	}
	let mut workspace = manifest::GuiWorkspace::default();
	for (_, file, mod_id) in winning_files(custom_gui) {
		workspace.add_custom_gui(file, &mod_id);
	}
	for (path, text) in winning_scripts(effects) {
		workspace.add_effect(path, text);
	}
	for (path, text) in winning_scripts(triggers) {
		workspace.add_trigger(path, text);
	}
	workspace.add_interface(interface);
	workspace.visibility_candidates()
}

/// The files that win, by game path: the last mod that has one.
fn winning_files(
	files: Vec<(GamePathBuf, AstFile, String)>,
) -> Vec<(GamePathBuf, AstFile, String)> {
	let mut winners: BTreeMap<GamePathBuf, (AstFile, String)> = BTreeMap::new();
	for (path, file, mod_id) in files {
		winners.insert(path, (file, mod_id));
	}
	winners
		.into_iter()
		.map(|(path, (file, mod_id))| (path, file, mod_id))
		.collect()
}

/// The scripts that win, by game path: the last mod that has one.
fn winning_scripts(files: Vec<(GamePathBuf, String)>) -> Vec<(GamePathBuf, String)> {
	let mut winners: BTreeMap<GamePathBuf, String> = BTreeMap::new();
	for (path, text) in files {
		winners.insert(path, text);
	}
	winners.into_iter().collect()
}

fn build_semantic_diagnostics(
	files: &WorkspaceFiles,
	findings: &[Finding],
) -> HashMap<PathBuf, Vec<Diagnostic>> {
	let mut diagnostics_by_path = HashMap::<PathBuf, Vec<Diagnostic>>::new();

	for finding in findings {
		let Some(relative_path) = finding.path.as_ref() else {
			continue;
		};
		let Some(mod_id) = finding.mod_id.as_deref() else {
			continue;
		};
		let Some(path) = files.get(mod_id, relative_path) else {
			continue;
		};
		diagnostics_by_path
			.entry(path.to_path_buf())
			.or_default()
			.push(finding_to_diagnostic(finding));
	}

	for diagnostics in diagnostics_by_path.values_mut() {
		sort_and_dedup_diagnostics(diagnostics);
	}

	diagnostics_by_path
}

fn sort_and_dedup_diagnostics(diagnostics: &mut Vec<Diagnostic>) {
	diagnostics.sort_by(|lhs, rhs| {
		range_start(&lhs.range)
			.cmp(&range_start(&rhs.range))
			.then_with(|| lhs.message.cmp(&rhs.message))
	});
	diagnostics.dedup_by(|lhs, rhs| {
		lhs.range == rhs.range && lhs.code == rhs.code && lhs.message == rhs.message
	});
}

/// The mod id the scan target at `ordinal` is indexed under. A UTF-8 root
/// is spelled exactly, so finding evidence names the folder; a root that is
/// not UTF-8 is named by its position instead of a lossy spelling that
/// another root could share. An absolute root never starts with `#`.
fn scan_target_mod_id(ordinal: usize, target: &ScanTarget) -> String {
	let role = match target.role {
		TargetRole::Game => "game",
		TargetRole::Mod => "mod",
	};
	match target.path.to_str() {
		Some(root) => format!("__lsp_{role}__{root}"),
		None => format!("__lsp_{role}__#{ordinal}"),
	}
}

/// The mod id of `target`, a scan target [`match_scan_target`] chose from
/// `targets`: the same slice, in the same order, the workspace was indexed
/// from.
fn matched_scan_target_mod_id(targets: &[ScanTarget], target: &ScanTarget) -> String {
	let ordinal = targets
		.iter()
		.position(|candidate| std::ptr::eq(candidate, target))
		.expect("the matched scan target comes from the same slice");
	scan_target_mod_id(ordinal, target)
}

/// The diagnostic a document gets when its name has no game path, so it is
/// neither indexed nor matched against the schema.
fn unportable_path_diagnostic(error: &GamePathError) -> Diagnostic {
	Diagnostic {
		range: lsp_range(1, 1),
		severity: Some(DiagnosticSeverity::ERROR),
		code: Some(NumberOrString::String("unportable-path".to_string())),
		source: Some("foch".to_string()),
		message: format!("this file is not analyzed: {error}"),
		..Diagnostic::default()
	}
}

fn collect_workspace_flag_values(index: &SemanticIndex) -> Vec<(&'static str, String)> {
	let mut out = Vec::new();
	for usage in &index.scalar_assignments {
		let Some(flag_kind) = flag_value_kind(usage.key.as_str()) else {
			continue;
		};
		if !is_workspace_scalar_candidate(usage.value.as_str()) {
			continue;
		}
		out.push((flag_kind, usage.value.clone()));
	}
	out.sort_by(|lhs, rhs| lhs.1.cmp(&rhs.1).then(lhs.0.cmp(rhs.0)));
	out.dedup_by(|lhs, rhs| lhs.0 == rhs.0 && lhs.1 == rhs.1);
	out
}

fn flag_value_kind(key: &str) -> Option<&'static str> {
	match key {
		"set_global_flag" | "has_global_flag" | "clr_global_flag" | "had_global_flag" => {
			Some("global")
		}
		"set_country_flag" | "has_country_flag" | "clr_country_flag" | "had_country_flag" => {
			Some("country")
		}
		"set_province_flag"
		| "set_permanent_province_flag"
		| "has_province_flag"
		| "clr_province_flag"
		| "had_province_flag" => Some("province"),
		"set_ruler_flag" | "has_ruler_flag" | "clr_ruler_flag" | "had_ruler_flag" => Some("ruler"),
		"set_heir_flag" | "has_heir_flag" | "clr_heir_flag" | "had_heir_flag" => Some("heir"),
		"set_consort_flag" | "has_consort_flag" | "clr_consort_flag" | "had_consort_flag" => {
			Some("consort")
		}
		_ => None,
	}
}

fn is_workspace_key_candidate(key: &str) -> bool {
	if key.is_empty() || key.len() > 128 {
		return false;
	}
	let mut chars = key.chars();
	let Some(first) = chars.next() else {
		return false;
	};
	if !matches!(first, 'A'..='Z' | 'a'..='z' | '_') {
		return false;
	}
	chars.all(|ch| matches!(ch, 'A'..='Z' | 'a'..='z' | '0'..='9' | '_' | ':' | '@' | '.'))
}

fn collect_workspace_scalars(files: &[ParsedScriptFile]) -> Vec<String> {
	let mut out = Vec::new();
	for file in files {
		for stmt in &file.ast.statements {
			collect_scalars_from_statement(stmt, &mut out);
		}
	}
	out.sort();
	out.dedup();
	out
}

fn collect_scalars_from_statement(stmt: &AstStatement, out: &mut Vec<String>) {
	match stmt {
		AstStatement::Assignment { value, .. } | AstStatement::Item { value, .. } => {
			collect_scalars_from_value(value, out)
		}
		AstStatement::Comment { .. } => {}
	}
}

fn collect_scalars_from_value(value: &AstValue, out: &mut Vec<String>) {
	match value {
		AstValue::Scalar { value, .. } => {
			if let ScalarValue::Identifier(text) = value
				&& is_workspace_scalar_candidate(text)
			{
				out.push(text.clone());
			}
		}
		AstValue::Block { items, .. } => {
			for item in items {
				collect_scalars_from_statement(item, out);
			}
		}
	}
}

fn is_workspace_scalar_candidate(value: &str) -> bool {
	if value.is_empty() || value.len() > 128 || value == "<parse-error>" {
		return false;
	}
	if !value
		.chars()
		.all(|ch| matches!(ch, 'A'..='Z' | 'a'..='z' | '0'..='9' | '_' | ':' | '@' | '.'))
	{
		return false;
	}
	let has_separator = value.contains('_') || value.contains('.');
	let has_upper = value.chars().any(|ch| ch.is_ascii_uppercase());
	has_separator || has_upper
}

/// The parse diagnostics of an open document. Under a scan root it has a
/// game path, and is read as `check` and a merge read it, the schema
/// settling a repair the syntax alone leaves open; elsewhere only by its
/// syntax.
fn document_parse_diagnostics(
	path: &Path,
	relative_path: Option<&GamePath>,
	text: &str,
) -> Vec<foch::game::eu4::script::parser::ParseDiagnostic> {
	match relative_path {
		Some(relative_path) => {
			foch::game::eu4::script::parse_cache::parse_clausewitz_for_path(relative_path, text)
				.diagnostics
		}
		None => {
			parse_clausewitz_statements(ScriptSyntax::for_physical_path(path), text).diagnostics
		}
	}
}

fn parse_diagnostics_for_text(
	path: &Path,
	relative_path: Option<&GamePath>,
	text: &str,
) -> Vec<Diagnostic> {
	document_parse_diagnostics(path, relative_path, text)
		.iter()
		.map(|item| parse_diagnostic(text, item))
		.chain(annotation_diagnostics_for_text(text))
		.collect()
}

/// A parse diagnostic under its stable code. One Foch repairs by itself is a
/// warning, still worth fixing in the source; one it cannot is an error.
fn parse_diagnostic(
	text: &str,
	item: &foch::game::eu4::script::parser::ParseDiagnostic,
) -> Diagnostic {
	let range = if item.span.end.offset > item.span.start.offset {
		editor_range(text, item.span.start.offset, item.span.end.offset)
	} else {
		None
	}
	.unwrap_or_else(|| lsp_range(item.span.start.line, item.span.start.column));
	let message = match (item.repair, &item.isolation) {
		(Some(repair), _) => format!(
			"{}; foch reads it as if it {}",
			item.message,
			repair.description()
		),
		(None, Some(_)) => format!("{}; a merge holds it for review", item.message),
		(None, None) => item.message.clone(),
	};
	Diagnostic {
		range,
		severity: Some(if item.repair.is_some() {
			DiagnosticSeverity::WARNING
		} else {
			DiagnosticSeverity::ERROR
		}),
		code: Some(NumberOrString::String(item.code.name().to_string())),
		source: Some("foch".to_string()),
		message,
		..Diagnostic::default()
	}
}

/// Quick fixes of the parse diagnostics in the requested range: each safe fix,
/// preferred, each unsafe one, and, when there are several safe fixes, one
/// that makes them all.
fn syntax_fix_code_actions(
	targets: &[ScanTarget],
	text: &str,
	params: &CodeActionParams,
) -> CodeActionResponse {
	let Ok(path) = params.text_document.uri.to_file_path() else {
		return Vec::new();
	};
	let relative_path = match match_scan_target(targets, &path) {
		Some((_, Ok(relative_path))) => Some(relative_path),
		_ => None,
	};
	let diagnostics = document_parse_diagnostics(&path, relative_path.as_deref(), text);
	let fixes = foch::repair::text_fixes(text, &diagnostics);
	let edit_of = |fix: &foch::repair::TextFix| {
		Some(LspTextEdit {
			range: editor_range(text, fix.edit.offset, fix.edit.offset + fix.edit.remove)?,
			new_text: fix.edit.insert.to_string(),
		})
	};
	let action = |title: String, edits: Vec<LspTextEdit>, preferred: bool| {
		CodeActionOrCommand::CodeAction(CodeAction {
			title,
			kind: Some(CodeActionKind::QUICKFIX),
			diagnostics: None,
			edit: Some(WorkspaceEdit {
				changes: Some(HashMap::from([(params.text_document.uri.clone(), edits)])),
				..WorkspaceEdit::default()
			}),
			command: None,
			is_preferred: Some(preferred),
			disabled: None,
			data: None,
		})
	};
	let mut actions = Vec::new();
	for fix in &fixes {
		let Some(range) = editor_range(text, fix.start, fix.end.max(fix.start)) else {
			continue;
		};
		if range.end.line < params.range.start.line || params.range.end.line < range.start.line {
			continue;
		}
		let Some(edit) = edit_of(fix) else {
			continue;
		};
		let title = if fix.safe {
			format!("Fix [{}]: {}", fix.code.name(), fix.title)
		} else {
			format!("Fix (unsafe) [{}]: {}", fix.code.name(), fix.title)
		};
		actions.push(action(title, vec![edit], fix.safe));
	}
	let all_safe = fixes
		.iter()
		.filter(|fix| fix.safe)
		.map(edit_of)
		.collect::<Option<Vec<_>>>()
		.unwrap_or_default();
	if all_safe.len() > 1 && !actions.is_empty() {
		actions.push(action(
			format!("Fix all {} syntax errors foch repairs", all_safe.len()),
			all_safe,
			false,
		));
	}
	actions
}

fn annotation_diagnostics_for_text(text: &str) -> Vec<Diagnostic> {
	// Spans are read by byte offset below, so any valid relative path works.
	let path = RelPath::new("annotations.txt").expect("valid relative path");
	foch_annotation::extract(&path, text, &ANNOTATIONS)
		.diagnostics
		.into_iter()
		// The native parser already publishes these through the existing path.
		.filter(|diagnostic| diagnostic.code != foch_annotation::Code::Parse)
		.filter_map(|diagnostic| {
			Some(Diagnostic {
				range: editor_range(
					text,
					diagnostic.span.start.offset,
					diagnostic.span.end.offset,
				)?,
				severity: Some(match diagnostic.severity {
					foch_annotation::Severity::Error => DiagnosticSeverity::ERROR,
					foch_annotation::Severity::Warning => DiagnosticSeverity::WARNING,
				}),
				code: serde_json::to_value(diagnostic.code).ok().and_then(|code| {
					code.as_str()
						.map(|code| NumberOrString::String(code.to_owned()))
				}),
				source: Some("foch-annotation".to_owned()),
				message: diagnostic.message,
				..Diagnostic::default()
			})
		})
		.collect()
}

/// Annotation completions; `Some`, even empty, claims the cursor position.
fn annotation_completions(text: &str, position: Position) -> Option<Vec<SchemaCompletion>> {
	let offset = byte_offset(text, editor_position(position))?;
	let items = foch_annotation::editor::completions(text, offset, &ANNOTATIONS)?;
	Some(
		items
			.into_iter()
			.map(|item| SchemaCompletion {
				label: item.label,
				insert_text: item.insert_text,
				kind: SchemaCompletionKind::Field,
				detail: item.detail,
			})
			.collect(),
	)
}

fn annotation_hover(text: &str, position: EditorPosition) -> Option<SchemaHover> {
	let offset = byte_offset(text, position)?;
	let hover = foch_annotation::editor::hover(text, offset, &ANNOTATIONS)?;
	Some(SchemaHover {
		markdown: hover.markdown,
		range: EditorRange {
			start: position_at(text, hover.range.start)?,
			end: position_at(text, hover.range.end)?,
		},
	})
}

fn editor_range(text: &str, start: usize, end: usize) -> Option<Range> {
	Some(lsp_range_from_editor(EditorRange {
		start: position_at(text, start)?,
		end: position_at(text, end)?,
	}))
}

fn finding_to_diagnostic(finding: &Finding) -> Diagnostic {
	let severity = match finding.severity {
		Severity::Error => DiagnosticSeverity::ERROR,
		Severity::Warning => DiagnosticSeverity::WARNING,
		Severity::Info => DiagnosticSeverity::INFORMATION,
	};
	let mut message = finding.message.clone();
	if let Some(evidence) = finding.evidence.as_ref()
		&& !evidence.is_empty()
	{
		message.push('\n');
		message.push_str(evidence);
	}
	Diagnostic {
		range: lsp_range(finding.line.unwrap_or(1), finding.column.unwrap_or(1)),
		severity: Some(severity),
		code: Some(NumberOrString::String(finding.rule_id.clone())),
		source: Some("foch".to_string()),
		message,
		..Diagnostic::default()
	}
}

fn lsp_range(line: usize, column: usize) -> Range {
	let line = line.saturating_sub(1) as u32;
	let start = column.saturating_sub(1) as u32;
	Range {
		start: Position {
			line,
			character: start,
		},
		end: Position {
			line,
			character: start.saturating_add(1),
		},
	}
}

fn range_start(range: &Range) -> (u32, u32) {
	(range.start.line, range.start.character)
}

fn resolve_definition_locations(
	snapshot: &WorkspaceSnapshot,
	targets: &[ScanTarget],
	uri: &Url,
	text: &str,
	position: Position,
) -> Option<Vec<Location>> {
	let session = snapshot.session.as_ref()?;
	let path = uri.to_file_path().ok()?;
	// A document without a game path was told so by its diagnostics.
	let (target, Ok(relative_path)) = match_scan_target(targets, &path)? else {
		return None;
	};
	let mod_id = matched_scan_target_mod_id(targets, target);
	let line = text.lines().nth(position.line as usize)?;
	let cursor = position.character as usize;
	let (token, _token_start, _) = extract_token_at_cursor(line, cursor)?;
	let (assignment_key, key_start, key_end, on_value_side) =
		assignment_context_at_cursor(line, cursor)?;
	let mut locations = Vec::new();

	if !on_value_side && cursor >= key_start && cursor <= key_end {
		let current_column = key_start + 1;
		for reference in &session.index.references {
			if reference.mod_id != mod_id
				|| reference.path != relative_path
				|| reference.line != position.line as usize + 1
				|| reference.column != current_column
				|| reference.name != assignment_key
			{
				continue;
			}
			for target in resolve_symbol_reference_targets(&session.index, reference) {
				if let Some(definition) = session.index.definitions.get(target)
					&& let Some(location) = definition_location(
						session,
						&definition.mod_id,
						&definition.path,
						definition.line,
						definition.column,
					) {
					locations.push(location);
				}
			}
		}
	} else if on_value_side {
		if assignment_key == "id" {
			for definition in session.find_definitions(&token, Some(FochSymbolKind::Event)) {
				if let Some(location) = definition_location(
					session,
					&definition.mod_id,
					&definition.path,
					definition.line,
					definition.column,
				) {
					locations.push(location);
				}
			}
		} else if is_localisation_reference_key(&assignment_key, &token) {
			for definition in &session.index.localisation_definitions {
				if definition.key != token {
					continue;
				}
				if let Some(location) = definition_location(
					session,
					&definition.mod_id,
					&definition.path,
					definition.line,
					definition.column,
				) {
					locations.push(location);
				}
			}
		} else if let Some(flag_kind) = flag_value_kind(assignment_key.as_str()) {
			let mut found_definition = false;
			for usage in &session.index.scalar_assignments {
				if usage.value != token || flag_value_kind(usage.key.as_str()) != Some(flag_kind) {
					continue;
				}
				if is_flag_definition_key(usage.key.as_str()) {
					found_definition = true;
					if let Some(location) = definition_location(
						session,
						&usage.mod_id,
						&usage.path,
						usage.line,
						usage.column,
					) {
						locations.push(location);
					}
				}
			}
			if !found_definition {
				for usage in &session.index.scalar_assignments {
					if usage.value != token
						|| flag_value_kind(usage.key.as_str()) != Some(flag_kind)
					{
						continue;
					}
					if let Some(location) = definition_location(
						session,
						&usage.mod_id,
						&usage.path,
						usage.line,
						usage.column,
					) {
						locations.push(location);
					}
				}
			}
		}
	}

	dedup_locations(&mut locations);
	if locations.is_empty() {
		None
	} else {
		Some(locations)
	}
}

fn resolve_reference_locations(
	snapshot: &WorkspaceSnapshot,
	targets: &[ScanTarget],
	uri: &Url,
	text: &str,
	position: Position,
	include_declaration: bool,
) -> Option<Vec<Location>> {
	let session = snapshot.session.as_ref()?;
	let path = uri.to_file_path().ok()?;
	// A document without a game path was told so by its diagnostics.
	let (target, Ok(relative_path)) = match_scan_target(targets, &path)? else {
		return None;
	};
	let mod_id = matched_scan_target_mod_id(targets, target);
	let line = text.lines().nth(position.line as usize)?;
	let cursor = position.character as usize;
	let (token, _token_start, _) = extract_token_at_cursor(line, cursor)?;
	let assignment = assignment_context_at_cursor(line, cursor);

	if let Some(locations) = flag_reference_locations(session, assignment.as_ref(), &token) {
		return Some(locations);
	}
	if let Some(locations) =
		localisation_reference_locations(session, assignment.as_ref(), &token, include_declaration)
	{
		return Some(locations);
	}

	let target_indices = symbol_target_indices_at_cursor(
		session,
		uri,
		&mod_id,
		&relative_path,
		position,
		&token,
		assignment.as_ref(),
	)?;
	let mut locations = Vec::new();
	if include_declaration {
		for target in &target_indices {
			let Some(definition) = session.index.definitions.get(*target) else {
				continue;
			};
			if let Some(location) = definition_location(
				session,
				&definition.mod_id,
				&definition.path,
				definition.line,
				definition.column,
			) {
				locations.push(location);
			}
		}
	}
	for reference in &session.index.references {
		let resolved = resolve_symbol_reference_targets(&session.index, reference);
		if resolved
			.iter()
			.any(|target| target_indices.contains(target))
			&& let Some(location) = definition_location(
				session,
				&reference.mod_id,
				&reference.path,
				reference.line,
				reference.column,
			) {
			locations.push(location);
		}
	}
	dedup_locations(&mut locations);
	if locations.is_empty() {
		None
	} else {
		Some(locations)
	}
}

/// The definitions the symbol at the cursor names. A reference matches only
/// in the document's own scan root (`mod_id`): another root can hold the same
/// game path with a different symbol at the same position.
fn symbol_target_indices_at_cursor(
	session: &WorkspaceSession,
	uri: &Url,
	mod_id: &str,
	relative_path: &GamePath,
	position: Position,
	token: &str,
	assignment: Option<&(String, usize, usize, bool)>,
) -> Option<HashSet<usize>> {
	let line_number = position.line as usize + 1;
	let cursor = position.character as usize;
	if let Some((assignment_key, _key_start, _key_end, true)) = assignment
		&& assignment_key == "id"
	{
		let targets = event_definition_indices(session, token);
		return (!targets.is_empty()).then_some(targets);
	}

	let mut targets = HashSet::new();
	for (idx, definition) in session.index.definitions.iter().enumerate() {
		if !definition_matches_cursor(session, definition, uri, line_number, cursor) {
			continue;
		}
		targets.insert(idx);
	}
	if !targets.is_empty() {
		return Some(targets);
	}

	let Some((assignment_key, key_start, _key_end, false)) = assignment else {
		return None;
	};
	let current_column = key_start + 1;
	for reference in &session.index.references {
		if reference.mod_id != mod_id
			|| *reference.path != *relative_path
			|| reference.line != line_number
			|| reference.column != current_column
			|| reference.name != *assignment_key
		{
			continue;
		}
		for target in resolve_symbol_reference_targets(&session.index, reference) {
			targets.insert(target);
		}
		if targets.is_empty() {
			for target in fallback_symbol_targets(session, reference.kind, &reference.name) {
				targets.insert(target);
			}
		}
	}
	(!targets.is_empty()).then_some(targets)
}

fn definition_matches_cursor(
	session: &WorkspaceSession,
	definition: &SymbolDefinition,
	uri: &Url,
	line_number: usize,
	cursor: usize,
) -> bool {
	if definition.line != line_number {
		return false;
	}
	let Some(location) = definition_location(
		session,
		&definition.mod_id,
		&definition.path,
		definition.line,
		definition.column,
	) else {
		return false;
	};
	if &location.uri != uri {
		return false;
	}
	let start = definition.column.saturating_sub(1);
	let end = start.saturating_add(definition.local_name.len().max(1));
	cursor >= start && cursor <= end
}

fn event_definition_indices(session: &WorkspaceSession, name: &str) -> HashSet<usize> {
	let mut targets = HashSet::new();
	for (idx, definition) in session.index.definitions.iter().enumerate() {
		if definition.kind != FochSymbolKind::Event {
			continue;
		}
		if event_name_matches(definition.name.as_str(), name) {
			targets.insert(idx);
		}
	}
	targets
}

fn event_name_matches(definition_name: &str, reference_name: &str) -> bool {
	if definition_name == reference_name {
		return true;
	}
	has_dotted_suffix(definition_name, reference_name)
		|| has_dotted_suffix(reference_name, definition_name)
}

fn has_dotted_suffix(full_name: &str, bare_name: &str) -> bool {
	full_name.len() > bare_name.len()
		&& full_name.ends_with(bare_name)
		&& full_name
			.as_bytes()
			.get(full_name.len() - bare_name.len() - 1)
			== Some(&b'.')
}

fn fallback_symbol_targets(
	session: &WorkspaceSession,
	kind: FochSymbolKind,
	name: &str,
) -> Vec<usize> {
	session
		.index
		.definitions
		.iter()
		.enumerate()
		.filter_map(|(idx, definition)| {
			(definition.kind == kind && (definition.local_name == name || definition.name == name))
				.then_some(idx)
		})
		.collect()
}

fn flag_reference_locations(
	session: &WorkspaceSession,
	assignment: Option<&(String, usize, usize, bool)>,
	token: &str,
) -> Option<Vec<Location>> {
	let Some((assignment_key, _, _, true)) = assignment else {
		return None;
	};
	let flag_kind = flag_value_kind(assignment_key.as_str())?;
	let mut locations = Vec::new();
	for usage in &session.index.scalar_assignments {
		if usage.value != token || flag_value_kind(usage.key.as_str()) != Some(flag_kind) {
			continue;
		}
		if let Some(location) = definition_location(
			session,
			&usage.mod_id,
			&usage.path,
			usage.line,
			usage.column,
		) {
			locations.push(location);
		}
	}
	dedup_locations(&mut locations);
	(!locations.is_empty()).then_some(locations)
}

fn localisation_reference_locations(
	session: &WorkspaceSession,
	assignment: Option<&(String, usize, usize, bool)>,
	token: &str,
	include_declaration: bool,
) -> Option<Vec<Location>> {
	let Some((assignment_key, _, _, true)) = assignment else {
		return None;
	};
	if !is_localisation_reference_key(assignment_key, token) {
		return None;
	}
	let mut locations = Vec::new();
	if include_declaration {
		for definition in &session.index.localisation_definitions {
			if definition.key != token {
				continue;
			}
			if let Some(location) = definition_location(
				session,
				&definition.mod_id,
				&definition.path,
				definition.line,
				definition.column,
			) {
				locations.push(location);
			}
		}
	}
	for usage in &session.index.scalar_assignments {
		if usage.value != token || !is_localisation_reference_key(&usage.key, token) {
			continue;
		}
		if let Some(location) = definition_location(
			session,
			&usage.mod_id,
			&usage.path,
			usage.line,
			usage.column,
		) {
			locations.push(location);
		}
	}
	for reference in &session.index.resource_references {
		if reference.value != token {
			continue;
		}
		if let Some(location) = definition_location(
			session,
			&reference.mod_id,
			&reference.path,
			reference.line,
			reference.column,
		) {
			locations.push(location);
		}
	}
	dedup_locations(&mut locations);
	(!locations.is_empty()).then_some(locations)
}

fn document_symbols(
	snapshot: &WorkspaceSnapshot,
	targets: &[ScanTarget],
	uri: &Url,
) -> Option<Vec<SymbolInformation>> {
	let session = snapshot.session.as_ref()?;
	let path = uri.to_file_path().ok()?;
	// Symbols are matched by URI; the document only has to lie in a scan root.
	let (_target, _game_path) = match_scan_target(targets, &path)?;
	let mut symbols = collect_symbol_information(session)
		.into_iter()
		.filter(|symbol| symbol.location.uri == *uri)
		.collect::<Vec<_>>();
	sort_symbol_information(&mut symbols);
	Some(symbols)
}

fn workspace_symbols(snapshot: &WorkspaceSnapshot, query: &str) -> Vec<SymbolInformation> {
	let Some(session) = snapshot.session.as_ref() else {
		return Vec::new();
	};
	let query = query.to_ascii_lowercase();
	let mut symbols = collect_symbol_information(session)
		.into_iter()
		.filter(|symbol| symbol_matches_query(symbol, &query))
		.collect::<Vec<_>>();
	sort_symbol_information(&mut symbols);
	symbols.truncate(500);
	symbols
}

fn code_action_context_allows_quickfix(params: &CodeActionParams) -> bool {
	params
		.context
		.only
		.as_ref()
		.is_none_or(|kinds| kinds.contains(&CodeActionKind::QUICKFIX))
}

fn localisation_stub_code_actions(
	targets: &[ScanTarget],
	params: &CodeActionParams,
) -> CodeActionResponse {
	let Ok(path) = params.text_document.uri.to_file_path() else {
		return Vec::new();
	};
	let Some((target, _)) = match_scan_target(targets, &path) else {
		return Vec::new();
	};
	if target.role != TargetRole::Mod {
		return Vec::new();
	}

	let mut actions = Vec::new();
	let mut seen = HashSet::new();
	for diagnostic in &params.context.diagnostics {
		if !is_missing_localisation_diagnostic(diagnostic) {
			continue;
		}
		let Some(key) = missing_localisation_key(diagnostic) else {
			continue;
		};
		if !seen.insert(key.clone()) {
			continue;
		}
		actions.push(CodeActionOrCommand::CodeAction(CodeAction {
			title: format!("Create localisation stub for `{key}`"),
			kind: Some(CodeActionKind::QUICKFIX),
			diagnostics: Some(vec![diagnostic.clone()]),
			edit: None,
			command: Some(Command::new(
				format!("Create localisation stub for `{key}`"),
				"foch.createLocalisationStub".to_string(),
				Some(vec![
					serde_json::json!(params.text_document.uri.as_str()),
					serde_json::json!(key),
				]),
			)),
			is_preferred: Some(true),
			disabled: None,
			data: None,
		}));
	}
	actions
}

fn is_missing_localisation_diagnostic(diagnostic: &Diagnostic) -> bool {
	matches!(
		diagnostic.code.as_ref(),
		Some(NumberOrString::String(code)) if code == "missing-localisation"
	)
}

fn missing_localisation_key(diagnostic: &Diagnostic) -> Option<String> {
	let key = diagnostic
		.message
		.strip_prefix("localisation key not found: ")?
		.trim();
	(!key.is_empty()).then(|| key.to_string())
}

fn collect_symbol_information(session: &WorkspaceSession) -> Vec<SymbolInformation> {
	let mut symbols = Vec::new();
	for definition in &session.index.definitions {
		let Some(location) = definition_location(
			session,
			&definition.mod_id,
			&definition.path,
			definition.line,
			definition.column,
		) else {
			continue;
		};
		symbols.push(make_symbol_information(
			symbol_display_name(definition),
			lsp_symbol_kind_for_foch(definition.kind),
			location,
			Some(definition.kind.as_str().to_string()),
		));
	}
	for definition in &session.index.localisation_definitions {
		let Some(location) = definition_location(
			session,
			&definition.mod_id,
			&definition.path,
			definition.line,
			definition.column,
		) else {
			continue;
		};
		symbols.push(make_symbol_information(
			definition.key.clone(),
			LspSymbolKind::STRING,
			location,
			Some("localisation".to_string()),
		));
	}
	for definition in &session.index.ui_definitions {
		let Some(location) = definition_location(
			session,
			&definition.mod_id,
			&definition.path,
			definition.line,
			definition.column,
		) else {
			continue;
		};
		symbols.push(make_symbol_information(
			definition.name.clone(),
			LspSymbolKind::OBJECT,
			location,
			Some("ui".to_string()),
		));
	}
	symbols
}

#[allow(deprecated)]
fn make_symbol_information(
	name: String,
	kind: LspSymbolKind,
	location: Location,
	container_name: Option<String>,
) -> SymbolInformation {
	SymbolInformation {
		name,
		kind,
		tags: None,
		deprecated: None,
		location,
		container_name,
	}
}

fn lsp_symbol_kind_for_foch(kind: FochSymbolKind) -> LspSymbolKind {
	match kind {
		FochSymbolKind::ScriptedEffect | FochSymbolKind::ScriptedTrigger => LspSymbolKind::FUNCTION,
		FochSymbolKind::Event => LspSymbolKind::EVENT,
		FochSymbolKind::Decision | FochSymbolKind::DiplomaticAction => LspSymbolKind::METHOD,
		FochSymbolKind::TriggeredModifier => LspSymbolKind::VARIABLE,
	}
}

fn symbol_display_name(definition: &SymbolDefinition) -> String {
	if definition.kind == FochSymbolKind::Event {
		definition.name.clone()
	} else {
		definition.local_name.clone()
	}
}

fn symbol_matches_query(symbol: &SymbolInformation, query: &str) -> bool {
	if query.is_empty() {
		return true;
	}
	symbol.name.to_ascii_lowercase().contains(query)
		|| symbol
			.container_name
			.as_deref()
			.unwrap_or_default()
			.to_ascii_lowercase()
			.contains(query)
}

fn sort_symbol_information(symbols: &mut [SymbolInformation]) {
	symbols.sort_by(|left, right| {
		left.name
			.cmp(&right.name)
			.then_with(|| left.location.uri.as_str().cmp(right.location.uri.as_str()))
			.then_with(|| {
				range_start(&left.location.range).cmp(&range_start(&right.location.range))
			})
	});
}

fn definition_location(
	session: &WorkspaceSession,
	mod_id: &str,
	relative_path: &GamePath,
	line: usize,
	column: usize,
) -> Option<Location> {
	let absolute_path = session.resolve_path(mod_id, relative_path)?;
	let uri = Url::from_file_path(absolute_path).ok()?;
	Some(Location {
		uri,
		range: lsp_range(line, column),
	})
}

fn dedup_locations(locations: &mut Vec<Location>) {
	let mut seen = HashSet::new();
	locations.retain(|location| {
		let key = format!(
			"{}:{}:{}",
			location.uri, location.range.start.line, location.range.start.character
		);
		seen.insert(key)
	});
}

/// The innermost scan target holding the physical file `path`, and the game
/// path of that file under the target's root, or why its name has none.
fn match_scan_target<'a>(
	targets: &'a [ScanTarget],
	path: &Path,
) -> Option<(
	&'a ScanTarget,
	std::result::Result<GamePathBuf, GamePathError>,
)> {
	let mut best: Option<(usize, &ScanTarget)> = None;
	for target in targets {
		if !path.starts_with(&target.path) {
			continue;
		}
		let len = target.path.components().count();
		match best {
			Some((best_len, _)) if best_len >= len => {}
			_ => best = Some((len, target)),
		}
	}
	best.map(|(_, target)| (target, GamePathBuf::from_physical(&target.path, path)))
}

fn assignment_context_at_cursor(line: &str, cursor: usize) -> Option<(String, usize, usize, bool)> {
	let (_, token_start, token_end) = extract_token_at_cursor(line, cursor)?;
	let chars: Vec<char> = line.chars().collect();

	let mut after = token_end;
	while after < chars.len() && chars[after].is_whitespace() {
		after += 1;
	}
	if after < chars.len() && chars[after] == '=' {
		let key = chars[token_start..token_end].iter().collect();
		return Some((key, token_start, token_end, false));
	}

	let eq_idx = chars[..token_start].iter().rposition(|ch| *ch == '=')?;
	let mut end = eq_idx;
	while end > 0 && chars[end - 1].is_whitespace() {
		end -= 1;
	}
	let mut start = end;
	while start > 0 && is_identifier_char(chars[start - 1]) {
		start -= 1;
	}
	if start == end {
		return None;
	}
	Some((chars[start..end].iter().collect(), start, end, true))
}

fn extract_token_at_cursor(line: &str, cursor: usize) -> Option<(String, usize, usize)> {
	let chars: Vec<char> = line.chars().collect();
	if chars.is_empty() {
		return None;
	}
	let mut idx = cursor.min(chars.len().saturating_sub(1));
	if !is_identifier_char(chars[idx]) {
		if idx == 0 || !is_identifier_char(chars[idx - 1]) {
			return None;
		}
		idx -= 1;
	}
	let mut start = idx;
	while start > 0 && is_identifier_char(chars[start - 1]) {
		start -= 1;
	}
	let mut end = idx + 1;
	while end < chars.len() && is_identifier_char(chars[end]) {
		end += 1;
	}
	Some((chars[start..end].iter().collect(), start, end))
}

#[cfg(test)]
fn assignment_key_on_line(line: &str) -> Option<(String, usize, usize, usize)> {
	let chars: Vec<char> = line.chars().collect();
	let eq_idx = chars.iter().position(|ch| *ch == '=')?;
	let mut end = eq_idx;
	while end > 0 && chars[end - 1].is_whitespace() {
		end -= 1;
	}
	let mut start = end;
	while start > 0 && is_identifier_char(chars[start - 1]) {
		start -= 1;
	}
	if start == end {
		return None;
	}
	Some((chars[start..end].iter().collect(), start, end, eq_idx))
}

fn is_flag_definition_key(key: &str) -> bool {
	matches!(
		key,
		"set_global_flag"
			| "set_country_flag"
			| "set_province_flag"
			| "set_permanent_province_flag"
			| "set_ruler_flag"
			| "set_heir_flag"
			| "set_consort_flag"
	)
}

fn is_localisation_reference_key(key: &str, value: &str) -> bool {
	match key {
		"tooltip" | "custom_tooltip" | "localisation_key" | "title" | "desc" => true,
		"name" => looks_like_localisation_name(value),
		_ => false,
	}
}

fn looks_like_localisation_name(value: &str) -> bool {
	value.contains('.')
		|| value.chars().any(|ch| ch.is_ascii_uppercase())
		|| value.ends_with("_title")
		|| value.ends_with("_desc")
		|| value.ends_with("_tt")
		|| value.ends_with("_tooltip")
}

/// Whether the document is a project manifest: the one the client named, or
/// a file the manifest is named after.
fn is_manifest_document(path: &Path, manifest_path: Option<&Path>) -> bool {
	if let Some(manifest) = manifest_path
		&& (manifest == path || same_file(manifest, path))
	{
		return true;
	}
	path.file_name().and_then(|name| name.to_str()) == Some("foch.toml")
}

/// Whether two paths name the same file.
fn same_file(left: &Path, right: &Path) -> bool {
	match (left.canonicalize(), right.canonicalize()) {
		(Ok(left), Ok(right)) => left == right,
		_ => false,
	}
}

/// The project manifest the client plays with, when it named one.
fn project_manifest_path() -> Option<PathBuf> {
	std::env::var_os("FOCH_LSP_PROJECT_MANIFEST")
		.map(PathBuf::from)
		.filter(|path| path.is_file())
}

/// The roots the server reads, and why it could not read them.
fn resolve_scan_targets(params: &InitializeParams) -> std::result::Result<Vec<ScanTarget>, String> {
	if std::env::var_os("FOCH_LSP_PROJECT_MANIFEST").is_some() {
		return scan_targets_from_project_manifest_env();
	}

	match scan_targets_from_env() {
		Ok(targets) if !targets.is_empty() => Ok(targets),
		Ok(_) | Err(_) => Ok(scan_targets_from_workspace(params)),
	}
}

fn scan_targets_from_project_manifest_env() -> std::result::Result<Vec<ScanTarget>, String> {
	let raw = match std::env::var("FOCH_LSP_PROJECT_MANIFEST") {
		Ok(value) => value,
		Err(std::env::VarError::NotPresent) => return Ok(Vec::new()),
		Err(err) => return Err(format!("read FOCH_LSP_PROJECT_MANIFEST failed: {err}")),
	};
	let manifest_path = PathBuf::from(raw);
	let config = load_or_init_config()
		.map(|(config, _path)| config)
		.unwrap_or_else(|_| Config::default());
	scan_targets_from_project_manifest_path(manifest_path, config)
}

fn scan_targets_from_project_manifest_path(
	manifest_path: PathBuf,
	config: Config,
) -> std::result::Result<Vec<ScanTarget>, String> {
	let request = InputRequest::new(InputSource::Manifest(manifest_path), config);
	let targets = resolve_input_targets(&request, true)
		.map_err(|err| format!("resolve FOCH_LSP_PROJECT_MANIFEST failed: {err}"))?;
	Ok(dedup_scan_targets(
		targets
			.into_iter()
			.map(|target| ScanTarget {
				path: target.path,
				role: match target.role {
					InputTargetRole::Game => TargetRole::Game,
					InputTargetRole::Mod => TargetRole::Mod,
				},
				mod_id: target.mod_id,
			})
			.collect(),
	))
}

fn scan_targets_from_env() -> std::result::Result<Vec<ScanTarget>, String> {
	let raw = match std::env::var("FOCH_LSP_TARGETS_JSON") {
		Ok(value) => value,
		Err(std::env::VarError::NotPresent) => return Ok(Vec::new()),
		Err(err) => return Err(format!("read FOCH_LSP_TARGETS_JSON failed: {err}")),
	};

	parse_scan_targets_json(&raw)
}

fn parse_scan_targets_json(raw: &str) -> std::result::Result<Vec<ScanTarget>, String> {
	let parsed: Vec<EnvScanTarget> = serde_json::from_str(raw)
		.map_err(|err| format!("parse FOCH_LSP_TARGETS_JSON failed: {err}"))?;
	let mut targets = Vec::new();
	for item in parsed {
		let path = PathBuf::from(item.path);
		if path.is_dir() {
			targets.push(ScanTarget {
				path,
				role: item.role,
				mod_id: None,
			});
		}
	}
	Ok(dedup_scan_targets(targets))
}

fn scan_targets_from_workspace(params: &InitializeParams) -> Vec<ScanTarget> {
	let mut targets = Vec::new();
	if let Some(folders) = params.workspace_folders.as_ref() {
		for folder in folders {
			if let Ok(path) = folder.uri.to_file_path() {
				targets.push(ScanTarget {
					path,
					role: TargetRole::Mod,
					mod_id: None,
				});
			}
		}
	}
	if targets.is_empty()
		&& let Some(root_uri) = params.root_uri.as_ref()
		&& let Ok(path) = root_uri.to_file_path()
	{
		targets.push(ScanTarget {
			path,
			role: TargetRole::Mod,
			mod_id: None,
		});
	}

	dedup_scan_targets(targets)
}

/// Keeps the first target for each root; roots compare as host paths.
fn dedup_scan_targets(targets: Vec<ScanTarget>) -> Vec<ScanTarget> {
	let mut seen = HashSet::<PathBuf>::new();
	targets
		.into_iter()
		.filter(|item| seen.insert(item.path.clone()))
		.collect()
}

fn completion_from_definition(
	kind: &FochSymbolKind,
	local_name: &str,
	full_name: &str,
) -> (String, CompletionItemKind, String) {
	match kind {
		FochSymbolKind::ScriptedEffect => (
			local_name.to_string(),
			CompletionItemKind::FUNCTION,
			"workspace scripted effect".to_string(),
		),
		FochSymbolKind::ScriptedTrigger => (
			local_name.to_string(),
			CompletionItemKind::FUNCTION,
			"workspace scripted trigger".to_string(),
		),
		FochSymbolKind::Event => (
			full_name.to_string(),
			CompletionItemKind::EVENT,
			"workspace event id".to_string(),
		),
		FochSymbolKind::Decision => (
			local_name.to_string(),
			CompletionItemKind::FUNCTION,
			"workspace decision".to_string(),
		),
		FochSymbolKind::DiplomaticAction => (
			local_name.to_string(),
			CompletionItemKind::FUNCTION,
			"workspace diplomatic action".to_string(),
		),
		FochSymbolKind::TriggeredModifier => (
			local_name.to_string(),
			CompletionItemKind::VARIABLE,
			"workspace triggered modifier".to_string(),
		),
	}
}

/// The script files under `root` the workspace index reads. A directory the
/// walk cannot read is reported in `warnings`.
fn collect_semantic_script_files(root: &Path, warnings: &mut Vec<String>) -> Vec<PathBuf> {
	let targets = [
		"events",
		"decisions",
		"common/scripted_effects",
		"common/scripted_triggers",
		"common/diplomatic_actions",
		"common/triggered_modifiers",
		"common/defines",
		"common/country_tags",
		"common/cultures",
		"customizable_localization",
		"interface",
		"common/interface",
		"gfx",
	];
	let file_targets = ["common/graphicalculturetype.txt"];

	let mut files = Vec::new();
	for target in targets {
		let dir = root.join(target);
		if !dir.is_dir() {
			continue;
		}
		for entry in WalkDir::new(dir) {
			let entry = match entry {
				Ok(entry) => entry,
				Err(error) => {
					warnings.push(format!(
						"foch lsp: not indexing under {}: {error}",
						root.display()
					));
					continue;
				}
			};
			if !entry.file_type().is_file() {
				continue;
			}
			let path = entry.path();
			if path
				.extension()
				.and_then(|ext| ext.to_str())
				.is_some_and(|ext| {
					ext.eq_ignore_ascii_case("txt") || ext.eq_ignore_ascii_case("lua")
				}) {
				files.push(path.to_path_buf());
			}
		}
	}
	for target in file_targets {
		let path = root.join(target);
		if path.is_file() {
			files.push(path);
		}
	}

	files.sort();
	files.dedup();
	files
}

fn select_completion_candidates(
	static_candidates: &[CompletionCandidate],
	workspace_candidates: &[CompletionCandidate],
	context: CompletionContext,
	prefix_lower: &str,
) -> Vec<CompletionCandidate> {
	if prefix_lower.is_empty() {
		return match context {
			CompletionContext::FlagValue => workspace_candidates
				.iter()
				.filter(|item| is_flag_completion_candidate(item))
				.cloned()
				.collect(),
			CompletionContext::Default => static_candidates
				.iter()
				.filter(|item| {
					item.source == CandidateSource::Keyword
						|| item.source == CandidateSource::Literal
				})
				.cloned()
				.collect(),
		};
	}

	if prefix_lower.len() < 2 {
		let iter: Box<dyn Iterator<Item = &CompletionCandidate>> = match context {
			CompletionContext::FlagValue => Box::new(
				static_candidates
					.iter()
					.chain(workspace_candidates.iter())
					.filter(|item| {
						is_flag_completion_candidate(item)
							|| item.source == CandidateSource::Literal
							|| item.source == CandidateSource::Keyword
					}),
			),
			CompletionContext::Default => Box::new(static_candidates.iter()),
		};
		return iter
			.filter(|item| item.label.to_ascii_lowercase().starts_with(prefix_lower))
			.cloned()
			.collect();
	}

	static_candidates
		.iter()
		.chain(workspace_candidates.iter())
		.filter(|item| item.label.to_ascii_lowercase().starts_with(prefix_lower))
		.cloned()
		.collect()
}

fn is_flag_completion_candidate(item: &CompletionCandidate) -> bool {
	item.detail.starts_with("workspace ") && item.detail.ends_with(" flag")
}

fn extract_completion_prefix(text: &str, position: Position) -> String {
	let line = text
		.lines()
		.nth(position.line as usize)
		.map(str::to_string)
		.unwrap_or_default();
	let upto: String = line.chars().take(position.character as usize).collect();
	let chars: Vec<char> = upto.chars().collect();
	let mut start = chars.len();
	while start > 0 && is_identifier_char(chars[start - 1]) {
		start -= 1;
	}
	chars[start..].iter().collect()
}

fn detect_completion_context(text: &str, position: Position) -> CompletionContext {
	let line = text
		.lines()
		.nth(position.line as usize)
		.map(str::to_string)
		.unwrap_or_default();
	let upto: String = line.chars().take(position.character as usize).collect();
	let Some(key) = current_assignment_key(&upto) else {
		return CompletionContext::Default;
	};
	if flag_value_kind(key).is_some() {
		CompletionContext::FlagValue
	} else {
		CompletionContext::Default
	}
}

fn current_assignment_key(line_prefix: &str) -> Option<&str> {
	let eq = line_prefix.rfind('=')?;
	let before = line_prefix[..eq].trim_end();
	if before.is_empty() {
		return None;
	}
	let mut start = before.len();
	let bytes = before.as_bytes();
	while start > 0 {
		let ch = bytes[start - 1] as char;
		if is_identifier_char(ch) {
			start -= 1;
		} else {
			break;
		}
	}
	if start == before.len() {
		return None;
	}
	Some(&before[start..])
}

fn is_identifier_char(ch: char) -> bool {
	ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | ':' | '$' | '@' | '-')
}

mod rename;

#[cfg(test)]
mod hover_tests;

#[cfg(test)]
mod tests {
	use super::{
		CandidateSource, CompletionCandidate, CompletionContext, InitializationOptions, ScanTarget,
		TargetRole, assignment_key_on_line, build_workspace_snapshot,
		build_workspace_snapshot_with_schema, dedup_scan_targets, detect_completion_context,
		document_diagnostics, document_hover, document_symbols, extract_completion_prefix,
		game_file_diagnostics, localisation_stub_code_actions, match_scan_target,
		parse_diagnostics_for_text, parse_scan_targets_json, resolve_definition_locations,
		resolve_reference_locations, scan_targets_from_project_manifest_path,
		schema_completion_candidate, schema_completion_candidates_with_index, schema_diagnostic,
		schema_hover_view, select_completion_candidates, syntax_fix_code_actions,
		visible_diagnostics, workspace_symbols,
	};
	use foch::game::eu4::editor::schema::{
		EditorPosition, EditorRange, EditorSchema, SchemaCompletion, SchemaCompletionKind,
		SchemaDiagnostic as EditorSchemaDiagnostic, SchemaHover,
	};
	use foch::game::eu4::script::parser::parse_clausewitz_content;
	use foch::input::Config;
	use foch::model::{GamePath, Severity, test_support};
	use foch::playset::descriptor::descriptor_path_text;
	use std::fs;
	use std::path::{Path, PathBuf};
	use tempfile::TempDir;
	use tower_lsp::LanguageServer;
	use tower_lsp::lsp_types::{
		CodeActionContext, CodeActionOrCommand, CodeActionParams, CodeActionResponse,
		CompletionItemKind, Diagnostic, DiagnosticSeverity, HoverContents, MarkupKind,
		NumberOrString, PartialResultParams, Position, Range, TextDocumentIdentifier,
		TextEdit as LspTextEdit, Url, WorkDoneProgressParams,
	};

	#[test]
	fn completion_prefix_extracts_identifier_tail() {
		let text = "add_country_mod";
		let prefix = extract_completion_prefix(
			text,
			Position {
				line: 0,
				character: 15,
			},
		);
		assert_eq!(prefix, "add_country_mod");
	}

	#[test]
	fn test_annotation_completion_is_available_on_existing_schema_path() {
		let schema = load_lsp_schema();
		let source = "#test(time=1444.11.11, ta";
		let items = schema_completion_candidates_with_index(
			&schema,
			foch::model::GamePath::new("events/test.txt").unwrap(),
			source,
			Position {
				line: 0,
				character: source.len() as u32,
			},
			"ta",
			None,
		)
		.expect("annotation completions");
		assert_eq!(items.len(), 1);
		assert_eq!(items[0].label, "tag");
		assert_eq!(items[0].kind, CompletionItemKind::FIELD);
	}

	#[test]
	fn test_annotation_hover_is_available_on_existing_schema_path() {
		let schema = load_lsp_schema();
		let source = "#test(name=\"😀\", tag=SWE)";
		let info = document_hover(
			Path::new("events/test.txt"),
			Some(foch::model::GamePath::new("events/test.txt").unwrap()),
			source,
			EditorPosition {
				line: 0,
				character: 18,
			},
			Some(&schema),
			None,
		)
		.map(schema_hover_view)
		.expect("annotation hover");
		let HoverContents::Markup(markup) = info.contents else {
			panic!("Markdown hover");
		};
		assert_eq!(markup.kind, MarkupKind::Markdown);
		assert!(markup.value.contains("country tag"));
		assert_eq!(info.range.unwrap().start.character, 17);
	}

	#[test]
	fn test_annotation_diagnostics_share_collection_and_do_not_duplicate_native_parse_errors() {
		let path = Path::new("events/test.txt");
		let source = "#test(time=1444.11.11, tag=sweden)\ncountry_event = { id = test.1 hidden = yes is_triggered_only = yes }\n";
		let diagnostics = parse_diagnostics_for_text(path, None, source);
		assert_eq!(diagnostics.len(), 1);
		assert_eq!(diagnostics[0].source.as_deref(), Some("foch-annotation"));
		assert!(diagnostics[0].message.contains("tag"));
		assert_eq!(diagnostics[0].range.start.line, 0);

		let broken = "country_event =";
		let native = parse_clausewitz_content(
			foch::model::GamePath::new("events/test.txt").unwrap(),
			broken,
		);
		let diagnostics = parse_diagnostics_for_text(path, None, broken);
		assert!(!diagnostics.is_empty());
		assert_eq!(diagnostics.len(), native.diagnostics.len());
		assert!(
			diagnostics
				.iter()
				.all(|item| item.source.as_deref() == Some("foch"))
		);
	}

	#[test]
	fn test_annotation_workspace_diagnostics_use_current_source() {
		let tmp = TempDir::new().expect("temp dir");
		fs::create_dir_all(tmp.path().join("events")).expect("events directory");
		let path = tmp.path().join("events/test.txt");
		fs::write(
			&path,
			"#test(time=1444.11.11, tag=sweden)\ncountry_event = { id = test.1 hidden = yes is_triggered_only = yes }\n",
		)
		.expect("event");
		let snapshot = build_workspace_snapshot_with_schema(
			&[ScanTarget {
				path: tmp.path().to_path_buf(),
				role: TargetRole::Mod,
				mod_id: None,
			}],
			None,
		);
		let annotation_diagnostics = snapshot
			.diagnostics_by_path
			.values()
			.flatten()
			.filter(|item| item.source.as_deref() == Some("foch-annotation"))
			.count();
		let _ = &path;
		assert_eq!(annotation_diagnostics, 1);
	}

	#[test]
	fn unsaved_syntax_repair_clears_scanned_errors_without_duplicate_parse_findings() {
		let tmp = TempDir::new().expect("temp dir");
		let path = tmp.path().join("common/scripted_triggers/a.txt");
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		let broken = "a = { always = yes }\n}\n";
		fs::write(&path, broken).unwrap();
		let targets = [ScanTarget {
			path: tmp.path().to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		}];
		let snapshot = build_workspace_snapshot(&targets);
		let scanned = snapshot.diagnostics_by_path.get(&path).unwrap();
		assert_eq!(scanned.len(), 1, "{scanned:?}");
		assert_eq!(
			scanned[0].code,
			Some(NumberOrString::String("unmatched_closing_brace".into()))
		);
		let opened = document_diagnostics(&path, broken, Some(&snapshot), &targets, None);
		assert_eq!(opened, *scanned);
		let repaired = document_diagnostics(
			&path,
			"a = { always = yes }\n",
			Some(&snapshot),
			&targets,
			None,
		);
		assert!(repaired.is_empty(), "{repaired:?}");
		assert_eq!(fs::read_to_string(path).unwrap(), broken);
	}

	#[test]
	fn unsaved_edits_discard_old_schema_annotation_and_semantic_findings() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let path = tmp.path().join("events/a.txt");
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		let broken = format!(
			"#test(time=1444.11.11, tag=sweden)\n{}",
			fs::read_to_string(lsp_fixture_dir().join("events/diagnostics.txt")).unwrap()
		);
		fs::write(&path, &broken).unwrap();
		let targets = [ScanTarget {
			path: tmp.path().to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		}];
		let schema = load_lsp_schema();
		let snapshot = build_workspace_snapshot_with_schema(&targets, Some(schema.clone()));
		let opened = document_diagnostics(&path, &broken, Some(&snapshot), &targets, Some(&schema));
		assert!(
			opened
				.iter()
				.any(|diagnostic| diagnostic.source.as_deref() == Some("foch-annotation")),
			"{opened:?}"
		);
		assert!(
			opened
				.iter()
				.any(|diagnostic| diagnostic.code == Some(NumberOrString::String("V001".into()))),
			"{opened:?}"
		);
		let semantic = snapshot.semantic_diagnostics_by_path.get(&path).unwrap();
		assert!(!semantic.is_empty());
		assert!(
			semantic
				.iter()
				.all(|diagnostic| opened.contains(diagnostic))
		);
		let edited = document_diagnostics(
			&path,
			"namespace = sample\n",
			Some(&snapshot),
			&targets,
			Some(&schema),
		);
		assert!(edited.is_empty(), "{edited:?}");
	}

	#[test]
	fn schema_hover_mapping_preserves_markdown_and_range() {
		let hover = schema_hover_view(SchemaHover {
			markdown: "**country_event**".to_string(),
			range: EditorRange {
				start: EditorPosition {
					line: 3,
					character: 4,
				},
				end: EditorPosition {
					line: 3,
					character: 17,
				},
			},
		});
		let HoverContents::Markup(markup) = hover.contents else {
			panic!("expected markdown hover contents");
		};
		assert_eq!(markup.value, "**country_event**");
		assert_eq!(
			hover.range,
			Some(Range {
				start: Position {
					line: 3,
					character: 4,
				},
				end: Position {
					line: 3,
					character: 17,
				},
			})
		);
	}

	#[test]
	fn schema_completion_mapping_preserves_editor_semantics() {
		let cases = [
			(SchemaCompletionKind::Field, CompletionItemKind::FIELD),
			(SchemaCompletionKind::Function, CompletionItemKind::FUNCTION),
			(
				SchemaCompletionKind::EnumMember,
				CompletionItemKind::ENUM_MEMBER,
			),
			(SchemaCompletionKind::Value, CompletionItemKind::VALUE),
			(
				SchemaCompletionKind::Reference,
				CompletionItemKind::REFERENCE,
			),
		];
		for (schema_kind, lsp_kind) in cases {
			let candidate = schema_completion_candidate(SchemaCompletion {
				label: "sample".to_string(),
				insert_text: "sample = {}".to_string(),
				kind: schema_kind,
				detail: "schema detail".to_string(),
			});
			assert_eq!(candidate.label, "sample");
			assert_eq!(candidate.insert_text, "sample = {}");
			assert_eq!(candidate.kind, lsp_kind);
			assert_eq!(candidate.detail, "schema detail");
			assert_eq!(candidate.source, CandidateSource::Schema);
		}
	}

	#[test]
	fn schema_diagnostic_mapping_preserves_protocol_fields() {
		let diagnostic = schema_diagnostic(EditorSchemaDiagnostic {
			range: EditorRange {
				start: EditorPosition {
					line: 7,
					character: 2,
				},
				end: EditorPosition {
					line: 7,
					character: 8,
				},
			},
			severity: Some(Severity::Warning),
			code: Some("V007".to_string()),
			source: Some("cwtools".to_string()),
			message: "scope mismatch".to_string(),
		});
		assert_eq!(diagnostic.severity, Some(DiagnosticSeverity::WARNING));
		assert_eq!(
			diagnostic.code,
			Some(NumberOrString::String("V007".to_string()))
		);
		assert_eq!(diagnostic.source.as_deref(), Some("cwtools"));
		assert_eq!(diagnostic.message, "scope mismatch");
		assert_eq!(diagnostic.range.start.line, 7);
		assert_eq!(diagnostic.range.end.character, 8);
	}

	#[test]
	fn completion_prefix_stops_on_whitespace() {
		let text = "trigger = has_co";
		let prefix = extract_completion_prefix(
			text,
			Position {
				line: 0,
				character: 16,
			},
		);
		assert_eq!(prefix, "has_co");
	}

	#[test]
	fn env_targets_parse_json() {
		let tmp = TempDir::new().expect("temp dir");
		let json = serde_json::json!([
			{"path": tmp.path(), "role": "game"},
			{"path": "/nonexistent/nope", "role": "mod"},
		])
		.to_string();
		let targets = parse_scan_targets_json(&json).expect("parse targets json");
		assert!(!targets.is_empty());
		assert_eq!(targets[0].role, TargetRole::Game);
	}

	#[test]
	fn project_manifest_targets_resolve_for_lsp() {
		let tmp = TempDir::new().expect("temp dir");
		let game_root = tmp.path().join("game-root");
		let mod_root = tmp.path().join("local-mod");
		fs::create_dir_all(&game_root).expect("create game root");
		fs::create_dir_all(mod_root.join("common").join("scripted_effects"))
			.expect("create mod root");
		fs::write(
			mod_root.join("descriptor.mod"),
			format!(
				"name=\"local-mod\"\npath=\"{}\"\n",
				descriptor_path_text(&mod_root).expect("a temp directory has descriptor text")
			),
		)
		.expect("write descriptor");
		let manifest = tmp.path().join("foch.toml");
		fs::write(
			&manifest,
			r#"
[project]
game = "eu4"
game_path = "game-root"

[[project.mods]]
id = "local_mod"
path = "local-mod"
"#,
		)
		.expect("write manifest");

		let targets = scan_targets_from_project_manifest_path(manifest, Config::default())
			.expect("resolve project manifest");
		assert_eq!(targets.len(), 2);
		assert!(targets.iter().any(|target| target.role == TargetRole::Game));
		assert!(targets.iter().any(|target| target.role == TargetRole::Mod));
	}

	#[test]
	fn detects_flag_completion_context() {
		let text = "has_country_flag = ";
		let context = detect_completion_context(
			text,
			Position {
				line: 0,
				character: text.len() as u32,
			},
		);
		assert_eq!(context, CompletionContext::FlagValue);
	}

	#[test]
	fn empty_prefix_in_flag_context_returns_workspace_flags() {
		let static_candidates = vec![CompletionCandidate {
			label: "always = yes".to_string(),
			insert_text: "always = yes".to_string(),
			kind: CompletionItemKind::SNIPPET,
			detail: "common trigger pattern".to_string(),
			source: CandidateSource::Literal,
		}];
		let workspace_candidates = vec![
			CompletionCandidate {
				label: "CTRLMA_open_config_menu_flag".to_string(),
				insert_text: "CTRLMA_open_config_menu_flag".to_string(),
				kind: CompletionItemKind::VARIABLE,
				detail: "workspace country flag".to_string(),
				source: CandidateSource::Workspace,
			},
			CompletionCandidate {
				label: "CTRLMA_config_events.0".to_string(),
				insert_text: "CTRLMA_config_events.0".to_string(),
				kind: CompletionItemKind::EVENT,
				detail: "workspace event id".to_string(),
				source: CandidateSource::Workspace,
			},
		];

		let selected = select_completion_candidates(
			&static_candidates,
			&workspace_candidates,
			CompletionContext::FlagValue,
			"",
		);

		assert_eq!(selected.len(), 1);
		assert_eq!(selected[0].label, "CTRLMA_open_config_menu_flag");
	}

	#[test]
	fn assignment_key_extracts_span() {
		let (key, start, end, eq) =
			assignment_key_on_line("\thas_country_flag = CTRLMA_open_config_menu_flag")
				.expect("assignment key");
		assert_eq!(key, "has_country_flag");
		assert_eq!(start, 1);
		assert_eq!(end, 17);
		assert_eq!(eq, 18);
	}

	fn init_scopes() {
		test_support::install_defaults();
	}

	#[test]
	fn definition_resolves_flag_value_to_setter() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		fs::create_dir_all(root.join("decisions")).expect("create decisions");
		fs::create_dir_all(root.join("events")).expect("create events");
		fs::write(
			root.join("decisions").join("a.txt"),
			"country_decisions = { test_decision = { effect = { set_country_flag = CTRLMA_open_config_menu_flag } } }\n",
		)
		.expect("write decision");
		fs::write(
			root.join("events").join("b.txt"),
			"namespace = test\ncountry_event = { id = test.1 trigger = { has_country_flag = CTRLMA_open_config_menu_flag } }\n",
		)
		.expect("write event");

		let snapshot = build_workspace_snapshot(&[ScanTarget {
			path: root.to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		}]);
		let target_path = root.join("events").join("b.txt");
		let text = fs::read_to_string(&target_path).expect("read event");
		let line = text.lines().nth(1).expect("event line");
		let uri = Url::from_file_path(&target_path).expect("uri");
		let column = line
			.find("CTRLMA_open_config_menu_flag")
			.expect("flag token") as u32;

		let locations = resolve_definition_locations(
			&snapshot,
			&[ScanTarget {
				path: root.to_path_buf(),
				role: TargetRole::Mod,
				mod_id: None,
			}],
			&uri,
			&text,
			Position {
				line: 1,
				character: column,
			},
		)
		.expect("definition locations");

		assert_eq!(locations.len(), 1);
		assert_eq!(
			locations[0].uri,
			Url::from_file_path(root.join("decisions").join("a.txt")).expect("decision uri")
		);
	}

	#[test]
	fn definition_resolves_scripted_effect_call_to_definition() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		fs::create_dir_all(root.join("common").join("scripted_effects"))
			.expect("create scripted effects");
		fs::create_dir_all(root.join("decisions")).expect("create decisions");
		fs::write(
			root.join("common").join("scripted_effects").join("a.txt"),
			"my_effect = { set_country_flag = TEST_FLAG }\n",
		)
		.expect("write effect");
		fs::write(
			root.join("decisions").join("b.txt"),
			"country_decisions = { test_decision = { effect = { my_effect = { } } } }\n",
		)
		.expect("write decision");

		let snapshot = build_workspace_snapshot(&[ScanTarget {
			path: root.to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		}]);
		let target_path = root.join("decisions").join("b.txt");
		let text = fs::read_to_string(&target_path).expect("read decision");
		let uri = Url::from_file_path(&target_path).expect("uri");
		let column = text.find("my_effect").expect("effect token") as u32;

		let locations = resolve_definition_locations(
			&snapshot,
			&[ScanTarget {
				path: root.to_path_buf(),
				role: TargetRole::Mod,
				mod_id: None,
			}],
			&uri,
			&text,
			Position {
				line: 0,
				character: column,
			},
		)
		.expect("definition locations");

		assert_eq!(locations.len(), 1);
		assert_eq!(
			locations[0].uri,
			Url::from_file_path(root.join("common").join("scripted_effects").join("a.txt"))
				.expect("effect uri")
		);
	}

	#[test]
	fn definition_resolves_scripted_trigger_call_to_definition() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		fs::create_dir_all(root.join("common").join("scripted_triggers"))
			.expect("create scripted triggers");
		fs::create_dir_all(root.join("events")).expect("create events");
		fs::write(
			root.join("common").join("scripted_triggers").join("a.txt"),
			"my_trigger = { has_country_flag = TEST_FLAG }\n",
		)
		.expect("write trigger");
		fs::write(
			root.join("events").join("b.txt"),
			"namespace = test\ncountry_event = { id = test.1 trigger = { my_trigger = yes } }\n",
		)
		.expect("write event");

		let snapshot = build_workspace_snapshot(&[ScanTarget {
			path: root.to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		}]);
		let target_path = root.join("events").join("b.txt");
		let text = fs::read_to_string(&target_path).expect("read event");
		let line = text.lines().nth(1).expect("event line");
		let uri = Url::from_file_path(&target_path).expect("uri");
		let column = line.find("my_trigger").expect("trigger token") as u32;

		let locations = resolve_definition_locations(
			&snapshot,
			&[ScanTarget {
				path: root.to_path_buf(),
				role: TargetRole::Mod,
				mod_id: None,
			}],
			&uri,
			&text,
			Position {
				line: 1,
				character: column,
			},
		)
		.expect("definition locations");

		assert_eq!(locations.len(), 1);
		assert_eq!(
			locations[0].uri,
			Url::from_file_path(root.join("common").join("scripted_triggers").join("a.txt"))
				.expect("trigger uri")
		);
	}

	/// Two scan roots hold the same game path with `foo` at the same position,
	/// an effect call in one and a trigger call in the other. Going to the
	/// definition or finding references from the first root follows only its
	/// own call, never the other root's.
	#[test]
	fn cursor_resolution_stays_in_the_documents_scan_root() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let effect_root = tmp.path().join("a");
		let trigger_root = tmp.path().join("b");
		fs::create_dir_all(effect_root.join("common").join("scripted_effects"))
			.expect("create scripted effects");
		fs::create_dir_all(trigger_root.join("common").join("scripted_triggers"))
			.expect("create scripted triggers");
		fs::write(
			effect_root
				.join("common")
				.join("scripted_effects")
				.join("x.txt"),
			"foo = { set_country_flag = TEST_FLAG }\n",
		)
		.expect("write effect");
		fs::write(
			trigger_root
				.join("common")
				.join("scripted_triggers")
				.join("x.txt"),
			"foo = { has_country_flag = TEST_FLAG }\n",
		)
		.expect("write trigger");
		for (root, body) in [
			(
				&effect_root,
				"country_decisions = { test_decision = { effect = { foo = { } } } }\n",
			),
			(
				&trigger_root,
				"country_decisions = { test_decision = { allow  = { foo = { } } } }\n",
			),
		] {
			fs::create_dir_all(root.join("decisions")).expect("create decisions");
			fs::write(root.join("decisions").join("d.txt"), body).expect("write decision");
		}
		let targets = [&effect_root, &trigger_root].map(|root| ScanTarget {
			path: root.to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		});
		let snapshot = build_workspace_snapshot(&targets);
		let document = effect_root.join("decisions").join("d.txt");
		let text = fs::read_to_string(&document).expect("read decision");
		let uri = Url::from_file_path(&document).expect("uri");
		let position = Position {
			line: 0,
			character: text.find("foo").expect("call token") as u32,
		};
		let effect_uri = Url::from_file_path(
			effect_root
				.join("common")
				.join("scripted_effects")
				.join("x.txt"),
		)
		.expect("effect uri");

		let definitions = resolve_definition_locations(&snapshot, &targets, &uri, &text, position)
			.expect("definition locations");
		assert_eq!(
			definitions
				.iter()
				.map(|location| &location.uri)
				.collect::<Vec<_>>(),
			[&effect_uri]
		);

		let references =
			resolve_reference_locations(&snapshot, &targets, &uri, &text, position, true)
				.expect("reference locations");
		let mut reference_uris = references
			.iter()
			.map(|location| location.uri.clone())
			.collect::<Vec<_>>();
		reference_uris.sort();
		let mut expected = vec![effect_uri, uri];
		expected.sort();
		assert_eq!(reference_uris, expected);
	}

	#[test]
	fn references_resolve_scripted_effect_callsites() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		fs::create_dir_all(root.join("common").join("scripted_effects"))
			.expect("create scripted effects");
		fs::create_dir_all(root.join("decisions")).expect("create decisions");
		fs::write(
			root.join("common").join("scripted_effects").join("a.txt"),
			"my_effect = { set_country_flag = TEST_FLAG }\n",
		)
		.expect("write effect");
		fs::write(
			root.join("decisions").join("b.txt"),
			"country_decisions = { test_decision = { effect = { my_effect = { } } } }\n",
		)
		.expect("write decision");

		let snapshot = build_workspace_snapshot(&[ScanTarget {
			path: root.to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		}]);
		let target_path = root.join("decisions").join("b.txt");
		let text = fs::read_to_string(&target_path).expect("read decision");
		let uri = Url::from_file_path(&target_path).expect("uri");
		let column = text.find("my_effect").expect("effect token") as u32;

		let locations = resolve_reference_locations(
			&snapshot,
			&[ScanTarget {
				path: root.to_path_buf(),
				role: TargetRole::Mod,
				mod_id: None,
			}],
			&uri,
			&text,
			Position {
				line: 0,
				character: column,
			},
			true,
		)
		.expect("reference locations");

		assert_eq!(locations.len(), 2);
		assert!(locations.iter().any(|location| {
			location.uri
				== Url::from_file_path(root.join("common").join("scripted_effects").join("a.txt"))
					.expect("effect uri")
		}));
		assert!(locations.iter().any(|location| location.uri == uri));
	}

	#[test]
	fn document_symbols_include_current_file_definitions() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		fs::create_dir_all(root.join("common").join("scripted_effects"))
			.expect("create scripted effects");
		fs::create_dir_all(root.join("decisions")).expect("create decisions");
		let effect_path = root.join("common").join("scripted_effects").join("a.txt");
		fs::write(
			&effect_path,
			"my_effect = { set_country_flag = TEST_FLAG }\n",
		)
		.expect("write effect");
		fs::write(
			root.join("decisions").join("b.txt"),
			"country_decisions = { test_decision = { effect = { my_effect = { } } } }\n",
		)
		.expect("write decision");

		let snapshot = build_workspace_snapshot(&[ScanTarget {
			path: root.to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		}]);
		let uri = Url::from_file_path(&effect_path).expect("uri");
		let symbols = document_symbols(
			&snapshot,
			&[ScanTarget {
				path: root.to_path_buf(),
				role: TargetRole::Mod,
				mod_id: None,
			}],
			&uri,
		)
		.expect("document symbols");

		assert_eq!(symbols.len(), 1);
		assert_eq!(symbols[0].name, "my_effect");
	}

	#[test]
	fn workspace_symbols_filter_by_query() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		fs::create_dir_all(root.join("common").join("scripted_effects"))
			.expect("create scripted effects");
		fs::write(
			root.join("common").join("scripted_effects").join("a.txt"),
			"my_effect = { set_country_flag = TEST_FLAG }\nother_effect = { }\n",
		)
		.expect("write effect");

		let snapshot = build_workspace_snapshot(&[ScanTarget {
			path: root.to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		}]);
		let symbols = workspace_symbols(&snapshot, "my_");

		assert_eq!(symbols.len(), 1);
		assert_eq!(symbols[0].name, "my_effect");
	}

	#[test]
	fn workspace_snapshot_indexes_localisation_files_for_navigation() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		fs::create_dir_all(root.join("events")).expect("create events");
		fs::create_dir_all(root.join("localisation").join("english")).expect("create localisation");
		let event_path = root.join("events").join("a.txt");
		fs::write(
			&event_path,
			"namespace = test\ncountry_event = { id = test.1 title = TEST_EVENT_TITLE }\n",
		)
		.expect("write event");
		let localisation_path = root
			.join("localisation")
			.join("english")
			.join("test_l_english.yml");
		fs::write(
			&localisation_path,
			"l_english:\n TEST_EVENT_TITLE:0 \"Title\"\n",
		)
		.expect("write localisation");

		let target = ScanTarget {
			path: root.to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		};
		let snapshot = build_workspace_snapshot(std::slice::from_ref(&target));
		assert!(snapshot.session.as_ref().is_some_and(|session| {
			session
				.index
				.localisation_definitions
				.iter()
				.any(|definition| definition.key == "TEST_EVENT_TITLE")
		}));

		let text = fs::read_to_string(&event_path).expect("read event");
		let uri = Url::from_file_path(&event_path).expect("event uri");
		let line = text.lines().nth(1).expect("event line");
		let column = line.find("TEST_EVENT_TITLE").expect("title token") as u32;
		let locations = resolve_definition_locations(
			&snapshot,
			&[target],
			&uri,
			&text,
			Position {
				line: 1,
				character: column,
			},
		)
		.expect("localisation definition location");

		assert_eq!(locations.len(), 1);
		assert_eq!(
			locations[0].uri,
			Url::from_file_path(localisation_path).expect("localisation uri")
		);
	}

	fn syntax_fix_params(uri: &Url, line: u32) -> CodeActionParams {
		let range = Range {
			start: Position { line, character: 0 },
			end: Position { line, character: 0 },
		};
		CodeActionParams {
			text_document: TextDocumentIdentifier { uri: uri.clone() },
			range,
			context: CodeActionContext {
				diagnostics: Vec::new(),
				only: None,
				trigger_kind: None,
			},
			work_done_progress_params: WorkDoneProgressParams::default(),
			partial_result_params: PartialResultParams::default(),
		}
	}

	fn fix_actions(actions: &CodeActionResponse) -> Vec<(&str, Vec<LspTextEdit>, bool)> {
		actions
			.iter()
			.filter_map(|action| match action {
				CodeActionOrCommand::CodeAction(action) => Some((
					action.title.as_str(),
					action
						.edit
						.as_ref()?
						.changes
						.as_ref()?
						.values()
						.flatten()
						.cloned()
						.collect(),
					action.is_preferred == Some(true),
				)),
				CodeActionOrCommand::Command(_) => None,
			})
			.collect()
	}

	#[test]
	fn a_repairable_syntax_error_is_a_warning_with_a_preferred_quick_fix() {
		let tmp = TempDir::new().expect("temp dir");
		let path = tmp
			.path()
			.join("common")
			.join("scripted_triggers")
			.join("a.txt");
		let uri = Url::from_file_path(&path).expect("uri");
		let text = "a = {\n\tx = 1\n}\n}\nb = { y = 2 }\n";

		let diagnostics = parse_diagnostics_for_text(&path, None, text);
		let [diagnostic] = diagnostics.as_slice() else {
			panic!("expected one diagnostic: {diagnostics:?}");
		};
		assert_eq!(diagnostic.severity, Some(DiagnosticSeverity::WARNING));
		assert_eq!(
			diagnostic.code,
			Some(NumberOrString::String("unmatched_closing_brace".into()))
		);

		let actions = syntax_fix_code_actions(&[], text, &syntax_fix_params(&uri, 3));
		let fixes = fix_actions(&actions);
		let [(title, edits, preferred)] = fixes.as_slice() else {
			panic!("expected one fix: {actions:?}");
		};
		assert!(
			title.starts_with("Fix [unmatched_closing_brace]"),
			"{title}"
		);
		assert!(preferred);
		assert_eq!(
			edits.as_slice(),
			[LspTextEdit {
				range: Range {
					start: Position {
						line: 3,
						character: 0
					},
					end: Position {
						line: 3,
						character: 1
					},
				},
				new_text: String::new(),
			}]
		);
	}

	#[test]
	fn a_repair_only_the_schema_settles_is_offered_under_a_scan_root() {
		let tmp = TempDir::new().expect("temp dir");
		let path = tmp.path().join("events").join("a.txt");
		let uri = Url::from_file_path(&path).expect("uri");
		// An event's trigger is a block, so only `{` after `trigger =` reads
		// it as the indentation shows; the syntax alone cannot tell.
		let text = "country_event = {\n\tid = a.1\n\ttrigger =\n\t\thas_country_flag = x\n\t\tis_year = 1500\n\t}\n\toption = { name = a.1.a }\n}\n";
		let targets = [ScanTarget {
			path: tmp.path().to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		}];

		let outside = document_diagnostics(&path, text, None, &[], None);
		assert!(
			outside
				.iter()
				.any(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR)),
			"{outside:?}"
		);

		let diagnostics = document_diagnostics(&path, text, None, &targets, None);
		let [diagnostic] = diagnostics.as_slice() else {
			panic!("expected one diagnostic: {diagnostics:?}");
		};
		assert_eq!(diagnostic.severity, Some(DiagnosticSeverity::WARNING));
		assert_eq!(
			diagnostic.code,
			Some(NumberOrString::String("missing_opening_brace".into()))
		);
		let actions = syntax_fix_code_actions(&targets, text, &syntax_fix_params(&uri, 2));
		let fixes = fix_actions(&actions);
		let [(_, edits, preferred)] = fixes.as_slice() else {
			panic!("expected one fix: {actions:?}");
		};
		assert!(preferred);
		assert_eq!(edits[0].new_text.trim(), "{");
	}

	#[test]
	fn a_statement_held_for_review_has_an_unsafe_quick_fix() {
		let tmp = TempDir::new().expect("temp dir");
		let path = tmp
			.path()
			.join("common")
			.join("scripted_triggers")
			.join("a.txt");
		let uri = Url::from_file_path(&path).expect("uri");
		let text = "a = {\n\tOR = {\n\t\tx = 1\n\ty = 2\n}\nb = { z = 3 }\n";

		let diagnostics = parse_diagnostics_for_text(&path, None, text);
		assert!(
			diagnostics
				.iter()
				.all(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR)),
			"{diagnostics:?}"
		);
		let actions = syntax_fix_code_actions(&[], text, &syntax_fix_params(&uri, 1));
		let fixes = fix_actions(&actions);
		let [(title, edits, preferred)] = fixes.as_slice() else {
			panic!("expected one fix: {actions:?}");
		};
		assert!(title.starts_with("Fix (unsafe)"), "{title}");
		assert!(!preferred);
		// The unreadable `OR` and its line are left out.
		assert_eq!(
			edits[0].range.start,
			Position {
				line: 1,
				character: 0
			}
		);
		assert_eq!(
			edits[0].range.end,
			Position {
				line: 3,
				character: 0
			}
		);
	}

	#[test]
	fn code_action_creates_missing_localisation_stub_command() {
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		let source_uri = Url::from_file_path(root.join("events").join("a.txt")).expect("uri");
		let diagnostic = Diagnostic {
			range: Range {
				start: Position {
					line: 0,
					character: 0,
				},
				end: Position {
					line: 0,
					character: 1,
				},
			},
			code: Some(NumberOrString::String("missing-localisation".to_string())),
			message: "localisation key not found: TEST_EVENT_TITLE".to_string(),
			..Diagnostic::default()
		};
		let params = CodeActionParams {
			text_document: TextDocumentIdentifier {
				uri: source_uri.clone(),
			},
			range: diagnostic.range,
			context: CodeActionContext {
				diagnostics: vec![diagnostic],
				only: None,
				trigger_kind: None,
			},
			work_done_progress_params: WorkDoneProgressParams::default(),
			partial_result_params: PartialResultParams::default(),
		};

		let actions = localisation_stub_code_actions(
			&[ScanTarget {
				path: root.to_path_buf(),
				role: TargetRole::Mod,
				mod_id: None,
			}],
			&params,
		);

		assert_eq!(actions.len(), 1);
		let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
			panic!("expected code action");
		};
		assert_eq!(
			action.title,
			"Create localisation stub for `TEST_EVENT_TITLE`"
		);
		let command = action.command.as_ref().expect("quickfix command");
		assert_eq!(command.command, "foch.createLocalisationStub");
		assert_eq!(
			command.arguments.as_ref().expect("arguments")[0],
			serde_json::json!(source_uri.as_str())
		);
		assert_eq!(
			command.arguments.as_ref().expect("arguments")[1],
			serde_json::json!("TEST_EVENT_TITLE")
		);
	}

	#[test]
	fn code_action_skips_missing_localisation_for_game_targets() {
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		let source_uri = Url::from_file_path(root.join("events").join("a.txt")).expect("uri");
		let diagnostic = Diagnostic {
			range: Range {
				start: Position {
					line: 0,
					character: 0,
				},
				end: Position {
					line: 0,
					character: 1,
				},
			},
			code: Some(NumberOrString::String("missing-localisation".to_string())),
			message: "localisation key not found: TEST_EVENT_TITLE".to_string(),
			..Diagnostic::default()
		};
		let params = CodeActionParams {
			text_document: TextDocumentIdentifier { uri: source_uri },
			range: diagnostic.range,
			context: CodeActionContext {
				diagnostics: vec![diagnostic],
				only: None,
				trigger_kind: None,
			},
			work_done_progress_params: WorkDoneProgressParams::default(),
			partial_result_params: PartialResultParams::default(),
		};

		let actions = localisation_stub_code_actions(
			&[ScanTarget {
				path: root.to_path_buf(),
				role: TargetRole::Game,
				mod_id: None,
			}],
			&params,
		);

		assert!(actions.is_empty());
	}

	fn lsp_fixture_dir() -> PathBuf {
		PathBuf::from(env!("CARGO_MANIFEST_DIR"))
			.join("tests")
			.join("fixtures")
			.join("lsp")
	}

	fn load_lsp_schema() -> EditorSchema {
		let cache = TempDir::new().expect("create test CWT rule cache");
		EditorSchema::load_from_directory_with_cache(
			&lsp_fixture_dir().join("schema"),
			Some(cache.path()),
		)
		.expect("load LSP editor schema")
	}

	fn load_inline_lsp_schema(schema: &str) -> EditorSchema {
		let schema_dir = TempDir::new().expect("create inline CWT schema dir");
		fs::write(schema_dir.path().join("inline.cwt"), schema).expect("write inline CWT schema");
		let cache = TempDir::new().expect("create inline CWT rule cache");
		EditorSchema::load_from_directory_with_cache(schema_dir.path(), Some(cache.path()))
			.expect("load inline LSP editor schema")
	}

	#[test]
	fn workspace_snapshot_includes_schema_diagnostics() {
		let engine = load_lsp_schema();
		let root = lsp_fixture_dir();
		let snapshot = build_workspace_snapshot_with_schema(
			&[ScanTarget {
				path: root.clone(),
				role: TargetRole::Mod,
				mod_id: None,
			}],
			Some(engine),
		);
		let key = root.join("events").join("diagnostics.txt");
		let diagnostics = snapshot
			.diagnostics_by_path
			.get(&key)
			.expect("workspace diagnostics for fixture");
		assert!(diagnostics.iter().any(|diagnostic| {
			diagnostic.code == Some(NumberOrString::String("V001".to_string()))
		}));
		assert!(diagnostics.iter().any(|diagnostic| {
			diagnostic.code == Some(NumberOrString::String("V002".to_string()))
		}));
	}

	#[test]
	fn workspace_snapshot_uses_cwt_localisation_metadata_for_missing_keys() {
		let schema = r#"
		types = {
			type[event] = {
				path = "game/events"
				name_field = "id"
				localisation = {
					## required
					custom = "$_custom"
				}
			}
		}

		event = {
			id = scalar
		}
		"#;
		let engine = load_inline_lsp_schema(schema);
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		fs::create_dir_all(root.join("events")).expect("create events");
		let event_path = root.join("events").join("a.txt");
		fs::write(&event_path, "country_event = { id = test.1 }\n").expect("write event");

		let target = ScanTarget {
			path: root.to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		};
		let snapshot = build_workspace_snapshot_with_schema(
			std::slice::from_ref(&target),
			Some(engine.clone()),
		);
		let diagnostics = snapshot
			.diagnostics_by_path
			.get(&event_path)
			.expect("event diagnostics");
		assert!(diagnostics.iter().any(|diagnostic| {
			diagnostic.code == Some(NumberOrString::String("missing-localisation".to_string()))
				&& diagnostic
					.message
					.contains("localisation key not found: test.1_custom")
		}));

		fs::create_dir_all(root.join("localisation").join("english")).expect("create localisation");
		fs::write(
			root.join("localisation")
				.join("english")
				.join("test_l_english.yml"),
			"l_english:\n test.1_custom:0 \"Custom\"\n",
		)
		.expect("write localisation");
		let snapshot = build_workspace_snapshot_with_schema(&[target], Some(engine));
		let diagnostics = snapshot
			.diagnostics_by_path
			.get(&event_path)
			.cloned()
			.unwrap_or_default();
		assert!(!diagnostics.iter().any(|diagnostic| {
			diagnostic.code == Some(NumberOrString::String("missing-localisation".to_string()))
				&& diagnostic.message.contains("test.1_custom")
		}));
	}

	#[test]
	fn workspace_files_resolve_by_game_path_under_their_own_root() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let game = tmp.path().join("game");
		let local = tmp.path().join("mod");
		for root in [&game, &local] {
			fs::create_dir_all(root.join("events")).expect("create events");
			fs::write(
				root.join("events").join("a.txt"),
				"namespace = test\ncountry_event = { id = test.1 }\n",
			)
			.expect("write event");
		}
		let targets = [
			ScanTarget {
				path: game.clone(),
				role: TargetRole::Game,
				mod_id: None,
			},
			ScanTarget {
				path: local.clone(),
				role: TargetRole::Mod,
				mod_id: None,
			},
		];
		let snapshot = build_workspace_snapshot(&targets);
		let session = snapshot.session.as_ref().expect("session");
		let path = GamePath::new("events/a.txt").expect("valid game path");
		for (ordinal, target) in targets.iter().enumerate() {
			assert_eq!(
				session.resolve_path(&super::scan_target_mod_id(ordinal, target), path),
				Some(target.path.join("events").join("a.txt").as_path())
			);
		}
		assert!(snapshot.warnings.is_empty(), "{:?}", snapshot.warnings);
	}

	/// The game's own files are read-only input, so by default they show
	/// nothing, and a mod file replacing one shows only the problems it adds:
	/// the game file's problems match by what they say, not where, one each.
	#[test]
	fn problems_the_game_files_already_have_are_hidden_unless_asked() {
		init_scopes();
		let engine = load_inline_lsp_schema(
			r#"
			types = {
				type[sample] = { path = "game/common/samples" }
			}
			sample = {
				## cardinality = 0..1
				rank = int
			}
			"#,
		);
		let tmp = TempDir::new().expect("temp dir");
		let game = tmp.path().join("game");
		let local = tmp.path().join("mod");
		let relative = Path::new("common").join("samples").join("sample.txt");
		let game_file = game.join(&relative);
		let mod_file = local.join(&relative);
		for file in [&game_file, &mod_file] {
			fs::create_dir_all(file.parent().expect("parent")).expect("create samples");
		}
		fs::write(&game_file, "sample = {\n\tmystery = yes\n}\n").expect("write game file");
		fs::write(
			&mod_file,
			"# moved down\n\nsample = {\n\tmystery = yes\n\tmystery = yes\n\tother = yes\n}\n",
		)
		.expect("write mod file");
		let targets = [
			ScanTarget {
				path: game.clone(),
				role: TargetRole::Game,
				mod_id: None,
			},
			ScanTarget {
				path: local.clone(),
				role: TargetRole::Mod,
				mod_id: None,
			},
		];
		let snapshot = build_workspace_snapshot_with_schema(&targets, Some(engine.clone()));
		let shown = |path: &Path, show_game_diagnostics: bool| {
			let text = fs::read_to_string(path).expect("read sample");
			visible_diagnostics(
				path,
				super::document_diagnostics(path, &text, Some(&snapshot), &targets, Some(&engine)),
				&targets,
				show_game_diagnostics,
				|relative_path| {
					game_file_diagnostics(relative_path, Some(&snapshot), &targets, Some(&engine))
				},
			)
			.into_iter()
			.filter(|diagnostic| diagnostic.code == Some(NumberOrString::String("V001".into())))
			.map(|diagnostic| (diagnostic.range.start.line, diagnostic.message))
			.collect::<Vec<_>>()
		};

		assert_eq!(
			shown(&game_file, true).len(),
			1,
			"{:?}",
			shown(&game_file, true)
		);
		assert!(shown(&game_file, false).is_empty());
		let all = shown(&mod_file, true);
		assert_eq!(all.len(), 3, "{all:?}");
		let added = shown(&mod_file, false);
		assert_eq!(added.len(), 2, "{added:?}");
		assert!(
			added.iter().any(|(_, message)| message.contains("`other`")),
			"{added:?}"
		);
		assert_eq!(
			added
				.iter()
				.filter(|(_, message)| message.contains("`mystery`"))
				.count(),
			1,
			"the repeat the mod adds is still shown: {added:?}"
		);
	}

	/// The workspace scan reads the game's file for every mod file it reads,
	/// so a mod's unchanged copy of a game file shows none of its problems.
	#[test]
	fn a_scanned_mod_copy_of_a_game_file_shows_none_of_its_problems() {
		init_scopes();
		let engine = load_lsp_schema();
		let text = fs::read_to_string(lsp_fixture_dir().join("events").join("diagnostics.txt"))
			.expect("read schema-violating fixture");
		let tmp = TempDir::new().expect("temp dir");
		let game = tmp.path().join("game");
		let local = tmp.path().join("mod");
		for root in [&game, &local] {
			fs::create_dir_all(root.join("events")).expect("create events");
			fs::write(root.join("events").join("diagnostics.txt"), &text).expect("write event");
		}
		let targets = [
			ScanTarget {
				path: game,
				role: TargetRole::Game,
				mod_id: None,
			},
			ScanTarget {
				path: local.clone(),
				role: TargetRole::Mod,
				mod_id: None,
			},
		];
		let snapshot = build_workspace_snapshot_with_schema(&targets, Some(engine));
		let mod_file = local.join("events").join("diagnostics.txt");
		let scanned = snapshot
			.diagnostics_by_path
			.get(&mod_file)
			.cloned()
			.expect("the scan checks the mod's copy");
		assert!(
			scanned.iter().any(|diagnostic| {
				diagnostic.code == Some(NumberOrString::String("V001".to_string()))
			}),
			"{scanned:?}"
		);
		let shown = visible_diagnostics(&mod_file, scanned, &targets, false, |relative_path| {
			snapshot
				.game_diagnostics
				.lock()
				.expect("unpoisoned")
				.get(relative_path)
				.cloned()
				.unwrap_or_default()
		});
		// What the mod's copy does to the game's definitions is the mod's
		// own, so only the copied schema problems go.
		let schema_problems = shown
			.iter()
			.filter(|diagnostic| {
				matches!(&diagnostic.code, Some(NumberOrString::String(code)) if code.starts_with('V'))
			})
			.collect::<Vec<_>>();
		assert!(schema_problems.is_empty(), "{shown:?}");
		assert!(
			shown
				.iter()
				.all(|diagnostic| diagnostic.message.contains("__lsp_mod__")),
			"{shown:?}"
		);
	}

	#[test]
	fn only_files_under_a_game_root_are_the_games_own() {
		let targets = [
			ScanTarget {
				path: PathBuf::from("/game"),
				role: TargetRole::Game,
				mod_id: None,
			},
			ScanTarget {
				path: PathBuf::from("/game/mod"),
				role: TargetRole::Mod,
				mod_id: None,
			},
		];
		let problem = vec![Diagnostic {
			message: "problem".to_string(),
			..Diagnostic::default()
		}];
		let shown = |path: &str, show_game_diagnostics: bool| {
			visible_diagnostics(
				Path::new(path),
				problem.clone(),
				&targets,
				show_game_diagnostics,
				|_| problem.clone(),
			)
			.len()
		};
		assert_eq!(shown("/game/events/a.txt", false), 0);
		assert_eq!(shown("/game/events/a.txt", true), 1);
		assert_eq!(shown("/game/mod/events/a.txt", false), 0);
		assert_eq!(shown("/game/mod/events/a.txt", true), 1);
		assert_eq!(shown("/elsewhere/events/a.txt", false), 1);
	}

	#[test]
	fn initialization_options_ask_for_the_game_files_problems() {
		let read = |value| {
			serde_json::from_value::<InitializationOptions>(value)
				.expect("options")
				.show_game_diagnostics
		};
		assert!(read(serde_json::json!({})));
		assert!(read(serde_json::json!({ "showGameDiagnostics": true })));
		assert!(!read(serde_json::json!({ "showGameDiagnostics": false })));
	}

	#[test]
	fn scan_targets_are_deduplicated_by_host_path() {
		let targets = dedup_scan_targets(vec![
			ScanTarget {
				path: PathBuf::from("/mods/a"),
				role: TargetRole::Mod,
				mod_id: None,
			},
			ScanTarget {
				path: PathBuf::from("/mods/a"),
				role: TargetRole::Game,
				mod_id: None,
			},
			ScanTarget {
				path: PathBuf::from("/mods/b"),
				role: TargetRole::Mod,
				mod_id: None,
			},
		]);
		assert_eq!(
			targets
				.iter()
				.map(|target| (target.path.clone(), target.role))
				.collect::<Vec<_>>(),
			[
				(PathBuf::from("/mods/a"), TargetRole::Mod),
				(PathBuf::from("/mods/b"), TargetRole::Mod),
			]
		);
	}

	/// On Unix `a\b.txt` is one file name, distinct from `a/b.txt`. It has no
	/// game path, so it must be reported rather than folded onto the nested
	/// file or silently skipped.
	#[cfg(unix)]
	#[test]
	fn a_literal_backslash_file_is_reported_not_folded_onto_the_nested_file() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		let nested = root.join("events").join("a").join("b.txt");
		let literal = root.join("events").join("a\\b.txt");
		fs::create_dir_all(nested.parent().expect("parent")).expect("create nested dir");
		fs::write(
			&nested,
			"namespace = nested\ncountry_event = { id = nested.1 }\n",
		)
		.expect("write nested event");
		fs::write(
			&literal,
			"namespace = literal\ncountry_event = { id = literal.1 }\n",
		)
		.expect("write literal event");
		let targets = [ScanTarget {
			path: root.to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		}];

		let snapshot = build_workspace_snapshot(&targets);
		let session = snapshot.session.as_ref().expect("session");
		let mod_id = super::scan_target_mod_id(0, &targets[0]);
		assert_eq!(
			session.resolve_path(
				&mod_id,
				GamePath::new("events/a/b.txt").expect("valid game path")
			),
			Some(nested.as_path())
		);
		assert!(
			session
				.index
				.definitions
				.iter()
				.all(|definition| definition.name != "literal.1"),
			"the unportable file is not indexed under any game path"
		);
		let diagnostics = snapshot
			.diagnostics_by_path
			.get(&literal)
			.expect("the unportable file has a diagnostic");
		assert!(diagnostics.iter().any(|diagnostic| {
			diagnostic.code == Some(NumberOrString::String("unportable-path".to_string()))
				&& diagnostic.message.contains("a\\b.txt")
		}));
		assert!(
			session.file_paths.contains(&literal),
			"its diagnostic is published"
		);
		assert!(
			snapshot
				.warnings
				.iter()
				.any(|warning| warning.contains("a\\b.txt")),
			"{:?}",
			snapshot.warnings
		);
		assert!(!snapshot.diagnostics_by_path.contains_key(&nested));

		let (_, literal_path) = match_scan_target(&targets, &literal).expect("under the root");
		assert!(literal_path.is_err());
		let (_, nested_path) = match_scan_target(&targets, &nested).expect("under the root");
		assert_eq!(
			nested_path.expect("nested file has a game path").as_str(),
			"events/a/b.txt"
		);
	}

	/// A localisation file whose name has no game path is reported on its own
	/// and costs no other file its definitions, so their keys are not reported
	/// missing.
	#[cfg(unix)]
	#[test]
	fn an_unportable_localisation_file_costs_only_itself() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		let event_path = root.join("events").join("a.txt");
		let kept = root.join("localisation").join("kept_l_english.yml");
		let literal = root.join("localisation").join("a\\b_l_english.yml");
		fs::create_dir_all(root.join("events")).expect("create events");
		fs::create_dir_all(root.join("localisation")).expect("create localisation");
		fs::write(
			&event_path,
			"namespace = test\ncountry_event = { id = test.1 title = KEPT_TITLE desc = MISSING_DESC }\n",
		)
		.expect("write event");
		fs::write(&kept, "l_english:\n KEPT_TITLE:0 \"Title\"\n").expect("write localisation");
		fs::write(&literal, "l_english:\n LITERAL_TITLE:0 \"Title\"\n")
			.expect("write unportable localisation");
		let targets = [ScanTarget {
			path: root.to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		}];

		let snapshot = build_workspace_snapshot(&targets);
		let session = snapshot.session.as_ref().expect("session");
		let keys = session
			.index
			.localisation_definitions
			.iter()
			.map(|definition| definition.key.as_str())
			.collect::<Vec<_>>();
		assert_eq!(keys, ["KEPT_TITLE"]);
		let missing = snapshot
			.diagnostics_by_path
			.get(&event_path)
			.into_iter()
			.flatten()
			.filter(|diagnostic| {
				diagnostic.code == Some(NumberOrString::String("missing-localisation".to_string()))
			})
			.map(|diagnostic| diagnostic.message.as_str())
			.collect::<Vec<_>>();
		assert!(
			missing
				.iter()
				.any(|message| message.contains("MISSING_DESC")),
			"{missing:?}"
		);
		assert!(
			!missing.iter().any(|message| message.contains("KEPT_TITLE")),
			"{missing:?}"
		);
		let diagnostics = snapshot
			.diagnostics_by_path
			.get(&literal)
			.expect("the unportable file has a diagnostic");
		assert!(diagnostics.iter().any(|diagnostic| {
			diagnostic.code == Some(NumberOrString::String("unportable-path".to_string()))
		}));
		assert!(
			session.file_paths.contains(&literal),
			"its diagnostic is published"
		);
	}

	/// A localisation directory the walk cannot read is reported and skipped;
	/// the rest of the root's localisation is still indexed.
	#[cfg(unix)]
	#[test]
	fn an_unreadable_localisation_directory_costs_only_itself() {
		use std::os::unix::fs::PermissionsExt;

		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		let locked = root.join("localisation").join("locked");
		fs::create_dir_all(&locked).expect("create localisation");
		fs::write(
			root.join("localisation").join("kept_l_english.yml"),
			"l_english:\n KEPT_TITLE:0 \"Title\"\n",
		)
		.expect("write localisation");
		fs::write(
			locked.join("hidden_l_english.yml"),
			"l_english:\n HIDDEN_TITLE:0 \"Title\"\n",
		)
		.expect("write hidden localisation");
		let targets = [ScanTarget {
			path: root.to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		}];

		fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("lock directory");
		let snapshot = build_workspace_snapshot(&targets);
		fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("unlock directory");

		let session = snapshot.session.as_ref().expect("session");
		let keys = session
			.index
			.localisation_definitions
			.iter()
			.map(|definition| definition.key.as_str())
			.collect::<Vec<_>>();
		assert_eq!(keys, ["KEPT_TITLE"]);
		assert!(
			snapshot
				.warnings
				.iter()
				.any(|warning| warning.contains("not indexing localisation under")),
			"{:?}",
			snapshot.warnings
		);
	}

	/// An open document whose name has no game path is told why it gets no
	/// schema features, once, even though the workspace scan reported the
	/// same file too.
	#[cfg(unix)]
	#[test]
	fn an_open_document_without_a_game_path_gets_one_unportable_path_diagnostic() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		let nested = root.join("events").join("a").join("b.txt");
		let literal = root.join("events").join("a\\b.txt");
		let text = fs::read_to_string(lsp_fixture_dir().join("events").join("diagnostics.txt"))
			.expect("read schema-violating fixture");
		fs::create_dir_all(nested.parent().expect("parent")).expect("create nested dir");
		fs::write(&nested, &text).expect("write nested event");
		fs::write(&literal, &text).expect("write literal event");
		let targets = [ScanTarget {
			path: root.to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		}];
		let schema = load_lsp_schema();
		let snapshot = build_workspace_snapshot_with_schema(&targets, Some(schema.clone()));
		let codes = |path: &Path| {
			super::document_diagnostics(path, &text, Some(&snapshot), &targets, Some(&schema))
				.into_iter()
				.filter_map(|diagnostic| match diagnostic.code {
					Some(NumberOrString::String(code)) => Some(code),
					_ => None,
				})
				.collect::<Vec<_>>()
		};

		let nested_codes = codes(&nested);
		assert!(
			nested_codes.iter().any(|code| code == "V001"),
			"the schema checks a document with a game path: {nested_codes:?}"
		);
		assert!(!nested_codes.iter().any(|code| code == "unportable-path"));
		assert_eq!(codes(&literal), ["unportable-path"]);
	}

	/// In memory: some filesystems refuse to create a non-UTF-8 name.
	#[cfg(unix)]
	#[test]
	fn a_document_whose_name_is_not_utf8_has_no_game_path() {
		use std::ffi::OsString;
		use std::os::unix::ffi::OsStringExt;

		let targets = [ScanTarget {
			path: PathBuf::from("/mods/a"),
			role: TargetRole::Mod,
			mod_id: None,
		}];
		let document =
			PathBuf::from("/mods/a/events").join(OsString::from_vec(b"\xff.txt".to_vec()));
		let (target, path) = match_scan_target(&targets, &document).expect("under the root");
		assert_eq!(target.path, PathBuf::from("/mods/a"));
		assert_eq!(
			path.expect_err("not UTF-8").kind,
			foch::model::GamePathErrorKind::NonUtf8
		);
		assert!(match_scan_target(&targets, Path::new("/mods/b/events/a.txt")).is_none());
	}

	#[test]
	fn the_innermost_scan_target_names_a_document() {
		let targets = [
			ScanTarget {
				path: PathBuf::from("/game"),
				role: TargetRole::Game,
				mod_id: None,
			},
			ScanTarget {
				path: PathBuf::from("/game/mod"),
				role: TargetRole::Mod,
				mod_id: None,
			},
		];
		let (target, path) =
			match_scan_target(&targets, Path::new("/game/mod/events/a.txt")).expect("matched");
		assert_eq!(target.role, TargetRole::Mod);
		assert_eq!(path.expect("valid").as_str(), "events/a.txt");
	}

	#[test]
	fn scan_target_mod_ids_spell_utf8_roots_exactly() {
		let target = ScanTarget {
			path: PathBuf::from("/mods/a"),
			role: TargetRole::Mod,
			mod_id: None,
		};
		assert_eq!(super::scan_target_mod_id(3, &target), "__lsp_mod__/mods/a");
	}

	/// On Unix `a\b` is one directory name, so the root `/mods/a\b` is a
	/// different folder from `/mods/a/b`. Folding `\` into `/` used to drop
	/// the second target and give both one mod id.
	#[cfg(unix)]
	#[test]
	fn a_root_with_a_literal_backslash_is_its_own_scan_target_and_mod() {
		let literal = ScanTarget {
			path: PathBuf::from("/mods/a\\b"),
			role: TargetRole::Mod,
			mod_id: None,
		};
		let nested = ScanTarget {
			path: PathBuf::from("/mods/a/b"),
			role: TargetRole::Mod,
			mod_id: None,
		};
		let targets = dedup_scan_targets(vec![literal.clone(), nested.clone()]);
		assert_eq!(
			targets
				.iter()
				.map(|target| target.path.clone())
				.collect::<Vec<_>>(),
			[literal.path.clone(), nested.path.clone()]
		);
		assert_ne!(
			super::scan_target_mod_id(0, &literal),
			super::scan_target_mod_id(1, &nested)
		);
	}

	/// A root that is not UTF-8 is named by its position, never by a lossy
	/// spelling another root could share.
	#[cfg(unix)]
	#[test]
	fn a_non_utf8_root_is_named_by_its_position() {
		use std::ffi::OsString;
		use std::os::unix::ffi::OsStringExt;

		let target = ScanTarget {
			path: PathBuf::from(OsString::from_vec(b"/mods/\xff".to_vec())),
			role: TargetRole::Mod,
			mod_id: None,
		};
		assert_eq!(super::scan_target_mod_id(3, &target), "__lsp_mod__#3");
		assert_eq!(super::scan_target_mod_id(4, &target), "__lsp_mod__#4");
		let game = ScanTarget {
			role: TargetRole::Game,
			mod_id: None,
			..target
		};
		assert_eq!(super::scan_target_mod_id(3, &game), "__lsp_game__#3");
	}

	fn cursor_of(text: &str, line: usize, token: &str) -> Position {
		let source_line = text.lines().nth(line).expect("line");
		let character = source_line.find(token).expect("token") as u32;
		Position {
			line: line as u32,
			character,
		}
	}

	fn range_text(text: &str, range: &Range) -> String {
		let start = super::byte_offset(text, super::editor_position(range.start)).expect("start");
		let end = super::byte_offset(text, super::editor_position(range.end)).expect("end");
		text[start..end].to_string()
	}

	fn plan_at(
		snapshot: &super::WorkspaceSnapshot,
		targets: &[ScanTarget],
		opens: &std::collections::HashMap<PathBuf, Option<String>>,
		path: &Path,
		position: Position,
		new_name: Option<&str>,
	) -> Result<super::rename::PlannedRename, super::rename::RenameBlock> {
		super::rename::plan_symbol_rename(snapshot, targets, opens, path, position, new_name)
	}

	fn apply_edit(edit: &tower_lsp::lsp_types::WorkspaceEdit) {
		let Some(changes) = edit.changes.as_ref() else {
			return;
		};
		for (uri, edits) in changes {
			let path = uri.to_file_path().expect("edit path");
			let mut text = fs::read_to_string(&path).expect("read edit target");
			let mut edits = edits.clone();
			edits.sort_by(|left, right| {
				(right.range.start.line, right.range.start.character)
					.cmp(&(left.range.start.line, left.range.start.character))
			});
			for edit in edits {
				let start = super::byte_offset(&text, super::editor_position(edit.range.start))
					.expect("start");
				let end =
					super::byte_offset(&text, super::editor_position(edit.range.end)).expect("end");
				assert_ne!(start, end, "rename must not emit an empty span");
				text.replace_range(start..end, &edit.new_text);
			}
			fs::write(path, text).expect("write renamed text");
		}
	}

	fn unresolved_messages(snapshot: &super::WorkspaceSnapshot) -> Vec<String> {
		let mut messages = Vec::new();
		for diagnostics in snapshot.semantic_diagnostics_by_path.values() {
			for diagnostic in diagnostics {
				if let Some(NumberOrString::String(code)) = &diagnostic.code
					&& code.contains("unresolved")
				{
					messages.push(format!("{code}: {}", diagnostic.message));
				}
			}
		}
		messages
	}

	fn mod_root(root: &Path) -> ScanTarget {
		ScanTarget {
			path: root.to_path_buf(),
			role: TargetRole::Mod,
			mod_id: None,
		}
	}

	#[test]
	fn prepare_rename_returns_exact_spans_for_mod_symbols() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		fs::create_dir_all(root.join("common").join("scripted_effects")).expect("effects");
		fs::create_dir_all(root.join("decisions")).expect("decisions");
		fs::create_dir_all(root.join("events")).expect("events");
		let effect = root.join("common").join("scripted_effects").join("a.txt");
		fs::write(&effect, "my_effect = { set_country_flag = MY_FLAG }\n").expect("effect");
		let decision = root.join("decisions").join("d.txt");
		fs::write(
			&decision,
			"country_decisions = { my_decision = { effect = { my_effect = { } } } }\n",
		)
		.expect("decision");
		let event = root.join("events").join("e.txt");
		fs::write(
			&event,
			"namespace = test\ncountry_event = { id = test.1 trigger = { has_country_flag = MY_FLAG } }\n",
		)
		.expect("event");
		let targets = [mod_root(root)];
		let snapshot = build_workspace_snapshot(&targets);
		let opens = std::collections::HashMap::new();

		let effect_text = fs::read_to_string(&effect).expect("read effect");
		let prepared = plan_at(
			&snapshot,
			&targets,
			&opens,
			&effect,
			cursor_of(&effect_text, 0, "my_effect"),
			None,
		)
		.expect("effect prepare");
		assert_eq!(prepared.old_name, "my_effect");
		assert_eq!(range_text(&effect_text, &prepared.cursor), "my_effect");

		let decision_text = fs::read_to_string(&decision).expect("read decision");
		let prepared = plan_at(
			&snapshot,
			&targets,
			&opens,
			&decision,
			cursor_of(&decision_text, 0, "my_decision"),
			None,
		)
		.expect("decision prepare");
		assert_eq!(prepared.old_name, "my_decision");
		assert_eq!(range_text(&decision_text, &prepared.cursor), "my_decision");

		let event_text = fs::read_to_string(&event).expect("read event");
		let prepared = plan_at(
			&snapshot,
			&targets,
			&opens,
			&event,
			cursor_of(&event_text, 1, "test.1"),
			None,
		)
		.expect("event prepare");
		assert_eq!(prepared.old_name, "test.1");
		assert_eq!(range_text(&event_text, &prepared.cursor), "test.1");

		let prepared = plan_at(
			&snapshot,
			&targets,
			&opens,
			&event,
			cursor_of(&event_text, 1, "MY_FLAG"),
			None,
		)
		.expect("flag prepare");
		assert_eq!(prepared.old_name, "MY_FLAG");
		assert_eq!(range_text(&event_text, &prepared.cursor), "MY_FLAG");
	}

	#[test]
	fn rename_updates_definitions_and_cross_file_references() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		fs::create_dir_all(root.join("common").join("scripted_effects")).expect("effects");
		fs::create_dir_all(root.join("decisions")).expect("decisions");
		fs::create_dir_all(root.join("events")).expect("events");
		let effect = root.join("common").join("scripted_effects").join("a.txt");
		fs::write(&effect, "my_effect = { set_country_flag = MY_FLAG }\n").expect("effect");
		let decision = root.join("decisions").join("d.txt");
		fs::write(
			&decision,
			"country_decisions = { my_decision = { effect = { my_effect = { } } } }\n",
		)
		.expect("decision");
		let event = root.join("events").join("e.txt");
		fs::write(
			&event,
			"namespace = test\ncountry_event = { id = test.1 option = { name = OPT country_event = { id = test.1 } } trigger = { has_country_flag = MY_FLAG } }\n",
		)
		.expect("event");
		let caller = root
			.join("common")
			.join("scripted_effects")
			.join("call.txt");
		fs::write(
			&caller,
			"fire_it = { country_event = { id = test.1 } set_country_flag = MY_FLAG }\n",
		)
		.expect("caller");
		let targets = [mod_root(root)];
		let snapshot = build_workspace_snapshot(&targets);
		let opens = std::collections::HashMap::new();

		let effect_text = fs::read_to_string(&effect).expect("read effect");
		let renamed = plan_at(
			&snapshot,
			&targets,
			&opens,
			&decision,
			cursor_of(
				&fs::read_to_string(&decision).expect("decision"),
				0,
				"my_effect",
			),
			Some("renamed_effect"),
		)
		.expect("rename effect");
		let changes = renamed.edit.changes.as_ref().expect("changes");
		assert!(changes.len() >= 2, "definition and calls: {changes:?}");
		apply_edit(&renamed.edit);
		let effect_after = fs::read_to_string(&effect).expect("effect after");
		let decision_after = fs::read_to_string(&decision).expect("decision after");
		assert!(effect_after.contains("renamed_effect"));
		assert!(!effect_after.contains("my_effect"));
		assert!(decision_after.contains("renamed_effect"));
		assert!(!decision_after.contains("my_effect"));
		let _ = effect_text;

		let flagged = plan_at(
			&snapshot,
			&targets,
			&opens,
			&effect,
			cursor_of(&effect_after, 0, "MY_FLAG"),
			Some("OTHER_FLAG"),
		);
		// The effect file changed, so the original snapshot is stale for it.
		assert_eq!(flagged.unwrap_err(), super::rename::RenameBlock::Stale);

		let fresh = build_workspace_snapshot(&targets);
		let effect_now = fs::read_to_string(&effect).expect("effect now");
		let flagged = plan_at(
			&fresh,
			&targets,
			&opens,
			&effect,
			cursor_of(&effect_now, 0, "MY_FLAG"),
			Some("OTHER_FLAG"),
		)
		.expect("rename flag");
		apply_edit(&flagged.edit);
		assert!(!fs::read_to_string(&effect).unwrap().contains("MY_FLAG"));
		assert!(fs::read_to_string(&event).unwrap().contains("OTHER_FLAG"));
		assert!(fs::read_to_string(&caller).unwrap().contains("OTHER_FLAG"));

		let fresh = build_workspace_snapshot(&targets);
		let event_now = fs::read_to_string(&event).expect("event now");
		let event_rename = plan_at(
			&fresh,
			&targets,
			&opens,
			&event,
			cursor_of(&event_now, 1, "test.1"),
			Some("test.9"),
		)
		.expect("rename event");
		apply_edit(&event_rename.edit);
		let event_after = fs::read_to_string(&event).unwrap();
		let caller_after = fs::read_to_string(&caller).unwrap();
		assert!(!event_after.contains("test.1"));
		assert!(event_after.contains("test.9"));
		assert!(!caller_after.contains("test.1"));
		assert!(caller_after.contains("test.9"));

		let fresh = build_workspace_snapshot(&targets);
		assert_eq!(
			unresolved_messages(&fresh),
			Vec::<String>::new(),
			"renamed symbols must not leave unresolved references"
		);
	}

	#[test]
	fn rename_refuses_base_game_symbols_without_edits() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let game = tmp.path().join("game");
		let module = tmp.path().join("mod");
		fs::create_dir_all(game.join("common").join("scripted_effects")).expect("game effects");
		fs::create_dir_all(module.join("decisions")).expect("mod decisions");
		let vanilla = game.join("common").join("scripted_effects").join("v.txt");
		let original = "vanilla_effect = { set_country_flag = VANILLA_FLAG }\n";
		fs::write(&vanilla, original).expect("vanilla");
		let decision = module.join("decisions").join("d.txt");
		fs::write(
			&decision,
			"country_decisions = { d = { effect = { vanilla_effect = { } has_country_flag = VANILLA_FLAG } } }\n",
		)
		.expect("decision");
		let targets = [
			ScanTarget {
				path: game.clone(),
				role: TargetRole::Game,
				mod_id: None,
			},
			mod_root(&module),
		];
		let snapshot = build_workspace_snapshot(&targets);
		let opens = std::collections::HashMap::new();
		let decision_text = fs::read_to_string(&decision).expect("read");
		let refused = plan_at(
			&snapshot,
			&targets,
			&opens,
			&decision,
			cursor_of(&decision_text, 0, "vanilla_effect"),
			Some("mod_effect"),
		);
		assert_eq!(refused.unwrap_err(), super::rename::RenameBlock::BaseGame);
		assert_eq!(
			plan_at(
				&snapshot,
				&targets,
				&opens,
				&decision,
				cursor_of(&decision_text, 0, "vanilla_effect"),
				None,
			)
			.unwrap_err(),
			super::rename::RenameBlock::BaseGame
		);
		assert_eq!(
			plan_at(
				&snapshot,
				&targets,
				&opens,
				&decision,
				cursor_of(&decision_text, 0, "VANILLA_FLAG"),
				Some("MOD_FLAG"),
			)
			.unwrap_err(),
			super::rename::RenameBlock::BaseGame
		);
		assert_eq!(fs::read_to_string(&vanilla).unwrap(), original);
		assert_eq!(fs::read_to_string(&decision).unwrap(), decision_text);
	}

	#[test]
	fn rename_refuses_stale_open_buffers_invalid_names_and_collisions() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		fs::create_dir_all(root.join("common").join("scripted_effects")).expect("effects");
		fs::create_dir_all(root.join("decisions")).expect("decisions");
		let effect = root.join("common").join("scripted_effects").join("a.txt");
		fs::write(&effect, "my_effect = { }\ntaken_effect = { }\n").expect("effects");
		let decision = root.join("decisions").join("d.txt");
		fs::write(
			&decision,
			"country_decisions = { d = { effect = { my_effect = { } } } }\n",
		)
		.expect("decision");
		let targets = [mod_root(root)];
		let snapshot = build_workspace_snapshot(&targets);
		let effect_text = fs::read_to_string(&effect).expect("effect");
		let position = cursor_of(&effect_text, 0, "my_effect");
		let mut opens = std::collections::HashMap::new();
		opens.insert(
			decision.clone(),
			Some(
				"country_decisions = { d = { effect = { my_effect = { x = 1 } } } }\n".to_string(),
			),
		);
		assert_eq!(
			plan_at(
				&snapshot,
				&targets,
				&opens,
				&effect,
				position,
				Some("fresh_effect")
			)
			.unwrap_err(),
			super::rename::RenameBlock::Stale
		);
		opens.insert(effect.clone(), None);
		assert_eq!(
			plan_at(
				&snapshot,
				&targets,
				&opens,
				&effect,
				position,
				Some("fresh_effect"),
			)
			.unwrap_err(),
			super::rename::RenameBlock::Stale
		);

		let opens = std::collections::HashMap::new();
		for bad in ["", " ", "a b", "a=b", "a{b", "a\"b", "9no", "test\n1"] {
			assert_eq!(
				plan_at(&snapshot, &targets, &opens, &effect, position, Some(bad)).unwrap_err(),
				super::rename::RenameBlock::InvalidName,
				"{bad}"
			);
		}
		assert_eq!(
			plan_at(
				&snapshot,
				&targets,
				&opens,
				&effect,
				position,
				Some("my_effect"),
			)
			.unwrap_err(),
			super::rename::RenameBlock::Unchanged
		);
		assert_eq!(
			plan_at(
				&snapshot,
				&targets,
				&opens,
				&effect,
				position,
				Some("taken_effect"),
			)
			.unwrap_err(),
			super::rename::RenameBlock::Collision
		);
		assert_eq!(fs::read_to_string(&effect).unwrap(), effect_text);
		assert!(
			super::rename::rename_error(super::rename::RenameBlock::Stale, "")
				.message
				.contains(super::rename::SAVE_BEFORE_RENAME)
		);
		assert!(
			super::rename::rename_error(super::rename::RenameBlock::BaseGame, "")
				.message
				.contains("base-game symbols cannot be renamed")
		);
	}

	#[test]
	fn rename_covers_triggers_actions_modifiers_and_localisation() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		fs::create_dir_all(root.join("common").join("scripted_triggers")).expect("triggers");
		fs::create_dir_all(root.join("common").join("diplomatic_actions")).expect("actions");
		fs::create_dir_all(root.join("common").join("triggered_modifiers")).expect("modifiers");
		fs::create_dir_all(root.join("events")).expect("events");
		fs::create_dir_all(root.join("localisation").join("english")).expect("loc");
		let trigger = root.join("common").join("scripted_triggers").join("a.txt");
		fs::write(&trigger, "my_trigger = { always = yes }\n").expect("trigger");
		let event = root.join("events").join("e.txt");
		fs::write(
			&event,
			"namespace = test\ncountry_event = { id = test.3 trigger = { my_trigger = yes } title = MY_TITLE }\n",
		)
		.expect("event");
		let action = root.join("common").join("diplomatic_actions").join("a.txt");
		fs::write(
			&action,
			"sell_indulgence = { is_visible = { always = yes } is_allowed = { always = yes } on_accept = { } }\n",
		)
		.expect("action");
		let modifier = root
			.join("common")
			.join("triggered_modifiers")
			.join("a.txt");
		fs::write(
			&modifier,
			"march_modifier = { potential = { always = yes } trigger = { always = yes } }\n",
		)
		.expect("modifier");
		let localisation = root
			.join("localisation")
			.join("english")
			.join("a_l_english.yml");
		fs::write(&localisation, "l_english:\n MY_TITLE:0 \"Hello\"\n").expect("loc");
		let targets = [mod_root(root)];
		let snapshot = build_workspace_snapshot(&targets);
		let opens = std::collections::HashMap::new();

		let trigger_text = fs::read_to_string(&trigger).unwrap();
		let renamed = plan_at(
			&snapshot,
			&targets,
			&opens,
			&trigger,
			cursor_of(&trigger_text, 0, "my_trigger"),
			Some("renamed_trigger"),
		)
		.expect("rename trigger");
		apply_edit(&renamed.edit);
		assert!(
			fs::read_to_string(&trigger)
				.unwrap()
				.contains("renamed_trigger")
		);
		assert!(
			fs::read_to_string(&event)
				.unwrap()
				.contains("renamed_trigger")
		);
		assert!(!fs::read_to_string(&event).unwrap().contains("my_trigger"));

		let fresh = build_workspace_snapshot(&targets);
		let action_text = fs::read_to_string(&action).unwrap();
		let prepared = plan_at(
			&fresh,
			&targets,
			&opens,
			&action,
			cursor_of(&action_text, 0, "sell_indulgence"),
			None,
		)
		.expect("diplomatic action");
		assert_eq!(
			range_text(&action_text, &prepared.cursor),
			"sell_indulgence"
		);

		let modifier_text = fs::read_to_string(&modifier).unwrap();
		let prepared = plan_at(
			&fresh,
			&targets,
			&opens,
			&modifier,
			cursor_of(&modifier_text, 0, "march_modifier"),
			None,
		)
		.expect("triggered modifier");
		assert_eq!(
			range_text(&modifier_text, &prepared.cursor),
			"march_modifier"
		);

		let loc_text = fs::read_to_string(&localisation).unwrap();
		let renamed = plan_at(
			&fresh,
			&targets,
			&opens,
			&localisation,
			cursor_of(&loc_text, 1, "MY_TITLE"),
			Some("OTHER_TITLE"),
		)
		.expect("rename localisation");
		apply_edit(&renamed.edit);
		assert!(
			fs::read_to_string(&localisation)
				.unwrap()
				.contains("OTHER_TITLE")
		);
		assert!(
			!fs::read_to_string(&localisation)
				.unwrap()
				.contains("MY_TITLE")
		);
		assert!(fs::read_to_string(&event).unwrap().contains("OTHER_TITLE"));
		assert!(!fs::read_to_string(&event).unwrap().contains("MY_TITLE"));
	}

	#[test]
	fn prepare_rename_refuses_unsupported_positions() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		fs::create_dir_all(root.join("events")).expect("events");
		let event = root.join("events").join("e.txt");
		let text = "namespace = test\ncountry_event = { id = test.1 trigger = { always = yes } }\n";
		fs::write(&event, text).expect("event");
		let targets = [mod_root(root)];
		let snapshot = build_workspace_snapshot(&targets);
		let opens = std::collections::HashMap::new();
		for (line, token) in [
			(0, "namespace"),
			(1, "country_event"),
			(1, "trigger"),
			(1, "always"),
		] {
			assert_eq!(
				plan_at(
					&snapshot,
					&targets,
					&opens,
					&event,
					cursor_of(text, line, token),
					None,
				)
				.unwrap_err(),
				super::rename::RenameBlock::NotRenameable,
				"{token}"
			);
		}
	}

	#[tokio::test]
	async fn language_server_prepare_and_rename_use_the_workspace_snapshot() {
		init_scopes();
		let tmp = TempDir::new().expect("temp dir");
		let root = tmp.path();
		fs::create_dir_all(root.join("common").join("scripted_effects")).expect("effects");
		fs::create_dir_all(root.join("decisions")).expect("decisions");
		let effect = root.join("common").join("scripted_effects").join("a.txt");
		let effect_text = "my_effect = { }\n";
		fs::write(&effect, effect_text).expect("effect");
		let decision = root.join("decisions").join("d.txt");
		let decision_text = "country_decisions = { d = { effect = { my_effect = { } } } }\n";
		fs::write(&decision, decision_text).expect("decision");
		let targets = [mod_root(root)];
		let snapshot = build_workspace_snapshot(&targets);
		let effect_uri = Url::from_file_path(&effect).expect("uri");
		let (service, _socket) = tower_lsp::LspService::new(super::Backend::new);
		let backend = service.inner();
		{
			let mut state = backend.state.write().await;
			state.targets = targets.to_vec();
			state.workspace = Some(std::sync::Arc::new(snapshot));
			state.docs.insert(
				effect_uri.clone(),
				super::OpenDocument {
					text: Some(effect_text.to_string()),
					version: 1,
				},
			);
		}
		let prepared = backend
			.prepare_rename(tower_lsp::lsp_types::TextDocumentPositionParams {
				text_document: tower_lsp::lsp_types::TextDocumentIdentifier {
					uri: effect_uri.clone(),
				},
				position: cursor_of(effect_text, 0, "my_effect"),
			})
			.await
			.expect("prepare")
			.expect("range");
		let tower_lsp::lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
			range,
			placeholder,
		} = prepared
		else {
			panic!("expected a range and placeholder");
		};
		assert_eq!(placeholder, "my_effect");
		assert_eq!(range_text(effect_text, &range), "my_effect");
		let edit = backend
			.rename(tower_lsp::lsp_types::RenameParams {
				text_document_position: tower_lsp::lsp_types::TextDocumentPositionParams {
					text_document: tower_lsp::lsp_types::TextDocumentIdentifier { uri: effect_uri },
					position: cursor_of(effect_text, 0, "my_effect"),
				},
				new_name: "renamed_effect".to_string(),
				work_done_progress_params: Default::default(),
			})
			.await
			.expect("rename")
			.expect("edit");
		apply_edit(&edit);
		assert!(
			fs::read_to_string(&effect)
				.unwrap()
				.contains("renamed_effect")
		);
		assert!(
			fs::read_to_string(&decision)
				.unwrap()
				.contains("renamed_effect")
		);
		let fresh = build_workspace_snapshot(&targets);
		assert_eq!(unresolved_messages(&fresh), Vec::<String>::new());
	}
}
