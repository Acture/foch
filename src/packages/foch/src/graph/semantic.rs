use super::model::{GraphBuildOptions, GraphBuildSummary};
use crate::check::runtime::{
	RuntimeState, build_runtime_state_from_input, nearest_enclosing_definition,
};
use crate::game::eu4::content::{ContentFamilyDescriptor, eu4};
use crate::input::request::InputRequest;
use crate::input::{ResolvedInput, resolve_input};
use crate::merge::CancellationToken;
use crate::model::{
	AliasUsage, GamePath, GamePathBuf, KeyUsage, ResourceReference, ScalarAssignment, ScopeKind,
	ScopeNode, SymbolReference,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub const SEMANTIC_GRAPH_PROGRESS_TARGET: &str = "crate::graph::progress";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SemanticGraphNodeKind {
	Family,
	ContributorFile,
	Definition,
	SemanticBlock,
	ExternalTarget,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
enum SemanticGraphEdgeKind {
	Contains,
	Overrides,
	ReferencesIntraFamily,
	ReferencesCrossFamily,
	ReferencesExternal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ExternalTargetKind {
	Family,
	Localisation,
	AssetUi,
	Unknown,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct SemanticGraphViewDefaults {
	pub show_contains: bool,
	pub show_overrides: bool,
	pub show_intra_family_refs: bool,
	pub show_cross_family_refs: bool,
	pub show_external_refs: bool,
	pub show_nested_blocks: bool,
	pub show_evidence_leaves: bool,
	pub show_unreferenced_blocks: bool,
	pub show_unreferenced_definitions: bool,
}

impl Default for SemanticGraphViewDefaults {
	fn default() -> Self {
		Self {
			show_contains: true,
			show_overrides: true,
			show_intra_family_refs: false,
			show_cross_family_refs: false,
			show_external_refs: false,
			show_nested_blocks: false,
			show_evidence_leaves: false,
			show_unreferenced_blocks: false,
			show_unreferenced_definitions: true,
		}
	}
}

#[derive(Clone, Debug, Default, Serialize)]
struct SemanticNodeEvidence {
	#[serde(skip_serializing_if = "Vec::is_empty", default)]
	resource_references: Vec<SemanticEvidenceItem>,
	#[serde(skip_serializing_if = "Vec::is_empty", default)]
	scalar_assignments: Vec<SemanticEvidenceItem>,
	#[serde(skip_serializing_if = "Vec::is_empty", default)]
	symbol_references: Vec<SemanticEvidenceItem>,
	#[serde(skip_serializing_if = "Vec::is_empty", default)]
	key_usages: Vec<SemanticEvidenceItem>,
	#[serde(skip_serializing_if = "Vec::is_empty", default)]
	alias_usages: Vec<SemanticEvidenceItem>,
}

#[derive(Clone, Debug, Serialize)]
struct SemanticEvidenceItem {
	label: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	value: Option<String>,
	line: usize,
	column: usize,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct SemanticGraphNode {
	id: String,
	kind: SemanticGraphNodeKind,
	label: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	mod_id: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	path: Option<GamePathBuf>,
	#[serde(skip_serializing_if = "Option::is_none")]
	line: Option<usize>,
	#[serde(skip_serializing_if = "Option::is_none")]
	column: Option<usize>,
	#[serde(skip_serializing_if = "Option::is_none")]
	precedence: Option<usize>,
	#[serde(skip_serializing_if = "Option::is_none")]
	is_base_game: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	parse_ok_hint: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	scope_id: Option<usize>,
	#[serde(skip_serializing_if = "Option::is_none")]
	scope_kind: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	definition_key: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	definition_value: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	target_kind: Option<ExternalTargetKind>,
	referenced: bool,
	resource_reference_count: usize,
	scalar_assignment_count: usize,
	symbol_reference_count: usize,
	key_usage_count: usize,
	alias_usage_count: usize,
	#[serde(skip_serializing_if = "is_false")]
	default_visible: bool,
	#[serde(flatten)]
	evidence: SemanticNodeEvidence,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct SemanticGraphEdge {
	kind: SemanticGraphEdgeKind,
	from: String,
	to: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	label: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	count: Option<usize>,
	#[serde(skip_serializing_if = "Option::is_none")]
	sample: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct SemanticGraphArtifact {
	family_id: String,
	defaults: SemanticGraphViewDefaults,
	nodes: Vec<SemanticGraphNode>,
	edges: Vec<SemanticGraphEdge>,
}

#[derive(Clone, Debug)]
struct FamilyContributor {
	mod_id: String,
	relative_path: GamePathBuf,
	precedence: usize,
	is_base_game: bool,
	parse_ok_hint: Option<bool>,
}

/// A file of one contributor: the mod that loads it and its game path.
type ContributorFileKey = (String, GamePathBuf);

#[derive(Clone, Debug)]
struct DefinitionSeed {
	node_id: String,
	label: String,
	mod_id: String,
	relative_path: GamePathBuf,
	line: usize,
	column: usize,
	precedence: usize,
	definition_key: String,
	definition_value: String,
}

struct ResourceReferenceContext<'a> {
	family_id: &'a str,
	contributor_ids: &'a HashMap<ContributorFileKey, String>,
	resource_definition_lines: &'a HashMap<ContributorFileKey, Vec<&'a DefinitionSeed>>,
	best_definition_by_identity: &'a HashMap<(String, String), String>,
	family_node_id: &'a str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ReferenceTargetClass {
	SameFamily,
	OtherFamily(&'static str),
	Localisation,
	AssetUi,
	Unknown,
}

pub(crate) fn run_semantic_graph_with_options(
	request: InputRequest,
	out_dir: &Path,
	options: GraphBuildOptions,
) -> Result<GraphBuildSummary, Box<dyn std::error::Error>> {
	let family_id = options
		.family
		.clone()
		.ok_or("semantic graph mode requires --family")?;
	let family = eu4()
		.descriptor_for_root_family(&family_id)
		.ok_or_else(|| format!("unknown content family {family_id}"))?;
	let _span = tracing::debug_span!("semantic_graph_run", family_id = %family_id).entered();
	let input = run_progress_stage(
		&family_id,
		"resolve input",
		|| {
			resolve_input(
				&request,
				options.include_game_base,
				&CancellationToken::new(),
			)
			.map_err(|err| err.message)
		},
		summarize_input,
	)
	.map_err(boxed_err)?;
	let state = run_progress_stage(
		&family_id,
		"build runtime state",
		|| build_runtime_state_from_input(&input),
		summarize_runtime_state,
	)
	.map_err(boxed_err)?;
	let artifact = run_progress_stage(
		&family_id,
		"build semantic artifact",
		|| build_semantic_graph_artifact(&input, &state, family),
		summarize_artifact,
	)?;
	let artifact_dir = family_artifact_dir(out_dir, family);
	fs::create_dir_all(&artifact_dir)?;
	let json_path = artifact_dir.join("semantic-graph.json");
	run_progress_stage(
		&family_id,
		"write semantic graph json",
		|| -> Result<(), Box<dyn std::error::Error>> {
			fs::write(&json_path, serde_json::to_vec_pretty(&artifact)?)?;
			Ok(())
		},
		|()| String::new(),
	)?;
	let html_path = artifact_dir.join("index.html");
	run_progress_stage(
		&family_id,
		"write semantic graph html",
		|| -> Result<(), Box<dyn std::error::Error>> {
			fs::write(&html_path, render_semantic_graph_html(&artifact)?)?;
			Ok(())
		},
		|()| String::new(),
	)?;
	Ok(GraphBuildSummary {
		out_dir: out_dir.to_path_buf(),
		semantic_written: true,
		..GraphBuildSummary::default()
	})
}

fn boxed_err(message: String) -> Box<dyn std::error::Error> {
	message.into()
}

/// The directory a family's semantic graph is written to. A family id is not
/// a path, but it is spelled as `/`-separated names (`common/holy_orders`),
/// and each name becomes one directory level below `semantic/`, so the id
/// `common/holy_orders` writes to `semantic/common/holy_orders`. The id comes
/// from the static family table, whose names are plain directory names.
fn family_artifact_dir(out_dir: &Path, family: &ContentFamilyDescriptor) -> PathBuf {
	family
		.id
		.as_str()
		.split('/')
		.fold(out_dir.join("semantic"), |dir, name| dir.join(name))
}

fn run_progress_stage<T, E, F, S>(
	family_id: &str,
	stage: &'static str,
	f: F,
	summarize: S,
) -> Result<T, E>
where
	F: FnOnce() -> Result<T, E>,
	S: FnOnce(&T) -> String,
	E: std::fmt::Display,
{
	let _span =
		tracing::debug_span!("semantic_graph_stage", family_id = %family_id, stage).entered();
	tracing::info!(
		target: SEMANTIC_GRAPH_PROGRESS_TARGET,
		family_id = %family_id,
		"semantic graph {stage}: start"
	);
	let started = Instant::now();
	let result = f();
	let elapsed_ms = started.elapsed().as_millis() as u64;
	match &result {
		Ok(value) => {
			let summary = summarize(value);
			if summary.is_empty() {
				tracing::info!(
					target: SEMANTIC_GRAPH_PROGRESS_TARGET,
					family_id = %family_id,
					elapsed_ms,
					"semantic graph {stage}: done"
				);
			} else {
				tracing::info!(
					target: SEMANTIC_GRAPH_PROGRESS_TARGET,
					family_id = %family_id,
					elapsed_ms,
					summary = %summary,
					"semantic graph {stage}: done"
				);
			}
		}
		Err(err) => {
			tracing::error!(
				target: SEMANTIC_GRAPH_PROGRESS_TARGET,
				family_id = %family_id,
				elapsed_ms,
				error = %err,
				"semantic graph {stage}: failed"
			);
		}
	}
	result
}

fn summarize_input(input: &ResolvedInput) -> String {
	let enabled_mod_count = input.mods.iter().filter(|item| item.entry.enabled).count();
	let inventory_file_count = input.file_inventory.len();
	let contributor_file_count = input
		.file_inventory
		.values()
		.map(|contributors| contributors.len())
		.sum::<usize>();
	tracing::debug!(
		family_inventory_files = inventory_file_count,
		family_contributor_files = contributor_file_count,
		enabled_mod_count,
		has_base_game = input.installed_base_snapshot.is_some(),
		"semantic graph input resolved"
	);
	format!(
		"enabled_mods={enabled_mod_count} inventory_files={inventory_file_count} contributors={contributor_file_count}"
	)
}

fn summarize_runtime_state(state: &RuntimeState) -> String {
	let document_count = state.semantic_index.documents.len();
	let definition_count = state.definitions.len();
	let reference_count = state.semantic_index.references.len();
	let resource_reference_count = state.semantic_index.resource_references.len();
	tracing::debug!(
		document_count,
		definition_count,
		reference_count,
		resource_reference_count,
		"semantic graph runtime state built"
	);
	format!(
		"documents={document_count} definitions={definition_count} references={reference_count} resource_refs={resource_reference_count}"
	)
}

fn summarize_artifact(artifact: &SemanticGraphArtifact) -> String {
	let node_count = artifact.nodes.len();
	let edge_count = artifact.edges.len();
	tracing::debug!(node_count, edge_count, "semantic graph artifact built");
	format!("nodes={node_count} edges={edge_count}")
}

fn build_semantic_graph_artifact(
	input: &ResolvedInput,
	state: &RuntimeState,
	family: &ContentFamilyDescriptor,
) -> Result<SemanticGraphArtifact, Box<dyn std::error::Error>> {
	let family_id = family.id.as_str();
	let contributors = collect_family_contributors(input, family_id);
	if contributors.is_empty() {
		return Err(format!("no contributors found for content family {family_id}").into());
	}

	let mut nodes = BTreeMap::<String, SemanticGraphNode>::new();
	let mut edges = BTreeMap::<(u8, String, String, String), SemanticGraphEdge>::new();
	// Lookups are keyed by (mod id, game path). Node ids are rendered from
	// those values once, for output; `file:{mod}:{path}` cannot be ambiguous
	// because a game path contains no `:`.
	let mut contributor_ids = HashMap::<ContributorFileKey, String>::new();
	let mut contributor_lookup = HashMap::<ContributorFileKey, &FamilyContributor>::new();

	let family_node_id = format!("family:{family_id}");
	nodes.insert(
		family_node_id.clone(),
		SemanticGraphNode {
			id: family_node_id.clone(),
			kind: SemanticGraphNodeKind::Family,
			label: family_id.to_string(),
			mod_id: None,
			path: None,
			line: None,
			column: None,
			precedence: None,
			is_base_game: None,
			parse_ok_hint: None,
			scope_id: None,
			scope_kind: None,
			definition_key: None,
			definition_value: None,
			target_kind: None,
			referenced: true,
			resource_reference_count: 0,
			scalar_assignment_count: 0,
			symbol_reference_count: 0,
			key_usage_count: 0,
			alias_usage_count: 0,
			default_visible: true,
			evidence: SemanticNodeEvidence::default(),
		},
	);

	for contributor in &contributors {
		let file_node_id =
			contributor_file_node_id(&contributor.mod_id, &contributor.relative_path);
		contributor_ids.insert(
			(
				contributor.mod_id.clone(),
				contributor.relative_path.clone(),
			),
			file_node_id.clone(),
		);
		contributor_lookup.insert(
			(
				contributor.mod_id.clone(),
				contributor.relative_path.clone(),
			),
			contributor,
		);
		nodes.insert(
			file_node_id.clone(),
			SemanticGraphNode {
				id: file_node_id.clone(),
				kind: SemanticGraphNodeKind::ContributorFile,
				label: contributor.relative_path.as_str().to_string(),
				mod_id: Some(contributor.mod_id.clone()),
				path: Some(contributor.relative_path.clone()),
				line: None,
				column: None,
				precedence: Some(contributor.precedence),
				is_base_game: Some(contributor.is_base_game),
				parse_ok_hint: contributor.parse_ok_hint,
				scope_id: None,
				scope_kind: None,
				definition_key: None,
				definition_value: None,
				target_kind: None,
				referenced: true,
				resource_reference_count: 0,
				scalar_assignment_count: 0,
				symbol_reference_count: 0,
				key_usage_count: 0,
				alias_usage_count: 0,
				default_visible: true,
				evidence: SemanticNodeEvidence::default(),
			},
		);
		insert_edge(
			&mut edges,
			SemanticGraphEdge {
				kind: SemanticGraphEdgeKind::Contains,
				from: family_node_id.clone(),
				to: file_node_id,
				label: None,
				count: None,
				sample: None,
			},
		);
	}

	let DefinitionSeeds {
		seeds: definition_seeds,
		symbol_seed_ids,
	} = collect_definition_seeds(state, family_id, &contributor_lookup);
	let mut best_definition_by_identity = HashMap::<(String, String), String>::new();
	for seed in &definition_seeds {
		let Some(file_node_id) = contributor_ids
			.get(&(seed.mod_id.clone(), seed.relative_path.clone()))
			.cloned()
		else {
			continue;
		};
		nodes.insert(
			seed.node_id.clone(),
			SemanticGraphNode {
				id: seed.node_id.clone(),
				kind: SemanticGraphNodeKind::Definition,
				label: seed.label.clone(),
				mod_id: Some(seed.mod_id.clone()),
				path: Some(seed.relative_path.clone()),
				line: Some(seed.line),
				column: Some(seed.column),
				precedence: Some(seed.precedence),
				is_base_game: None,
				parse_ok_hint: None,
				scope_id: None,
				scope_kind: None,
				definition_key: Some(seed.definition_key.clone()),
				definition_value: Some(seed.definition_value.clone()),
				target_kind: None,
				referenced: false,
				resource_reference_count: 0,
				scalar_assignment_count: 0,
				symbol_reference_count: 0,
				key_usage_count: 0,
				alias_usage_count: 0,
				default_visible: true,
				evidence: SemanticNodeEvidence::default(),
			},
		);
		insert_edge(
			&mut edges,
			SemanticGraphEdge {
				kind: SemanticGraphEdgeKind::Contains,
				from: file_node_id,
				to: seed.node_id.clone(),
				label: None,
				count: None,
				sample: None,
			},
		);
		let identity = (seed.definition_key.clone(), seed.definition_value.clone());
		match best_definition_by_identity.get(&identity) {
			Some(existing) => {
				let existing_precedence = nodes
					.get(existing)
					.and_then(|item| item.precedence)
					.unwrap_or_default();
				if seed.precedence >= existing_precedence {
					best_definition_by_identity.insert(identity, seed.node_id.clone());
				}
			}
			None => {
				best_definition_by_identity.insert(identity, seed.node_id.clone());
			}
		}
	}

	let mut override_groups = BTreeMap::<(String, String), Vec<&DefinitionSeed>>::new();
	for seed in &definition_seeds {
		override_groups
			.entry((seed.definition_key.clone(), seed.definition_value.clone()))
			.or_default()
			.push(seed);
	}
	for seeds in override_groups.values_mut() {
		seeds.sort_by_key(|item| (item.precedence, item.line, item.column));
		for pair in seeds.windows(2) {
			let from = pair[0];
			let to = pair[1];
			insert_edge(
				&mut edges,
				SemanticGraphEdge {
					kind: SemanticGraphEdgeKind::Overrides,
					from: from.node_id.clone(),
					to: to.node_id.clone(),
					label: None,
					count: None,
					sample: None,
				},
			);
		}
	}

	for relative_path in contributors
		.iter()
		.map(|item| item.relative_path.clone())
		.collect::<BTreeSet<_>>()
	{
		let mut same_path = contributors
			.iter()
			.filter(|item| item.relative_path == relative_path)
			.collect::<Vec<_>>();
		same_path.sort_by_key(|item| item.precedence);
		for pair in same_path.windows(2) {
			let from = contributor_file_node_id(&pair[0].mod_id, &pair[0].relative_path);
			let to = contributor_file_node_id(&pair[1].mod_id, &pair[1].relative_path);
			insert_edge(
				&mut edges,
				SemanticGraphEdge {
					kind: SemanticGraphEdgeKind::Overrides,
					from,
					to,
					label: None,
					count: None,
					sample: None,
				},
			);
		}
	}

	let mut resource_definition_lines = HashMap::<ContributorFileKey, Vec<&DefinitionSeed>>::new();
	for seed in &definition_seeds {
		resource_definition_lines
			.entry((seed.mod_id.clone(), seed.relative_path.clone()))
			.or_default()
			.push(seed);
	}
	for seeds in resource_definition_lines.values_mut() {
		seeds.sort_by_key(|item| (item.line, item.column));
	}

	let block_attachments = build_block_nodes(
		state,
		family_id,
		&contributor_ids,
		&BlockParents {
			symbol_seed_ids: &symbol_seed_ids,
			resource_definition_lines: &resource_definition_lines,
		},
		&mut nodes,
		&mut edges,
	);

	attach_scalar_assignments(
		state,
		family_id,
		&contributor_ids,
		&block_attachments,
		&mut nodes,
	);
	attach_key_usages(
		state,
		family_id,
		&contributor_ids,
		&block_attachments,
		&mut nodes,
	);
	attach_alias_usages(
		state,
		family_id,
		&contributor_ids,
		&block_attachments,
		&mut nodes,
	);
	attach_symbol_references(
		state,
		family_id,
		&contributor_ids,
		&block_attachments,
		&mut nodes,
	);
	attach_resource_references(
		state,
		ResourceReferenceContext {
			family_id,
			contributor_ids: &contributor_ids,
			resource_definition_lines: &resource_definition_lines,
			best_definition_by_identity: &best_definition_by_identity,
			family_node_id: &family_node_id,
		},
		&mut nodes,
		&mut edges,
	);
	mark_referenced_nodes(&mut nodes, &edges);

	let artifact = SemanticGraphArtifact {
		family_id: family_id.to_string(),
		defaults: SemanticGraphViewDefaults::default(),
		nodes: nodes.into_values().collect(),
		edges: edges.into_values().collect(),
	};
	Ok(artifact)
}

fn collect_family_contributors(input: &ResolvedInput, family_id: &str) -> Vec<FamilyContributor> {
	let profile = eu4();
	let mut contributors = Vec::new();
	for (relative_path, items) in &input.file_inventory {
		let Some(fid) = profile.family_id_for(relative_path) else {
			continue;
		};
		if fid != family_id {
			continue;
		}
		for item in items {
			contributors.push(FamilyContributor {
				mod_id: item.mod_id.clone(),
				relative_path: relative_path.clone(),
				precedence: item.precedence,
				is_base_game: item.is_base_game,
				parse_ok_hint: item.parse_ok_hint,
			});
		}
	}
	// Each mod contributes a game path once. The only pair sharing (path,
	// precedence, mod) is a synthetic base and the contributor it copies,
	// which also share their file, so the stable sort keeps them in inventory
	// order without consulting where either file lies on disk.
	contributors.sort_by(|left, right| {
		(&left.relative_path, left.precedence, &left.mod_id).cmp(&(
			&right.relative_path,
			right.precedence,
			&right.mod_id,
		))
	});
	contributors
}

/// The definitions of a family's contributor files, in node id order, and
/// the node standing for each symbol definition, by its index in
/// `semantic_index.definitions`.
struct DefinitionSeeds {
	seeds: Vec<DefinitionSeed>,
	symbol_seed_ids: HashMap<usize, String>,
}

fn collect_definition_seeds(
	state: &RuntimeState,
	family_id: &str,
	contributor_lookup: &HashMap<ContributorFileKey, &FamilyContributor>,
) -> DefinitionSeeds {
	let mut seeds = BTreeMap::<String, DefinitionSeed>::new();
	let mut symbol_seed_ids = HashMap::new();
	for (index, definition) in state.semantic_index.definitions.iter().enumerate() {
		let Some(contributor) =
			contributor_lookup.get(&(definition.mod_id.clone(), definition.path.clone()))
		else {
			continue;
		};
		let seed = DefinitionSeed {
			node_id: format!(
				"definition:symbol:{}:{}:{}:{}:{}",
				symbol_kind_text(definition.kind),
				definition.mod_id,
				definition.path,
				definition.line,
				definition.name
			),
			label: definition.name.clone(),
			mod_id: definition.mod_id.clone(),
			relative_path: definition.path.clone(),
			line: definition.line,
			column: definition.column,
			precedence: contributor.precedence,
			definition_key: format!("symbol:{}", symbol_kind_text(definition.kind)),
			definition_value: definition.name.clone(),
		};
		symbol_seed_ids.insert(index, seed.node_id.clone());
		seeds.insert(seed.node_id.clone(), seed);
	}

	for reference in &state.semantic_index.resource_references {
		let Some(contributor) =
			contributor_lookup.get(&(reference.mod_id.clone(), reference.path.clone()))
		else {
			continue;
		};
		let Some(target_family) = definition_reference_family(&reference.key) else {
			continue;
		};
		if target_family != family_id {
			continue;
		}
		let seed = DefinitionSeed {
			node_id: format!(
				"definition:resource:{}:{}:{}:{}:{}",
				reference.key, reference.mod_id, reference.path, reference.line, reference.value
			),
			label: reference.value.clone(),
			mod_id: reference.mod_id.clone(),
			relative_path: reference.path.clone(),
			line: reference.line,
			column: reference.column,
			precedence: contributor.precedence,
			definition_key: reference.key.clone(),
			definition_value: reference.value.clone(),
		};
		seeds.insert(seed.node_id.clone(), seed);
	}

	DefinitionSeeds {
		seeds: seeds.into_values().collect(),
		symbol_seed_ids,
	}
}

/// Where a semantic block hangs: under the symbol definition enclosing it,
/// else under the nearest resource definition above it in its file.
struct BlockParents<'a> {
	symbol_seed_ids: &'a HashMap<usize, String>,
	resource_definition_lines: &'a HashMap<ContributorFileKey, Vec<&'a DefinitionSeed>>,
}

fn build_block_nodes(
	state: &RuntimeState,
	family_id: &str,
	contributor_ids: &HashMap<ContributorFileKey, String>,
	parents: &BlockParents<'_>,
	nodes: &mut BTreeMap<String, SemanticGraphNode>,
	edges: &mut BTreeMap<(u8, String, String, String), SemanticGraphEdge>,
) -> HashMap<usize, String> {
	let mut attachments = HashMap::new();
	for scope in &state.semantic_index.scopes {
		if scope.kind == ScopeKind::File {
			continue;
		}
		let profile = eu4();
		let Some(fid) = profile.family_id_for(&scope.path) else {
			continue;
		};
		if fid != family_id {
			continue;
		}
		let Some(file_node_id) = contributor_ids
			.get(&(scope.mod_id.clone(), scope.path.clone()))
			.cloned()
		else {
			continue;
		};
		let node_id = format!("block:{}:{}:{}", scope.mod_id, scope.path, scope.id);
		let parent_id =
			definition_parent_for_scope(state, scope, parents, nodes).unwrap_or(file_node_id);
		nodes.insert(
			node_id.clone(),
			SemanticGraphNode {
				id: node_id.clone(),
				kind: SemanticGraphNodeKind::SemanticBlock,
				label: format!("{} @ {}", scope_kind_text(scope.kind), scope.span.line),
				mod_id: Some(scope.mod_id.clone()),
				path: Some(scope.path.clone()),
				line: Some(scope.span.line),
				column: Some(scope.span.column),
				precedence: nodes.get(&parent_id).and_then(|item| item.precedence),
				is_base_game: None,
				parse_ok_hint: None,
				scope_id: Some(scope.id),
				scope_kind: Some(scope_kind_text(scope.kind).to_string()),
				definition_key: None,
				definition_value: None,
				target_kind: None,
				referenced: false,
				resource_reference_count: 0,
				scalar_assignment_count: 0,
				symbol_reference_count: 0,
				key_usage_count: 0,
				alias_usage_count: 0,
				default_visible: false,
				evidence: SemanticNodeEvidence::default(),
			},
		);
		insert_edge(
			edges,
			SemanticGraphEdge {
				kind: SemanticGraphEdgeKind::Contains,
				from: parent_id,
				to: node_id.clone(),
				label: None,
				count: None,
				sample: None,
			},
		);
		attachments.insert(scope.id, node_id);
	}
	attachments
}

fn definition_parent_for_scope(
	state: &RuntimeState,
	scope: &ScopeNode,
	parents: &BlockParents<'_>,
	nodes: &BTreeMap<String, SemanticGraphNode>,
) -> Option<String> {
	if let Some(def_idx) = nearest_enclosing_definition(state, scope.id)
		&& let Some(node_id) = parents.symbol_seed_ids.get(&def_idx)
		&& nodes.contains_key(node_id)
	{
		return Some(node_id.clone());
	}

	parents
		.resource_definition_lines
		.get(&(scope.mod_id.clone(), scope.path.clone()))
		.and_then(|items| {
			items
				.iter()
				.rev()
				.find(|item| item.line <= scope.span.line)
				.map(|item| item.node_id.clone())
		})
}

fn attach_scalar_assignments(
	state: &RuntimeState,
	family_id: &str,
	contributor_ids: &HashMap<ContributorFileKey, String>,
	block_attachments: &HashMap<usize, String>,
	nodes: &mut BTreeMap<String, SemanticGraphNode>,
) {
	for item in &state.semantic_index.scalar_assignments {
		if let Some(node_id) = attachment_node_for_scoped_item(
			&item.mod_id,
			&item.path,
			item.scope_id,
			family_id,
			contributor_ids,
			block_attachments,
		) {
			push_scalar_evidence(nodes, &node_id, item);
		}
	}
}

fn attach_key_usages(
	state: &RuntimeState,
	family_id: &str,
	contributor_ids: &HashMap<ContributorFileKey, String>,
	block_attachments: &HashMap<usize, String>,
	nodes: &mut BTreeMap<String, SemanticGraphNode>,
) {
	for item in &state.semantic_index.key_usages {
		if let Some(node_id) = attachment_node_for_scoped_item(
			&item.mod_id,
			&item.path,
			item.scope_id,
			family_id,
			contributor_ids,
			block_attachments,
		) {
			push_key_usage_evidence(nodes, &node_id, item);
		}
	}
}

fn attach_alias_usages(
	state: &RuntimeState,
	family_id: &str,
	contributor_ids: &HashMap<ContributorFileKey, String>,
	block_attachments: &HashMap<usize, String>,
	nodes: &mut BTreeMap<String, SemanticGraphNode>,
) {
	for item in &state.semantic_index.alias_usages {
		if let Some(node_id) = attachment_node_for_scoped_item(
			&item.mod_id,
			&item.path,
			item.scope_id,
			family_id,
			contributor_ids,
			block_attachments,
		) {
			push_alias_usage_evidence(nodes, &node_id, item);
		}
	}
}

fn attach_symbol_references(
	state: &RuntimeState,
	family_id: &str,
	contributor_ids: &HashMap<ContributorFileKey, String>,
	block_attachments: &HashMap<usize, String>,
	nodes: &mut BTreeMap<String, SemanticGraphNode>,
) {
	for item in &state.semantic_index.references {
		if let Some(node_id) = attachment_node_for_scoped_item(
			&item.mod_id,
			&item.path,
			item.scope_id,
			family_id,
			contributor_ids,
			block_attachments,
		) {
			push_symbol_reference_evidence(nodes, &node_id, item);
		}
	}
}

fn attachment_node_for_scoped_item(
	mod_id: &str,
	path: &GamePath,
	scope_id: usize,
	family_id: &str,
	contributor_ids: &HashMap<ContributorFileKey, String>,
	block_attachments: &HashMap<usize, String>,
) -> Option<String> {
	let profile = eu4();
	let fid = profile.family_id_for(path)?;
	if fid != family_id {
		return None;
	}
	if let Some(node_id) = block_attachments.get(&scope_id) {
		return Some(node_id.clone());
	}
	contributor_ids
		.get(&(mod_id.to_string(), path.to_owned()))
		.cloned()
}

fn attach_resource_references(
	state: &RuntimeState,
	ctx: ResourceReferenceContext<'_>,
	nodes: &mut BTreeMap<String, SemanticGraphNode>,
	edges: &mut BTreeMap<(u8, String, String, String), SemanticGraphEdge>,
) {
	let mut aggregate_edges =
		HashMap::<(SemanticGraphEdgeKind, String, String), (usize, String)>::new();
	for item in &state.semantic_index.resource_references {
		let Some(file_node_id) = ctx
			.contributor_ids
			.get(&(item.mod_id.clone(), item.path.clone()))
			.cloned()
		else {
			continue;
		};
		let profile = eu4();
		let Some(fid) = profile.family_id_for(&item.path) else {
			continue;
		};
		if fid != ctx.family_id {
			continue;
		}
		if definition_reference_family(&item.key) == Some(ctx.family_id) {
			continue;
		}
		let source =
			resource_reference_source_node(item, &file_node_id, ctx.resource_definition_lines);
		push_resource_reference_evidence(nodes, &source, item);
		match classify_reference_target(ctx.family_id, &item.key) {
			ReferenceTargetClass::SameFamily => {
				let target = ctx
					.best_definition_by_identity
					.get(&(item.key.clone(), item.value.clone()))
					.cloned()
					.unwrap_or_else(|| ctx.family_node_id.to_string());
				let entry = aggregate_edges
					.entry((
						SemanticGraphEdgeKind::ReferencesIntraFamily,
						source.clone(),
						target,
					))
					.or_insert((0, format!("{} = {}", item.key, item.value)));
				entry.0 += 1;
			}
			ReferenceTargetClass::OtherFamily(target_family) => {
				let target =
					ensure_external_target_node(nodes, target_family, ExternalTargetKind::Family);
				let entry = aggregate_edges
					.entry((
						SemanticGraphEdgeKind::ReferencesCrossFamily,
						source.clone(),
						target,
					))
					.or_insert((0, format!("{} = {}", item.key, item.value)));
				entry.0 += 1;
			}
			ReferenceTargetClass::Localisation => {
				let target = ensure_external_target_node(
					nodes,
					"localisation",
					ExternalTargetKind::Localisation,
				);
				let entry = aggregate_edges
					.entry((
						SemanticGraphEdgeKind::ReferencesExternal,
						source.clone(),
						target,
					))
					.or_insert((0, format!("{} = {}", item.key, item.value)));
				entry.0 += 1;
			}
			ReferenceTargetClass::AssetUi => {
				let target =
					ensure_external_target_node(nodes, "asset_ui", ExternalTargetKind::AssetUi);
				let entry = aggregate_edges
					.entry((
						SemanticGraphEdgeKind::ReferencesExternal,
						source.clone(),
						target,
					))
					.or_insert((0, format!("{} = {}", item.key, item.value)));
				entry.0 += 1;
			}
			ReferenceTargetClass::Unknown => {
				let target =
					ensure_external_target_node(nodes, "unknown", ExternalTargetKind::Unknown);
				let entry = aggregate_edges
					.entry((
						SemanticGraphEdgeKind::ReferencesExternal,
						source.clone(),
						target,
					))
					.or_insert((0, format!("{} = {}", item.key, item.value)));
				entry.0 += 1;
			}
		}
	}

	for ((kind, from, to), (count, sample)) in aggregate_edges {
		insert_edge(
			edges,
			SemanticGraphEdge {
				kind,
				from,
				to,
				label: Some(sample.clone()),
				count: Some(count),
				sample: Some(sample),
			},
		);
	}
}

fn resource_reference_source_node(
	item: &ResourceReference,
	file_node_id: &str,
	resource_definition_lines: &HashMap<ContributorFileKey, Vec<&DefinitionSeed>>,
) -> String {
	resource_definition_lines
		.get(&(item.mod_id.clone(), item.path.clone()))
		.and_then(|items| {
			items
				.iter()
				.rev()
				.find(|seed| seed.line <= item.line)
				.map(|seed| seed.node_id.clone())
		})
		.unwrap_or_else(|| file_node_id.to_string())
}

fn ensure_external_target_node(
	nodes: &mut BTreeMap<String, SemanticGraphNode>,
	label: &str,
	target_kind: ExternalTargetKind,
) -> String {
	let node_id = format!("external_target:{target_kind:?}:{label}");
	nodes
		.entry(node_id.clone())
		.or_insert_with(|| SemanticGraphNode {
			id: node_id.clone(),
			kind: SemanticGraphNodeKind::ExternalTarget,
			label: label.to_string(),
			mod_id: None,
			path: None,
			line: None,
			column: None,
			precedence: None,
			is_base_game: None,
			parse_ok_hint: None,
			scope_id: None,
			scope_kind: None,
			definition_key: None,
			definition_value: None,
			target_kind: Some(target_kind),
			referenced: true,
			resource_reference_count: 0,
			scalar_assignment_count: 0,
			symbol_reference_count: 0,
			key_usage_count: 0,
			alias_usage_count: 0,
			default_visible: false,
			evidence: SemanticNodeEvidence::default(),
		});
	node_id
}

fn mark_referenced_nodes(
	nodes: &mut BTreeMap<String, SemanticGraphNode>,
	edges: &BTreeMap<(u8, String, String, String), SemanticGraphEdge>,
) {
	let parent_by_child = edges
		.values()
		.filter(|edge| edge.kind == SemanticGraphEdgeKind::Contains)
		.map(|edge| (edge.to.clone(), edge.from.clone()))
		.collect::<HashMap<_, _>>();
	let mut pending = Vec::<String>::new();
	for edge in edges.values() {
		if matches!(
			edge.kind,
			SemanticGraphEdgeKind::Contains | SemanticGraphEdgeKind::Overrides
		) {
			continue;
		}
		pending.push(edge.from.clone());
		pending.push(edge.to.clone());
	}
	for node in nodes.values() {
		if node.kind == SemanticGraphNodeKind::SemanticBlock
			&& (node.resource_reference_count > 0
				|| node.scalar_assignment_count > 0
				|| node.symbol_reference_count > 0
				|| node.key_usage_count > 0
				|| node.alias_usage_count > 0)
		{
			pending.push(node.id.clone());
		}
	}
	let mut visited = HashSet::<String>::new();
	while let Some(node_id) = pending.pop() {
		if !visited.insert(node_id.clone()) {
			continue;
		}
		if let Some(node) = nodes.get_mut(&node_id) {
			node.referenced = true;
			if let Some(parent_id) = parent_by_child.get(&node_id) {
				pending.push(parent_id.clone());
			}
		}
	}
}

fn classify_reference_target(current_family_id: &str, key: &str) -> ReferenceTargetClass {
	if let Some(target_family) = definition_reference_family(key) {
		if target_family == current_family_id {
			return ReferenceTargetClass::SameFamily;
		}
		return ReferenceTargetClass::OtherFamily(target_family);
	}
	if is_localisation_reference_key(key) {
		return ReferenceTargetClass::Localisation;
	}
	if is_asset_reference_key(key) {
		return ReferenceTargetClass::AssetUi;
	}
	if let Some(target_family) = gameplay_target_family(key) {
		if target_family == current_family_id {
			return ReferenceTargetClass::SameFamily;
		}
		return ReferenceTargetClass::OtherFamily(target_family);
	}
	ReferenceTargetClass::Unknown
}

/// The content families whose definitions the index records under a
/// definition key, and the family each key's declarations live in.
pub(crate) const DEFINITION_REFERENCE_FAMILIES: &[(&str, &str)] = &[
	("fervor_definition", "common/fervor"),
	("decree_definition", "common/decrees"),
	(
		"federation_advancement_definition",
		"common/federation_advancements",
	),
	("golden_bull_definition", "common/golden_bulls"),
	(
		"flagship_modification_definition",
		"common/flagship_modifications",
	),
	("holy_order_definition", "common/holy_orders"),
	("naval_doctrine_definition", "common/naval_doctrines"),
	("defender_of_faith_definition", "common/defender_of_faith"),
	("isolationism_definition", "common/isolationism"),
	("professionalism_definition", "common/professionalism"),
	("powerprojection_definition", "common/powerprojection"),
	(
		"subject_type_upgrade_definition",
		"common/subject_type_upgrades",
	),
	("government_rank_definition", "common/government_ranks"),
	("achievement_definition", "common/achievements"),
	("age_definition", "common/ages"),
	("institution_definition", "common/institutions"),
	("great_project_definition", "common/great_projects"),
	("culture_definition", "common/cultures"),
	("advisor_type_definition", "common/advisortypes"),
	("government_name_definition", "common/government_names"),
	("custom_gui_definition", "common/custom_gui"),
	("event_modifier_definition", "common/event_modifiers"),
	(
		"province_triggered_modifier_definition",
		"common/province_triggered_modifiers",
	),
	("cb_type_definition", "common/cb_types"),
	("idea_group_definition", "common/ideas"),
	("diplomatic_action_definition", "common/diplomatic_actions"),
	("scripted_trigger_definition", "common/scripted_triggers"),
	(
		"new_diplomatic_action_definition",
		"common/new_diplomatic_actions",
	),
	("building_definition", "common/buildings"),
	("province_name_table", "common/province_names"),
	("tile_definition", "map/random/tiles"),
	("random_name_table", "map/random_names"),
	("random_map_scenario", "map/random/scenarios"),
	("advisor_definition", "history/advisors"),
	("technology_definition", "common/technologies"),
];

/// The content family a definition key's declarations live in.
pub(crate) fn definition_reference_family(key: &str) -> Option<&'static str> {
	DEFINITION_REFERENCE_FAMILIES
		.iter()
		.find(|(name, _)| *name == key)
		.map(|(_, family)| *family)
}

fn gameplay_target_family(key: &str) -> Option<&'static str> {
	match key {
		"region" => Some("map/region"),
		"area" => Some("map/area"),
		"superregion" => Some("map/superregion"),
		"continent" => Some("map/continent"),
		"provincegroup" => Some("map/provincegroup"),
		"religion" => Some("common/religions"),
		"culture" => Some("common/cultures"),
		"technology_group" => Some("common/technology"),
		"government_reform" => Some("common/government_reforms"),
		"estate" => Some("common/estates"),
		"province_id" | "location" => Some("history/provinces"),
		"first" | "second" => Some("common/country_tags"),
		_ => None,
	}
}

fn is_localisation_reference_key(key: &str) -> bool {
	matches!(
		key,
		"localisation" | "custom_tooltip" | "scenario_name_key" | "province_name_literal"
	)
}

fn is_asset_reference_key(key: &str) -> bool {
	matches!(
		key,
		"icon"
			| "gfx" | "button_gfx"
			| "marker_sprite"
			| "unit_sprite_start"
			| "tile_color_group"
			| "tile_color_rgb"
	)
}

fn push_resource_reference_evidence(
	nodes: &mut BTreeMap<String, SemanticGraphNode>,
	node_id: &str,
	item: &ResourceReference,
) {
	if let Some(node) = nodes.get_mut(node_id) {
		node.resource_reference_count += 1;
		node.evidence
			.resource_references
			.push(SemanticEvidenceItem {
				label: item.key.clone(),
				value: Some(item.value.clone()),
				line: item.line,
				column: item.column,
			});
	}
}

fn push_scalar_evidence(
	nodes: &mut BTreeMap<String, SemanticGraphNode>,
	node_id: &str,
	item: &ScalarAssignment,
) {
	if let Some(node) = nodes.get_mut(node_id) {
		node.scalar_assignment_count += 1;
		node.evidence.scalar_assignments.push(SemanticEvidenceItem {
			label: item.key.clone(),
			value: Some(item.value.clone()),
			line: item.line,
			column: item.column,
		});
	}
}

fn push_symbol_reference_evidence(
	nodes: &mut BTreeMap<String, SemanticGraphNode>,
	node_id: &str,
	item: &SymbolReference,
) {
	if let Some(node) = nodes.get_mut(node_id) {
		node.symbol_reference_count += 1;
		node.evidence.symbol_references.push(SemanticEvidenceItem {
			label: symbol_kind_text(item.kind).to_string(),
			value: Some(item.name.clone()),
			line: item.line,
			column: item.column,
		});
	}
}

fn push_key_usage_evidence(
	nodes: &mut BTreeMap<String, SemanticGraphNode>,
	node_id: &str,
	item: &KeyUsage,
) {
	if let Some(node) = nodes.get_mut(node_id) {
		node.key_usage_count += 1;
		node.evidence.key_usages.push(SemanticEvidenceItem {
			label: item.key.clone(),
			value: None,
			line: item.line,
			column: item.column,
		});
	}
}

fn push_alias_usage_evidence(
	nodes: &mut BTreeMap<String, SemanticGraphNode>,
	node_id: &str,
	item: &AliasUsage,
) {
	if let Some(node) = nodes.get_mut(node_id) {
		node.alias_usage_count += 1;
		node.evidence.alias_usages.push(SemanticEvidenceItem {
			label: item.alias.clone(),
			value: None,
			line: item.line,
			column: item.column,
		});
	}
}

fn insert_edge(
	edges: &mut BTreeMap<(u8, String, String, String), SemanticGraphEdge>,
	edge: SemanticGraphEdge,
) {
	let edge_order = match edge.kind {
		SemanticGraphEdgeKind::Contains => 0,
		SemanticGraphEdgeKind::Overrides => 1,
		SemanticGraphEdgeKind::ReferencesIntraFamily => 2,
		SemanticGraphEdgeKind::ReferencesCrossFamily => 3,
		SemanticGraphEdgeKind::ReferencesExternal => 4,
	};
	let key = (
		edge_order,
		edge.from.clone(),
		edge.to.clone(),
		edge.label.clone().unwrap_or_default(),
	);
	edges.insert(key, edge);
}

fn contributor_file_node_id(mod_id: &str, relative_path: &GamePath) -> String {
	format!("file:{mod_id}:{relative_path}")
}

fn scope_kind_text(kind: ScopeKind) -> &'static str {
	match kind {
		ScopeKind::File => "file",
		ScopeKind::Event => "event",
		ScopeKind::ScriptedEffect => "scripted_effect",
		ScopeKind::Trigger => "trigger",
		ScopeKind::Effect => "effect",
		ScopeKind::Block => "block",
	}
}

fn symbol_kind_text(kind: crate::model::SymbolKind) -> &'static str {
	match kind {
		crate::model::SymbolKind::Event => "event",
		crate::model::SymbolKind::Decision => "decision",
		crate::model::SymbolKind::ScriptedEffect => "scripted_effect",
		crate::model::SymbolKind::ScriptedTrigger => "scripted_trigger",
		crate::model::SymbolKind::DiplomaticAction => "diplomatic_action",
		crate::model::SymbolKind::TriggeredModifier => "triggered_modifier",
	}
}

fn is_false(value: &bool) -> bool {
	!*value
}

fn render_semantic_graph_html(
	artifact: &SemanticGraphArtifact,
) -> Result<String, Box<dyn std::error::Error>> {
	// `<` appears only inside JSON strings, where `<` is the same
	// character, so no data text can close the script element or open a
	// comment whatever its case.
	let embedded_json = serde_json::to_string(artifact)?.replace('<', "\\u003c");
	let family = html_text(&artifact.family_id);
	let template = r#"<!doctype html>
<html lang="en">
<head>
	<meta charset="utf-8">
	<meta name="viewport" content="width=device-width, initial-scale=1">
	<title>foch semantic graph - __FAMILY__</title>
	<style>
		:root {{
			color-scheme: light dark;
			font-family: ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
			background: #0f1115;
			color: #e6e9ef;
		}}
		body {{
			margin: 0;
			display: grid;
			grid-template-columns: 280px 1fr 360px;
			min-height: 100vh;
			background: #0f1115;
		}}
		aside, main {{
			padding: 16px;
			overflow: auto;
			border-right: 1px solid #232733;
		}}
		#details {{
			border-right: 0;
			background: #121724;
		}}
		h1, h2, h3 {{
			margin: 0 0 12px 0;
			font-size: 16px;
		}}
		.controls label {{
			display: flex;
			gap: 8px;
			align-items: center;
			margin: 8px 0;
			font-size: 13px;
		}}
		.tree {{
			font-size: 13px;
			line-height: 1.45;
		}}
		.tree ul {{
			list-style: none;
			margin: 0;
			padding-left: 20px;
			border-left: 1px solid #2b3344;
		}}
		.tree li {{
			margin: 6px 0;
		}}
		.node {{
			display: block;
			width: 100%;
			text-align: left;
			border: 1px solid #2d3547;
			background: #171d28;
			color: inherit;
			border-radius: 8px;
			padding: 8px 10px;
			cursor: pointer;
		}}
		.node.active {{
			border-color: #7aa2f7;
			box-shadow: 0 0 0 1px #7aa2f7 inset;
		}}
		.badges {{
			display: flex;
			flex-wrap: wrap;
			gap: 6px;
			margin-top: 6px;
		}}
		.badge {{
			display: inline-block;
			padding: 1px 6px;
			border-radius: 999px;
			font-size: 11px;
			background: #243047;
			color: #b9c7e3;
		}}
		.edge-list {{
			margin-top: 6px;
			display: flex;
			flex-direction: column;
			gap: 4px;
		}}
		.edge-item {{
			font-size: 12px;
			color: #a8b3cf;
		}}
		.section {{
			margin-top: 18px;
		}}
		.section ul {{
			padding-left: 18px;
		}}
		code {{
			font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
		}}
	</style>
</head>
<body>
	<aside>
		<h1>Semantic Graph</h1>
		<p><code>__FAMILY__</code></p>
		<div class="controls" id="controls"></div>
	</aside>
	<main>
		<div id="tree" class="tree"></div>
	</main>
	<aside id="details">
		<h2>Details</h2>
		<div id="details-body">Select a node.</div>
	</aside>
	<script id="semantic-graph-data" type="application/json">__JSON__</script>
	<script>
	const graph = JSON.parse(document.getElementById("semantic-graph-data").textContent);
	const defaults = graph.defaults;
	const state = {{
		showContains: defaults.show_contains,
		showOverrides: defaults.show_overrides,
		showIntraFamilyRefs: defaults.show_intra_family_refs,
		showCrossFamilyRefs: defaults.show_cross_family_refs,
		showExternalRefs: defaults.show_external_refs,
		showNestedBlocks: defaults.show_nested_blocks,
		showEvidenceLeaves: defaults.show_evidence_leaves,
		showUnreferencedBlocks: defaults.show_unreferenced_blocks,
		showUnreferencedDefinitions: defaults.show_unreferenced_definitions,
		selectedNodeId: null,
	}};
	const controls = [
		["showContains", "Show contains"],
		["showOverrides", "Show overrides"],
		["showIntraFamilyRefs", "Show intra-family refs"],
		["showCrossFamilyRefs", "Show cross-family refs"],
		["showExternalRefs", "Show external refs"],
		["showNestedBlocks", "Show nested blocks"],
		["showEvidenceLeaves", "Show evidence leaves"],
		["showUnreferencedBlocks", "Show unreferenced blocks"],
		["showUnreferencedDefinitions", "Show unreferenced definitions"],
	];
	const nodesById = new Map(graph.nodes.map((node) => [node.id, node]));
	const containsChildren = new Map();
	const outgoingById = new Map();
	const incomingById = new Map();
	for (const edge of graph.edges) {{
		if (edge.kind === "contains") {{
			if (!containsChildren.has(edge.from)) containsChildren.set(edge.from, []);
			containsChildren.get(edge.from).push(edge.to);
		}} else {{
			if (!outgoingById.has(edge.from)) outgoingById.set(edge.from, []);
			outgoingById.get(edge.from).push(edge);
			if (!incomingById.has(edge.to)) incomingById.set(edge.to, []);
			incomingById.get(edge.to).push(edge);
		}}
	}}
	function visibleNode(node) {{
		if (node.kind === "semantic_block") {{
			return state.showNestedBlocks && (state.showUnreferencedBlocks || node.referenced);
		}}
		if (node.kind === "definition") {{
			return state.showUnreferencedDefinitions || node.referenced;
		}}
		return node.kind !== "external_target";
	}}
	function allowedRefKind(kind) {{
		if (kind === "references_intra_family") return state.showIntraFamilyRefs;
		if (kind === "references_cross_family") return state.showCrossFamilyRefs;
		if (kind === "references_external") return state.showExternalRefs;
		if (kind === "overrides") return state.showOverrides;
		return false;
	}}
	function renderControls() {{
		const el = document.getElementById("controls");
		el.innerHTML = controls.map(([key, label]) => `
			<label><input type="checkbox" data-key="${{key}}" ${{state[key] ? "checked" : ""}}> ${{label}}</label>
		`).join("");
		for (const input of el.querySelectorAll("input")) {{
			input.addEventListener("change", (event) => {{
				state[event.target.dataset.key] = event.target.checked;
				render();
			}});
		}}
	}}
	// Every value from the graph data is text: script names, values and
	// file names can hold `<`, `&` or quotes, which must show as written.
	function esc(value) {{
		return String(value ?? "").replace(/[&<>"']/g, (ch) => ({{
			"&": "&amp;",
			"<": "&lt;",
			">": "&gt;",
			'"': "&quot;",
			"'": "&#39;",
		}})[ch]);
	}}
	function renderBadges(node) {{
		const badges = [];
		badges.push(`<span class="badge">${{esc(node.kind)}}</span>`);
		if (node.mod_id) badges.push(`<span class="badge">${{esc(node.mod_id)}}</span>`);
		if (node.precedence !== null && node.precedence !== undefined) badges.push(`<span class="badge">precedence ${{esc(node.precedence)}}</span>`);
		if (node.scope_kind) badges.push(`<span class="badge">${{esc(node.scope_kind)}}</span>`);
		if (node.referenced) badges.push(`<span class="badge">referenced</span>`);
		if (node.resource_reference_count) badges.push(`<span class="badge">${{esc(node.resource_reference_count)}} refs</span>`);
		if (node.scalar_assignment_count) badges.push(`<span class="badge">${{esc(node.scalar_assignment_count)}} scalars</span>`);
		if (node.symbol_reference_count) badges.push(`<span class="badge">${{esc(node.symbol_reference_count)}} symbol refs</span>`);
		if (node.key_usage_count) badges.push(`<span class="badge">${{esc(node.key_usage_count)}} keys</span>`);
		return badges.length ? `<div class="badges">${{badges.join("")}}</div>` : "";
	}}
	function renderEdgeList(nodeId) {{
		const edges = (outgoingById.get(nodeId) || []).filter((edge) => allowedRefKind(edge.kind));
		if (!edges.length) return "";
		return `<div class="edge-list">${{edges.map((edge) => {{
			const target = nodesById.get(edge.to);
			const label = edge.label ? ` <code>${{esc(edge.label)}}</code>` : "";
			const count = edge.count ? ` ×${{esc(edge.count)}}` : "";
			return `<div class="edge-item">${{esc(edge.kind)}} → <button data-node="${{esc(edge.to)}}" class="link-button">${{esc(target ? target.label : edge.to)}}</button>${{count}}${{label}}</div>`;
		}}).join("")}}</div>`;
	}}
	function renderEvidencePreview(node) {{
		if (!state.showEvidenceLeaves) return "";
		const samples = [];
		for (const item of (node.evidence?.resource_references || []).slice(0, 3)) {{
			samples.push(`<span class="badge">${{esc(item.label)}}=${{esc(item.value)}}</span>`);
		}}
		for (const item of (node.evidence?.scalar_assignments || []).slice(0, 3)) {{
			samples.push(`<span class="badge">${{esc(item.label)}}=${{esc(item.value)}}</span>`);
		}}
		return samples.length ? `<div class="badges">${{samples.join("")}}</div>` : "";
	}}
	function renderTreeNode(nodeId) {{
		const node = nodesById.get(nodeId);
		if (!node || !visibleNode(node)) return "";
		const childIds = state.showContains || node.kind === "family"
			? (containsChildren.get(nodeId) || [])
			: [];
		const children = childIds.map(renderTreeNode).filter(Boolean).join("");
		return `
			<li>
				<button class="node ${{state.selectedNodeId === nodeId ? "active" : ""}}" data-node="${{esc(nodeId)}}">
					<div><strong>${{esc(node.label)}}</strong></div>
					${{renderBadges(node)}}
					${{state.showOverrides ? renderEdgeList(nodeId).replaceAll("references_", "").replaceAll("overrides", "overrides") : renderEdgeList(nodeId)}}
					${{renderEvidencePreview(node)}}
				</button>
				${{children ? `<ul>${{children}}</ul>` : ""}}
			</li>
		`;
	}}
	function renderTree() {{
		const tree = document.getElementById("tree");
		const roots = graph.nodes.filter((node) => node.kind === "family");
		tree.innerHTML = `<ul>${{roots.map((node) => renderTreeNode(node.id)).join("")}}</ul>`;
		for (const button of tree.querySelectorAll("button[data-node]")) {{
			button.addEventListener("click", (event) => {{
				const id = event.currentTarget.dataset.node;
				state.selectedNodeId = id;
				renderDetails(id);
				renderTree();
			}});
		}}
	}
	function renderEvidenceSection(title, items) {{
		if (!items || !items.length) return "";
		return `<div class="section"><h3>${{esc(title)}}</h3><ul>${{items.map((item) => `<li><code>${{esc(item.label)}}</code>${{item.value ? ` = <code>${{esc(item.value)}}</code>` : ""}} <span>(${{esc(item.line)}}:${{esc(item.column)}})</span></li>`).join("")}}</ul></div>`;
	}}
	function renderDetails(nodeId) {{
		const node = nodesById.get(nodeId);
		const details = document.getElementById("details-body");
		if (!node) {{
			details.textContent = "Select a node.";
			return;
		}}
		const outgoing = (outgoingById.get(nodeId) || []).filter((edge) => allowedRefKind(edge.kind));
		const incoming = (incomingById.get(nodeId) || []).filter((edge) => allowedRefKind(edge.kind));
		details.innerHTML = `
			<div class="section"><strong>${{esc(node.label)}}</strong></div>
			<div class="section"><code>${{esc(node.kind)}}</code></div>
			${{node.mod_id ? `<div class="section">mod: <code>${{esc(node.mod_id)}}</code></div>` : ""}}
			${{node.path ? `<div class="section">path: <code>${{esc(node.path)}}</code></div>` : ""}}
			${{node.definition_key ? `<div class="section">definition: <code>${{esc(node.definition_key)}}</code> = <code>${{esc(node.definition_value)}}</code></div>` : ""}}
			${{node.scope_id !== null && node.scope_id !== undefined ? `<div class="section">scope: <code>${{esc(node.scope_id)}}</code></div>` : ""}}
			${{renderEvidenceSection("Resource references", node.evidence?.resource_references)}}
			${{renderEvidenceSection("Scalar assignments", node.evidence?.scalar_assignments)}}
			${{renderEvidenceSection("Symbol references", node.evidence?.symbol_references)}}
			${{renderEvidenceSection("Key usages", node.evidence?.key_usages)}}
			${{renderEvidenceSection("Alias usages", node.evidence?.alias_usages)}}
			${{outgoing.length ? `<div class="section"><h3>Outgoing edges</h3><ul>${{outgoing.map((edge) => {{
				const target = nodesById.get(edge.to);
				return `<li><code>${{esc(edge.kind)}}</code> → ${{esc(target ? target.label : edge.to)}}</li>`;
			}}).join("")}}</ul></div>` : ""}}
			${{incoming.length ? `<div class="section"><h3>Incoming edges</h3><ul>${{incoming.map((edge) => {{
				const source = nodesById.get(edge.from);
				return `<li><code>${{esc(edge.kind)}}</code> ← ${{esc(source ? source.label : edge.from)}}</li>`;
			}}).join("")}}</ul></div>` : ""}}
		`;
		for (const button of details.querySelectorAll("button[data-node]")) {{
			button.addEventListener("click", (event) => {{
				const id = event.currentTarget.dataset.node;
				state.selectedNodeId = id;
				render();
			}});
		}}
	}
	function render() {{
		renderControls();
		renderTree();
		if (state.selectedNodeId) {{
			renderDetails(state.selectedNodeId);
		}}
	}}
	render();
	</script>
</body>
</html>
	"#;
	let html = template
		.replace("{{", "{")
		.replace("}}", "}")
		.replace("__FAMILY__", &family)
		.replace("__JSON__", &embedded_json);
	Ok(html)
}

/// `text` escaped for HTML element content.
fn html_text(text: &str) -> String {
	let mut escaped = String::with_capacity(text.len());
	for character in text.chars() {
		match character {
			'&' => escaped.push_str("&amp;"),
			'<' => escaped.push_str("&lt;"),
			'>' => escaped.push_str("&gt;"),
			'"' => escaped.push_str("&quot;"),
			'\'' => escaped.push_str("&#39;"),
			other => escaped.push(other),
		}
	}
	escaped
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::game::eu4::Eu4;
	use crate::graph::model::{GraphArtifactFormat, GraphModeSelection, GraphScopeSelection};
	use crate::input::ResolvedInputContributor;
	use crate::input::request::InputRequest;
	use crate::model::{
		DocumentFamily, DocumentRecord, GamePathBuf, KeyUsage, MaybeScope, ScalarAssignment,
		ScopeNode, SemanticIndex, SourceSpan, base_scope, test_support,
	};
	use crate::playset::Playset;
	use std::collections::{BTreeMap, HashMap};
	use std::path::PathBuf;

	#[test]
	fn classifier_keeps_same_family_definitions_separate_from_cross_family_refs() {
		assert_eq!(
			classify_reference_target("common/holy_orders", "holy_order_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/achievements", "achievement_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/ages", "age_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/buildings", "building_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/institutions", "institution_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/great_projects", "great_project_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/cultures", "culture_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/advisortypes", "advisor_type_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/government_names", "government_name_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/custom_gui", "custom_gui_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/event_modifiers", "event_modifier_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target(
				"common/province_triggered_modifiers",
				"province_triggered_modifier_definition"
			),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/cb_types", "cb_type_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/ideas", "idea_group_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/diplomatic_actions", "diplomatic_action_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/scripted_triggers", "scripted_trigger_definition"),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target(
				"common/new_diplomatic_actions",
				"new_diplomatic_action_definition"
			),
			ReferenceTargetClass::SameFamily
		);
		assert_eq!(
			classify_reference_target("common/holy_orders", "region"),
			ReferenceTargetClass::OtherFamily("map/region")
		);
		assert_eq!(
			classify_reference_target("common/holy_orders", "custom_tooltip"),
			ReferenceTargetClass::Localisation
		);
		assert_eq!(
			classify_reference_target("common/holy_orders", "icon"),
			ReferenceTargetClass::AssetUi
		);
	}

	#[test]
	fn semantic_mode_requires_family_before_input_resolution() {
		let request = InputRequest::from_playset_path(
			PathBuf::from("/definitely/missing.playset"),
			crate::input::config::Config::default(),
		);
		let result = run_semantic_graph_with_options(
			request,
			Path::new("/tmp/ignored"),
			GraphBuildOptions {
				include_game_base: false,
				mode: GraphModeSelection::Semantic,
				scope: GraphScopeSelection::Input,
				format: GraphArtifactFormat::Both,
				root: None,
				family: None,
				definition_kinds: Vec::new(),
			},
		);
		assert!(result.is_err());
		assert_eq!(
			result.expect_err("missing family").to_string(),
			"semantic graph mode requires --family"
		);
	}

	fn holy_orders() -> &'static ContentFamilyDescriptor {
		eu4()
			.descriptor_for_root_family("common/holy_orders")
			.expect("holy orders family")
	}

	fn game_path(text: &str) -> GamePathBuf {
		GamePathBuf::parse(text).expect("valid game path")
	}

	fn contributor(
		mod_id: &str,
		root: &str,
		path: &GamePathBuf,
		precedence: usize,
	) -> ResolvedInputContributor {
		ResolvedInputContributor {
			mod_id: mod_id.to_string(),
			root_path: PathBuf::from(root),
			relative_path: path.clone(),
			precedence,
			is_base_game: false,
			is_synthetic_base: false,
			parse_ok_hint: None,
			mod_hash: None,
		}
	}

	#[test]
	fn family_artifacts_are_written_one_directory_level_per_family_id_name() {
		let out = Path::new("graphs");
		assert_eq!(
			family_artifact_dir(out, holy_orders()),
			out.join("semantic").join("common").join("holy_orders")
		);
		for family in crate::game::eu4::content::eu4_content_families() {
			let dir = family_artifact_dir(out, family);
			let below = dir
				.strip_prefix(out.join("semantic"))
				.unwrap_or_else(|_| panic!("{} escapes semantic/", family.id.as_str()));
			assert!(
				below
					.components()
					.all(|component| matches!(component, std::path::Component::Normal(_))),
				"{} is not a plain directory under semantic/",
				family.id.as_str()
			);
			assert_eq!(
				below.components().count(),
				family.id.as_str().split('/').count(),
				"{}",
				family.id.as_str()
			);
		}
	}

	#[test]
	fn family_contributors_are_ordered_by_game_path_precedence_and_mod() {
		let extra = game_path("common/holy_orders/extra.txt");
		let mut input = test_input();
		// A synthetic base copies its seed contributor, file included, at
		// precedence 0, so the two are the same family contributor and their
		// relative order is not observable. The roots are spelled so their
		// disk order is the reverse of the mod order, which must not decide.
		let mut synthetic = contributor("mod:b", "/z", &extra, 0);
		synthetic.is_synthetic_base = true;
		input.file_inventory.insert(
			extra.clone(),
			vec![
				synthetic,
				contributor("mod:b", "/z", &extra, 0),
				contributor("mod:c", "/a", &extra, 2),
				contributor("mod:a", "/y", &extra, 2),
			],
		);
		let elsewhere = game_path("common/ideas/elsewhere.txt");
		input.file_inventory.insert(
			elsewhere.clone(),
			vec![contributor("mod:a", "/y", &elsewhere, 1)],
		);

		let order = collect_family_contributors(&input, "common/holy_orders")
			.into_iter()
			.map(|item| {
				(
					item.relative_path.as_str().to_string(),
					item.precedence,
					item.mod_id,
				)
			})
			.collect::<Vec<_>>();
		assert_eq!(
			order,
			[
				(
					"common/holy_orders/extra.txt".to_string(),
					0,
					"mod:b".to_string()
				),
				(
					"common/holy_orders/extra.txt".to_string(),
					0,
					"mod:b".to_string()
				),
				(
					"common/holy_orders/extra.txt".to_string(),
					2,
					"mod:a".to_string()
				),
				(
					"common/holy_orders/extra.txt".to_string(),
					2,
					"mod:c".to_string()
				),
				(
					"common/holy_orders/orders.txt".to_string(),
					0,
					"base:eu4".to_string()
				),
				(
					"common/holy_orders/orders.txt".to_string(),
					1,
					"mod:test".to_string()
				),
			]
		);
	}

	#[test]
	fn blocks_hang_under_the_symbol_definition_that_encloses_them() {
		let input = test_input();
		let mut state = test_runtime_state();
		state
			.semantic_index
			.definitions
			.push(crate::model::SymbolDefinition {
				kind: crate::model::SymbolKind::ScriptedEffect,
				name: "order_effect".to_string(),
				module: String::new(),
				local_name: "order_effect".to_string(),
				mod_id: "mod:test".to_string(),
				path: game_path("common/holy_orders/orders.txt"),
				line: 2,
				column: 1,
				scope_id: 0,
				declared_this_type: MaybeScope::Unknown,
				inferred_this_type: MaybeScope::Unknown,
				inferred_this_mask: crate::model::ScopeSet::EMPTY,
				inferred_from_mask: crate::model::ScopeSet::EMPTY,
				inferred_root_mask: crate::model::ScopeSet::EMPTY,
				required_params: Vec::new(),
				optional_params: Vec::new(),
				scope_param_names: Vec::new(),
			});
		state.scope_definition_map.insert(0, vec![0]);

		let artifact =
			build_semantic_graph_artifact(&input, &state, holy_orders()).expect("artifact");
		let definition = "definition:symbol:scripted_effect:mod:test:common/holy_orders/orders.txt:2:order_effect";
		assert!(artifact.nodes.iter().any(|node| node.id == definition));
		assert!(artifact.edges.iter().any(|edge| {
			edge.kind == SemanticGraphEdgeKind::Contains
				&& edge.from == definition
				&& edge.to == "block:mod:test:common/holy_orders/orders.txt:1"
		}));
	}

	#[test]
	fn builder_keeps_definition_trunk_but_prunes_unreferenced_block_details() {
		let input = test_input();
		let state = test_runtime_state();
		let artifact =
			build_semantic_graph_artifact(&input, &state, holy_orders()).expect("artifact");
		let family = artifact
			.nodes
			.iter()
			.find(|node| node.kind == SemanticGraphNodeKind::Family)
			.expect("family node");
		assert_eq!(family.label, "common/holy_orders");
		let definition = artifact
			.nodes
			.iter()
			.find(|node| {
				node.kind == SemanticGraphNodeKind::Definition
					&& node.definition_key.as_deref() == Some("holy_order_definition")
					&& node.definition_value.as_deref() == Some("order_alpha")
			})
			.expect("definition");
		assert!(definition.default_visible);
		let block = artifact
			.nodes
			.iter()
			.find(|node| node.kind == SemanticGraphNodeKind::SemanticBlock)
			.expect("block");
		assert!(!block.default_visible);
		assert!(artifact.edges.iter().any(|edge| {
			edge.kind == SemanticGraphEdgeKind::ReferencesCrossFamily
				&& edge.label.as_deref() == Some("region = europe_region")
		}));
		assert!(artifact.edges.iter().any(|edge| {
			edge.kind == SemanticGraphEdgeKind::ReferencesExternal
				&& edge.label.as_deref() == Some("custom_tooltip = HOLY_ORDER_TOOLTIP")
		}));
	}

	#[test]
	fn html_renderer_emits_valid_braces_for_css_and_js_templates() {
		let input = test_input();
		let state = test_runtime_state();
		let artifact =
			build_semantic_graph_artifact(&input, &state, holy_orders()).expect("artifact");
		let html = render_semantic_graph_html(&artifact).expect("html");
		assert!(html.contains("const state = {"));
		assert!(html.contains(":root {"));
		assert!(html.contains("data-key=\"${key}\""));
		assert!(!html.contains("const state = {{"));
		assert!(!html.contains("${{"));
	}

	/// Script values and file names are data: a node label that looks like
	/// markup cannot close the data script or reach `innerHTML` unescaped.
	#[test]
	fn html_renderer_treats_graph_text_as_text() {
		let input = test_input();
		let state = test_runtime_state();
		let mut artifact =
			build_semantic_graph_artifact(&input, &state, holy_orders()).expect("artifact");
		let payload = "</SCRIPT><img src=x onerror=alert(1)>";
		artifact.nodes[0].label = payload.to_string();
		artifact.family_id = "<b>family</b>".to_string();
		let html = render_semantic_graph_html(&artifact).expect("html");

		assert!(!html.contains("<img"), "a data `<` reached the markup");
		assert!(!html.to_ascii_lowercase().contains("</script><"));
		assert!(html.contains("&lt;b&gt;family&lt;/b&gt;"));
		let data = html
			.split(r#"<script id="semantic-graph-data" type="application/json">"#)
			.nth(1)
			.and_then(|rest| rest.split("</script>").next())
			.expect("embedded data");
		let parsed: serde_json::Value = serde_json::from_str(data).expect("embedded JSON");
		assert_eq!(parsed["nodes"][0]["label"], payload);
		// Every interpolation of graph data goes through `esc`.
		for raw in [
			"${node.label}",
			"${node.kind}",
			"${node.mod_id}",
			"${node.path}",
			"${node.definition_value}",
			"${item.label}",
			"${item.value}",
			"${edge.label}",
			"${edge.kind}",
			"${edge.to}",
			"${target ? ",
			"${source ? ",
			"${title}",
			"${nodeId}",
		] {
			assert!(!html.contains(raw), "unescaped interpolation {raw}");
		}
	}

	#[test]
	fn referenced_blocks_mark_definition_ancestors_visible() {
		let mut nodes = BTreeMap::from([
			(
				"family:common/holy_orders".to_string(),
				test_graph_node("family:common/holy_orders", SemanticGraphNodeKind::Family),
			),
			(
				"file:mod:test:common/holy_orders/orders.txt".to_string(),
				test_graph_node(
					"file:mod:test:common/holy_orders/orders.txt",
					SemanticGraphNodeKind::ContributorFile,
				),
			),
			(
				"definition:holy_order_definition:order_alpha".to_string(),
				test_graph_node(
					"definition:holy_order_definition:order_alpha",
					SemanticGraphNodeKind::Definition,
				),
			),
			(
				"block:mod:test:common/holy_orders/orders.txt:1".to_string(),
				SemanticGraphNode {
					id: "block:mod:test:common/holy_orders/orders.txt:1".to_string(),
					kind: SemanticGraphNodeKind::SemanticBlock,
					label: "block @ 3".to_string(),
					mod_id: None,
					path: None,
					line: None,
					column: None,
					precedence: None,
					is_base_game: None,
					parse_ok_hint: None,
					scope_id: Some(1),
					scope_kind: Some("block".to_string()),
					definition_key: None,
					definition_value: None,
					target_kind: None,
					referenced: false,
					resource_reference_count: 1,
					scalar_assignment_count: 0,
					symbol_reference_count: 0,
					key_usage_count: 0,
					alias_usage_count: 0,
					default_visible: false,
					evidence: SemanticNodeEvidence::default(),
				},
			),
			(
				"external_target:Family:map/region".to_string(),
				SemanticGraphNode {
					id: "external_target:Family:map/region".to_string(),
					kind: SemanticGraphNodeKind::ExternalTarget,
					label: "map/region".to_string(),
					mod_id: None,
					path: None,
					line: None,
					column: None,
					precedence: None,
					is_base_game: None,
					parse_ok_hint: None,
					scope_id: None,
					scope_kind: None,
					definition_key: None,
					definition_value: None,
					target_kind: Some(ExternalTargetKind::Family),
					referenced: true,
					resource_reference_count: 0,
					scalar_assignment_count: 0,
					symbol_reference_count: 0,
					key_usage_count: 0,
					alias_usage_count: 0,
					default_visible: false,
					evidence: SemanticNodeEvidence::default(),
				},
			),
		]);
		let mut edges = BTreeMap::new();
		insert_edge(
			&mut edges,
			SemanticGraphEdge {
				kind: SemanticGraphEdgeKind::Contains,
				from: "family:common/holy_orders".to_string(),
				to: "file:mod:test:common/holy_orders/orders.txt".to_string(),
				label: None,
				count: None,
				sample: None,
			},
		);
		insert_edge(
			&mut edges,
			SemanticGraphEdge {
				kind: SemanticGraphEdgeKind::Contains,
				from: "file:mod:test:common/holy_orders/orders.txt".to_string(),
				to: "definition:holy_order_definition:order_alpha".to_string(),
				label: None,
				count: None,
				sample: None,
			},
		);
		insert_edge(
			&mut edges,
			SemanticGraphEdge {
				kind: SemanticGraphEdgeKind::Contains,
				from: "definition:holy_order_definition:order_alpha".to_string(),
				to: "block:mod:test:common/holy_orders/orders.txt:1".to_string(),
				label: None,
				count: None,
				sample: None,
			},
		);
		insert_edge(
			&mut edges,
			SemanticGraphEdge {
				kind: SemanticGraphEdgeKind::ReferencesCrossFamily,
				from: "block:mod:test:common/holy_orders/orders.txt:1".to_string(),
				to: "external_target:Family:map/region".to_string(),
				label: Some("region = europe_region".to_string()),
				count: Some(1),
				sample: None,
			},
		);

		mark_referenced_nodes(&mut nodes, &edges);

		assert!(nodes["block:mod:test:common/holy_orders/orders.txt:1"].referenced);
		assert!(nodes["definition:holy_order_definition:order_alpha"].referenced);
		assert!(nodes["file:mod:test:common/holy_orders/orders.txt"].referenced);
		assert!(nodes["family:common/holy_orders"].referenced);
	}

	fn test_graph_node(id: &str, kind: SemanticGraphNodeKind) -> SemanticGraphNode {
		SemanticGraphNode {
			id: id.to_string(),
			kind,
			label: id.to_string(),
			mod_id: None,
			path: None,
			line: None,
			column: None,
			precedence: None,
			is_base_game: None,
			parse_ok_hint: None,
			scope_id: None,
			scope_kind: None,
			definition_key: None,
			definition_value: None,
			target_kind: None,
			referenced: false,
			resource_reference_count: 0,
			scalar_assignment_count: 0,
			symbol_reference_count: 0,
			key_usage_count: 0,
			alias_usage_count: 0,
			default_visible: false,
			evidence: SemanticNodeEvidence::default(),
		}
	}

	fn test_input() -> ResolvedInput {
		let mut file_inventory = BTreeMap::new();
		let orders = GamePathBuf::parse("common/holy_orders/orders.txt").expect("valid game path");
		file_inventory.insert(
			orders.clone(),
			vec![
				ResolvedInputContributor {
					mod_id: "base:eu4".to_string(),
					root_path: PathBuf::from("/base"),
					relative_path: orders.clone(),
					precedence: 0,
					is_base_game: true,
					is_synthetic_base: false,
					parse_ok_hint: Some(true),
					mod_hash: None,
				},
				ResolvedInputContributor {
					mod_id: "mod:test".to_string(),
					root_path: PathBuf::from("/mod"),
					relative_path: orders.clone(),
					precedence: 1,
					is_base_game: false,
					is_synthetic_base: false,
					parse_ok_hint: Some(true),
					mod_hash: Some("hash-mod-test".to_string()),
				},
			],
		);
		ResolvedInput {
			playlist_path: PathBuf::from("/tmp/test.playset"),
			playlist: Playset {
				game: Eu4,
				name: "test".to_string(),
				mods: Vec::new(),
			},
			mods: Vec::new(),
			installed_base_snapshot: None,
			cache_game_version: None,
			game_version: None,
			mod_snapshots: Vec::new(),
			script_cache: Default::default(),
			file_inventory,
			verified_absent_base_paths: BTreeSet::new(),
			requested_retained_paths: None,
			effective_retained_paths: None,
		}
	}

	fn test_runtime_state() -> RuntimeState {
		test_support::install_defaults();
		let scopes = vec![
			ScopeNode {
				id: 0,
				kind: ScopeKind::File,
				parent: None,
				this_type: MaybeScope::Known(base_scope::country()),
				aliases: std::collections::BTreeMap::new(),
				mod_id: "mod:test".to_string(),
				path: crate::model::GamePathBuf::parse("common/holy_orders/orders.txt")
					.expect("valid game path"),
				span: SourceSpan { line: 1, column: 1 },
				key: String::new(),
				inherits_this: false,
			},
			ScopeNode {
				id: 1,
				kind: ScopeKind::Block,
				parent: Some(0),
				this_type: MaybeScope::Known(base_scope::country()),
				aliases: std::collections::BTreeMap::new(),
				mod_id: "mod:test".to_string(),
				path: crate::model::GamePathBuf::parse("common/holy_orders/orders.txt")
					.expect("valid game path"),
				span: SourceSpan { line: 2, column: 1 },
				key: String::new(),
				inherits_this: false,
			},
		];
		RuntimeState {
			semantic_index: SemanticIndex {
				documents: vec![DocumentRecord {
					mod_id: "mod:test".to_string(),
					path: crate::model::GamePathBuf::parse("common/holy_orders/orders.txt")
						.expect("valid game path"),
					family: DocumentFamily::Clausewitz,
					parse_ok: true,
				}],
				scopes,
				definitions: vec![],
				references: vec![],
				alias_usages: vec![],
				key_usages: vec![KeyUsage {
					key: "modifier".to_string(),
					mod_id: "mod:test".to_string(),
					path: crate::model::GamePathBuf::parse("common/holy_orders/orders.txt")
						.expect("valid game path"),
					line: 3,
					column: 2,
					scope_id: 1,
					this_type: MaybeScope::Known(base_scope::country()),
				}],
				scalar_assignments: vec![ScalarAssignment {
					key: "cost".to_string(),
					value: "50".to_string(),
					mod_id: "mod:test".to_string(),
					path: crate::model::GamePathBuf::parse("common/holy_orders/orders.txt")
						.expect("valid game path"),
					line: 4,
					column: 2,
					scope_id: 1,
				}],
				localisation_definitions: vec![],
				localisation_duplicates: vec![],
				ui_definitions: vec![],
				resource_references: vec![
					ResourceReference {
						key: "holy_order_definition".to_string(),
						value: "order_alpha".to_string(),
						mod_id: "base:eu4".to_string(),
						path: crate::model::GamePathBuf::parse("common/holy_orders/orders.txt")
							.expect("valid game path"),
						line: 1,
						column: 1,
					},
					ResourceReference {
						key: "holy_order_definition".to_string(),
						value: "order_alpha".to_string(),
						mod_id: "mod:test".to_string(),
						path: crate::model::GamePathBuf::parse("common/holy_orders/orders.txt")
							.expect("valid game path"),
						line: 1,
						column: 1,
					},
					ResourceReference {
						key: "region".to_string(),
						value: "europe_region".to_string(),
						mod_id: "mod:test".to_string(),
						path: crate::model::GamePathBuf::parse("common/holy_orders/orders.txt")
							.expect("valid game path"),
						line: 5,
						column: 2,
					},
					ResourceReference {
						key: "custom_tooltip".to_string(),
						value: "HOLY_ORDER_TOOLTIP".to_string(),
						mod_id: "mod:test".to_string(),
						path: crate::model::GamePathBuf::parse("common/holy_orders/orders.txt")
							.expect("valid game path"),
						line: 6,
						column: 2,
					},
				],
				csv_rows: vec![],
				json_properties: vec![],
				parse_issues: vec![],
			},
			definitions: vec![],
			overlap_status_by_def: HashMap::new(),
			winner_by_symbol: HashMap::new(),
			dependency_hints: HashMap::new(),
			scope_definition_map: HashMap::new(),
			enabled_mod_ids: BTreeSet::from(["mod:test".to_string()])
				.into_iter()
				.collect(),
			base_game_mod_id: Some("base:eu4".to_string()),
		}
	}
}
