//! One review event stream for progress, unit outcomes, later revisions, and
//! the finished review. Replaying it rebuilds that review. The relationship
//! graph reads the same stream.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::analyze::MergeAnalysisStage;
use super::error::{MergeError, MergeErrorSubject};
use super::review::{
	BASE_GAME_DISPLAY_NAME, MergeDisposition, MergeReview, MergeReviewContributor,
	MergeReviewDependency, MergeReviewMod, MergeUnitOutcome,
};
use crate::merge::conflict_view::ConflictView;
use crate::model::{GamePathBuf, HandlerResolutionRecord, MergeReportConflictResolution};

pub const REVIEW_EVENT_SCHEMA: &str = "foch.review_events.v1";
pub const RELATIONSHIP_GRAPH_SCHEMA: &str = "foch.relationship_graph.v1";

/// How many runs of one frozen identity to keep. A run still in progress is
/// kept only while it is among the newest names; eight newer runs of the same
/// identity can delete an older one that has not finished.
pub(crate) const REVIEW_RUN_RETENTION: usize = 8;

static REVIEW_RUN_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlannedUnit {
	pub index: u32,
	pub id: String,
	pub contributors: Vec<MergeReviewContributor>,
}

/// A revision output validation would apply to one unit. The product stream
/// carries an empty list: validation currently records counts and does not
/// change the review. Replay applies a non-empty list after finish.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ValidationPatch {
	pub id: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub disposition: Option<MergeDisposition>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub summary: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub note: Option<String>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub clear_output: bool,
}

/// Inputs `finish` used, captured before it rewrites contributor names or
/// appends the base-game node.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewFinish {
	pub display_names: BTreeMap<String, String>,
	pub mods: Vec<MergeReviewMod>,
	pub dependencies: Vec<MergeReviewDependency>,
	pub handler_resolutions: Vec<HandlerResolutionRecord>,
	pub conflict_resolutions: Vec<MergeReportConflictResolution>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReviewEvent {
	Progress {
		stage: MergeAnalysisStage,
		completed: bool,
		completed_units: Option<u64>,
		total_units: Option<u64>,
	},
	Planned {
		units: Vec<PlannedUnit>,
	},
	Unit {
		index: u32,
		outcome: Box<MergeUnitOutcome>,
	},
	Notes {
		id: String,
		notes: Vec<String>,
	},
	Withheld {
		id: String,
		reason: String,
	},
	Conflicts {
		id: String,
		file: GamePathBuf,
		views: Vec<ConflictView>,
	},
	Pruned {
		path: GamePathBuf,
	},
	Validation {
		fatal_errors: usize,
		strict_findings: usize,
		advisory_findings: usize,
		parse_errors: usize,
		unresolved_references: usize,
		missing_localisation: usize,
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		patches: Vec<ValidationPatch>,
	},
	Finish(Box<ReviewFinish>),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewStream {
	pub schema: String,
	pub events: Vec<ReviewEvent>,
}

impl ReviewStream {
	pub fn new(events: Vec<ReviewEvent>) -> Self {
		Self {
			schema: REVIEW_EVENT_SCHEMA.to_string(),
			events,
		}
	}
}

pub fn replay_review(events: &[ReviewEvent]) -> Result<MergeReview, MergeError> {
	super::review::replay_review(events)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GraphQuery {
	/// The `n` mods with the worst incident disposition, then the most shared
	/// units. Nodes stay in load order.
	Top { n: usize },
	/// The named mod and the mods that share a unit with it.
	Ego { mod_id: String },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RelationshipGraph {
	pub schema: String,
	pub nodes: Vec<GraphNode>,
	pub edges: Vec<GraphEdge>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GraphNode {
	pub mod_id: String,
	pub name: String,
	pub load_order: usize,
	pub is_base_game: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GraphEdge {
	pub left: String,
	pub right: String,
	pub shared_units: usize,
	pub worst: MergeDisposition,
}

impl RelationshipGraph {
	fn empty() -> Self {
		Self {
			schema: RELATIONSHIP_GRAPH_SCHEMA.to_string(),
			nodes: Vec::new(),
			edges: Vec::new(),
		}
	}
}

impl Default for RelationshipGraph {
	fn default() -> Self {
		Self::empty()
	}
}

pub fn relationship_graph(review: &MergeReview, query: GraphQuery) -> RelationshipGraph {
	relationship_graph_of_review_parts(review.mods(), review.units(), query)
}

/// The graph of one review's playset mods and units. A frontend that holds
/// the review's parts builds the same graph `--graph-json` exports.
pub fn relationship_graph_of_review_parts(
	mods: &[MergeReviewMod],
	units: &[MergeUnitOutcome],
	query: GraphQuery,
) -> RelationshipGraph {
	graph_from_units(units, &graph_nodes(mods), query)
}

/// The graph's nodes in load order. The base game comes last: it is the
/// ancestor every mod loads over, not a peer of them.
fn graph_nodes(mods: &[MergeReviewMod]) -> Vec<GraphNode> {
	mods.iter()
		.enumerate()
		.map(|(load_order, playset_mod)| GraphNode {
			mod_id: playset_mod.mod_id.clone(),
			name: playset_mod.name.clone(),
			load_order,
			is_base_game: playset_mod.is_base_game,
		})
		.collect::<Vec<_>>()
}

pub fn relationship_graph_from_events(
	events: &[ReviewEvent],
	query: GraphQuery,
) -> Result<RelationshipGraph, MergeError> {
	if events
		.iter()
		.any(|event| matches!(event, ReviewEvent::Finish(_)))
	{
		return Ok(relationship_graph(&replay_review(events)?, query));
	}
	let mut accumulator = GraphAccumulator::default();
	for event in events {
		accumulator.push(event);
	}
	Ok(accumulator.view(query))
}

/// Text form of a graph: one load-order line, then one edge per line.
pub fn render_relationship_graph(graph: &RelationshipGraph) -> String {
	if graph.edges.is_empty() {
		return String::new();
	}
	let mut lines = Vec::with_capacity(graph.edges.len() + 1);
	lines.push(
		graph
			.nodes
			.iter()
			.map(|node| node.name.as_str())
			.collect::<Vec<_>>()
			.join(" · "),
	);
	for edge in &graph.edges {
		lines.push(format!(
			"{} — {}  {}  {}",
			node_name(graph, &edge.left),
			node_name(graph, &edge.right),
			edge.shared_units,
			disposition_label(edge.worst)
		));
	}
	lines.join("\n")
}

fn node_name<'a>(graph: &'a RelationshipGraph, mod_id: &'a str) -> &'a str {
	graph
		.nodes
		.iter()
		.find(|node| node.mod_id == mod_id)
		.map_or(mod_id, |node| node.name.as_str())
}

fn disposition_label(disposition: MergeDisposition) -> &'static str {
	match disposition {
		MergeDisposition::Safe => "safe",
		MergeDisposition::Copy => "copy",
		MergeDisposition::NeedsUserChoice => "needs_user_choice",
		MergeDisposition::UnsupportedInput => "unsupported_input",
		MergeDisposition::EngineFailure => "engine_failure",
		MergeDisposition::Deferred => "deferred",
	}
}

fn graph_from_units(
	units: &[MergeUnitOutcome],
	nodes: &[GraphNode],
	query: GraphQuery,
) -> RelationshipGraph {
	let mut edges = BTreeMap::<(String, String), EdgeAccum>::new();
	for unit in units {
		add_pairs(
			&mut edges,
			unit.contributors
				.iter()
				.map(|contributor| contributor.mod_id.as_str()),
			unit.disposition,
		);
	}
	project(nodes, edges, query)
}

fn add_pairs<'a>(
	edges: &mut BTreeMap<(String, String), EdgeAccum>,
	contributors: impl IntoIterator<Item = &'a str>,
	disposition: MergeDisposition,
) {
	let ids = contributors.into_iter().collect::<Vec<_>>();
	for left_index in 0..ids.len() {
		for right in ids.iter().skip(left_index + 1) {
			let left = ids[left_index];
			if left == *right {
				continue;
			}
			let key = if left <= *right {
				(left.to_string(), (*right).to_string())
			} else {
				((*right).to_string(), left.to_string())
			};
			let edge = edges.entry(key).or_insert(EdgeAccum {
				shared_units: 0,
				worst: disposition,
			});
			edge.shared_units += 1;
			if disposition_rank(disposition) > disposition_rank(edge.worst) {
				edge.worst = disposition;
			}
		}
	}
}

struct EdgeAccum {
	shared_units: usize,
	worst: MergeDisposition,
}

/// The graph's nodes when the playset order is unknown: the contributors'
/// own precedence orders them, and the base game comes last.
fn nodes_from_review_contributors(contributors: &[&MergeReviewContributor]) -> Vec<GraphNode> {
	let mut by_id = BTreeMap::<String, GraphNode>::new();
	for contributor in contributors {
		by_id
			.entry(contributor.mod_id.clone())
			.and_modify(|node| {
				if contributor.precedence < node.load_order {
					node.load_order = contributor.precedence;
				}
				if !contributor.name.is_empty() {
					node.name = contributor.name.clone();
				}
			})
			.or_insert(GraphNode {
				mod_id: contributor.mod_id.clone(),
				name: contributor.name.clone(),
				load_order: contributor.precedence,
				is_base_game: contributor.is_base_game,
			});
	}
	let mut nodes = by_id.into_values().collect::<Vec<_>>();
	nodes.sort_by(|left, right| {
		left.is_base_game
			.cmp(&right.is_base_game)
			.then_with(|| left.load_order.cmp(&right.load_order))
			.then_with(|| left.mod_id.cmp(&right.mod_id))
	});
	for (index, node) in nodes.iter_mut().enumerate() {
		node.load_order = index;
	}
	nodes
}

fn project(
	nodes: &[GraphNode],
	edges: BTreeMap<(String, String), EdgeAccum>,
	query: GraphQuery,
) -> RelationshipGraph {
	let (selected, focus) = match query {
		GraphQuery::Ego { mod_id } => {
			if !nodes.iter().any(|node| node.mod_id == mod_id) {
				return RelationshipGraph::empty();
			}
			let mut keep = BTreeSet::new();
			keep.insert(mod_id.clone());
			for (left, right) in edges.keys() {
				if left == &mod_id || right == &mod_id {
					keep.insert(left.clone());
					keep.insert(right.clone());
				}
			}
			(keep, Some(mod_id))
		}
		GraphQuery::Top { n } => (top_mods(nodes, &edges, n), None),
	};
	let nodes = nodes
		.iter()
		.filter(|node| selected.contains(&node.mod_id))
		.cloned()
		.collect::<Vec<_>>();
	let edges = edges
		.into_iter()
		.filter(|((left, right), _)| {
			selected.contains(left)
				&& selected.contains(right)
				// One hop: an edge between two neighbours is two hops away.
				&& focus
					.as_ref()
					.is_none_or(|focus| left == focus || right == focus)
		})
		.map(|((left, right), edge)| GraphEdge {
			left,
			right,
			shared_units: edge.shared_units,
			worst: edge.worst,
		})
		.collect();
	RelationshipGraph {
		schema: RELATIONSHIP_GRAPH_SCHEMA.to_string(),
		nodes,
		edges,
	}
}

fn top_mods(
	nodes: &[GraphNode],
	edges: &BTreeMap<(String, String), EdgeAccum>,
	n: usize,
) -> BTreeSet<String> {
	let mut rank = nodes
		.iter()
		.map(|node| {
			let mut worst = 0_u8;
			let mut shared = 0_usize;
			for ((left, right), edge) in edges {
				if left == &node.mod_id || right == &node.mod_id {
					worst = worst.max(disposition_rank(edge.worst));
					shared += edge.shared_units;
				}
			}
			(worst, shared, node.mod_id.clone())
		})
		.collect::<Vec<_>>();
	rank.sort_by(|left, right| {
		right
			.0
			.cmp(&left.0)
			.then_with(|| right.1.cmp(&left.1))
			.then_with(|| left.2.cmp(&right.2))
	});
	rank.into_iter().take(n).map(|(_, _, id)| id).collect()
}

fn disposition_rank(disposition: MergeDisposition) -> u8 {
	match disposition {
		MergeDisposition::Safe => 1,
		MergeDisposition::Copy => 2,
		MergeDisposition::Deferred => 3,
		MergeDisposition::NeedsUserChoice => 4,
		MergeDisposition::UnsupportedInput => 5,
		MergeDisposition::EngineFailure => 6,
	}
}

#[derive(Clone, Debug)]
struct AccUnit {
	contributors: Vec<MergeReviewContributor>,
	disposition: MergeDisposition,
}

/// Live graph built as events arrive. `view` is computed from the snaps, so a
/// later withhold replaces the edge color.
#[derive(Clone, Debug, Default)]
pub struct GraphAccumulator {
	/// Units in plan order. A planned unit that has not resolved yet keeps
	/// its contributors, so the live graph shows the shape of the playset
	/// before the merge finishes.
	units: Vec<Option<AccUnit>>,
	by_id: BTreeMap<String, usize>,
	/// The playset's mods, learned from the finish event.
	mods: Option<Vec<MergeReviewMod>>,
}

impl GraphAccumulator {
	pub fn push(&mut self, event: &ReviewEvent) {
		match event {
			ReviewEvent::Planned { units } => {
				for unit in units {
					let index = self.reserve(unit.index);
					self.units[index] = Some(AccUnit {
						contributors: acc_contributors(&unit.contributors),
						disposition: MergeDisposition::Deferred,
					});
					self.by_id.insert(unit.id.clone(), index);
				}
			}
			ReviewEvent::Unit { index, outcome } => {
				let index = self.reserve(*index);
				self.units[index] = Some(AccUnit {
					contributors: acc_contributors(&outcome.contributors),
					disposition: outcome.disposition,
				});
				self.by_id.insert(outcome.id.clone(), index);
			}
			ReviewEvent::Withheld { id, .. } => {
				let Some(index) = self.by_id.get(id).copied() else {
					return;
				};
				if let Some(unit) = self.units[index].as_mut()
					&& matches!(
						unit.disposition,
						MergeDisposition::Safe | MergeDisposition::Copy
					) {
					unit.disposition = MergeDisposition::NeedsUserChoice;
				}
			}
			ReviewEvent::Finish(finish) => {
				self.mods = Some(finish.mods.clone());
			}
			_ => {}
		}
	}

	pub fn view(&self, query: GraphQuery) -> RelationshipGraph {
		let units = self.units.iter().flatten().collect::<Vec<&AccUnit>>();
		let nodes = acc_nodes(&units, self.mods.as_deref());
		let mut edges = BTreeMap::<(String, String), EdgeAccum>::new();
		for unit in &units {
			add_pairs(
				&mut edges,
				unit.contributors
					.iter()
					.map(|contributor| contributor.mod_id.as_str()),
				unit.disposition,
			);
		}
		project(&nodes, edges, query)
	}

	/// The plan slot an event names, growing the plan to fit it.
	fn reserve(&mut self, index: u32) -> usize {
		let index = usize::try_from(index).unwrap_or(usize::MAX);
		if index >= self.units.len() {
			self.units.resize(index + 1, None);
		}
		index
	}
}

/// The graph's nodes for a stream that has not finished yet. The playset
/// order is unknown then, so the contributors' own precedence orders them.
fn acc_nodes(units: &[&AccUnit], mods: Option<&[MergeReviewMod]>) -> Vec<GraphNode> {
	let Some(mods) = mods else {
		let contributors = units
			.iter()
			.flat_map(|unit| unit.contributors.iter())
			.collect::<Vec<_>>();
		return nodes_from_review_contributors(&contributors);
	};
	let mut all = mods.to_vec();
	let mut seen = BTreeSet::new();
	for contributor in units.iter().flat_map(|unit| unit.contributors.iter()) {
		if contributor.is_base_game && seen.insert(contributor.mod_id.clone()) {
			all.push(MergeReviewMod {
				mod_id: contributor.mod_id.clone(),
				name: BASE_GAME_DISPLAY_NAME.to_string(),
				position: None,
				is_base_game: true,
			});
		}
	}
	graph_nodes(&all)
}

fn acc_contributors(contributors: &[MergeReviewContributor]) -> Vec<MergeReviewContributor> {
	contributors
		.iter()
		.map(|contributor| MergeReviewContributor {
			mod_id: contributor.mod_id.clone(),
			name: if contributor.name.is_empty() {
				contributor.mod_id.clone()
			} else {
				contributor.name.clone()
			},
			source_paths: contributor.source_paths.clone(),
			precedence: contributor.precedence,
			is_base_game: contributor.is_base_game,
		})
		.collect()
}

#[derive(Clone, Debug)]
pub struct ReviewRunIdentity {
	pub frozen_id: String,
	pub run_id: String,
	pub playset_fingerprint: Option<String>,
	pub base_label: String,
}

pub(crate) fn new_review_run_identity(
	fingerprint: Option<&str>,
	base_label: &str,
	unit_ids: &[String],
) -> ReviewRunIdentity {
	ReviewRunIdentity {
		frozen_id: frozen_review_identity(fingerprint, base_label, unit_ids),
		run_id: new_run_id(),
		playset_fingerprint: fingerprint.map(str::to_owned),
		base_label: base_label.to_owned(),
	}
}

fn frozen_review_identity(
	fingerprint: Option<&str>,
	base_label: &str,
	unit_ids: &[String],
) -> String {
	let mut hasher = blake3::Hasher::new();
	hasher.update(b"foch.review_events.frozen.v1\0");
	hasher.update(fingerprint.unwrap_or("").as_bytes());
	hasher.update(&[0]);
	hasher.update(base_label.as_bytes());
	hasher.update(&[0]);
	for id in unit_ids {
		hasher.update(id.as_bytes());
		hasher.update(&[0]);
	}
	hasher.finalize().to_hex().to_string()
}

fn new_run_id() -> String {
	let millis = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|elapsed| elapsed.as_millis())
		.unwrap_or(0);
	let seq = REVIEW_RUN_SEQ.fetch_add(1, Ordering::Relaxed);
	// The name is sorted as text to find the newest runs, so every part of it
	// keeps a fixed width.
	format!("{millis:020}-{}-{seq:06}", std::process::id())
}

/// Journal when this process is the installed `foch` or `foch-desktop` binary.
/// `FOCH_REVIEW_EVENT_JOURNAL=1` forces it on and `0` forces it off. Cargo
/// test processes set `CARGO_MANIFEST_DIR`, so they do not write a journal
/// unless the variable forces one.
pub(crate) fn journal_enabled() -> bool {
	if let Ok(value) = std::env::var("FOCH_REVIEW_EVENT_JOURNAL") {
		let value = value.trim();
		if matches!(value, "0" | "false" | "FALSE") {
			return false;
		}
		if matches!(value, "1" | "true" | "TRUE") {
			return true;
		}
	}
	if std::env::var_os("CARGO_MANIFEST_DIR").is_some() {
		return false;
	}
	std::env::current_exe()
		.ok()
		.and_then(|path| path.file_stem().map(|stem| stem.to_owned()))
		.and_then(|stem| stem.into_string().ok())
		.is_some_and(|stem| matches!(stem.as_str(), "foch" | "foch-desktop"))
}

pub(crate) struct ReviewJournal {
	dir: PathBuf,
	events: File,
}

impl ReviewJournal {
	pub(crate) fn open(root: &Path, identity: &ReviewRunIdentity, keep: usize) -> io::Result<Self> {
		let frozen_dir = review_frozen_dir(root, &identity.frozen_id)?;
		fs::create_dir_all(&frozen_dir)?;
		let _lock = lock_frozen(&frozen_dir)?;
		let run_dir = frozen_dir.join(&identity.run_id);
		if !is_safe_component(&identity.run_id) {
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				"review run id is not a safe path component",
			));
		}
		fs::create_dir(&run_dir)?;
		let identity_json = serde_json::to_vec_pretty(&IdentityFile {
			schema: REVIEW_EVENT_SCHEMA,
			frozen_id: &identity.frozen_id,
			run_id: &identity.run_id,
			playset_fingerprint: identity.playset_fingerprint.as_deref(),
			base_label: &identity.base_label,
		})
		.map_err(io::Error::other)?;
		let mut identity_bytes = identity_json;
		identity_bytes.push(b'\n');
		fs::write(run_dir.join("identity.json"), identity_bytes)?;
		let events = OpenOptions::new()
			.create_new(true)
			.write(true)
			.open(run_dir.join("events.jsonl"))?;
		retain_runs(&frozen_dir, keep)?;
		Ok(Self {
			dir: run_dir,
			events,
		})
	}

	pub(crate) fn append(&mut self, event: &ReviewEvent) -> io::Result<()> {
		serde_json::to_writer(&mut self.events, event).map_err(io::Error::other)?;
		self.events.write_all(b"\n")?;
		self.events.flush()
	}

	pub(crate) fn finish(self) -> io::Result<()> {
		fs::write(self.dir.join("done"), b"ok\n")
	}
}

#[derive(Serialize)]
struct IdentityFile<'a> {
	schema: &'a str,
	frozen_id: &'a str,
	run_id: &'a str,
	playset_fingerprint: Option<&'a str>,
	base_label: &'a str,
}

#[cfg(test)]
pub(crate) fn persist_review_run(
	root: &Path,
	identity: &ReviewRunIdentity,
	events: &[ReviewEvent],
	keep: usize,
) -> io::Result<PathBuf> {
	let mut journal = ReviewJournal::open(root, identity, keep)?;
	for event in events {
		journal.append(event)?;
	}
	let dir = journal.dir.clone();
	journal.finish()?;
	Ok(dir)
}

#[cfg(test)]
pub(crate) fn load_review_events(path: &Path) -> io::Result<Vec<ReviewEvent>> {
	let text = fs::read_to_string(path)?;
	let mut events = Vec::new();
	for (index, line) in text.lines().enumerate() {
		if line.is_empty() {
			continue;
		}
		let event = serde_json::from_str(line).map_err(|error| {
			io::Error::new(
				io::ErrorKind::InvalidData,
				format!("review event line {}: {error}", index + 1),
			)
		})?;
		events.push(event);
	}
	Ok(events)
}

pub(crate) fn write_review_event_sidecar(
	staging: &Path,
	stream: &ReviewStream,
) -> Result<(), MergeError> {
	let path = staging.join(crate::model::MERGE_REVIEW_EVENTS_ARTIFACT_PATH);
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent)?;
	}
	let mut json = serde_json::to_vec_pretty(stream).map_err(|error| MergeError::Validation {
		subject: Some(MergeErrorSubject::Named("review events".to_string())),
		message: error.to_string(),
	})?;
	json.push(b'\n');
	fs::write(path, json)?;
	Ok(())
}

fn review_frozen_dir(root: &Path, frozen_id: &str) -> io::Result<PathBuf> {
	if !is_safe_component(frozen_id) {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"frozen review identity is not a safe path component",
		));
	}
	Ok(root.join("merge-review").join(frozen_id))
}

fn is_safe_component(value: &str) -> bool {
	!value.is_empty()
		&& value
			.bytes()
			.all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
		&& !value.contains("--")
}

struct ReviewLock {
	file: File,
}

impl Drop for ReviewLock {
	fn drop(&mut self) {
		let _ = self.file.unlock();
	}
}

fn lock_file(frozen_dir: &Path) -> io::Result<File> {
	OpenOptions::new()
		.create(true)
		.truncate(false)
		.read(true)
		.write(true)
		.open(frozen_dir.join(".lock"))
}

fn lock_frozen(frozen_dir: &Path) -> io::Result<ReviewLock> {
	let file = lock_file(frozen_dir)?;
	file.lock()?;
	Ok(ReviewLock { file })
}

#[cfg(all(test, windows))]
fn try_lock_frozen(frozen_dir: &Path) -> io::Result<ReviewLock> {
	let file = lock_file(frozen_dir)?;
	file.try_lock()?;
	Ok(ReviewLock { file })
}

fn retain_runs(frozen_dir: &Path, keep: usize) -> io::Result<()> {
	let mut runs = Vec::new();
	for entry in fs::read_dir(frozen_dir)? {
		let entry = entry?;
		let name = entry.file_name();
		let Some(name) = name.to_str() else {
			continue;
		};
		if !is_safe_component(name) || !entry.file_type()?.is_dir() {
			continue;
		}
		runs.push((name.to_string(), entry.path()));
	}
	runs.sort_by(|left, right| right.0.cmp(&left.0));
	for (_, path) in runs.into_iter().skip(keep) {
		fs::remove_dir_all(path)?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::merge::review::MergeUnitKind;

	fn contributor(mod_id: &str, precedence: usize) -> MergeReviewContributor {
		MergeReviewContributor {
			mod_id: mod_id.to_string(),
			name: mod_id.to_string(),
			source_paths: Vec::new(),
			precedence,
			is_base_game: false,
		}
	}

	fn path_for(index: u32) -> GamePathBuf {
		GamePathBuf::parse(&format!("common/test/{index}.txt")).expect("game path")
	}

	fn unit_event(
		index: u32,
		left: &str,
		right: &str,
		disposition: MergeDisposition,
	) -> ReviewEvent {
		ReviewEvent::Unit {
			index,
			outcome: Box::new(MergeUnitOutcome {
				id: format!("file:common/test/{index}.txt"),
				path: path_for(index),
				family: "test".to_string(),
				kind: MergeUnitKind::File,
				disposition,
				strategy: "structural_merge".to_string(),
				summary: String::new(),
				output_path: None,
				output_paths: Vec::new(),
				contributors: vec![contributor(left, 1), contributor(right, 2)],
				notes: Vec::new(),
				conflict_ids: Vec::new(),
				handler_resolutions: Vec::new(),
			}),
		}
	}

	fn planned(index: u32, left: &str, right: &str) -> PlannedUnit {
		PlannedUnit {
			index,
			id: format!("file:common/test/{index}.txt"),
			contributors: vec![contributor(left, 1), contributor(right, 2)],
		}
	}

	fn chain_events(count: u32) -> Vec<ReviewEvent> {
		let mut planned_units = Vec::new();
		let mut events = Vec::new();
		for index in 0..count {
			let left = format!("m{index:02}");
			let right = format!("m{:02}", index + 1);
			let disposition = if index >= 30 {
				MergeDisposition::EngineFailure
			} else {
				MergeDisposition::Safe
			};
			planned_units.push(planned(index, &left, &right));
			events.push(unit_event(index, &left, &right, disposition));
		}
		let mods = (0..=count)
			.map(|index| MergeReviewMod {
				mod_id: format!("m{index:02}"),
				name: format!("Mod {index:02}"),
				position: Some(index as usize),
				is_base_game: false,
			})
			.collect();
		let mut stream = vec![ReviewEvent::Planned {
			units: planned_units,
		}];
		stream.append(&mut events);
		stream.push(ReviewEvent::Finish(Box::new(ReviewFinish {
			display_names: BTreeMap::new(),
			mods,
			dependencies: Vec::new(),
			handler_resolutions: Vec::new(),
			conflict_resolutions: Vec::new(),
		})));
		stream
	}

	fn edge_key(edge: &GraphEdge) -> (String, String, usize, MergeDisposition) {
		(
			edge.left.clone(),
			edge.right.clone(),
			edge.shared_units,
			edge.worst,
		)
	}

	#[test]
	fn top_n_caps_nodes_and_ego_is_one_hop() {
		let events = chain_events(39);
		let top = relationship_graph_from_events(&events, GraphQuery::Top { n: 8 }).expect("graph");
		assert_eq!(top.nodes.len(), 8);
		assert!(top.edges.iter().all(|edge| {
			top.nodes.iter().any(|node| node.mod_id == edge.left)
				&& top.nodes.iter().any(|node| node.mod_id == edge.right)
		}));
		let ego = relationship_graph_from_events(
			&events,
			GraphQuery::Ego {
				mod_id: "m05".to_string(),
			},
		)
		.expect("ego");
		let ids = ego
			.nodes
			.iter()
			.map(|node| node.mod_id.as_str())
			.collect::<BTreeSet<_>>();
		assert_eq!(ids, BTreeSet::from(["m04", "m05", "m06"]));
		let ego_edges = ego
			.edges
			.iter()
			.map(|edge| (edge.left.as_str(), edge.right.as_str()))
			.collect::<BTreeSet<_>>();
		assert_eq!(
			ego_edges,
			BTreeSet::from([("m04", "m05"), ("m05", "m06")]),
			"the ego graph keeps one hop"
		);
		let missing = relationship_graph_from_events(
			&events,
			GraphQuery::Ego {
				mod_id: "missing".to_string(),
			},
		)
		.expect("missing focus");
		assert!(missing.nodes.is_empty());
		assert!(missing.edges.is_empty());
	}

	#[test]
	fn partial_snaps_match_replayed_edges_after_withhold() {
		let mut events = vec![
			ReviewEvent::Planned {
				units: vec![planned(0, "a", "b")],
			},
			unit_event(0, "a", "b", MergeDisposition::Safe),
			ReviewEvent::Withheld {
				id: "file:common/test/0.txt".to_string(),
				reason: "transformation withheld because related units require review: other"
					.to_string(),
			},
			ReviewEvent::Finish(Box::new(ReviewFinish {
				display_names: BTreeMap::from([
					("a".to_string(), "Alpha".to_string()),
					("b".to_string(), "Beta".to_string()),
				]),
				mods: vec![
					MergeReviewMod {
						mod_id: "a".to_string(),
						name: "Alpha".to_string(),
						position: Some(0),
						is_base_game: false,
					},
					MergeReviewMod {
						mod_id: "b".to_string(),
						name: "Beta".to_string(),
						position: Some(1),
						is_base_game: false,
					},
				],
				dependencies: Vec::new(),
				handler_resolutions: Vec::new(),
				conflict_resolutions: Vec::new(),
			})),
		];
		let replayed = relationship_graph_from_events(&events, GraphQuery::Top { n: 12 })
			.expect("replay graph");
		let mut accumulator = GraphAccumulator::default();
		for event in &events {
			accumulator.push(event);
		}
		let snap = accumulator.view(GraphQuery::Top { n: 12 });
		let replay_edges = replayed.edges.iter().map(edge_key).collect::<Vec<_>>();
		let snap_edges = snap.edges.iter().map(edge_key).collect::<Vec<_>>();
		assert_eq!(snap_edges, replay_edges);
		assert_eq!(snap, replayed, "the live snap and the review differ");
		assert_eq!(replay_edges[0].3, MergeDisposition::NeedsUserChoice);
		events.push(ReviewEvent::Validation {
			fatal_errors: 0,
			strict_findings: 0,
			advisory_findings: 0,
			parse_errors: 0,
			unresolved_references: 0,
			missing_localisation: 0,
			patches: Vec::new(),
		});
		let unchanged = replay_review(&events).expect("empty validation");
		events.push(ReviewEvent::Validation {
			fatal_errors: 1,
			strict_findings: 0,
			advisory_findings: 0,
			parse_errors: 0,
			unresolved_references: 0,
			missing_localisation: 0,
			patches: vec![ValidationPatch {
				id: "file:common/test/0.txt".to_string(),
				disposition: Some(MergeDisposition::EngineFailure),
				summary: Some("validation failed".to_string()),
				note: Some("checked".to_string()),
				clear_output: true,
			}],
		});
		let patched = replay_review(&events).expect("patched");
		assert_ne!(patched, unchanged);
		assert_eq!(
			patched.unit("file:common/test/0.txt").unwrap().disposition,
			MergeDisposition::EngineFailure
		);
	}

	#[test]
	fn a_base_game_contributor_loads_last_in_both_graphs() {
		let mut base = contributor("vanilla", 0);
		base.is_base_game = true;
		let mut outcome = unit_event(0, "a", "b", MergeDisposition::Safe).clone();
		let ReviewEvent::Unit { outcome: unit, .. } = &mut outcome else {
			unreachable!("unit event");
		};
		unit.contributors.push(base.clone());
		let events = vec![
			ReviewEvent::Planned {
				units: vec![PlannedUnit {
					index: 0,
					id: "file:common/test/0.txt".to_string(),
					contributors: vec![contributor("a", 1), contributor("b", 2), base.clone()],
				}],
			},
			outcome,
			ReviewEvent::Finish(Box::new(ReviewFinish {
				display_names: BTreeMap::from([
					("a".to_string(), "Alpha".to_string()),
					("b".to_string(), "Beta".to_string()),
				]),
				mods: vec![
					MergeReviewMod {
						mod_id: "a".to_string(),
						name: "Alpha".to_string(),
						position: Some(0),
						is_base_game: false,
					},
					MergeReviewMod {
						mod_id: "b".to_string(),
						name: "Beta".to_string(),
						position: Some(1),
						is_base_game: false,
					},
				],
				dependencies: Vec::new(),
				handler_resolutions: Vec::new(),
				conflict_resolutions: Vec::new(),
			})),
		];
		let replayed = relationship_graph_from_events(&events, GraphQuery::Top { n: 12 })
			.expect("replay graph");
		let mut accumulator = GraphAccumulator::default();
		for event in &events {
			accumulator.push(event);
		}
		let snap = accumulator.view(GraphQuery::Top { n: 12 });
		assert_eq!(snap, replayed, "the live snap and the review differ");
		let ids = replayed
			.nodes
			.iter()
			.map(|node| node.mod_id.as_str())
			.collect::<Vec<_>>();
		assert_eq!(ids, vec!["a", "b", "vanilla"]);
		assert!(
			replayed
				.nodes
				.last()
				.is_some_and(|node| node.is_base_game && node.name == "Europa Universalis IV")
		);
	}

	#[test]
	fn journal_keeps_eight_runs_reloads_and_stores_no_mod_bytes() {
		let root = tempfile::tempdir().expect("temp");
		let events = vec![ReviewEvent::Progress {
			stage: MergeAnalysisStage::Inventory,
			completed: false,
			completed_units: Some(0),
			total_units: None,
		}];
		let frozen_id = frozen_review_identity(Some("fp"), "base", &[]);
		for index in 0..10 {
			let identity = ReviewRunIdentity {
				frozen_id: frozen_id.clone(),
				run_id: format!("{index:020}-1-0"),
				playset_fingerprint: Some("fp".to_string()),
				base_label: "base".to_string(),
			};
			persist_review_run(root.path(), &identity, &events, 8).expect("persist");
		}
		let frozen = root.path().join("merge-review").join(&frozen_id);
		let mut names = fs::read_dir(&frozen)
			.expect("frozen dir")
			.map(|entry| {
				entry
					.expect("entry")
					.file_name()
					.into_string()
					.expect("utf8")
			})
			.filter(|name| name != ".lock")
			.collect::<Vec<_>>();
		names.sort();
		assert_eq!(names.len(), 8);
		assert_eq!(names[0], format!("{:020}-1-0", 2));
		let newest = frozen.join(format!("{:020}-1-0", 9));
		let loaded = load_review_events(&newest.join("events.jsonl")).expect("load");
		assert_eq!(loaded.len(), 1);
		// The journal holds the run's events and nothing else: no source mod
		// is copied into the data directory.
		let mut files = fs::read_dir(&newest)
			.expect("run dir")
			.map(|entry| {
				entry
					.expect("entry")
					.file_name()
					.into_string()
					.expect("utf8")
			})
			.collect::<Vec<_>>();
		files.sort();
		assert_eq!(files, vec!["done", "events.jsonl", "identity.json"]);
		let identity = fs::read_to_string(newest.join("identity.json")).expect("identity");
		let identity: serde_json::Value = serde_json::from_str(&identity).expect("identity json");
		assert_eq!(identity["schema"], REVIEW_EVENT_SCHEMA);
		assert_eq!(identity["frozen_id"], frozen_id);
		assert!(newest.join("done").is_file());
		// The advisory lock is per process on Unix, so a second lock in this
		// process does not fail there. Windows locks the other handle out.
		#[cfg(windows)]
		{
			let _held = lock_frozen(&frozen).expect("lock");
			assert!(try_lock_frozen(&frozen).is_err());
		}
	}

	#[test]
	fn the_frozen_identity_names_one_input_and_each_run_its_own() {
		let units = vec![
			"file:common/a.txt".to_string(),
			"file:common/b.txt".to_string(),
		];
		let first = new_review_run_identity(Some("fp"), "base", &units);
		let again = new_review_run_identity(Some("fp"), "base", &units);
		assert_eq!(first.frozen_id, again.frozen_id, "the same input");
		assert_ne!(first.run_id, again.run_id, "each run has its own name");
		let other_units = vec!["file:common/a.txt".to_string()];
		assert_ne!(
			first.frozen_id,
			new_review_run_identity(Some("fp"), "base", &other_units).frozen_id,
			"a different plan is a different input"
		);
		assert_ne!(
			first.frozen_id,
			new_review_run_identity(Some("other"), "base", &units).frozen_id,
			"a different playset is a different input"
		);
		assert_ne!(
			first.frozen_id,
			new_review_run_identity(Some("fp"), "other-base", &units).frozen_id,
			"a different base snapshot is a different input"
		);
		assert!(
			is_safe_component(&first.frozen_id),
			"the frozen id is a safe path component: {}",
			first.frozen_id
		);
		assert!(is_safe_component(&first.run_id));
	}
}
