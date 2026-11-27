use super::backend::backend_for;
use super::commit::{
	BaseSnapshotCommitGuard, CommitAuthorization, CommitResult, PriorOutputGuard,
	ProductInputCommitGuard,
};
use super::conflict_handler::ConflictHandler;
use super::error::{MergeError, MergeErrorSubject};
use super::events::{
	REVIEW_RUN_RETENTION, ReviewEvent, ReviewJournal, ReviewStream, journal_enabled,
	new_review_run_identity,
};
use super::materialize::{
	MaterializeOutput, MergeMaterializeOptions, freeze_path_plan, materialize_with_adaptations,
};
use super::output::artifact_tree::AnalyzedArtifactTree;
use super::review::{MergeReview, MergeReviewSummary, MergeUnitOutcome, review_unit_id};
use super::timing::stage;
use crate::game::eu4::base::snapshot::{InstalledBaseSnapshotIdentity, is_base_game_mod_id};
use crate::game::eu4::script::emit::EmitOptions;
static VALIDATION_PLAYSET_COUNTER: AtomicU64 = AtomicU64::new(0);
use crate::check::run_checks_with_options;
use crate::input::request::{CheckOptions, InputRequest};
use crate::input::{
	Config, InputResolveError, build_input_inventory_for_paths, resolve_input_from_inventory,
	resolve_input_summary,
};
use crate::model::{
	AnalysisMode, ChannelMode, Finding, GamePathBuf, MERGE_EXECUTION_ATTESTATION_SCHEMA,
	MERGE_PROVENANCE_ARTIFACT_PATH, MERGE_REPORT_ARTIFACT_PATH, MERGE_TRACE_ARTIFACT_PATH,
	MERGED_MOD_DESCRIPTOR_PATH, MergeExecutionAttestation, MergePlanResult,
	MergeProvenanceArtifact, MergeProvenanceFile, MergeReport, MergeReportBaseSnapshot,
	MergeReportScope, MergeReportStatus, MergeReportValidation,
};
use crate::playset::descriptor::{descriptor_path_text, escape_descriptor_value};
use crate::project::{AppliedDepOverride, Project, ResolutionDecision, ResolutionMap};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::kernel_adapter::MergeBackendId;

pub struct MergeAnalysisOptions {
	pub out_dir: PathBuf,
	pub include_game_base: bool,
	pub include_base: bool,
	pub gui_scroll_merge: bool,
	pub force: bool,
	/// Leave conflicts nothing resolves for review, instead of keeping a
	/// change over a deletion and otherwise what the game loads last.
	pub strict: bool,
	pub ignore_replace_path: bool,
	pub dep_overrides: Vec<AppliedDepOverride>,
	/// Optional explicit foch.toml path supplied by the CLI.
	pub resolution_config_path: Option<PathBuf>,
	/// Optional frontend-provided handler for post-pass conflict prompts.
	pub interactive_conflict_handler: Option<Box<dyn ConflictHandler>>,
	/// foch.toml path where interactive prompt decisions should be persisted.
	pub interactive_resolution_config_path: Option<PathBuf>,
	/// Caller-computed input fingerprint stamped on the merge report so later
	/// validation can identify the exact analyzed load order and decisions.
	/// `None` skips the stamp (e.g., merge invoked from a context where
	/// computing it isn't possible).
	pub playset_fingerprint: Option<String>,
	/// Annotate merged definitions with their adopted source mods (inline
	/// `# foch: …` comments + a `.foch/foch-provenance.json` sidecar). Off by
	/// default; when off, emitted output is byte-identical to a normal merge.
	pub provenance: bool,
	/// Most merge units analyzed at once. Results are applied in plan order, so
	/// the output does not depend on it, and fewer run while their estimated
	/// memory does not fit. Interactive prompts still come in plan order.
	pub merge_workers: NonZeroUsize,
	/// Optional game-path retention set for scoring callers that only need
	/// target corpus paths. Full production merge leaves this unset. A caller
	/// holding text parses it with [`GamePathBuf::parse`], which names the
	/// text it rejects.
	pub retained_paths: Option<BTreeSet<GamePathBuf>>,
}

/// Worker count for callers that do not choose one: the detected available
/// parallelism. Memory is bounded separately: a unit starts only while its
/// estimated memory fits beside the units already running.
pub fn default_merge_workers() -> NonZeroUsize {
	std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MergeAnalysisStatus {
	ReadyToCommit,
	CommittableWithDeferrals,
	Blocked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeAnalysisStage {
	Inventory,
	ResolveInput,
	SemanticMerge,
	ValidateOutput,
	FreezeArtifacts,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MergeProgress {
	pub stage: MergeAnalysisStage,
	pub completed: bool,
	pub completed_units: Option<u64>,
	pub total_units: Option<u64>,
	pub elapsed: Duration,
}

pub trait ProgressObserver: Send + Sync {
	fn update(&self, progress: MergeProgress);

	/// A review event. The default ignores it, so existing observers keep
	/// working. Events are a view of the review; they do not change output.
	fn review_event(&self, _event: &ReviewEvent) {}
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoopProgressObserver;

impl ProgressObserver for NoopProgressObserver {
	fn update(&self, _progress: MergeProgress) {}
}

#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
	cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
	pub fn new() -> Self {
		Self::default()
	}

	pub fn cancel(&self) {
		self.cancelled.store(true, Ordering::Release);
	}

	pub fn is_cancelled(&self) -> bool {
		self.cancelled.load(Ordering::Acquire)
	}

	pub(crate) fn check(&self) -> Result<(), MergeError> {
		if self.is_cancelled() {
			Err(MergeError::Cancelled)
		} else {
			Ok(())
		}
	}
}

#[derive(Clone, Debug)]
pub struct MergeAnalysis {
	pub(super) plan: MergePlanResult,
	pub(super) report: MergeReport,
	pub(super) merge_status: MergeStatusView,
	pub(super) analysis_status: AnalysisStatusView,
	status: MergeAnalysisStatus,
	activation_safe: bool,
	artifact_file_count: usize,
}

impl MergeAnalysis {
	pub fn plan(&self) -> &MergePlanResult {
		&self.plan
	}

	pub fn report(&self) -> &MergeReport {
		&self.report
	}

	pub fn merge_status(&self) -> &MergeStatusView {
		&self.merge_status
	}

	pub fn analysis_status(&self) -> &AnalysisStatusView {
		&self.analysis_status
	}

	pub fn status(&self) -> MergeAnalysisStatus {
		self.status
	}

	pub fn activation_safe(&self) -> bool {
		self.activation_safe
	}

	pub fn artifact_file_count(&self) -> usize {
		self.artifact_file_count
	}
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MergeStatusView {
	pub status: MergeReportStatus,
	pub manual_conflict_count: usize,
	pub unsupported_input_count: usize,
	pub engine_failure_count: usize,
	pub handler_resolution_count: usize,
	pub generated_file_count: usize,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AnalysisStatusView {
	pub fatal_errors: usize,
	pub strict_findings: usize,
	pub advisory_findings: usize,
	pub parse_errors: usize,
	pub unresolved_references: usize,
	pub missing_localisation: usize,
}

pub fn run_merge_with_options(
	request: InputRequest,
	options: MergeAnalysisOptions,
) -> Result<CommitResult, MergeError> {
	analyze_merge(
		request,
		options,
		&NoopProgressObserver,
		&CancellationToken::new(),
	)?
	.commit(CommitAuthorization::EmptyTargetOnly)
}

/// Run the complete semantic merge and freeze its exact output bytes without
/// touching the requested target directory.
///
/// [`AnalyzedMerge::commit`] only validates drift and atomically installs the
/// reviewed bytes; it never invokes a merge backend or schema engine again.
pub fn analyze_merge(
	request: InputRequest,
	options: MergeAnalysisOptions,
	progress: &dyn ProgressObserver,
	cancellation: &CancellationToken,
) -> Result<AnalyzedMerge, MergeError> {
	analyze_merge_with_backend_and_observer(
		request,
		options,
		MergeBackendId::GumtreePcsNway,
		progress,
		cancellation,
	)
}

pub fn run_merge_for_evaluation(
	request: InputRequest,
	options: MergeAnalysisOptions,
	backend: MergeBackendId,
) -> Result<CommitResult, MergeError> {
	analyze_merge_with_backend_and_observer(
		request,
		options,
		backend,
		&NoopProgressObserver,
		&CancellationToken::new(),
	)?
	.commit(CommitAuthorization::EmptyTargetOnly)
}

pub struct AnalyzedMerge {
	pub(super) transform_source_guard: super::transform::input::SourceGuard,
	pub(super) out_dir: PathBuf,
	pub(super) analysis: MergeAnalysis,
	pub(super) artifacts: AnalyzedArtifactTree,
	pub(super) base_snapshot_commit_guard: Option<BaseSnapshotCommitGuard>,
	pub(super) product_input_commit_guard: Option<ProductInputCommitGuard>,
	pub(super) prior_output_guard: Option<PriorOutputGuard>,
	pub(super) review: MergeReview,
	pub(super) review_events: ReviewStream,
	source_roots: Vec<PathBuf>,
}

struct PendingAnalysis {
	request: InputRequest,
	options: MergeAnalysisOptions,
	backend_id: MergeBackendId,
	input_result: Result<crate::input::ResolvedInput, crate::input::InputResolveError>,
	plan: MergePlanResult,
	resolution_map: ResolutionMap,
	emit_options: EmitOptions,
	frozen_external_files: BTreeMap<PathBuf, Vec<u8>>,
	base_snapshot_commit_guard: Option<BaseSnapshotCommitGuard>,
	product_input_commit_guard: Option<ProductInputCommitGuard>,
	execution_attestation: MergeExecutionAttestation,
	transforms: super::transform::TransformPlan,
	source_roots: Vec<PathBuf>,
}

impl AnalyzedMerge {
	pub fn analysis(&self) -> &MergeAnalysis {
		&self.analysis
	}

	pub fn review_summary(&self) -> &MergeReviewSummary {
		self.review.summary()
	}

	pub fn list_units(&self) -> &[MergeUnitOutcome] {
		self.review.units()
	}

	pub fn unit(&self, id: &str) -> Option<&MergeUnitOutcome> {
		self.review.unit(id)
	}

	/// The directories the analysis read: each mod's root and the game
	/// installation. They are read-only inputs, so nothing written for this
	/// analysis may land inside them.
	pub fn source_roots(&self) -> &[PathBuf] {
		&self.source_roots
	}

	/// The complete review: units, their contributors and dependency edges,
	/// conflict trees with candidates, and decision points.
	pub fn review(&self) -> &MergeReview {
		&self.review
	}

	/// The event stream that replays to [`Self::review`].
	pub fn review_events(&self) -> &ReviewStream {
		&self.review_events
	}
}

fn analyze_merge_with_backend_and_observer(
	request: InputRequest,
	options: MergeAnalysisOptions,
	backend_id: MergeBackendId,
	progress: &dyn ProgressObserver,
	cancellation: &CancellationToken,
) -> Result<AnalyzedMerge, MergeError> {
	let collector = CollectingObserver::new(progress);
	let progress: &dyn ProgressObserver = &collector;
	let analysis_started = Instant::now();
	cancellation.check()?;
	notify_progress(
		progress,
		analysis_started,
		MergeAnalysisStage::Inventory,
		false,
		Some(0),
		None,
	);
	let inventory_started = Instant::now();
	let mut inventory_result = build_input_inventory_for_paths(
		&request,
		options.include_game_base,
		options.retained_paths.as_ref(),
	);
	if let Ok(inventory) = inventory_result.as_ref() {
		let versioned_mods = inventory
			.mod_hashes
			.iter()
			.filter(|hash| hash.is_some())
			.count();
		eprintln!(
			"[merge] build_input_inventory: done elapsed_ms={} mods={} versioned_mods={}",
			inventory_started.elapsed().as_millis(),
			inventory.mods.len(),
			versioned_mods
		);
	}
	if options.retained_paths.is_some()
		&& let Ok(inventory) = inventory_result.as_mut()
		&& inventory.mod_cache_game_version.is_none()
	{
		inventory.mod_cache_game_version = Some("unknown".to_string());
		inventory.cache_game_version = Some(format!("{} unknown", inventory.playlist.game.key()));
	}
	if let Ok(inventory) = inventory_result.as_mut() {
		inventory.defer_base_snapshot_current_validation();
	}
	let base_snapshot_commit_guard = match inventory_result.as_ref() {
		Ok(inventory) => BaseSnapshotCommitGuard::from_inventory(inventory)?,
		Err(_) => None,
	};
	let product_input_commit_guard = inventory_result
		.as_ref()
		.ok()
		.and_then(|inventory| ProductInputCommitGuard::from_inventory(request.clone(), inventory));
	let source_roots = inventory_result
		.as_ref()
		.map(|inventory| {
			inventory
				.mods
				.iter()
				.filter_map(|candidate| candidate.root_path.clone())
				.chain(inventory.base_game_root.clone())
				.collect::<Vec<_>>()
		})
		.unwrap_or_default();
	let execution_attestation = merge_execution_attestation(
		backend_id,
		options.retained_paths.is_some(),
		options.include_game_base,
		base_snapshot_commit_guard.as_ref(),
	);
	let LoadedMergePolicy {
		resolution_map,
		emit_options,
		frozen_external_files,
		transform_project,
	} = load_merge_policy(&request, options.resolution_config_path.as_deref())?;
	let inventory_units = inventory_result
		.as_ref()
		.ok()
		.map_or(0, |inventory| inventory.mods.len() as u64);
	notify_progress(
		progress,
		analysis_started,
		MergeAnalysisStage::Inventory,
		true,
		Some(inventory_units),
		Some(inventory_units),
	);
	cancellation.check()?;
	notify_progress(
		progress,
		analysis_started,
		MergeAnalysisStage::ResolveInput,
		false,
		Some(0),
		None,
	);
	let resolve_started = Instant::now();
	let mut input_result = inventory_result.and_then(resolve_input_from_inventory);
	match input_result.as_ref() {
		Ok(input) => {
			let cache_hits = input
				.mod_snapshots
				.iter()
				.flatten()
				.filter(|snapshot| snapshot.cache_hit)
				.count();
			let cache_misses = input
				.mod_snapshots
				.iter()
				.flatten()
				.filter(|snapshot| !snapshot.cache_hit)
				.count();
			eprintln!(
				"[merge] resolve_input: done elapsed_ms={} mods={} files={} requested_paths={} effective_paths={} mod_snapshot_cache_hits={} mod_snapshot_cache_misses={}",
				resolve_started.elapsed().as_millis(),
				input.mods.len(),
				input.file_inventory.len(),
				input
					.requested_retained_paths
					.as_ref()
					.map_or(0, BTreeSet::len),
				input
					.effective_retained_paths
					.as_ref()
					.map_or(0, BTreeSet::len),
				cache_hits,
				cache_misses
			);
		}
		Err(err) => eprintln!(
			"[merge] resolve_input: error elapsed_ms={} kind={:?} message={}",
			resolve_started.elapsed().as_millis(),
			err.kind,
			err.message
		),
	}
	let mut transforms = if backend_id == MergeBackendId::GumtreePcsNway {
		if let Ok(input) = input_result.as_mut() {
			let overrides = options
				.dep_overrides
				.iter()
				.map(crate::project::DepOverride::from)
				.collect::<Vec<_>>();
			let ignore = if options.ignore_replace_path {
				super::dag::IgnoreReplacePath::All
			} else {
				super::dag::IgnoreReplacePath::None
			};
			stage("prepare_transforms", || {
				super::transform::TransformPlan::prepare(
					input,
					&super::transform::TransformRequest {
						project: &transform_project,
						dep_overrides: &overrides,
						ignore_replace_path: &ignore,
						emit_options: &emit_options,
						duplicate_definitions: backend_for(backend_id)
							.profile()
							.duplicate_definition_override,
						reference_inventory_complete: request
							.config
							.extra_ignore_patterns
							.is_empty(),
						load_order_default: !options.strict,
					},
				)
			})?
		} else {
			super::transform::TransformPlan::default()
		}
	} else {
		super::transform::TransformPlan::default()
	};
	let mut plan = freeze_path_plan(
		&mut input_result,
		options.include_game_base,
		&resolution_map,
	);
	// Generated files join the plan before the outcome ledger reads it.
	if let Ok(input) = input_result.as_ref() {
		transforms.register_generated(&input.file_inventory, &mut plan);
	}
	transforms.annotate(&mut plan);
	let plan_units = plan.paths.len() as u64;
	notify_progress(
		progress,
		analysis_started,
		MergeAnalysisStage::ResolveInput,
		true,
		Some(plan_units),
		Some(plan_units),
	);
	cancellation.check()?;

	complete_merge_analysis(
		PendingAnalysis {
			request,
			options,
			backend_id,
			input_result,
			plan,
			resolution_map,
			emit_options,
			frozen_external_files,
			base_snapshot_commit_guard,
			product_input_commit_guard,
			execution_attestation,
			transforms,
			source_roots,
		},
		&collector,
		cancellation,
		analysis_started,
	)
}

fn complete_merge_analysis(
	pending: PendingAnalysis,
	collector: &CollectingObserver<'_>,
	cancellation: &CancellationToken,
	analysis_started: Instant,
) -> Result<AnalyzedMerge, MergeError> {
	let PendingAnalysis {
		request,
		options,
		backend_id,
		input_result,
		plan,
		resolution_map,
		emit_options,
		frozen_external_files,
		base_snapshot_commit_guard,
		product_input_commit_guard,
		execution_attestation,
		transforms,
		source_roots,
	} = pending;
	attach_review_journal(
		collector,
		&plan,
		&options,
		&transforms,
		base_snapshot_commit_guard.as_ref(),
	);
	let progress: &dyn ProgressObserver = collector;

	let final_out_dir = options.out_dir.clone();
	let prior_out_dir = final_out_dir.is_dir().then_some(final_out_dir.as_path());
	let artifact_root = AnalyzedArtifactTree::create_beside(&final_out_dir)?;
	let staging_dir = artifact_root.path().to_path_buf();
	cancellation.check()?;
	let semantic_total = plan.paths.len() as u64;
	notify_progress(
		progress,
		analysis_started,
		MergeAnalysisStage::SemanticMerge,
		false,
		Some(0),
		Some(semantic_total),
	);
	let effective_retained_paths = input_result
		.as_ref()
		.ok()
		.and_then(|input| input.effective_retained_paths.clone());
	// Resolved before merging, since interactive prompts may append
	// resolutions to the manifest this reads.
	let output_validation_config: Option<Config> = match &input_result {
		Ok(_) => Some(stage("validation_config", || validation_config(&request))?),
		Err(_) => None,
	};
	let materialized = materialize_with_adaptations(
		request.clone(),
		MaterializeOutput {
			artifacts_dir: &staging_dir,
			prior_dir: prior_out_dir,
			target_dir: &final_out_dir,
		},
		MergeMaterializeOptions {
			include_game_base: options.include_game_base,
			include_base: options.include_base,
			gui_scroll_merge: options.gui_scroll_merge,
			force: options.force,
			load_order_default: !options.strict,
			ignore_replace_path: options.ignore_replace_path,
			dep_overrides: options.dep_overrides.clone(),
			resolution_map,
			emit_options,
			frozen_external_files,
			interactive_conflict_handler: options.interactive_conflict_handler,
			interactive_resolution_config_path: options.interactive_resolution_config_path,
			provenance: options.provenance,
			backend: backend_for(backend_id),
			retained_paths: effective_retained_paths,
			cancellation: cancellation.clone(),
			workers: options.merge_workers,
			memory_budget: None,
		},
		input_result,
		plan.clone(),
		Some((progress, analysis_started)),
		&transforms,
	)?;
	let mut report = materialized.report;
	let review = materialized.review;
	notify_progress(
		progress,
		analysis_started,
		MergeAnalysisStage::SemanticMerge,
		true,
		Some(semantic_total),
		Some(semantic_total),
	);
	cancellation.check()?;
	report.playset_fingerprint = transforms.fingerprint(options.playset_fingerprint.as_deref());
	report.execution = Some(execution_attestation);
	report.input = product_input_commit_guard
		.as_ref()
		.map(|guard| guard.expected.clone());

	if !matches!(
		report.status,
		MergeReportStatus::Fatal | MergeReportStatus::Blocked
	) && options.retained_paths.is_none()
	{
		notify_progress(
			progress,
			analysis_started,
			MergeAnalysisStage::ValidateOutput,
			false,
			Some(0),
			Some(report.generated_file_count as u64),
		);
		let config: Config = output_validation_config.ok_or_else(|| MergeError::Validation {
			subject: None,
			message: "output validation requires a resolved input".to_string(),
		})?;
		report.validation = stage("validate_output", || {
			revalidate_generated_output(
				&request,
				config,
				&staging_dir,
				options.include_game_base,
				base_snapshot_commit_guard
					.as_ref()
					.map(|guard| guard.identity.clone()),
			)
		})?;
		let generated = report.generated_file_count as u64;
		notify_progress(
			progress,
			analysis_started,
			MergeAnalysisStage::ValidateOutput,
			true,
			Some(generated),
			Some(generated),
		);
	}
	cancellation.check()?;
	progress.review_event(&ReviewEvent::Validation {
		fatal_errors: report.validation.fatal_errors,
		strict_findings: report.validation.strict_findings,
		advisory_findings: report.validation.advisory_findings,
		parse_errors: report.validation.parse_errors,
		unresolved_references: report.validation.unresolved_references,
		missing_localisation: report.validation.missing_localisation,
		patches: Vec::new(),
	});
	let execution = merge_execution_result(report);
	stage("write_merge_report", || {
		write_merge_report_artifact(&staging_dir, &execution.report)
	})?;
	let prior_output_guard = stage("guard_prior_output", || {
		PriorOutputGuard::from_report(&final_out_dir, &execution.report)
	})?;
	notify_progress(
		progress,
		analysis_started,
		MergeAnalysisStage::FreezeArtifacts,
		false,
		Some(0),
		None,
	);
	let artifacts = stage("freeze_artifacts", || {
		AnalyzedArtifactTree::freeze(artifact_root)
	})?;
	let artifact_count = artifacts.file_count() as u64;
	notify_progress(
		progress,
		analysis_started,
		MergeAnalysisStage::FreezeArtifacts,
		true,
		Some(artifact_count),
		Some(artifact_count),
	);
	let status = merge_analysis_status(&execution);
	let activation_safe = status == MergeAnalysisStatus::ReadyToCommit;
	let analysis = MergeAnalysis {
		plan,
		report: execution.report,
		merge_status: execution.merge_status,
		analysis_status: execution.analysis_status,
		status,
		activation_safe,
		artifact_file_count: artifacts.file_count(),
	};
	Ok(AnalyzedMerge {
		transform_source_guard: transforms.source_guard.clone(),
		out_dir: final_out_dir,
		analysis,
		artifacts,
		base_snapshot_commit_guard,
		product_input_commit_guard,
		prior_output_guard,
		review,
		review_events: ReviewStream::new(collector.take_events()),
		source_roots,
	})
}

fn notify_progress(
	observer: &dyn ProgressObserver,
	started: Instant,
	stage: MergeAnalysisStage,
	completed: bool,
	completed_units: Option<u64>,
	total_units: Option<u64>,
) {
	observer.update(MergeProgress {
		stage,
		completed,
		completed_units,
		total_units,
		elapsed: started.elapsed(),
	});
	observer.review_event(&ReviewEvent::Progress {
		stage,
		completed,
		completed_units,
		total_units,
	});
}

struct CollectingState {
	events: Vec<ReviewEvent>,
	journal: Option<ReviewJournal>,
	journal_warned: bool,
}

struct CollectingObserver<'a> {
	inner: &'a dyn ProgressObserver,
	state: Mutex<CollectingState>,
}

impl<'a> CollectingObserver<'a> {
	fn new(inner: &'a dyn ProgressObserver) -> Self {
		Self {
			inner,
			state: Mutex::new(CollectingState {
				events: Vec::new(),
				journal: None,
				journal_warned: false,
			}),
		}
	}

	fn attach(&self, mut journal: ReviewJournal) {
		let mut state = self
			.state
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner());
		for event in &state.events {
			if let Err(error) = journal.append(event) {
				if !state.journal_warned {
					eprintln!("[foch] review event journal stopped: {error}");
					state.journal_warned = true;
				}
				return;
			}
		}
		state.journal = Some(journal);
	}

	fn take_events(&self) -> Vec<ReviewEvent> {
		let mut state = self
			.state
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner());
		if let Some(journal) = state.journal.take()
			&& let Err(error) = journal.finish()
		{
			eprintln!("[foch] review event journal could not record completion: {error}");
		}
		std::mem::take(&mut state.events)
	}
}

impl ProgressObserver for CollectingObserver<'_> {
	fn update(&self, progress: MergeProgress) {
		self.inner.update(progress);
	}

	fn review_event(&self, event: &ReviewEvent) {
		{
			let mut state = self
				.state
				.lock()
				.unwrap_or_else(|poisoned| poisoned.into_inner());
			state.events.push(event.clone());
			if let Some(journal) = state.journal.as_mut()
				&& let Err(error) = journal.append(event)
			{
				state.journal = None;
				if !state.journal_warned {
					eprintln!("[foch] review event journal stopped: {error}");
					state.journal_warned = true;
				}
			}
		}
		self.inner.review_event(event);
	}
}

fn attach_review_journal(
	collector: &CollectingObserver<'_>,
	plan: &MergePlanResult,
	options: &MergeAnalysisOptions,
	transforms: &super::transform::TransformPlan,
	base_snapshot: Option<&BaseSnapshotCommitGuard>,
) {
	if !journal_enabled() {
		return;
	}
	let Ok(unit_ids) = plan
		.paths
		.iter()
		.map(review_unit_id)
		.collect::<Result<Vec<_>, _>>()
	else {
		return;
	};
	let fingerprint = transforms.fingerprint(options.playset_fingerprint.as_deref());
	let base_label = base_snapshot
		.map(|guard| guard.identity.as_label())
		.unwrap_or_default();
	let identity = new_review_run_identity(fingerprint.as_deref(), &base_label, &unit_ids);
	match ReviewJournal::open(
		&crate::game::eu4::base::snapshot::data_root(),
		&identity,
		REVIEW_RUN_RETENTION,
	) {
		Ok(journal) => collector.attach(journal),
		Err(error) => eprintln!("[foch] review event journal skipped: {error}"),
	}
}

fn merge_execution_attestation(
	backend: MergeBackendId,
	retained_path_evaluation: bool,
	include_game_base: bool,
	base_snapshot: Option<&BaseSnapshotCommitGuard>,
) -> MergeExecutionAttestation {
	let scope = if retained_path_evaluation {
		MergeReportScope::RetainedPathEvaluation
	} else {
		MergeReportScope::FullProductMerge
	};
	let base_snapshot = if !include_game_base {
		MergeReportBaseSnapshot::Disabled
	} else if let Some(base_snapshot) = base_snapshot {
		MergeReportBaseSnapshot::Resolved {
			identity: base_snapshot.identity.as_label(),
		}
	} else {
		MergeReportBaseSnapshot::Unavailable
	};
	MergeExecutionAttestation {
		schema: MERGE_EXECUTION_ATTESTATION_SCHEMA.to_string(),
		backend,
		scope,
		base_snapshot,
	}
}

pub(super) fn merge_execution_result(mut report: MergeReport) -> CommitResult {
	let merge_status = compute_merge_status(&report);
	report.status = merge_status.status;
	let analysis_status = compute_analysis_status(&report);
	let exit_code = merge_execution_exit_code(&merge_status, &analysis_status);
	CommitResult {
		report,
		merge_status,
		analysis_status,
		exit_code,
	}
}

fn merge_analysis_status(execution: &CommitResult) -> MergeAnalysisStatus {
	if matches!(
		execution.merge_status.status,
		MergeReportStatus::Fatal | MergeReportStatus::Blocked
	) || execution.analysis_status.fatal_errors > 0
	{
		MergeAnalysisStatus::Blocked
	} else if execution.merge_status.status == MergeReportStatus::PartialSuccess {
		MergeAnalysisStatus::CommittableWithDeferrals
	} else {
		MergeAnalysisStatus::ReadyToCommit
	}
}

pub(super) fn commit_exit_code(analysis: &MergeAnalysis) -> i32 {
	merge_execution_exit_code(&analysis.merge_status, &analysis.analysis_status)
}

fn compute_merge_status(report: &MergeReport) -> MergeStatusView {
	let status = if report.status == MergeReportStatus::Fatal {
		MergeReportStatus::Fatal
	} else if report.status == MergeReportStatus::Blocked {
		MergeReportStatus::Blocked
	} else if report.deferred_unit_count() > 0 || !report.handler_resolutions.is_empty() {
		MergeReportStatus::PartialSuccess
	} else {
		MergeReportStatus::Ready
	};

	MergeStatusView {
		status,
		manual_conflict_count: report.manual_conflict_count,
		unsupported_input_count: report.unsupported_input_count,
		engine_failure_count: report.engine_failure_count,
		handler_resolution_count: report.handler_resolutions.len(),
		generated_file_count: report.generated_file_count,
	}
}

fn compute_analysis_status(report: &MergeReport) -> AnalysisStatusView {
	AnalysisStatusView {
		fatal_errors: report.validation.fatal_errors,
		strict_findings: report.validation.strict_findings,
		advisory_findings: report.validation.advisory_findings,
		parse_errors: report.validation.parse_errors,
		unresolved_references: report.validation.unresolved_references,
		missing_localisation: report.validation.missing_localisation,
	}
}

fn merge_execution_exit_code(
	merge_status: &MergeStatusView,
	analysis_status: &AnalysisStatusView,
) -> i32 {
	if merge_status.status == MergeReportStatus::Fatal || analysis_status.fatal_errors > 0 {
		1
	} else if merge_status.status == MergeReportStatus::Blocked {
		2
	} else {
		0
	}
}

struct LoadedMergePolicy {
	transform_project: Project,
	resolution_map: ResolutionMap,
	emit_options: EmitOptions,
	frozen_external_files: BTreeMap<PathBuf, Vec<u8>>,
}

fn load_merge_policy(
	request: &InputRequest,
	explicit_path: Option<&Path>,
) -> Result<LoadedMergePolicy, MergeError> {
	let playset_root = request
		.source_path()
		.parent()
		.unwrap_or_else(|| Path::new("."));
	let config = if let Some(path) = explicit_path {
		Project::load_from_path(path).map_err(|err| MergeError::Validation {
			subject: Some(MergeErrorSubject::Host(path.to_path_buf())),
			message: err.to_string(),
		})?
	} else {
		Project::try_load(playset_root).map_err(|err| MergeError::Validation {
			subject: Some(MergeErrorSubject::Host(playset_root.to_path_buf())),
			message: err.to_string(),
		})?
	};
	let resolution_map =
		ResolutionMap::from_entries(&config.resolutions).map_err(|err| MergeError::Validation {
			subject: Some(MergeErrorSubject::Host(
				explicit_path.unwrap_or(playset_root).to_path_buf(),
			)),
			message: err.to_string(),
		})?;
	let emit_options = EmitOptions::with_indent(config.emit_indent())
		.with_unread_decimals_dropped(config.emit_drops_unread_decimals());
	let frozen_external_files = freeze_external_resolution_files(&resolution_map)?;
	Ok(LoadedMergePolicy {
		transform_project: config,
		resolution_map,
		emit_options,
		frozen_external_files,
	})
}

fn freeze_external_resolution_files(
	resolution_map: &ResolutionMap,
) -> Result<BTreeMap<PathBuf, Vec<u8>>, MergeError> {
	let decisions = resolution_map
		.by_file
		.values()
		.chain(resolution_map.by_conflict_id.values())
		.chain(
			resolution_map
				.pattern_rules
				.iter()
				.map(|rule| &rule.decision),
		);
	let mut sources = BTreeSet::new();
	for decision in decisions {
		if let ResolutionDecision::UseFile(path) = decision {
			sources.insert(path.clone());
		}
	}

	let mut frozen = BTreeMap::new();
	for path in sources {
		let bytes = fs::read(&path).map_err(|err| MergeError::Validation {
			subject: Some(MergeErrorSubject::Host(path.to_path_buf())),
			message: format!("failed to freeze external resolution source: {err}"),
		})?;
		frozen.insert(path, bytes);
	}
	Ok(frozen)
}

fn revalidate_generated_output(
	request: &InputRequest,
	config: Config,
	out_dir: &Path,
	include_game_base: bool,
	base_snapshot_lease: Option<InstalledBaseSnapshotIdentity>,
) -> Result<MergeReportValidation, MergeError> {
	let canonical_out_dir = out_dir
		.canonicalize()
		.unwrap_or_else(|_| out_dir.to_path_buf());
	let parent_dir = canonical_out_dir
		.parent()
		.ok_or_else(|| MergeError::Validation {
			subject: Some(MergeErrorSubject::Host(canonical_out_dir.to_path_buf())),
			message: format!(
				"generated output {} has no parent directory",
				canonical_out_dir.display()
			),
		})?;
	let out_dir_text =
		descriptor_path_text(&canonical_out_dir).map_err(|reason| MergeError::Validation {
			subject: Some(MergeErrorSubject::Host(canonical_out_dir.to_path_buf())),
			message: format!(
				"generated output {} cannot be named in a descriptor: {reason}",
				canonical_out_dir.display()
			),
		})?;
	let out_dir_name = canonical_out_dir
		.file_name()
		.and_then(|name| name.to_str())
		.ok_or_else(|| MergeError::Validation {
			subject: Some(MergeErrorSubject::Host(canonical_out_dir.to_path_buf())),
			message: format!(
				"generated output {} has no terminal directory name",
				canonical_out_dir.display()
			),
		})?;
	let validation_dir = validation_playlist_dir(parent_dir);
	fs::create_dir_all(validation_dir.join("mod")).map_err(|err| {
		MergeError::Io(io::Error::other(format!(
			"failed to create validation playset dir {}: {err}",
			validation_dir.display()
		)))
	})?;
	let synthetic_steam_id = format!("validation_{out_dir_name}");
	let descriptor_rel = format!("mod/ugc_{synthetic_steam_id}.mod");
	let dlc_load = serde_json::json!({
		"enabled_mods": [descriptor_rel.clone()],
		"disabled_dlcs": Vec::<String>::new(),
	});
	let dlc_load_bytes = serde_json::to_vec_pretty(&dlc_load).map_err(|err| {
		MergeError::Io(io::Error::other(format!(
			"failed to serialize validation dlc_load.json: {err}"
		)))
	})?;
	let dlc_load_path = validation_dir.join("dlc_load.json");
	fs::write(&dlc_load_path, dlc_load_bytes)?;
	let descriptor_body = format!(
		"name=\"{}\"\npath=\"{}\"\nremote_file_id=\"{}\"\n",
		escape_descriptor_value(out_dir_name),
		out_dir_text,
		escape_descriptor_value(&synthetic_steam_id)
	);
	fs::write(validation_dir.join(&descriptor_rel), descriptor_body)?;

	let mut cleanup_error = None;
	let mut validation_request = InputRequest::new(
		crate::input::request::InputSource::DlcLoad(dlc_load_path.clone()),
		config,
	)
	.with_base_snapshot_lease(base_snapshot_lease);
	if let Some(expected) = request.expected_base_snapshot_identity.as_ref() {
		validation_request =
			validation_request.with_expected_base_snapshot_identity(expected.clone());
	}
	let result = stage("check_generated_output", || {
		run_checks_with_options(
			validation_request,
			CheckOptions {
				analysis_mode: AnalysisMode::Semantic,
				channel_mode: ChannelMode::All,
				include_game_base,
			},
		)
	});
	if let Err(err) = stage("remove_validation_playset", || {
		fs::remove_dir_all(&validation_dir)
	}) {
		cleanup_error = Some(MergeError::Io(io::Error::other(format!(
			"failed to remove validation playset dir {}: {err}",
			validation_dir.display()
		))));
	}
	if let Some(err) = cleanup_error {
		return Err(err);
	}

	Ok(MergeReportValidation {
		fatal_errors: result.fatal_errors.len(),
		strict_findings: count_output_findings(&result.strict_findings, None),
		advisory_findings: count_output_findings(&result.advisory_findings, None),
		parse_errors: result.analysis_meta.parse_errors,
		unresolved_references: count_output_findings(
			&result.findings,
			Some(&[
				"unresolved-call-target",
				"call-in-wrong-position",
				"missing-effect-parameter",
				"unresolved-flag-reference",
			]),
		),
		missing_localisation: count_output_findings(
			&result.findings,
			Some(&["missing-localisation"]),
		),
	})
}

/// Findings in the generated output, of `rule_ids` when given. The game's own
/// files carry findings of their own, the same with or without the merge, so
/// they are not counted.
fn count_output_findings(findings: &[Finding], rule_ids: Option<&[&str]>) -> usize {
	findings
		.iter()
		.filter(|finding| !finding.mod_id.as_deref().is_some_and(is_base_game_mod_id))
		.filter(|finding| {
			rule_ids.is_none_or(|rule_ids| rule_ids.contains(&finding.rule_id.as_str()))
		})
		.count()
}

/// The configuration that checks the generated output. A project manifest can
/// name the game installation itself, which the merge used; the synthetic
/// playset built for validation has no manifest, so without pinning that
/// installation here validation would look for the game elsewhere, or fail to
/// find one.
fn validation_config(request: &InputRequest) -> Result<Config, InputResolveError> {
	let mut config: Config = request.config.clone();
	let summary = resolve_input_summary(request)?;
	if let Some(game_root) = summary.game_root {
		config
			.game_path
			.insert(summary.game.key().to_string(), game_root);
	}
	Ok(config)
}

/// An absolute path with no `.` or `..` components. Callers retarget a frozen
/// analysis only with a path that already has that shape.
pub(super) fn normalized_output_dir(out_dir: &Path) -> Result<PathBuf, MergeError> {
	if out_dir.as_os_str().is_empty() {
		return Err(MergeError::Validation {
			subject: Some(MergeErrorSubject::Host(out_dir.to_path_buf())),
			message: "merge output directory is empty".to_string(),
		});
	}
	if !out_dir.is_absolute()
		|| out_dir
			.components()
			.any(|component| matches!(component, Component::CurDir | Component::ParentDir))
	{
		return Err(MergeError::Validation {
			subject: Some(MergeErrorSubject::Host(out_dir.to_path_buf())),
			message: "merge output directory must be an absolute normalized path".to_string(),
		});
	}
	Ok(out_dir.to_path_buf())
}

/// Refuse an output that is, contains, or sits inside a mod root or the game
/// installation. Those directories are read-only inputs.
pub(super) fn ensure_output_outside_source_roots(
	out_dir: &Path,
	source_roots: &[PathBuf],
) -> Result<(), MergeError> {
	let destination =
		canonicalize_existing_prefix(out_dir).map_err(|error| MergeError::Validation {
			subject: Some(MergeErrorSubject::Host(out_dir.to_path_buf())),
			message: format!(
				"failed to resolve merge output {}: {error}",
				out_dir.display()
			),
		})?;
	for root in source_roots {
		let source =
			canonicalize_existing_prefix(root).map_err(|error| MergeError::Validation {
				subject: Some(MergeErrorSubject::Host(root.clone())),
				message: format!(
					"failed to resolve read-only input {}: {error}",
					root.display()
				),
			})?;
		if destination.starts_with(&source) || source.starts_with(&destination) {
			return Err(MergeError::Validation {
				subject: Some(MergeErrorSubject::Host(out_dir.to_path_buf())),
				message: format!(
					"merge output {} overlaps the read-only input {}; source mods and the game directory cannot be merge targets",
					destination.display(),
					source.display()
				),
			});
		}
	}
	Ok(())
}

enum MissingComponent {
	Normal(std::ffi::OsString),
	Parent,
	Cur,
}

/// The longest existing ancestor of `path`, with links resolved, plus the
/// components that do not exist yet. `.` and `..` are applied on that tail.
fn canonicalize_existing_prefix(path: &Path) -> std::io::Result<PathBuf> {
	let absolute = std::path::absolute(path)?;
	let mut existing = absolute.as_path();
	let mut missing = Vec::new();
	loop {
		match fs::canonicalize(existing) {
			Ok(mut resolved) => {
				for component in missing.into_iter().rev() {
					match component {
						MissingComponent::Parent => {
							resolved.pop();
						}
						MissingComponent::Cur => {}
						MissingComponent::Normal(name) => resolved.push(name),
					}
				}
				return Ok(resolved);
			}
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
				let component = match existing.components().next_back() {
					Some(Component::Normal(name)) => MissingComponent::Normal(name.to_os_string()),
					Some(Component::ParentDir) => MissingComponent::Parent,
					Some(Component::CurDir) => MissingComponent::Cur,
					_ => return Err(error),
				};
				missing.push(component);
				existing = existing.parent().ok_or(error)?;
			}
			Err(error) => return Err(error),
		}
	}
}

/// Rewrite `descriptor.mod` inside the frozen artifact tree so `name` and
/// `path` name `out_dir`. `replace_path` lines and the source-playset comment
/// stay as analysis wrote them.
pub(super) fn write_output_descriptor(
	artifacts: &mut AnalyzedArtifactTree,
	out_dir: &Path,
) -> Result<(), MergeError> {
	let bytes = artifacts.read_file(MERGED_MOD_DESCRIPTOR_PATH)?;
	let existing = String::from_utf8(bytes).map_err(|_| MergeError::Validation {
		subject: Some(MergeErrorSubject::Host(out_dir.to_path_buf())),
		message: "merged descriptor.mod is not valid UTF-8".to_string(),
	})?;
	let rewritten = retarget_descriptor_text(&existing, out_dir)?;
	artifacts.rewrite_file(MERGED_MOD_DESCRIPTOR_PATH, rewritten.as_bytes())
}

fn retarget_descriptor_text(existing: &str, out_dir: &Path) -> Result<String, MergeError> {
	let out_dir_text = descriptor_path_text(out_dir).map_err(|reason| MergeError::Validation {
		subject: Some(MergeErrorSubject::Host(out_dir.to_path_buf())),
		message: format!(
			"merged output {} cannot be named in a descriptor: {reason}",
			out_dir.display()
		),
	})?;
	let directory_name = out_dir
		.file_name()
		.and_then(|name| name.to_str())
		.ok_or_else(|| MergeError::Validation {
			subject: Some(MergeErrorSubject::Host(out_dir.to_path_buf())),
			message: format!(
				"merged output {} has no UTF-8 directory name",
				out_dir.display()
			),
		})?;
	let escaped_name = escape_descriptor_value(&format!("{directory_name} (Merged)"));
	let mut saw_name = false;
	let mut saw_path = false;
	let mut output = String::with_capacity(existing.len().saturating_add(out_dir_text.len()));
	for line in existing.split_inclusive('\n') {
		let body = line.trim_end_matches(['\r', '\n']);
		let ending = &line[body.len()..];
		if !saw_name && body.starts_with("name=") {
			saw_name = true;
			output.push_str(&format!("name=\"{escaped_name}\""));
			output.push_str(ending);
			continue;
		}
		if !saw_path && body.starts_with("path=") {
			saw_path = true;
			output.push_str(&format!("path=\"{out_dir_text}\""));
			output.push_str(ending);
			continue;
		}
		output.push_str(line);
	}
	if !saw_name || !saw_path {
		return Err(MergeError::Validation {
			subject: Some(MergeErrorSubject::Host(out_dir.to_path_buf())),
			message: "merged descriptor.mod is missing its name or path".to_string(),
		});
	}
	Ok(output)
}

pub(super) fn write_merge_report_artifact(
	out_dir: &Path,
	report: &MergeReport,
) -> Result<(), MergeError> {
	let path = out_dir.join(MERGE_REPORT_ARTIFACT_PATH);
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent)?;
	}
	let bytes = serde_json::to_vec_pretty(report).map_err(|err| {
		MergeError::Io(io::Error::other(format!(
			"failed to serialize merge report {}: {err}",
			path.display()
		)))
	})?;
	fs::write(path, bytes)?;
	write_provenance_artifact(out_dir, report)?;
	write_merge_trace_artifact(out_dir, report)?;
	Ok(())
}

/// Write the `.foch/foch-provenance.json` sidecar when provenance was collected
/// (i.e. `--provenance` was on). When the map is empty the sidecar is omitted,
/// and any stale relic from a previous provenance run is removed so toggling the
/// flag off leaves a clean tree.
fn write_provenance_artifact(out_dir: &Path, report: &MergeReport) -> Result<(), MergeError> {
	let path = out_dir.join(MERGE_PROVENANCE_ARTIFACT_PATH);
	if report.definition_provenance.is_empty() {
		if path.exists() {
			let _ = fs::remove_file(&path);
		}
		return Ok(());
	}
	let mut files = BTreeMap::new();
	for (relative, definitions) in &report.definition_provenance {
		let mut output_path = out_dir.to_path_buf();
		for component in relative.iter() {
			output_path.push(component);
			let metadata = fs::symlink_metadata(&output_path)?;
			if metadata.is_symlink() || (!metadata.is_dir() && !metadata.is_file()) {
				return Err(MergeError::Validation {
					subject: Some(MergeErrorSubject::Game(relative.clone())),
					message: "provenance output contains a symlink or special file".to_string(),
				});
			}
		}
		let content_hash = blake3::hash(&fs::read(&output_path)?).to_hex().to_string();
		files.insert(
			relative.clone(),
			MergeProvenanceFile {
				content_hash,
				definitions: definitions.clone(),
			},
		);
	}
	let artifact = MergeProvenanceArtifact {
		version: 1,
		files,
		mod_names: report.provenance_mod_names.clone(),
	};
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent)?;
	}
	let bytes = serde_json::to_vec_pretty(&artifact).map_err(|err| {
		MergeError::Io(io::Error::other(format!(
			"failed to serialize provenance sidecar {}: {err}",
			path.display()
		)))
	})?;
	fs::write(path, bytes)?;
	Ok(())
}

fn write_merge_trace_artifact(out_dir: &Path, report: &MergeReport) -> Result<(), MergeError> {
	let path = out_dir.join(MERGE_TRACE_ARTIFACT_PATH);
	if report.merge_trace.is_empty() {
		if path.exists() {
			let _ = fs::remove_file(&path);
		}
		return Ok(());
	}
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent)?;
	}
	let bytes = serde_json::to_vec_pretty(&report.merge_trace).map_err(|err| {
		MergeError::Io(io::Error::other(format!(
			"failed to serialize merge trace sidecar {}: {err}",
			path.display()
		)))
	})?;
	fs::write(path, bytes)?;
	Ok(())
}

fn validation_playlist_dir(parent_dir: &Path) -> PathBuf {
	let pid = std::process::id();
	let nonce = VALIDATION_PLAYSET_COUNTER.fetch_add(1, Ordering::Relaxed);
	let nanos = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|duration| duration.as_nanos())
		.unwrap_or_default();
	parent_dir.join(format!(".foch-merge-validation-{pid}-{nanos}-{nonce}"))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::game::eu4::Eu4;
	use crate::game::eu4::base::snapshot::{
		BASE_DATA_DIR_ENV, BASE_DATA_ENV_LOCK, BaseDataSource, build_base_snapshot,
		clear_cached_loaded_base_snapshot, install_built_snapshot,
		installed_snapshot_cold_decode_count, installed_snapshot_current_digest_count,
		installed_snapshot_current_validation_count, installed_snapshot_file_read_count,
		reset_installed_snapshot_test_counters,
	};
	use crate::input::FileFilter;
	use crate::input::config::Config;
	use crate::model::HandlerResolutionRecord;
	use std::collections::HashMap;
	use std::sync::Mutex;

	#[test]
	fn validation_counts_only_the_generated_outputs_findings() {
		let finding = |rule_id: &str, mod_id: &str| Finding {
			rule_id: rule_id.to_string(),
			severity: crate::model::Severity::Error,
			channel: crate::model::FindingChannel::Strict,
			message: String::new(),
			mod_id: Some(mod_id.to_string()),
			path: None,
			source_file: None,
			evidence: None,
			line: None,
			column: None,
			confidence: None,
		};
		let findings = [
			finding("unresolved-call-target", "__game__eu4"),
			finding("missing-localisation", "__game__eu4"),
			finding("unresolved-call-target", "validation_merged"),
			finding("missing-localisation", "validation_merged"),
			finding("missing-localisation", "validation_merged"),
		];

		assert_eq!(count_output_findings(&findings, None), 3);
		assert_eq!(
			count_output_findings(&findings, Some(&["unresolved-call-target"])),
			1
		);
		assert_eq!(
			count_output_findings(&findings, Some(&["missing-localisation"])),
			2
		);
	}

	#[derive(Default)]
	struct RecordingProgressObserver {
		updates: Mutex<Vec<MergeProgress>>,
	}

	impl ProgressObserver for RecordingProgressObserver {
		fn update(&self, progress: MergeProgress) {
			self.updates
				.lock()
				.expect("progress observer lock")
				.push(progress);
		}
	}

	impl RecordingProgressObserver {
		fn updates(&self) -> Vec<MergeProgress> {
			self.updates.lock().expect("progress observer lock").clone()
		}
	}

	struct CancellingProgressObserver {
		cancellation: CancellationToken,
	}

	impl ProgressObserver for CancellingProgressObserver {
		fn update(&self, progress: MergeProgress) {
			if progress.stage == MergeAnalysisStage::SemanticMerge && !progress.completed {
				self.cancellation.cancel();
			}
		}
	}

	fn analyze_merge_for_test(
		request: InputRequest,
		options: MergeAnalysisOptions,
	) -> Result<AnalyzedMerge, MergeError> {
		analyze_merge(
			request,
			options,
			&NoopProgressObserver,
			&CancellationToken::new(),
		)
	}

	fn report_with(mut update: impl FnMut(&mut MergeReport)) -> MergeReport {
		let mut report = MergeReport::default();
		update(&mut report);
		report
	}

	#[test]
	fn provenance_artifact_rejects_unsafe_serialized_paths() {
		for path in [
			"../outside.txt",
			"/absolute.txt",
			"C:/outside.txt",
			"common/../outside.txt",
			"common\\outside.txt",
			"common//outside.txt",
			"",
		] {
			let serialized: serde_json::Value = serde_json::json!({
				"version": 1,
				"files": {path: {
					"content_hash": "unused",
					"definitions": {"effect": ["mod_a"]}
				}},
				"mod_names": {"mod_a": "A"}
			});
			serde_json::from_value::<MergeProvenanceArtifact>(serialized)
				.expect_err("unsafe paths must be rejected before provenance is consumed");
		}
	}

	#[test]
	fn provenance_artifact_removes_stale_sidecar_when_map_is_empty() {
		let temp = tempfile::TempDir::new().expect("temporary output");
		let sidecar = temp.path().join(MERGE_PROVENANCE_ARTIFACT_PATH);
		fs::create_dir_all(sidecar.parent().expect("sidecar parent")).expect("metadata directory");
		fs::write(&sidecar, b"stale provenance").expect("old sidecar");
		write_provenance_artifact(temp.path(), &MergeReport::default()).expect("omit provenance");
		assert!(!sidecar.exists());
	}

	#[test]
	fn product_attestation_distinguishes_scope_backend_and_disabled_base() {
		let attestation =
			merge_execution_attestation(MergeBackendId::GumtreePcsNway, false, false, None);

		assert_eq!(attestation.schema, MERGE_EXECUTION_ATTESTATION_SCHEMA);
		assert_eq!(attestation.backend, MergeBackendId::GumtreePcsNway);
		assert_eq!(attestation.scope, MergeReportScope::FullProductMerge);
		assert_eq!(attestation.base_snapshot, MergeReportBaseSnapshot::Disabled);

		let evaluation =
			merge_execution_attestation(MergeBackendId::AddressPatch, true, true, None);
		assert_eq!(evaluation.backend, MergeBackendId::AddressPatch);
		assert_eq!(evaluation.scope, MergeReportScope::RetainedPathEvaluation);
		assert_eq!(
			evaluation.base_snapshot,
			MergeReportBaseSnapshot::Unavailable
		);
	}

	#[test]
	fn analysis_freezes_complete_output_without_creating_target() {
		let temp = tempfile::TempDir::new().expect("temp dir");
		let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
			.join("tests/fixtures/playsets/eu4_minimal_passthrough");
		let out_dir = temp.path().join("out");
		let analyzed = analyze_merge_for_test(
			InputRequest::from_playset_path(
				fixture.join("dlc_load.json"),
				Config {
					steam_root_path: None,
					paradox_data_path: None,
					game_path: HashMap::new(),
					extra_ignore_patterns: Vec::new(),
				},
			),
			MergeAnalysisOptions {
				out_dir: out_dir.clone(),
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
			},
		)
		.expect("analyze merge");

		assert!(analyzed.analysis().plan().strategies.total_paths > 0);
		assert_eq!(
			analyzed.review_summary().total,
			analyzed.analysis().plan().paths.len()
		);
		assert!(
			analyzed
				.list_units()
				.iter()
				.all(|unit| analyzed.unit(&unit.id) == Some(unit))
		);
		assert!(analyzed.analysis().artifact_file_count() > 0);
		assert_ne!(analyzed.analysis().status(), MergeAnalysisStatus::Blocked);
		assert!(!out_dir.exists(), "analysis must not touch the output path");
		let reviewed_plan =
			serde_json::to_value(analyzed.analysis().plan()).expect("serialize reviewed plan");
		analyzed
			.commit(CommitAuthorization::EmptyTargetOnly)
			.expect("commit analyzed merge");
		let persisted_plan: serde_json::Value = serde_json::from_slice(
			&fs::read(out_dir.join(crate::model::MERGE_PLAN_ARTIFACT_PATH))
				.expect("read persisted plan"),
		)
		.expect("decode persisted plan");
		assert_eq!(persisted_plan, reviewed_plan);
	}

	#[test]
	fn analysis_freezes_emit_options() {
		let temp = tempfile::TempDir::new().expect("temp dir");
		let root = temp.path();
		let mod_root = root.join("mods/minimal");
		fs::create_dir_all(root.join("mod")).expect("create descriptor dir");
		fs::create_dir_all(mod_root.join("common/cultures")).expect("create culture dir");
		fs::write(
			root.join("dlc_load.json"),
			r#"{"enabled_mods":["mod/ugc_1.mod"],"disabled_dlcs":[]}"#,
		)
		.expect("write playset");
		fs::write(
			root.join("mod/ugc_1.mod"),
			"name=\"Minimal\"\npath=\"mods/minimal\"\nremote_file_id=\"1\"\n",
		)
		.expect("write launcher descriptor");
		fs::write(
			mod_root.join("descriptor.mod"),
			"name=\"Minimal\"\nremote_file_id=\"1\"\n",
		)
		.expect("write mod descriptor");
		fs::write(
			mod_root.join("common/cultures/test.txt"),
			"test_group = { graphical_culture = testgfx }\n",
		)
		.expect("write culture");
		let config_path = root.join("foch.toml");
		fs::write(&config_path, "[emit]\nindent = \"  \"\n").expect("write emit config");
		let out_dir = root.join("out");
		let analyzed = analyze_merge_for_test(
			InputRequest::from_playset_path(root.join("dlc_load.json"), Config::default()),
			MergeAnalysisOptions {
				out_dir: out_dir.clone(),
				include_game_base: false,
				include_base: false,
				gui_scroll_merge: false,
				force: false,
				strict: true,
				ignore_replace_path: false,
				dep_overrides: Vec::new(),
				resolution_config_path: Some(config_path.clone()),
				interactive_conflict_handler: None,
				interactive_resolution_config_path: None,
				playset_fingerprint: None,
				provenance: false,
				merge_workers: std::num::NonZeroUsize::new(2).unwrap(),
				retained_paths: None,
			},
		)
		.expect("analyze merge");

		fs::write(&config_path, "[emit]\nindent = \"\\t\"\n").expect("mutate emit config");
		analyzed
			.commit(CommitAuthorization::EmptyTargetOnly)
			.expect("commit analyzed merge");
		let output = fs::read_to_string(out_dir.join("common/cultures/zzz_foch_cultures.txt"))
			.expect("read generated culture module");
		assert!(output.contains("\n  graphical_culture"), "{output}");
		assert!(!output.contains("\n\tgraphical_culture"), "{output}");
	}

	#[test]
	fn cancelled_analysis_stops_before_reading_inputs() {
		let cancellation = CancellationToken::new();
		cancellation.cancel();
		let error = analyze_merge(
			InputRequest::from_playset_path(
				PathBuf::from("missing/cancelled-dlc-load.json"),
				Config::default(),
			),
			MergeAnalysisOptions {
				out_dir: PathBuf::from("target/cancelled-analysis-must-not-exist"),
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
			},
			&NoopProgressObserver,
			&cancellation,
		)
		.err()
		.expect("cancelled analysis must stop immediately");

		assert!(matches!(error, MergeError::Cancelled));
	}

	#[test]
	fn cancellation_during_semantic_merge_leaves_target_untouched() {
		let temp = tempfile::TempDir::new().expect("temp dir");
		let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
			.join("tests/fixtures/playsets/eu4_minimal_passthrough");
		let out_dir = temp.path().join("out");
		let cancellation = CancellationToken::new();
		let observer = CancellingProgressObserver {
			cancellation: cancellation.clone(),
		};
		let error = analyze_merge(
			InputRequest::from_playset_path(fixture.join("dlc_load.json"), Config::default()),
			MergeAnalysisOptions {
				out_dir: out_dir.clone(),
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
			},
			&observer,
			&cancellation,
		)
		.err()
		.expect("semantic analysis should be cancelled");

		assert!(matches!(error, MergeError::Cancelled));
		assert!(!out_dir.exists());
	}

	#[test]
	fn analysis_reports_ordered_stages_counts_and_elapsed_time() {
		let temp = tempfile::TempDir::new().expect("temp dir");
		let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
			.join("tests/fixtures/playsets/eu4_minimal_passthrough");
		let observer = RecordingProgressObserver::default();
		analyze_merge(
			InputRequest::from_playset_path(fixture.join("dlc_load.json"), Config::default()),
			MergeAnalysisOptions {
				out_dir: temp.path().join("out"),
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
			},
			&observer,
			&CancellationToken::new(),
		)
		.expect("analyze merge");

		let updates = observer.updates();
		let stage_boundaries = updates
			.iter()
			.filter(|progress| progress.completed || progress.completed_units == Some(0))
			.map(|progress| (progress.stage, progress.completed))
			.collect::<Vec<_>>();
		assert_eq!(
			stage_boundaries,
			vec![
				(MergeAnalysisStage::Inventory, false),
				(MergeAnalysisStage::Inventory, true),
				(MergeAnalysisStage::ResolveInput, false),
				(MergeAnalysisStage::ResolveInput, true),
				(MergeAnalysisStage::SemanticMerge, false),
				(MergeAnalysisStage::SemanticMerge, true),
				(MergeAnalysisStage::ValidateOutput, false),
				(MergeAnalysisStage::ValidateOutput, true),
				(MergeAnalysisStage::FreezeArtifacts, false),
				(MergeAnalysisStage::FreezeArtifacts, true),
			],
		);
		assert!(
			updates
				.windows(2)
				.all(|pair| pair[0].elapsed <= pair[1].elapsed)
		);
		for progress in updates.iter().filter(|progress| progress.completed) {
			assert_eq!(progress.completed_units, progress.total_units);
		}
	}

	struct CountingReviewObserver {
		events: AtomicU64,
	}

	impl ProgressObserver for CountingReviewObserver {
		fn update(&self, _progress: MergeProgress) {}

		fn review_event(&self, _event: &ReviewEvent) {
			self.events.fetch_add(1, Ordering::Relaxed);
		}
	}

	fn passthrough_options(out_dir: PathBuf) -> MergeAnalysisOptions {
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
		}
	}

	/// Module time and the plan's `generated_at` are wall-clock, and
	/// `descriptor.mod` names the output directory. Everything else in the
	/// committed tree, including the review-event sidecar, must match across
	/// observers.
	fn committed_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
		let needles = output_path_needles(root);
		fn walk(
			root: &Path,
			dir: &Path,
			needles: &[Vec<u8>],
			out: &mut BTreeMap<PathBuf, Vec<u8>>,
		) {
			for entry in fs::read_dir(dir).expect("read committed tree") {
				let path = entry.expect("read committed entry").path();
				if path.is_dir() {
					walk(root, &path, needles, out);
					continue;
				}
				let relative = path
					.strip_prefix(root)
					.expect("entry below the commit root")
					.to_path_buf();
				let mut bytes = fs::read(&path).expect("read committed file");
				for needle in needles {
					replace_bytes(&mut bytes, needle, b"<out>");
				}
				if relative == Path::new(MERGE_REPORT_ARTIFACT_PATH) {
					bytes = without_json_field(&bytes, "definition_module_elapsed_ms");
				} else if relative == Path::new(crate::model::MERGE_PLAN_ARTIFACT_PATH) {
					bytes = without_json_field(&bytes, "generated_at");
				}
				out.insert(relative, bytes);
			}
		}
		let mut out = BTreeMap::new();
		walk(root, root, &needles, &mut out);
		out
	}

	fn without_json_field(bytes: &[u8], field: &str) -> Vec<u8> {
		let mut value: serde_json::Value =
			serde_json::from_slice(bytes).expect("parse json artifact");
		let removed = value
			.as_object_mut()
			.expect("artifact is an object")
			.remove(field);
		assert!(removed.is_some(), "artifact records {field}");
		serde_json::to_vec(&value).expect("serialize artifact")
	}

	fn output_path_needles(root: &Path) -> Vec<Vec<u8>> {
		let mut texts = BTreeSet::new();
		let mut add = |text: String| {
			if text.is_empty() {
				return;
			}
			texts.insert(text.replace('\\', "/"));
			texts.insert(text);
		};
		add(root.display().to_string());
		if let Ok(canonical) = root.canonicalize() {
			let display = canonical.display().to_string();
			add(display.trim_start_matches(r"\\?\").to_string());
			add(display);
		}
		let mut needles = texts
			.into_iter()
			.map(|text| text.into_bytes())
			.collect::<Vec<_>>();
		needles.sort_by_key(|needle| std::cmp::Reverse(needle.len()));
		needles
	}

	fn replace_bytes(bytes: &mut Vec<u8>, from: &[u8], to: &[u8]) {
		if from.is_empty() || !bytes.windows(from.len()).any(|window| window == from) {
			return;
		}
		let mut rewritten = Vec::with_capacity(bytes.len());
		let mut index = 0;
		while index < bytes.len() {
			if bytes[index..].starts_with(from) {
				rewritten.extend_from_slice(to);
				index += from.len();
			} else {
				rewritten.push(bytes[index]);
				index += 1;
			}
		}
		*bytes = rewritten;
	}

	fn assert_same_committed_tree(left_root: &Path, right_root: &Path) {
		let left = committed_tree(left_root);
		let right = committed_tree(right_root);
		assert_eq!(
			left.keys().collect::<Vec<_>>(),
			right.keys().collect::<Vec<_>>(),
			"committed file lists differ"
		);
		for key in left.keys() {
			if left[key] != right[key] {
				panic!(
					"committed file {key:?} differs\n--- left\n{}\n--- right\n{}",
					String::from_utf8_lossy(&left[key]),
					String::from_utf8_lossy(&right[key])
				);
			}
		}
	}

	#[test]
	fn review_event_replay_matches_and_sidecar_bytes_are_stable() {
		let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
			.join("tests/fixtures/playsets/eu4_minimal_passthrough");
		let request =
			InputRequest::from_playset_path(fixture.join("dlc_load.json"), Config::default());
		let temp = tempfile::TempDir::new().expect("temp dir");
		let noop_out = temp.path().join("noop");
		let analyzed = analyze_merge(
			request.clone(),
			passthrough_options(noop_out.clone()),
			&NoopProgressObserver,
			&CancellationToken::new(),
		)
		.expect("analyze merge");
		let replayed = crate::merge::replay_review(analyzed.review_events().events.as_slice())
			.expect("replay review");
		assert_eq!(replayed, *analyzed.review());
		assert!(analyzed.review_events().events.iter().any(
			|event| matches!(event, ReviewEvent::Validation { patches, .. } if patches.is_empty())
		));
		// The units arrive in plan order, whatever order the workers
		// resolved them in.
		let mut last_index = None;
		for event in &analyzed.review_events().events {
			let ReviewEvent::Unit { index, .. } = event else {
				continue;
			};
			assert!(
				last_index.is_none_or(|last| *index > last),
				"the units are not in plan order: {index} after {last_index:?}"
			);
			last_index = Some(*index);
		}
		assert!(last_index.is_some(), "the run resolved no unit");
		assert!(
			!noop_out.exists(),
			"analysis must not touch the output path"
		);
		analyzed
			.commit(CommitAuthorization::EmptyTargetOnly)
			.expect("commit analyzed merge");

		let counter = CountingReviewObserver {
			events: AtomicU64::new(0),
		};
		let counted_out = temp.path().join("counted");
		let analyzed = analyze_merge(
			request,
			passthrough_options(counted_out.clone()),
			&counter,
			&CancellationToken::new(),
		)
		.expect("analyze merge with a counting observer");
		assert!(counter.events.load(Ordering::Relaxed) > 0);
		assert_eq!(
			crate::merge::replay_review(analyzed.review_events().events.as_slice())
				.expect("replay counted review"),
			*analyzed.review()
		);
		analyzed
			.commit(CommitAuthorization::EmptyTargetOnly)
			.expect("commit counted merge");

		let sidecar = Path::new(crate::model::MERGE_REVIEW_EVENTS_ARTIFACT_PATH);
		assert!(
			noop_out.join(sidecar).is_file(),
			"sidecar commits with the tree"
		);
		assert_same_committed_tree(&noop_out, &counted_out);
	}

	#[test]
	fn compute_merge_status_partial_on_manual_conflict() {
		let report = report_with(|report| {
			report.manual_conflict_count = 1;
			report.generated_file_count = 7;
		});

		assert_eq!(
			compute_merge_status(&report),
			MergeStatusView {
				status: MergeReportStatus::PartialSuccess,
				manual_conflict_count: 1,
				unsupported_input_count: 0,
				engine_failure_count: 0,
				handler_resolution_count: 0,
				generated_file_count: 7,
			}
		);
	}

	#[test]
	fn compute_merge_status_partial_on_handler_resolutions() {
		let report = report_with(|report| {
			report.handler_resolutions.push(HandlerResolutionRecord {
				path: crate::model::GamePathBuf::parse("common/test.txt").expect("valid game path"),
				action: "last_writer".to_string(),
				source: None,
				rationale: None,
			});
		});

		assert_eq!(
			compute_merge_status(&report),
			MergeStatusView {
				status: MergeReportStatus::PartialSuccess,
				manual_conflict_count: 0,
				unsupported_input_count: 0,
				engine_failure_count: 0,
				handler_resolution_count: 1,
				generated_file_count: 0,
			}
		);
	}

	#[test]
	fn compute_merge_status_ready_on_clean_merge() {
		let report = MergeReport::default();

		assert_eq!(
			compute_merge_status(&report),
			MergeStatusView {
				status: MergeReportStatus::Ready,
				manual_conflict_count: 0,
				unsupported_input_count: 0,
				engine_failure_count: 0,
				handler_resolution_count: 0,
				generated_file_count: 0,
			}
		);
	}

	#[test]
	fn compute_merge_status_partial_on_non_conflict_deferred_units() {
		let unsupported = report_with(|report| report.unsupported_input_count = 1);
		let engine_failure = report_with(|report| report.engine_failure_count = 1);

		assert_eq!(
			compute_merge_status(&unsupported).status,
			MergeReportStatus::PartialSuccess
		);
		assert_eq!(
			compute_merge_status(&engine_failure).status,
			MergeReportStatus::PartialSuccess
		);
	}

	#[test]
	fn analysis_status_uses_precommit_lifecycle_terms() {
		let ready = merge_execution_result(MergeReport::default());
		assert_eq!(
			merge_analysis_status(&ready),
			MergeAnalysisStatus::ReadyToCommit
		);

		let deferred = merge_execution_result(report_with(|report| {
			report.unsupported_input_count = 1;
		}));
		assert_eq!(
			merge_analysis_status(&deferred),
			MergeAnalysisStatus::CommittableWithDeferrals
		);

		let blocked = merge_execution_result(report_with(|report| {
			report.status = MergeReportStatus::Blocked;
		}));
		assert_eq!(
			merge_analysis_status(&blocked),
			MergeAnalysisStatus::Blocked
		);
	}

	#[test]
	fn compute_analysis_status_fatal_on_fatal_errors() {
		let report = report_with(|report| {
			report.validation.fatal_errors = 2;
			report.validation.strict_findings = 3;
			report.validation.advisory_findings = 4;
			report.validation.parse_errors = 5;
			report.validation.unresolved_references = 6;
			report.validation.missing_localisation = 7;
		});

		assert_eq!(
			compute_analysis_status(&report),
			AnalysisStatusView {
				fatal_errors: 2,
				strict_findings: 3,
				advisory_findings: 4,
				parse_errors: 5,
				unresolved_references: 6,
				missing_localisation: 7,
			}
		);
	}

	#[test]
	fn compute_analysis_status_clean_when_no_findings() {
		let report = MergeReport::default();

		assert_eq!(
			compute_analysis_status(&report),
			AnalysisStatusView::default()
		);
	}

	#[test]
	fn merge_status_ignores_analysis_buckets() {
		let report = report_with(|report| {
			report.validation.strict_findings = 5;
		});

		assert_eq!(
			compute_merge_status(&report).status,
			MergeReportStatus::Ready
		);
	}

	#[test]
	fn analysis_status_ignores_merge_state() {
		let report = report_with(|report| {
			report.manual_conflict_count = 3;
			report.status = MergeReportStatus::Blocked;
		});

		assert_eq!(compute_analysis_status(&report).fatal_errors, 0);
	}

	#[test]
	fn output_validation_uses_the_game_installation_the_manifest_names() {
		let temp: tempfile::TempDir = tempfile::tempdir().expect("temp dir");
		let game_root: PathBuf = temp.path().join("game-root");
		fs::create_dir_all(&game_root).expect("create game root");
		let manifest_path: PathBuf = temp.path().join("foch.toml");
		fs::write(
			&manifest_path,
			"[project]\ngame = \"eu4\"\ngame_path = \"game-root\"\n",
		)
		.expect("write manifest");
		// The caller's configuration names no installation; only the manifest
		// does, and the synthetic validation playset has no manifest.
		let request: InputRequest =
			InputRequest::from_manifest_path(manifest_path, Config::default());
		assert!(request.config.game_path.is_empty());
		let config: Config = validation_config(&request).expect("resolve manifest");
		assert_eq!(
			config.game_path.get("eu4").map(PathBuf::as_path),
			Some(game_root.as_path())
		);
	}

	#[test]
	fn full_merge_revalidation_reuses_initial_base_snapshot_lease() {
		let _guard = BASE_DATA_ENV_LOCK.lock().expect("base data env lock");
		let temp = tempfile::TempDir::new().expect("temp dir");
		unsafe {
			std::env::set_var(BASE_DATA_DIR_ENV, temp.path().join("base-data"));
		}

		let game = Eu4;
		let game_version = "1.37.5";
		let game_root = temp.path().join("eu4-game");
		fs::create_dir_all(game_root.join("common/scripted_triggers"))
			.expect("create base content root");
		fs::write(game_root.join("version.txt"), format!("{game_version}\n"))
			.expect("write game version");
		fs::write(
			game_root.join("common/scripted_triggers/base.txt"),
			"base_trigger = { always = yes }\n",
		)
		.expect("write base script");
		let filter = FileFilter::new(game, &[]).expect("build file filter");
		let built = build_base_snapshot(&game, &game_root, Some(game_version), &filter)
			.expect("build base snapshot");
		install_built_snapshot(
			&built.encoded_snapshot,
			BaseDataSource::Build,
			Some(built.snapshot_asset_name),
			Some(built.snapshot_sha256),
		)
		.expect("install base snapshot");

		let paradox_dir = temp.path().join("Europa Universalis IV");
		let mod_root = temp.path().join("mod-source");
		fs::create_dir_all(paradox_dir.join("mod")).expect("create playset mod dir");
		fs::create_dir_all(mod_root.join("common/scripted_triggers"))
			.expect("create mod content root");
		fs::write(
			mod_root.join("common/scripted_triggers/mod.txt"),
			"mod_trigger = { always = yes }\n",
		)
		.expect("write mod script");
		fs::write(
			paradox_dir.join("mod/ugc_100.mod"),
			format!(
				"name=\"Test Mod\"\npath=\"{}\"\nremote_file_id=\"100\"\n",
				descriptor_path_text(&mod_root).expect("UTF-8 mod root")
			),
		)
		.expect("write mod descriptor");
		fs::write(
			paradox_dir.join("dlc_load.json"),
			serde_json::to_vec_pretty(&serde_json::json!({
				"enabled_mods": ["mod/ugc_100.mod"],
				"disabled_dlcs": [],
			}))
			.expect("serialize playset"),
		)
		.expect("write playset");

		clear_cached_loaded_base_snapshot(temp.path());
		reset_installed_snapshot_test_counters();
		let mut game_path = HashMap::new();
		game_path.insert("eu4".to_string(), game_root);
		let request = InputRequest::from_playset_path(
			paradox_dir.join("dlc_load.json"),
			Config {
				steam_root_path: None,
				paradox_data_path: None,
				game_path,
				extra_ignore_patterns: Vec::new(),
			},
		);
		let result = run_merge_with_options(
			request,
			MergeAnalysisOptions {
				out_dir: temp.path().join("out"),
				include_game_base: true,
				include_base: false,
				gui_scroll_merge: false,
				force: false,
				strict: true,
				ignore_replace_path: false,
				dep_overrides: Vec::new(),
				resolution_config_path: None,
				interactive_conflict_handler: Some(Box::new(
					crate::merge::conflict_handler::DeferHandler,
				)),
				interactive_resolution_config_path: None,
				playset_fingerprint: None,
				provenance: false,
				merge_workers: std::num::NonZeroUsize::new(2).unwrap(),
				retained_paths: None,
			},
		)
		.expect("run full merge with revalidation");

		assert_eq!(result.report.status, MergeReportStatus::Ready);
		assert!(result.report.input.is_none());
		let persisted = serde_json::from_slice::<MergeReport>(
			&fs::read(temp.path().join("out").join(MERGE_REPORT_ARTIFACT_PATH))
				.expect("read merge report"),
		)
		.expect("decode merge report");
		assert!(persisted.input.is_none());
		assert_eq!(installed_snapshot_file_read_count(), 1);
		assert_eq!(installed_snapshot_cold_decode_count(), 1);
		assert_eq!(installed_snapshot_current_validation_count(), 1);
		#[cfg(unix)]
		assert_eq!(installed_snapshot_current_digest_count(), 0);
		#[cfg(not(unix))]
		assert_eq!(installed_snapshot_current_digest_count(), 1);

		unsafe {
			std::env::remove_var(BASE_DATA_DIR_ENV);
		}
	}
}
