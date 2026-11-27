#![allow(dead_code)]

mod analysis;
mod cross_file_dedup;
mod executor;
mod gui_provenance;
mod io;
mod output_transaction;
mod per_entry_noop;
mod provenance_tooltip;

#[cfg(test)]
pub(crate) use provenance_tooltip::materialize_condition_provenance_tooltips;
mod stale_detect;
pub(crate) mod structural;

use super::super::conflict_handler::ConflictHandler;
use super::super::dag::{
	DagDiagnostic, DagDiagnosticKind, IgnoreReplacePath, ModDag, ModId, build_mod_dag,
};
use super::super::error::{MergeError, MergeErrorSubject};
#[allow(unused_imports)]
use super::super::namespace::{
	FamilyKeyIndex, build_family_key_index, detect_key_conflicts, group_by_family,
};
use super::super::path_plan::{build_merge_plan_from_input, fatal_plan_from_input_error};
use super::super::planning::module_view::declared_definition_keys;
use super::localisation_merge::LocalisationMergeOutcome;
use crate::game::eu4::Eu4;
use crate::game::eu4::analysis::rules::{detect_dependency_misuse, detect_version_mismatch};
use crate::game::eu4::content::{ContentFamilyDescriptor, ContentLoadPolicy, MergeKeySource, eu4};
use crate::game::eu4::script::emit::EmitOptions;
use crate::input::request::InputRequest;
use crate::input::{
	InputResolveError, InputScriptCache, ResolvedInput, ResolvedInputContributor, resolve_input,
};
use crate::merge::analyze::{
	CancellationToken, MergeAnalysisStage, MergeProgress, ProgressObserver,
};
use crate::merge::backend::{GumtreePcsNwayBackend, MergeBackend};
use crate::merge::conflict_view::ConflictView;
use crate::merge::events::ReviewEvent;
use crate::merge::model::ExternalFileResolution;
use crate::merge::model::VanillaBaseMode;
use crate::merge::review::{MergeDisposition, MergeReview, PlaysetProvenance, UnitOutcomeLedger};
use crate::merge::timing::{KernelTimes, stage, stage_log_with};
use crate::model::{
	CheckContext, ConflictKind, DeferredUnitReason, DepMisuseFinding, GamePath, GamePathBuf,
	HandlerResolutionRecord, LeafConflictDetail, MERGED_MOD_DESCRIPTOR_PATH, MergeBackendId,
	MergeModuleOutput, MergePlanEntry, MergePlanResult, MergePlanStrategy, MergePlanTarget,
	MergeReport, MergeReportConflictResolution, MergeReportIsolatedDefinition,
	MergeReportSourceRepair, MergeReportStatus, MergeTraceEntry, SemanticIndex,
	StaleVanillaTargetDescriptor,
};
use crate::project::{AppliedDepOverride, DepOverride, ResolutionDecision, ResolutionMap};
use analysis::{
	FileAnalysis, InteractivePrompt, ModuleAnalysis, NamespaceAnalysis, UnitAnalysis,
	UnitAnalysisContext, analyze_unit, unit_needs_analysis, working_set_estimate,
};
use cross_file_dedup::{CrossFilePruneResult, prune_cross_file_noop_duplicates};
use executor::{UnitSchedule, run_units};
use io::StructuralOutputMaterialization;
use io::{
	copy_winner_file, is_text_placeholder_path, write_clean_metadata_only,
	write_conflict_placeholder, write_generated_descriptor, write_metadata_only,
	write_structural_merge_output,
};
pub(crate) use output_transaction::OutputTransaction;
use provenance_tooltip::write_surviving_provenance_localisation;
use stale_detect::apply_dep_misuse_remove_counts;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::IsTerminal;
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) struct MergeMaterializeOptions {
	pub include_game_base: bool,
	pub include_base: bool,
	pub gui_scroll_merge: bool,
	pub force: bool,
	/// Whether conflicts nothing resolves keep a change over a deletion and
	/// otherwise what the game loads last, instead of waiting for review.
	pub load_order_default: bool,
	pub ignore_replace_path: bool,
	pub dep_overrides: Vec<AppliedDepOverride>,
	pub resolution_map: crate::project::ResolutionMap,
	pub emit_options: EmitOptions,
	/// External resolution payloads read during analysis. Configured `use_file`
	/// decisions consume these bytes so export cannot drift during review.
	pub frozen_external_files: BTreeMap<PathBuf, Vec<u8>>,
	pub interactive_conflict_handler: Option<Box<dyn ConflictHandler>>,
	pub interactive_resolution_config_path: Option<PathBuf>,
	/// When set, annotate merged definitions with their adopted source mods
	/// (inline `# foch: …` comments + `.foch/foch-provenance.json`).
	pub provenance: bool,
	pub backend: Box<dyn MergeBackend>,
	/// Optional game-path retention set for callers that only need a subset
	/// of copy-through output.
	pub retained_paths: Option<BTreeSet<GamePathBuf>>,
	pub cancellation: CancellationToken,
	/// Units analyzed at once. With one worker every unit is analyzed and
	/// applied on the calling thread. With several and an interactive conflict
	/// handler, a unit that could prompt is analyzed again on the calling
	/// thread, in plan order, while every worker is paused.
	pub workers: NonZeroUsize,
	/// Estimated memory, in bytes, that units being analyzed may use at once.
	/// `None` derives it from this machine when materialization starts.
	pub memory_budget: Option<u64>,
}

pub(crate) struct MaterializeOutput<'a> {
	pub artifacts_dir: &'a Path,
	pub prior_dir: Option<&'a Path>,
	pub target_dir: &'a Path,
}

pub(crate) struct MaterializedMerge {
	pub report: MergeReport,
	pub review: MergeReview,
}

fn publish_review(
	review: &mut UnitOutcomeLedger,
	progress: Option<(&dyn ProgressObserver, Instant)>,
) {
	if let Some((observer, _)) = progress {
		review.publish_with(&mut |event| observer.review_event(event));
	}
}

fn finish_recorded_review(
	review: UnitOutcomeLedger,
	mod_display_names: &HashMap<String, String>,
	report: &MergeReport,
	playset: PlaysetProvenance,
	progress: Option<(&dyn ProgressObserver, Instant)>,
) -> Result<MergeReview, MergeError> {
	let mut publish = |event: &ReviewEvent| {
		if let Some((observer, _)) = progress {
			observer.review_event(event);
		}
	};
	review.finish_recording(mod_display_names, report, playset, &mut publish)
}

impl Default for MergeMaterializeOptions {
	fn default() -> Self {
		Self {
			include_game_base: true,
			include_base: false,
			gui_scroll_merge: false,
			force: false,
			load_order_default: false,
			ignore_replace_path: false,
			dep_overrides: Vec::new(),
			resolution_map: crate::project::ResolutionMap::default(),
			emit_options: EmitOptions::default(),
			frozen_external_files: BTreeMap::new(),
			interactive_conflict_handler: None,
			interactive_resolution_config_path: None,
			provenance: false,
			backend: Box::new(GumtreePcsNwayBackend),
			retained_paths: None,
			cancellation: CancellationToken::new(),
			workers: NonZeroUsize::MIN,
			memory_budget: None,
		}
	}
}

fn apply_mod_priority_boosts(input: &mut ResolvedInput, boosts: &BTreeMap<String, i32>) {
	if boosts.is_empty() {
		return;
	}

	for contributors in input.file_inventory.values_mut() {
		for contributor in contributors.iter_mut() {
			if contributor.is_base_game || contributor.is_synthetic_base {
				continue;
			}
			let Some(boost) = boosts.get(&contributor.mod_id) else {
				continue;
			};
			contributor.precedence = boosted_precedence(contributor.precedence, *boost);
		}
		contributors.sort_by(|left, right| {
			left.precedence
				.cmp(&right.precedence)
				.then_with(|| {
					contributor_priority_rank(left).cmp(&contributor_priority_rank(right))
				})
				.then_with(|| left.mod_id.cmp(&right.mod_id))
		});
	}
}

/// Freeze the exact path-level plan that materialization will consume.
///
/// Merge-only priority changes and no-op pruning must happen before the user
/// reviews the plan. Keeping this analysis step in one helper prevents commit
/// from resolving or planning the input again.
pub(crate) fn freeze_path_plan(
	input_result: &mut Result<ResolvedInput, InputResolveError>,
	include_game_base: bool,
	resolution_map: &ResolutionMap,
) -> MergePlanResult {
	if let Ok(input) = input_result {
		apply_mod_priority_boosts(input, &resolution_map.mod_priority_boost);
	}

	stage_log_with("build_merge_plan", || {
		let plan = match input_result {
			Ok(input) => build_merge_plan_from_input(input, include_game_base, resolution_map),
			Err(err) => fatal_plan_from_input_error(err, include_game_base),
		};
		let summary = format!(
			"total_paths={} copy_through={} last_writer_overlay={} structural_merge={} localisation_merge={} manual_conflict={}",
			plan.strategies.total_paths,
			plan.strategies.copy_through,
			plan.strategies.last_writer_overlay,
			plan.strategies.structural_merge,
			plan.strategies.localisation_merge,
			plan.strategies.manual_conflict,
		);
		(plan, Some(summary))
	})
}

fn boosted_precedence(precedence: usize, boost: i32) -> usize {
	if boost >= 0 {
		precedence.saturating_add(boost as usize)
	} else {
		precedence.saturating_sub(boost.saturating_abs() as usize)
	}
}

fn contributor_priority_rank(contributor: &ResolvedInputContributor) -> u8 {
	if contributor.is_base_game || contributor.is_synthetic_base {
		0
	} else {
		1
	}
}

pub(crate) fn run_materialization_test(
	request: InputRequest,
	out_dir: &Path,
	options: MergeMaterializeOptions,
) -> Result<MergeReport, MergeError> {
	// Resolve once and reuse: planning and materialization consume the same
	// ResolvedInput snapshot.
	let input_result = stage_log_with("resolve_input", || {
		let result = resolve_input(&request, options.include_game_base);
		let summary = result
			.as_ref()
			.ok()
			.map(|w| format!("mods={} files={}", w.mods.len(), w.file_inventory.len()));
		(result, summary)
	});
	let transaction = OutputTransaction::begin(out_dir)?;
	let staging_dir = transaction.staging_dir().to_path_buf();
	let prior_out_dir = transaction.prior_dir().map(Path::to_path_buf);
	let materialized = materialize_with_resolved_input(
		request,
		&staging_dir,
		prior_out_dir.as_deref(),
		out_dir,
		options,
		input_result,
	)?;
	transaction.commit()?;
	Ok(materialized.report)
}

pub(crate) fn materialize_with_resolved_input(
	request: InputRequest,
	out_dir: &Path,
	prior_out_dir: Option<&Path>,
	committed_out_dir: &Path,
	options: MergeMaterializeOptions,
	mut input_result: Result<ResolvedInput, InputResolveError>,
) -> Result<MaterializedMerge, MergeError> {
	let plan = freeze_path_plan(
		&mut input_result,
		options.include_game_base,
		&options.resolution_map,
	);
	materialize_analyzed_input(
		request,
		MaterializeOutput {
			artifacts_dir: out_dir,
			prior_dir: prior_out_dir,
			target_dir: committed_out_dir,
		},
		options,
		input_result,
		plan,
		None,
	)
}

pub(crate) fn materialize_analyzed_input(
	request: InputRequest,
	output: MaterializeOutput<'_>,
	options: MergeMaterializeOptions,
	input_result: Result<ResolvedInput, InputResolveError>,
	plan: MergePlanResult,
	progress: Option<(&dyn ProgressObserver, Instant)>,
) -> Result<MaterializedMerge, MergeError> {
	materialize_with_adaptations(
		request,
		output,
		options,
		input_result,
		plan,
		progress,
		&crate::merge::transform::TransformPlan::default(),
	)
}

pub(crate) fn materialize_with_adaptations(
	request: InputRequest,
	output: MaterializeOutput<'_>,
	mut options: MergeMaterializeOptions,
	input_result: Result<ResolvedInput, InputResolveError>,
	plan: MergePlanResult,
	progress: Option<(&dyn ProgressObserver, Instant)>,
	adaptations: &crate::merge::transform::TransformPlan,
) -> Result<MaterializedMerge, MergeError> {
	let MaterializeOutput {
		artifacts_dir: out_dir,
		prior_dir: prior_out_dir,
		target_dir: committed_out_dir,
	} = output;
	let mut report = MergeReport::default();
	let mut review = UnitOutcomeLedger::from_plan(&plan)?;
	publish_review(&mut review, progress);
	let profile = eu4();
	report.unsupported_input_count = plan.strategies.manual_conflict;
	report.definition_module_count = plan
		.paths
		.iter()
		.filter(|entry| matches!(&entry.target, MergePlanTarget::Module { .. }))
		.count();
	report.definition_module_blocked_count = plan
		.paths
		.iter()
		.filter(|entry| {
			matches!(&entry.target, MergePlanTarget::Module { .. })
				&& entry.strategy == MergePlanStrategy::ManualConflict
		})
		.count();

	if plan.has_fatal_errors() {
		report.status = MergeReportStatus::Fatal;
		// Keep fatal snapshot and resolution failures actionable in the report;
		// Path-plan fatal errors are intentionally not serialized.
		report.fatal_reason = input_result
			.as_ref()
			.err()
			.map(|err| err.message.clone())
			.or_else(|| plan.fatal_errors.first().cloned());
		write_clean_metadata_only(out_dir, &plan, &report)?;
		let review = finish_recorded_review(
			review,
			&HashMap::new(),
			&report,
			PlaysetProvenance::default(),
			progress,
		)?;
		return Ok(MaterializedMerge { report, review });
	}
	if options.backend.profile().validate_semantic_units {
		validate_structured_plan_selection(&plan, options.retained_paths.as_ref())?;
	}
	record_plan_unsupported_inputs(&mut report, &plan);

	let input = input_result?;
	record_case_only_path_collisions(&mut report, &input);
	let (mod_dag, dag_diagnostics) = stage_log_with("build_mod_dag", || {
		let (dag, diags) = build_mod_dag(&input.mods);
		let summary = format!("nodes={} diagnostics={}", dag.topo().len(), diags.len());
		((dag, diags), Some(summary))
	});
	record_dag_diagnostics(&mut report, &dag_diagnostics);
	let analyzer_context = dependency_misuse_context(&input);
	report.dep_misuse = stage_log_with("dependency_misuse_detection", || {
		let findings = detect_dependency_misuse(&analyzer_context);
		let summary = format!("findings={}", findings.len());
		(findings, Some(summary))
	});
	if let Some(game_version) = input_game_version(&input) {
		report.version_mismatch = detect_version_mismatch(&analyzer_context, game_version);
	}
	report.dep_overrides_applied = filter_applied_dep_overrides(&mod_dag, &options.dep_overrides);
	let dep_overrides: Vec<DepOverride> = report
		.dep_overrides_applied
		.iter()
		.map(DepOverride::from)
		.collect();
	let ignore_replace_path = if options.ignore_replace_path {
		IgnoreReplacePath::All
	} else {
		IgnoreReplacePath::None
	};

	fs::create_dir_all(out_dir)?;
	let descriptor_root = descriptor_output_root(committed_out_dir)?;

	let mod_versions = input_mod_versions(&input);
	let mod_display_names = input_mod_display_names(&input);
	let playset = PlaysetProvenance::new(
		&input.mods,
		&mod_display_names,
		&mod_dag,
		&dag_diagnostics,
		&report.dep_overrides_applied,
	);
	let cache_game_version = input_cache_game_version(&input);
	let cache_game_version =
		cache_game_version_with_resolution_salt(&cache_game_version, &options.resolution_map);
	let cache_game_version = adaptations.cache_identity(&cache_game_version);
	let emit_options = options.emit_options.clone();

	crate::merge::address_patch::cache::reset_mod_diff_cache_stats();
	crate::merge::address_patch::cache::reset_dag_base_cache_stats();
	let materialize_started = Instant::now();
	let kernel_started = KernelTimes::now();
	let total_paths = plan.paths.len();
	let mut interactive_handler = options.interactive_conflict_handler.take();
	// Prompts, and the resolutions they persist, must follow plan order: a
	// unit that could prompt is analyzed again here when its turn comes.
	let prompts: bool =
		interactive_handler.is_some() && options.interactive_resolution_config_path.is_some();
	let workers: NonZeroUsize = options.workers;
	let memory_budget: u64 = options.memory_budget.unwrap_or_else(derived_memory_budget);
	eprintln!(
		"[merge] materialize: start (total_paths={total_paths} workers={workers} memory_budget_mib={})",
		memory_budget / (1024 * 1024)
	);
	let mut materialize_progress = MaterializeProgress::new(total_paths, progress);
	let mut outputs = UnitOutputs::default();
	let translation = crate::merge::translation::TranslationPlan::from_mods(&input.mods);
	// Units read the findings as detected; the evidence count a unit adds is
	// applied to the report with the rest of that unit.
	let dep_misuse_findings: Vec<DepMisuseFinding> = report.dep_misuse.clone();
	let options = &options;
	let analysis_context = UnitAnalysisContext {
		input: &input,
		profile,
		backend: &*options.backend,
		mod_dag: &mod_dag,
		ignore_replace_path: &ignore_replace_path,
		dep_overrides: &dep_overrides,
		dep_misuse: &dep_misuse_findings,
		resolution_map: &options.resolution_map,
		mod_versions: &mod_versions,
		mod_display_names: &mod_display_names,
		cache_game_version: &cache_game_version,
		emit_options: &emit_options,
		include_game_base: options.include_game_base,
		gui_scroll_merge: options.gui_scroll_merge,
		load_order_default: options.load_order_default,
		provenance: options.provenance,
		transforms: adaptations,
		translation: &translation,
	};
	let apply_env = ApplyEnv {
		input: &input,
		out_dir,
		prior_out_dir,
		options,
		profile,
		transforms: adaptations,
	};
	let entries: &[MergePlanEntry] = &plan.paths;
	let needs_adaptation_review =
		|index: usize| -> bool { !adaptations.findings(&entries[index]).is_empty() };
	let runs_here = |index: usize| -> bool {
		needs_adaptation_review(index) || !unit_needs_analysis(&entries[index])
	};
	let label = |index: usize| -> String { entries[index].output_path().to_string() };
	let estimate = |index: usize| -> u64 { working_set_estimate(&input, &entries[index]) };
	let analyze = |index: usize| -> UnitAnalysis {
		if needs_adaptation_review(index) {
			return UnitAnalysis::Nothing;
		}
		analyze_unit(
			&analysis_context,
			&entries[index],
			InteractivePrompt::none(),
		)
	};
	let mut analyze_here = |index: usize| -> UnitAnalysis {
		if needs_adaptation_review(index) {
			return UnitAnalysis::Nothing;
		}
		analyze_unit(
			&analysis_context,
			&entries[index],
			InteractivePrompt {
				handler: interactive_handler.as_deref_mut(),
				config_path: options.interactive_resolution_config_path.as_deref(),
			},
		)
	};
	let mut apply = |index: usize, analysis: UnitAnalysis| -> Result<(), MergeError> {
		if needs_adaptation_review(index) {
			let entry = &entries[index];
			let reason = adaptations.findings(entry).join("; ");
			record_deferred_unit(&mut report, DeferredUnitReason::NeedsUserChoice);
			if matches!(entry.target, MergePlanTarget::Module { .. }) {
				report.definition_module_blocked_count += 1;
			}
			report
				.conflict_resolutions
				.push(input_conflict_skipped_resolution(
					entry,
					&reason,
					DeferredUnitReason::NeedsUserChoice,
					Vec::new(),
				));
			review.resolve(entry, MergeDisposition::NeedsUserChoice, reason, None, [])?;
			publish_review(&mut review, progress);
			materialize_progress.tick();
			return Ok(());
		}
		apply_unit(
			&apply_env,
			&mut report,
			&mut review,
			&mut outputs,
			&entries[index],
			analysis,
		)?;
		publish_review(&mut review, progress);
		materialize_progress.tick();
		Ok(())
	};
	let redo_here = |analysis: &UnitAnalysis| -> bool { prompts && analysis.could_prompt() };
	run_units(
		&UnitSchedule {
			count: entries.len(),
			workers,
			estimate: &estimate,
			memory_budget,
			runs_here: &runs_here,
			label: &label,
		},
		&options.cancellation,
		&analyze,
		&mut analyze_here,
		&redo_here,
		&mut apply,
	)?;
	materialize_progress.finish();
	withhold_incomplete_transformations(
		adaptations,
		&plan,
		out_dir,
		&input,
		&mut outputs,
		&mut review,
		&mut report,
	)?;
	publish_review(&mut review, progress);
	// Only the default backend reads an isolated definition as unchanged; any
	// other would have read its absence as a deletion.
	let keep_with_force =
		options.force && options.backend.descriptor().id == MergeBackendId::GumtreePcsNway;
	withhold_isolated_definitions(
		&input,
		&plan,
		keep_with_force,
		out_dir,
		&mut outputs,
		&mut review,
		&mut report,
	)?;
	publish_review(&mut review, progress);
	let UnitOutputs {
		generated_paths,
		mut counted_generated_paths,
		mut provenance_localisation_by_script,
		pending_copy_through,
	} = outputs;
	// Cross-file dedup must observe the same files that the game loader will:
	// pending one-writer paths are real mod outputs, not vanilla fallbacks.
	let prune_result = build_surviving_output_manifest(
		&input,
		out_dir,
		&pending_copy_through,
		generated_paths,
		profile,
		&mut report,
	)?;
	review.mark_output_pruned(&prune_result.pruned_paths)?;
	publish_review(&mut review, progress);
	record_source_repairs(&input, &plan, out_dir, &mut review, &mut report)?;
	publish_review(&mut review, progress);
	let committed_module_replacements = reconcile_surviving_output_facts(
		&plan,
		&prune_result,
		&mut counted_generated_paths,
		&mut provenance_localisation_by_script,
		&mut report,
	);
	report.provenance_mod_names = report
		.definition_provenance
		.values()
		.flat_map(BTreeMap::values)
		.flatten()
		.filter_map(|mod_id| {
			mod_display_names
				.get(mod_id)
				.map(|name| (mod_id.clone(), name.clone()))
		})
		.collect();
	let mut generated_paths = prune_result.surviving_generated_paths;
	if options.provenance
		&& let Some(localisation_path) = write_surviving_provenance_localisation(
			out_dir,
			&provenance_localisation_by_script,
			&generated_paths,
		)? {
		record_counted_generated_output(
			&localisation_path,
			&mut generated_paths,
			&mut counted_generated_paths,
			&mut report,
		);
	}
	if let Some(localisation_path) =
		write_combined_text_localisation(&input, out_dir, &generated_paths)?
	{
		record_counted_generated_output(
			&localisation_path,
			&mut generated_paths,
			&mut counted_generated_paths,
			&mut report,
		);
	}
	let mod_diff_cache_stats = crate::merge::address_patch::cache::mod_diff_cache_stats();
	let dag_base_cache_stats = crate::merge::address_patch::cache::dag_base_cache_stats();
	eprintln!(
		"[merge] materialize: kernels {}",
		KernelTimes::now().summary_since(&kernel_started)
	);
	crate::merge::timing::record_stage("materialize", materialize_started);
	eprintln!(
		"[merge] materialize: done elapsed_ms={} generated={} copied={} overlay={} definition_modules={} definition_modules_generated={} definition_modules_blocked={} definition_module_elapsed_ms={} base_passthrough_skipped={} noop_skipped={} cross_file_noop_skipped={} per_entry_noop_skipped={} mod_diff_cache_hits={} mod_diff_cache_misses={} dag_base_cache_hits={} dag_base_cache_misses={}",
		materialize_started.elapsed().as_millis(),
		report.generated_file_count,
		report.copied_file_count,
		report.overlay_file_count,
		report.definition_module_count,
		report.definition_module_generated_count,
		report.definition_module_blocked_count,
		report.definition_module_elapsed_ms,
		report.base_passthrough_skipped_file_count,
		report.noop_skipped_file_count,
		report.cross_file_noop_skipped_file_count,
		report.per_entry_noop_skipped_count,
		mod_diff_cache_stats.hits,
		mod_diff_cache_stats.misses,
		dag_base_cache_stats.hits,
		dag_base_cache_stats.misses
	);

	// Namespace conflict warnings (skipped for large inputs to avoid
	// excessive parsing; will be done incrementally by the LSP).
	// TODO: re-enable once parse_script_file uses iterative instead of
	// recursive parsing for deeply nested files.
	/*
	let grouped = group_by_family(&input.file_inventory, profile);
	for (family_id, paths_by_file) in &grouped {
		let descriptor = profile.descriptor_for_root_family(family_id);
		let merge_key_source = descriptor.and_then(|d| d.merge_key_source);
		if let (Some(_descriptor), Some(merge_key_source)) = (descriptor, merge_key_source) {
			let index =
				build_family_key_index(family_id, merge_key_source, paths_by_file, profile);
			let conflicts = detect_key_conflicts(&index);
			for conflict in &conflicts {
				let mod_ids: Vec<_> = conflict
					.contributors
					.iter()
					.filter(|c| !c.is_base_game)
					.map(|c| format!("{}({})", c.mod_id, c.file_path))
					.collect();
				report.warnings.push(format!(
					"namespace conflict: key '{}' in family '{}' defined by multiple mods: {}",
					conflict.key,
					conflict.family_id,
					mod_ids.join(", "),
				));
			}

		}
	}
	*/

	report.translation_adoptions = translation.report_adoptions();
	report.status = if report.deferred_unit_count() > 0 {
		MergeReportStatus::PartialSuccess
	} else {
		MergeReportStatus::Ready
	};

	write_generated_descriptor(
		&descriptor_root,
		request.source_path(),
		&plan.playset_name,
		&committed_module_replacements,
		&out_dir.join(MERGED_MOD_DESCRIPTOR_PATH),
	)?;
	stage("write_merge_metadata", || {
		write_metadata_only(out_dir, &plan, &report)
	})?;
	let review = stage("finish_review", || {
		finish_recorded_review(review, &mod_display_names, &report, playset, progress)
	})?;
	// The frozen input holds every parsed source document.
	crate::platform::memory::release_in_background(input);
	Ok(MaterializedMerge { report, review })
}

/// Output facts that units accumulate for the manifest built after the loop.
#[derive(Default)]
struct UnitOutputs {
	generated_paths: BTreeSet<GamePathBuf>,
	counted_generated_paths: BTreeSet<GamePathBuf>,
	provenance_localisation_by_script: BTreeMap<GamePathBuf, BTreeMap<String, String>>,
	pending_copy_through: Vec<MergePlanEntry>,
}

/// Records, on each unit and in the report, the source repairs behind the
/// parsed files the unit's analysis read. A copied unit installs its source
/// bytes unchanged, so no repair stands behind its output.
fn record_source_repairs(
	input: &ResolvedInput,
	plan: &MergePlanResult,
	out_dir: &Path,
	review: &mut UnitOutcomeLedger,
	report: &mut MergeReport,
) -> Result<(), MergeError> {
	for entry in &plan.paths {
		let unit = review.outcome(entry)?;
		let unit_id = unit.id.clone();
		let disposition = unit.disposition;
		let issues = unit_parse_issues(input, entry, disposition)
			.into_iter()
			.filter(|(_, issue)| issue.repair.is_some())
			.collect::<Vec<_>>();
		if issues.is_empty() {
			continue;
		}
		// A copied file is written with its repairs when its encoding can
		// carry them back exactly; otherwise its bytes are copied unchanged.
		if disposition == MergeDisposition::Copy && !copy_was_repaired(input, entry, out_dir)? {
			let warning = format!(
				"{} is copied unchanged: its repairs cannot be written back in its encoding",
				entry.output_path()
			);
			report.warnings.push(warning.clone());
			review.add_notes(entry, [warning])?;
			continue;
		}
		let mut notes = Vec::new();
		for (_, issue) in issues {
			let Some(repair) = issue.repair else {
				continue;
			};
			notes.push(format!(
				"source repair in {}: {}:{}:{}: {}; the source file is unchanged",
				issue.mod_id,
				issue.path,
				issue.line,
				issue.column,
				repair.description()
			));
			report.source_repairs.push(MergeReportSourceRepair {
				unit: unit_id.clone(),
				mod_id: issue.mod_id,
				path: issue.path,
				line: issue.line,
				column: issue.column,
				repair,
			});
		}
		if !notes.is_empty() {
			review.add_notes(entry, notes)?;
		}
	}
	Ok(())
}

fn withhold_incomplete_transformations(
	adaptations: &crate::merge::transform::TransformPlan,
	plan: &MergePlanResult,
	out_dir: &Path,
	input: &ResolvedInput,
	outputs: &mut UnitOutputs,
	review: &mut UnitOutcomeLedger,
	report: &mut MergeReport,
) -> Result<(), MergeError> {
	report.warnings.extend(adaptations.unplaced_findings(plan));
	for group in adaptations.output_groups(plan) {
		withhold_incomplete_transform_group(&group, plan, out_dir, input, outputs, review, report)?;
	}
	Ok(())
}

fn withhold_incomplete_transform_group(
	group: &crate::merge::transform::TransformOutputGroup<'_>,
	plan: &MergePlanResult,
	out_dir: &Path,
	input: &ResolvedInput,
	outputs: &mut UnitOutputs,
	review: &mut UnitOutcomeLedger,
	report: &mut MergeReport,
) -> Result<(), MergeError> {
	let related = group
		.entries
		.iter()
		.map(|index| &plan.paths[*index])
		.collect::<Vec<_>>();
	let mut blocked = related
		.iter()
		.map(|entry| review.outcome(entry))
		.collect::<Result<Vec<_>, _>>()?
		.into_iter()
		.filter(|unit| {
			!matches!(
				unit.disposition,
				MergeDisposition::Safe | MergeDisposition::Copy
			)
		})
		.map(|unit| unit.path.to_string())
		.collect::<Vec<_>>();
	if blocked.is_empty() && !related.is_empty() {
		let mut emitted = crate::merge::transform::EmittedOutput::default();
		for entry in &related {
			let unit = review.outcome(entry)?;
			if unit.output_paths.is_empty() {
				// An omitted output leaves the original loader winners active.
				for path in entry.target.input_paths() {
					if let Some(winner) = input
						.file_inventory
						.get(path)
						.and_then(|items| items.last())
					{
						let bytes = fs::read(winner.absolute_path()).map_err(|_| {
							MergeError::Validation {
								subject: Some(MergeErrorSubject::Game(path.clone())),
								message: "cannot read original transformation fallback".into(),
							}
						})?;
						// Problems in a source fallback belong to that source.
						emitted.push(path, &bytes);
					}
				}
				continue;
			}
			for path in &unit.output_paths {
				if outputs
					.pending_copy_through
					.iter()
					.any(|pending| pending.output_path() == path)
				{
					if let Some(winner) = input
						.file_inventory
						.get(path)
						.and_then(|items| items.last())
					{
						// A pending copy writes the frozen overlay when one exists.
						let bytes = match input.script_cache.overlay_bytes(&winner.mod_id, path) {
							Some(bytes) => bytes.to_vec(),
							None => fs::read(winner.absolute_path())?,
						};
						emitted.push(path, &bytes);
					}
				} else {
					let bytes = fs::read(path.to_path(out_dir))?;
					blocked.extend(emitted.push(path, &bytes));
				}
			}
		}
		blocked.extend(group.validate_emitted(&emitted));
	}
	if blocked.is_empty() {
		return Ok(());
	}
	let reason = format!(
		"transformation withheld because related units require review: {}",
		blocked.join(", ")
	);
	for entry in related {
		withhold_unit_output(entry, &reason, out_dir, outputs, review, report)?;
	}
	report.warnings.push(reason);
	Ok(())
}

/// Takes back everything a resolved unit wrote or queued and leaves it for
/// review with `reason`; a unit that was safe is counted as deferred.
fn withhold_unit_output(
	entry: &MergePlanEntry,
	reason: &str,
	out_dir: &Path,
	outputs: &mut UnitOutputs,
	review: &mut UnitOutcomeLedger,
	report: &mut MergeReport,
) -> Result<(), MergeError> {
	let unit = review.outcome(entry)?;
	let was_safe = matches!(
		unit.disposition,
		MergeDisposition::Safe | MergeDisposition::Copy
	);
	let written = !unit.output_paths.is_empty();
	discard_module_output(entry, out_dir, &mut outputs.generated_paths)?;
	for path in entry.target.output_paths() {
		outputs.counted_generated_paths.remove(path);
		outputs.provenance_localisation_by_script.remove(path);
	}
	let queued = outputs.pending_copy_through.len();
	outputs
		.pending_copy_through
		.retain(|pending| pending.output_path() != entry.output_path());
	report.copied_file_count -= queued - outputs.pending_copy_through.len();
	if written && entry.strategy == MergePlanStrategy::LastWriterOverlay {
		report.overlay_file_count = report.overlay_file_count.saturating_sub(1);
	}
	if was_safe {
		record_deferred_unit(report, DeferredUnitReason::NeedsUserChoice);
		if matches!(entry.target, MergePlanTarget::Module { .. }) {
			report.definition_module_blocked_count += 1;
		}
		report
			.conflict_resolutions
			.push(input_conflict_skipped_resolution(
				entry,
				reason,
				DeferredUnitReason::NeedsUserChoice,
				Vec::new(),
			));
	}
	review.withhold_dependency(entry, reason)
}

/// Each definition a unit read that was left out of its file because its
/// syntax error has no trustworthy repair. The merge read it as the mod's
/// parent has it, so that mod's version is missing from the result: a unit
/// that read one is held for review, unless `--force` accepts the result. A
/// copied unit installs the file's bytes unchanged and only gets the notes.
fn withhold_isolated_definitions(
	input: &ResolvedInput,
	plan: &MergePlanResult,
	keep_with_force: bool,
	out_dir: &Path,
	outputs: &mut UnitOutputs,
	review: &mut UnitOutcomeLedger,
	report: &mut MergeReport,
) -> Result<(), MergeError> {
	for entry in &plan.paths {
		let unit = review.outcome(entry)?;
		let disposition = unit.disposition;
		let unit_id = unit.id.clone();
		let mut notes = Vec::new();
		for (contributor, issue) in unit_parse_issues(input, entry, disposition) {
			let Some(isolation) = &issue.isolation else {
				continue;
			};
			let mod_id = contributor.mod_id.as_str();
			let proposals = isolation
				.proposals
				.iter()
				.map(|proposal| proposal.description())
				.collect::<Vec<_>>();
			// The likeliest repair, ready to review into foch.toml.
			let entry = isolation.proposals.first().and_then(|proposal| {
				let bytes =
					fs::read(contributor.relative_path.to_path(&contributor.root_path)).ok()?;
				crate::project::proposed_repair_entry(mod_id, &issue.path, &bytes, *proposal)
			});
			let what = match isolation.dropped {
				Some(lines) => format!(
					"lines {}-{} of definition `{}` in {}: {} have a syntax error with no trustworthy repair, so {}'s version of the definition is read without them",
					lines.first, lines.last, isolation.definition, mod_id, issue.path, mod_id
				),
				None => format!(
					"definition `{}` in {}: {}:{}-{} has a syntax error with no trustworthy repair, so {}'s version of it is not in the result",
					isolation.definition,
					mod_id,
					issue.path,
					issue.line,
					isolation.end_line,
					mod_id
				),
			};
			notes.push(format!(
				"{what}{}{}",
				if proposals.is_empty() {
					String::new()
				} else {
					format!("; repairs that could be meant: {}", proposals.join(", "))
				},
				entry.map_or_else(String::new, |entry| format!(
					"; to apply the first after review, add to foch.toml:\n{}",
					crate::project::render_repairs_toml(&[entry])
				))
			));
			report
				.isolated_definitions
				.push(MergeReportIsolatedDefinition {
					unit: unit_id.clone(),
					mod_id: mod_id.to_owned(),
					path: issue.path.clone(),
					line: issue.line,
					column: issue.column,
					isolation: isolation.clone(),
				});
		}
		if notes.is_empty() {
			continue;
		}
		let held = matches!(disposition, MergeDisposition::Safe) && !keep_with_force;
		if held {
			let reason = format!(
				"{} definition(s) could not be read with confidence; review them, or merge with --force to keep each without its unreadable part, or as the mod's parent has it",
				notes.len()
			);
			withhold_unit_output(entry, &reason, out_dir, outputs, review, report)?;
		} else if matches!(disposition, MergeDisposition::Safe) {
			let warning = format!(
				"--force kept {} with {} definition(s) that could not be read with confidence",
				entry.output_path(),
				notes.len()
			);
			report.warnings.push(warning.clone());
			notes.push(warning);
		}
		review.add_notes(entry, notes)?;
	}
	Ok(())
}

/// Whether a copied unit's output differs from its winner's file, which
/// it does only when the copy was written with its repairs.
fn copy_was_repaired(
	input: &ResolvedInput,
	entry: &MergePlanEntry,
	out_dir: &Path,
) -> Result<bool, MergeError> {
	let output = entry.output_path().to_path(out_dir);
	let Ok(written) = fs::read(&output) else {
		return Ok(false);
	};
	Ok(fs::read(io::winner_source_path(input, entry)?)? != written)
}

/// The parse issues of the files a unit read, with the mod that each file
/// belongs to. A copied unit reads nothing; its issues are those the mod's
/// analyzed snapshot recorded.
fn unit_parse_issues<'a>(
	input: &'a ResolvedInput,
	entry: &'a MergePlanEntry,
	disposition: MergeDisposition,
) -> Vec<(&'a ResolvedInputContributor, crate::model::ParseIssue)> {
	let input_paths: Vec<&GamePath> = match &entry.target {
		MergePlanTarget::File { path } => vec![path],
		MergePlanTarget::Module { input_paths, .. } => {
			input_paths.iter().map(GamePathBuf::as_game_path).collect()
		}
	};
	let mut issues = Vec::new();
	for path in input_paths {
		for contributor in input.file_inventory.get(path).into_iter().flatten() {
			if contributor.is_synthetic_base {
				continue;
			}
			if disposition == MergeDisposition::Copy {
				for issue in input.snapshot_parse_issues(&contributor.mod_id, path) {
					issues.push((contributor, issue.clone()));
				}
				continue;
			}
			// Only a parsed script has issues; anything else fails to load
			// here and is reported by the unit itself.
			let parsed = input.script_cache.load(contributor).ok();
			for issue in parsed.iter().flat_map(|parsed| &parsed.parse_issues) {
				issues.push((contributor, issue.clone()));
			}
		}
	}
	issues
}

/// What applying a unit's analysis reads. Applying writes the output tree and
/// the report, so it runs on one thread, in plan order.
#[derive(Clone, Copy)]
struct ApplyEnv<'a> {
	input: &'a ResolvedInput,
	out_dir: &'a Path,
	prior_out_dir: Option<&'a Path>,
	options: &'a MergeMaterializeOptions,
	profile: &'a Eu4,
	transforms: &'a crate::merge::transform::TransformPlan,
}

fn apply_unit(
	env: &ApplyEnv<'_>,
	report: &mut MergeReport,
	review: &mut UnitOutcomeLedger,
	outputs: &mut UnitOutputs,
	entry: &MergePlanEntry,
	analysis: UnitAnalysis,
) -> Result<(), MergeError> {
	let ApplyEnv {
		input,
		out_dir,
		options,
		..
	} = *env;
	match entry.strategy {
		MergePlanStrategy::CopyThrough => {
			let adapted = input.script_cache.has_overlay_for_path(entry.output_path());
			let omitted = (!adapted
				&& should_skip_base_passthrough(
					input
						.file_inventory
						.get(entry.output_path())
						.map(Vec::as_slice),
					options.include_base,
				)) || options
				.retained_paths
				.as_ref()
				.is_some_and(|paths| !paths.contains(entry.output_path()));
			materialize_copy_through(
				input,
				entry,
				out_dir,
				options.include_base,
				report,
				options.retained_paths.as_ref(),
				&mut outputs.pending_copy_through,
			)?;
			review.resolve(
				entry,
				MergeDisposition::Copy,
				if omitted {
					"copy-through output omitted"
				} else {
					"copied unchanged from the selected contributor"
				},
				(!omitted).then(|| entry.output_path().to_owned()),
				[],
			)?;
		}
		MergePlanStrategy::LastWriterOverlay => {
			copy_winner_file(input, entry, out_dir)?;
			report.overlay_file_count += 1;
			review.resolve(
				entry,
				MergeDisposition::Copy,
				"copied the highest-precedence contributor",
				Some(entry.output_path().to_owned()),
				[],
			)?;
		}
		MergePlanStrategy::LocalisationMerge => {
			let UnitAnalysis::Localisation(outcome) = analysis else {
				return Err(analysis_mismatch(entry));
			};
			apply_localisation_unit(env, report, review, outputs, entry, outcome)?;
		}
		MergePlanStrategy::StructuralMerge => {
			apply_structural_unit(env, report, review, outputs, entry, analysis)?;
		}
		MergePlanStrategy::ManualConflict => {
			let reason = if entry.notes.is_empty() {
				"input is not supported by a safe merge strategy".to_string()
			} else {
				entry.notes.join("; ")
			};
			let force_note = if options.force {
				"; --force applies only to genuine conflicts"
			} else {
				""
			};
			if matches!(&entry.target, MergePlanTarget::Module { .. }) {
				discard_module_output(entry, out_dir, &mut outputs.generated_paths)?;
				report.warnings.push(format!(
					"{} for {}; deferred complete module output{}",
					reason,
					entry.output_path(),
					force_note
				));
			} else {
				report.warnings.push(format!(
					"{} for {}; unsupported input deferred, skipping output{}",
					reason,
					entry.output_path(),
					force_note
				));
			}
			review.resolve(entry, MergeDisposition::UnsupportedInput, reason, None, [])?;
		}
		MergePlanStrategy::Generated => {
			let path = entry.output_path();
			let bytes =
				env.transforms
					.generated_bytes(path)
					.ok_or_else(|| MergeError::Validation {
						subject: Some(MergeErrorSubject::Game(path.to_owned())),
						message: "generated output has no frozen transformation payload".into(),
					})?;
			let omitted = options
				.retained_paths
				.as_ref()
				.is_some_and(|paths| !paths.contains(path));
			if !omitted {
				let target = path.to_path(out_dir);
				if let Some(parent) = target.parent() {
					fs::create_dir_all(parent)?;
				}
				fs::write(&target, bytes)?;
				record_counted_generated_output(
					path,
					&mut outputs.generated_paths,
					&mut outputs.counted_generated_paths,
					report,
				);
			}
			review.resolve(
				entry,
				MergeDisposition::Safe,
				if omitted {
					"generated output omitted"
				} else {
					"generated by a reviewed transformation"
				},
				(!omitted).then(|| path.to_owned()),
				[],
			)?;
		}
	}
	Ok(())
}

/// Analysis and applying dispatch on the same planned strategy, so a mismatch
/// is an internal invariant failure rather than a property of the input.
fn analysis_mismatch(entry: &MergePlanEntry) -> MergeError {
	MergeError::Validation {
		subject: Some(MergeErrorSubject::Game(entry.output_path().to_owned())),
		message: format!(
			"internal error: the unit analysis does not match its planned {} strategy",
			merge_plan_strategy_name(entry.strategy)
		),
	}
}

fn apply_localisation_unit(
	env: &ApplyEnv<'_>,
	report: &mut MergeReport,
	review: &mut UnitOutcomeLedger,
	outputs: &mut UnitOutputs,
	entry: &MergePlanEntry,
	outcome: Option<Result<LocalisationMergeOutcome, String>>,
) -> Result<(), MergeError> {
	let ApplyEnv { input, out_dir, .. } = *env;
	let summary = match outcome {
		Some(Ok(LocalisationMergeOutcome::Merged(bytes))) => {
			let target = entry.output_path().to_path(out_dir);
			if let Some(parent) = target.parent() {
				fs::create_dir_all(parent)?;
			}
			fs::write(target, bytes)?;
			record_counted_generated_output(
				entry.output_path(),
				&mut outputs.generated_paths,
				&mut outputs.counted_generated_paths,
				report,
			);
			review.resolve(
				entry,
				MergeDisposition::Safe,
				"merged localisation keys",
				Some(entry.output_path().to_owned()),
				[],
			)?;
			return Ok(());
		}
		Some(Ok(LocalisationMergeOutcome::LanguageMismatch { warning })) => {
			report.warnings.push(warning);
			"localisation languages differed; copied the highest-precedence contributor"
		}
		Some(Err(err)) => {
			report.warnings.push(format!(
				"localisation merge overlay for {}: {err}",
				entry.output_path()
			));
			"localisation merge failed safely; copied the highest-precedence contributor"
		}
		None => "localisation contributors unavailable; copied the highest-precedence contributor",
	};
	copy_winner_file(input, entry, out_dir)?;
	report.overlay_file_count += 1;
	review.resolve(
		entry,
		MergeDisposition::Copy,
		summary,
		Some(entry.output_path().to_owned()),
		[],
	)
}

fn apply_structural_unit(
	env: &ApplyEnv<'_>,
	report: &mut MergeReport,
	review: &mut UnitOutcomeLedger,
	outputs: &mut UnitOutputs,
	entry: &MergePlanEntry,
	analysis: UnitAnalysis,
) -> Result<(), MergeError> {
	let ApplyEnv {
		input,
		options,
		profile,
		..
	} = *env;
	if options.backend.profile().validate_semantic_units {
		let contributors = input
			.file_inventory
			.get(entry.output_path())
			.map(Vec::as_slice);
		let descriptor = profile.classify_content_family(entry.output_path());
		let vanilla_base_mode = effective_vanilla_base_mode(
			descriptor,
			contributors,
			VanillaBaseMode::from_include_game_base(options.include_game_base),
			input
				.verified_absent_base_paths
				.contains(entry.output_path()),
		);
		validate_structured_merge_entry(entry, contributors, vanilla_base_mode, profile)?;
	}
	match analysis {
		UnitAnalysis::Module(module) => {
			apply_module_unit(env, report, review, outputs, entry, module)
		}
		UnitAnalysis::File(file) => apply_file_unit(env, report, review, outputs, entry, file),
		UnitAnalysis::Nothing | UnitAnalysis::Localisation(_) => Err(analysis_mismatch(entry)),
	}
}

fn apply_module_unit(
	env: &ApplyEnv<'_>,
	report: &mut MergeReport,
	review: &mut UnitOutcomeLedger,
	outputs: &mut UnitOutputs,
	entry: &MergePlanEntry,
	module: ModuleAnalysis,
) -> Result<(), MergeError> {
	let module_started = Instant::now();
	report.warnings.extend(module.warnings.iter().cloned());
	let deferred_before = report.deferred_unit_count();
	let outcome = materialize_cross_file_module(CrossFileModuleMaterializeContext {
		input: env.input,
		entry,
		analyses: module.namespaces,
		out_dir: env.out_dir,
		prior_out_dir: env.prior_out_dir,
		options: env.options,
		report,
		generated_paths: &mut outputs.generated_paths,
		counted_generated_paths: &mut outputs.counted_generated_paths,
		provenance_localisation_by_script: &mut outputs.provenance_localisation_by_script,
	})?;
	// A unit writes one file per contributing directory, and a directory that
	// merges to a no-op against vanilla writes none, so the review records what
	// was written rather than what was planned.
	let written: Vec<GamePathBuf> = entry
		.target
		.output_paths()
		.into_iter()
		.filter(|path| outputs.generated_paths.contains(*path))
		.map(ToOwned::to_owned)
		.collect();
	let wrote_nothing: bool = written.is_empty();
	review.resolve_written(entry, outcome.disposition, outcome.summary, written, [])?;
	if let Some((file, views)) = outcome.conflicts {
		review.attach_conflicts(entry, file, views)?;
	}
	// Analysis and applying may run on different threads, so the unit's time is
	// the sum of both rather than one wall-clock span.
	let unit_elapsed: Duration = module.elapsed + module_started.elapsed();
	report.definition_module_elapsed_ms = report
		.definition_module_elapsed_ms
		.saturating_add(unit_elapsed.as_millis() as u64);
	if wrote_nothing && report.deferred_unit_count() > deferred_before {
		report.definition_module_blocked_count += 1;
	}
	Ok(())
}

fn apply_file_unit(
	env: &ApplyEnv<'_>,
	report: &mut MergeReport,
	review: &mut UnitOutcomeLedger,
	outputs: &mut UnitOutputs,
	entry: &MergePlanEntry,
	analysis: FileAnalysis,
) -> Result<(), MergeError> {
	let ApplyEnv {
		out_dir,
		prior_out_dir,
		options,
		..
	} = *env;
	let result = match analysis {
		FileAnalysis::Merged(result) => result,
		FileAnalysis::NoMergeNeeded => {
			return copy_file_unit_winner(
				env,
				report,
				review,
				outputs,
				entry,
				"structural merge was unnecessary; copied the sole mod contributor",
			);
		}
		FileAnalysis::NoVerifiedBase => {
			// No observed vanilla base and the family does not permit a
			// known-empty semantic ancestor; fall back to last-writer copy.
			return copy_file_unit_winner(
				env,
				report,
				review,
				outputs,
				entry,
				"no verified semantic base; copied the highest-precedence contributor",
			);
		}
	};
	let (mut conflict, deferred_reason, disposition, summary, allow_force) = match *result {
		Ok(Ok(mut merge_output)) => {
			report
				.stale_vanilla_targets
				.append(&mut merge_output.stale_vanilla_targets);
			apply_dep_misuse_remove_counts(
				&mut report.dep_misuse,
				std::mem::take(&mut merge_output.dep_remove_counts),
			);
			let materialization = write_structural_merge_output(
				entry.output_path(),
				&mut merge_output,
				out_dir,
				prior_out_dir,
				&options.resolution_map,
				&options.frozen_external_files,
				report,
			)?;
			if materialization.uses_rendered_output() {
				report.per_entry_noop_skipped_count += merge_output.per_entry_noop_skipped_count;
			}
			if materialization.commits_output() && materialization.uses_rendered_output() {
				let entries = std::mem::take(&mut merge_output.provenance_localisation);
				if !entries.is_empty() {
					outputs
						.provenance_localisation_by_script
						.insert(entry.output_path().to_owned(), entries);
				}
			}
			if materialization.counts_as_generated() {
				record_counted_generated_output(
					entry.output_path(),
					&mut outputs.generated_paths,
					&mut outputs.counted_generated_paths,
					report,
				);
				if options.provenance && materialization.uses_rendered_output() {
					let trace = std::mem::take(&mut merge_output.merge_trace);
					if !trace.is_empty() {
						report
							.merge_trace
							.insert(entry.output_path().to_owned(), trace);
					}
					let prov = std::mem::take(&mut merge_output.definition_provenance);
					if !prov.is_empty() {
						report
							.definition_provenance
							.insert(entry.output_path().to_owned(), prov);
					}
				}
			} else if materialization.counts_as_noop_skipped() {
				report.noop_skipped_file_count += 1;
			}
			return review.resolve(
				entry,
				MergeDisposition::Safe,
				"structural merge completed safely",
				materialization
					.commits_output()
					.then(|| entry.output_path().to_owned()),
				[],
			);
		}
		Ok(Err(StructuralMergeFailure::Unresolved(conflict))) => {
			let explicitly_deferred = conflict.explicitly_deferred;
			// The review shows which conflicts, as it does for definition modules.
			let reason = conflict.reason.clone();
			(
				conflict,
				DeferredUnitReason::NeedsUserChoice,
				if explicitly_deferred {
					MergeDisposition::Deferred
				} else {
					MergeDisposition::NeedsUserChoice
				},
				reason,
				!explicitly_deferred,
			)
		}
		Ok(Err(StructuralMergeFailure::Merge(err))) => {
			// The review shows the cause before commit, as definition modules do.
			let reason = format!("structural merge failed: {err}");
			(
				StructuralConflictReport::without_details(reason.clone()),
				DeferredUnitReason::EngineFailure,
				MergeDisposition::EngineFailure,
				reason,
				true,
			)
		}
		Err(_) => (
			StructuralConflictReport::without_details("structural merge panicked".to_string()),
			DeferredUnitReason::EngineFailure,
			MergeDisposition::EngineFailure,
			"structural backend panicked".to_string(),
			true,
		),
	};
	let placeholder_written: bool = deferred_reason == DeferredUnitReason::NeedsUserChoice
		&& options.force
		&& allow_force
		&& is_text_placeholder_path(entry.output_path());
	let conflict_views = std::mem::take(&mut conflict.conflict_views);
	resolve_structural_merge_failure(StructuralMergeFailureCtx {
		entry,
		out_dir,
		conflict,
		deferred_reason,
		options,
		report,
		generated_paths: &mut outputs.generated_paths,
		counted_generated_paths: &mut outputs.counted_generated_paths,
		allow_force,
	})?;
	review.resolve(
		entry,
		disposition,
		&summary,
		placeholder_written.then(|| entry.output_path().to_owned()),
		[],
	)?;
	review.attach_conflicts(entry, entry.output_path().to_owned(), conflict_views)
}

fn copy_file_unit_winner(
	env: &ApplyEnv<'_>,
	report: &mut MergeReport,
	review: &mut UnitOutcomeLedger,
	outputs: &mut UnitOutputs,
	entry: &MergePlanEntry,
	summary: &str,
) -> Result<(), MergeError> {
	copy_winner_file(env.input, entry, env.out_dir)?;
	record_counted_generated_output(
		entry.output_path(),
		&mut outputs.generated_paths,
		&mut outputs.counted_generated_paths,
		report,
	);
	review.resolve(
		entry,
		MergeDisposition::Copy,
		summary,
		Some(entry.output_path().to_owned()),
		[],
	)
}

/// Share of physical memory, in percent, that merging may occupy: what the
/// process already holds when units start, plus the units running at once.
const MERGE_MEMORY_SHARE_PERCENT: u64 = 60;

/// The memory budget for units running at once: the merge's share of physical
/// memory, less what the process holds when units start (mostly the loaded
/// inputs). An unknown machine size leaves the worker count as the only bound.
fn derived_memory_budget() -> u64 {
	let Some(physical) = crate::platform::memory::physical_memory_bytes() else {
		return u64::MAX;
	};
	let resident: u64 = crate::platform::memory::resident_bytes().unwrap_or(0);
	(physical / 100 * MERGE_MEMORY_SHARE_PERCENT).saturating_sub(resident)
}

/// The text of every combined key the written scripts name, in each
/// language, read from the playset's localisation as the game loads it.
fn write_combined_text_localisation(
	input: &ResolvedInput,
	out_dir: &Path,
	generated_paths: &BTreeSet<GamePathBuf>,
) -> Result<Option<GamePathBuf>, MergeError> {
	let mut keys = BTreeSet::new();
	for path in generated_paths {
		if !path.as_str().ends_with(".txt") {
			continue;
		}
		let Ok(bytes) = fs::read(path.to_path(out_dir)) else {
			continue;
		};
		keys.extend(crate::merge::combined_text::keys_in(
			&String::from_utf8_lossy(&bytes),
		));
	}
	if keys.is_empty() {
		return Ok(None);
	}
	let mut files = Vec::new();
	for (path, contributors) in &input.file_inventory {
		if !(path.as_str().starts_with("localisation/") && path.as_str().ends_with(".yml")) {
			continue;
		}
		for contributor in contributors {
			let bytes = match input
				.script_cache
				.overlay_bytes(&contributor.mod_id, &contributor.relative_path)
			{
				Some(bytes) => bytes.to_vec(),
				None => fs::read(contributor.absolute_path())?,
			};
			files.push((contributor.precedence, bytes));
		}
	}
	// Highest precedence first: the first definition of a key wins.
	files.sort_by_key(|(precedence, _)| std::cmp::Reverse(*precedence));
	let mut texts = crate::game::eu4::derived_localisation::EffectiveLocalisation::default();
	for (_, bytes) in &files {
		texts.add_file(bytes);
	}
	let keys = keys.into_iter().collect::<Vec<_>>();
	let bytes = crate::merge::combined_text::render_localisation(&keys, &texts);
	let digest = blake3::hash(&bytes).to_hex();
	let relative_path =
		GamePathBuf::try_from(format!("localisation/foch_text_{}.yml", &digest[..16])).map_err(
			|error| MergeError::Validation {
				subject: None,
				message: format!("combined text localisation has no game path: {error}"),
			},
		)?;
	let target = relative_path.to_path(out_dir);
	if let Some(parent) = target.parent() {
		fs::create_dir_all(parent)?;
	}
	fs::write(target, bytes)?;
	Ok(Some(relative_path))
}

fn record_counted_generated_output(
	path: &GamePath,
	generated_paths: &mut BTreeSet<GamePathBuf>,
	counted_generated_paths: &mut BTreeSet<GamePathBuf>,
	report: &mut MergeReport,
) {
	generated_paths.insert(path.to_owned());
	if counted_generated_paths.insert(path.to_owned()) {
		report.generated_file_count += 1;
	}
}

fn reconcile_surviving_output_facts(
	plan: &MergePlanResult,
	prune_result: &CrossFilePruneResult,
	counted_generated_paths: &mut BTreeSet<GamePathBuf>,
	provenance_localisation_by_script: &mut BTreeMap<GamePathBuf, BTreeMap<String, String>>,
	report: &mut MergeReport,
) -> BTreeSet<GamePathBuf> {
	let surviving_paths = &prune_result.surviving_generated_paths;
	debug_assert!(
		prune_result
			.pruned_paths
			.iter()
			.all(|pruned| !surviving_paths.contains(pruned))
	);

	counted_generated_paths.retain(|path| surviving_paths.contains(path));
	report.generated_file_count = counted_generated_paths.len();
	report.cross_file_noop_skipped_file_count = prune_result.pruned_paths.len();
	report
		.merge_trace
		.retain(|path, _| surviving_paths.contains(path));
	report
		.definition_provenance
		.retain(|path, _| surviving_paths.contains(path));
	provenance_localisation_by_script.retain(|path, _| surviving_paths.contains(path));

	let mut committed_module_replacements = BTreeSet::new();
	report.definition_module_generated_count = 0;
	for entry in &plan.paths {
		// A unit writes one file per contributing directory, and each directory
		// carries its own `replace_path`. Reading only the primary output would
		// drop the other directories' resets from the generated descriptor,
		// leaving the merged mod overlaying a namespace it merged as replaced.
		for output in entry.target.module_outputs() {
			if !surviving_paths.contains(output.output_path()) {
				continue;
			}
			report.definition_module_generated_count += 1;
			if let Some(prefix) = output.replace_prefix() {
				committed_module_replacements.insert(prefix.to_owned());
			}
		}
	}

	committed_module_replacements
}

fn descriptor_output_root(committed_out_dir: &Path) -> Result<PathBuf, MergeError> {
	if committed_out_dir.is_absolute() {
		return Ok(committed_out_dir.to_path_buf());
	}
	Ok(std::env::current_dir()?.join(committed_out_dir))
}

struct CrossFileModuleMaterializeContext<'a> {
	input: &'a ResolvedInput,
	entry: &'a MergePlanEntry,
	analyses: Vec<NamespaceAnalysis>,
	out_dir: &'a Path,
	prior_out_dir: Option<&'a Path>,
	options: &'a MergeMaterializeOptions,
	report: &'a mut MergeReport,
	generated_paths: &'a mut BTreeSet<GamePathBuf>,
	counted_generated_paths: &'a mut BTreeSet<GamePathBuf>,
	provenance_localisation_by_script: &'a mut BTreeMap<GamePathBuf, BTreeMap<String, String>>,
}

struct CrossFileModuleOutcome {
	disposition: MergeDisposition,
	summary: String,
	/// The conflicting namespace's file and its rendered candidates.
	conflicts: Option<(GamePathBuf, Vec<ConflictView>)>,
}

/// One namespace's merged bytes, staged but not yet installed.
///
/// A database unit writes every namespace or none: staging all of them before
/// committing any keeps a unit that fails in its second directory from leaving
/// the first one's file behind.
struct StagedNamespaceOutput<'a> {
	namespace: &'a MergeModuleOutput,
	stage_dir: PathBuf,
	merge_output: StructuralMergeOutput,
	materialization: StructuralOutputMaterialization,
}

/// Report state captured before a unit stages, so a withheld unit publishes no
/// facts about files it never wrote.
struct ReportStagingMarks {
	stale_vanilla_targets: usize,
	handler_resolutions: usize,
	warnings: usize,
	dep_misuse: Vec<DepMisuseFinding>,
}

impl ReportStagingMarks {
	fn capture(report: &MergeReport) -> Self {
		Self {
			stale_vanilla_targets: report.stale_vanilla_targets.len(),
			handler_resolutions: report.handler_resolutions.len(),
			warnings: report.warnings.len(),
			dep_misuse: report.dep_misuse.clone(),
		}
	}

	fn roll_back(&self, report: &mut MergeReport) {
		report
			.stale_vanilla_targets
			.truncate(self.stale_vanilla_targets);
		report
			.handler_resolutions
			.truncate(self.handler_resolutions);
		report.warnings.truncate(self.warnings);
		report.dep_misuse.clone_from(&self.dep_misuse);
	}
}

fn materialize_cross_file_module(
	context: CrossFileModuleMaterializeContext<'_>,
) -> Result<CrossFileModuleOutcome, MergeError> {
	let CrossFileModuleMaterializeContext {
		input,
		entry,
		analyses,
		out_dir,
		prior_out_dir,
		options,
		report,
		generated_paths,
		counted_generated_paths,
		provenance_localisation_by_script,
	} = context;

	let namespaces: &[MergeModuleOutput] = entry.target.module_outputs();
	if namespaces.is_empty() {
		return resolve_cross_file_module_failure(
			entry,
			out_dir,
			options,
			report,
			generated_paths,
			DeferredUnitReason::EngineFailure,
			format!(
				"definition module {} has no output namespace",
				entry.output_path()
			),
		);
	}

	let mut staged: Vec<StagedNamespaceOutput<'_>> = Vec::new();
	let mut failure: Option<(DeferredUnitReason, String)> = None;
	let mut conflict: Option<(
		MergeDisposition,
		String,
		&GamePath,
		StructuralConflictReport,
	)> = None;
	// Staging a namespace records facts about the file it expects to write. A
	// unit that is later withheld writes none of them, so those records are
	// rolled back rather than published for a file the merged mod never gets.
	let staging_marks: ReportStagingMarks = ReportStagingMarks::capture(report);

	// Analysis ends at the first namespace that did not merge, which is also
	// where staging stops.
	for (namespace, analysis) in namespaces.iter().zip(analyses) {
		match stage_cross_file_module_namespace(
			namespace,
			analysis,
			out_dir,
			prior_out_dir,
			options,
			report,
		) {
			Ok(NamespaceStaging::Staged(output)) => staged.push(*output),
			Ok(NamespaceStaging::Conflict(disposition, summary, report_detail)) => {
				conflict = Some((disposition, summary, namespace.output_path(), report_detail));
				break;
			}
			Ok(NamespaceStaging::Failed(reason, message)) => {
				failure = Some((reason, message));
				break;
			}
			Err(error) => {
				for output in &staged {
					let _ = fs::remove_dir_all(&output.stage_dir);
				}
				return Err(error);
			}
		}
	}

	if failure.is_none() && conflict.is_none() && staged.len() != namespaces.len() {
		failure = Some((
			DeferredUnitReason::EngineFailure,
			"definition module analysis did not cover every output namespace".to_string(),
		));
	}

	// A database whose directories share one definition lookup cannot keep the
	// same name in two of them: the loader registers one over the other. When
	// the loading rules record the registration order, the later directory's
	// entry is the one every lookup returns — the merged mod behaves exactly as
	// the game would read the mods unmerged, so the unit commits and the
	// shadowing is reported for review. Without a recorded order the repeat is
	// an engine evidence gap no merge may guess away.
	if failure.is_none() && conflict.is_none() {
		match cross_namespace_repeat(entry, input, &staged) {
			CrossNamespaceRepeat::Unsupported(detail) => {
				failure = Some((DeferredUnitReason::UnsupportedInput, detail));
			}
			CrossNamespaceRepeat::Resolved(shadowed) => {
				for name in shadowed {
					report.warnings.push(format!(
						"shadowed definition: `{}` resolves to {}, the directory the game registers last; its entries in {} stay in the output but no lookup returns them",
						name.name,
						name.winner,
						name.shadowed
							.iter()
							.map(|directory| directory.as_str())
							.collect::<Vec<_>>()
							.join(", "),
					));
				}
			}
			CrossNamespaceRepeat::Composed => {}
		}
	}

	if let Some((deferred_reason, reason)) = failure {
		for output in &staged {
			let _ = fs::remove_dir_all(&output.stage_dir);
		}
		staging_marks.roll_back(report);
		return resolve_cross_file_module_failure(
			entry,
			out_dir,
			options,
			report,
			generated_paths,
			deferred_reason,
			reason,
		);
	}
	if let Some((disposition, summary, conflict_file, mut report_detail)) = conflict {
		for output in &staged {
			let _ = fs::remove_dir_all(&output.stage_dir);
		}
		staging_marks.roll_back(report);
		let conflict_views = std::mem::take(&mut report_detail.conflict_views);
		resolve_cross_file_module_conflict(
			entry,
			out_dir,
			options,
			report,
			generated_paths,
			DeferredUnitReason::NeedsUserChoice,
			report_detail,
		)?;
		return Ok(CrossFileModuleOutcome {
			disposition,
			summary,
			conflicts: Some((conflict_file.to_owned(), conflict_views)),
		});
	}

	let mut committed_any = false;
	for output in &mut staged {
		let output_path: &GamePath = output.namespace.output_path();
		if output.materialization.uses_rendered_output() {
			report.per_entry_noop_skipped_count += output.merge_output.per_entry_noop_skipped_count;
		}
		if output.materialization.commits_output() {
			if !output_path.to_path(&output.stage_dir).is_file() {
				for output in &staged {
					let _ = fs::remove_dir_all(&output.stage_dir);
				}
				staging_marks.roll_back(report);
				return resolve_cross_file_module_failure(
					entry,
					out_dir,
					options,
					report,
					generated_paths,
					DeferredUnitReason::EngineFailure,
					"definition module staging completed without an output file".to_string(),
				);
			}
			commit_staged_module_output(&output.stage_dir, out_dir, output_path)?;
			generated_paths.insert(output_path.to_owned());
			committed_any = true;
			if output.materialization.uses_rendered_output() {
				let entries = std::mem::take(&mut output.merge_output.provenance_localisation);
				if !entries.is_empty() {
					provenance_localisation_by_script.insert(output_path.to_owned(), entries);
				}
			}
			if output.materialization.counts_as_generated() {
				record_counted_generated_output(
					output_path,
					generated_paths,
					counted_generated_paths,
					report,
				);
			}
			if output.materialization.counts_as_generated()
				&& output.materialization.uses_rendered_output()
				&& options.provenance
			{
				let trace = std::mem::take(&mut output.merge_output.merge_trace);
				if !trace.is_empty() {
					report.merge_trace.insert(output_path.to_owned(), trace);
				}
				let provenance = std::mem::take(&mut output.merge_output.definition_provenance);
				if !provenance.is_empty() {
					report
						.definition_provenance
						.insert(output_path.to_owned(), provenance);
				}
			}
		} else if output.materialization.counts_as_noop_skipped()
			&& output.namespace.replace_prefix().is_none()
		{
			report.noop_skipped_file_count += 1;
		} else {
			for output in &staged {
				let _ = fs::remove_dir_all(&output.stage_dir);
			}
			staging_marks.roll_back(report);
			return resolve_cross_file_module_failure(
				entry,
				out_dir,
				options,
				report,
				generated_paths,
				DeferredUnitReason::EngineFailure,
				"definition module did not produce its required staged output".to_string(),
			);
		}
	}
	for output in &staged {
		let _ = fs::remove_dir_all(&output.stage_dir);
	}
	let _ = committed_any;
	Ok(CrossFileModuleOutcome {
		conflicts: None,
		disposition: MergeDisposition::Safe,
		summary: if namespaces.len() > 1 {
			format!(
				"merged the complete definition module safely across {} directories",
				namespaces.len()
			)
		} else {
			"merged the complete definition module safely".to_string()
		},
	})
}

enum NamespaceStaging<'a> {
	Staged(Box<StagedNamespaceOutput<'a>>),
	Conflict(MergeDisposition, String, StructuralConflictReport),
	Failed(DeferredUnitReason, String),
}

fn stage_cross_file_module_namespace<'a>(
	namespace: &'a MergeModuleOutput,
	analysis: NamespaceAnalysis,
	out_dir: &Path,
	prior_out_dir: Option<&Path>,
	options: &MergeMaterializeOptions,
	report: &mut MergeReport,
) -> Result<NamespaceStaging<'a>, MergeError> {
	let output_path: &GamePath = namespace.output_path();
	let result = match analysis {
		NamespaceAnalysis::Analyzed(result) => result,
		NamespaceAnalysis::Failed(reason, message) => {
			return Ok(NamespaceStaging::Failed(reason, message));
		}
	};
	match *result {
		Ok(Ok(mut merge_output)) => {
			report
				.stale_vanilla_targets
				.append(&mut merge_output.stale_vanilla_targets);
			apply_dep_misuse_remove_counts(
				&mut report.dep_misuse,
				std::mem::take(&mut merge_output.dep_remove_counts),
			);
			// A namespace replacement cannot skip output merely because it matches
			// vanilla: its descriptor will hide the original prefix. An overlay
			// module can safely remain absent when it is a semantic no-op.
			if namespace.replace_prefix().is_some() {
				merge_output.noop_vs_vanilla = false;
			}
			let stage_dir = prepare_module_stage_dir(out_dir, output_path)?;
			let materialization = match write_structural_merge_output(
				output_path,
				&mut merge_output,
				&stage_dir,
				prior_out_dir,
				&options.resolution_map,
				&options.frozen_external_files,
				report,
			) {
				Ok(materialization) => materialization,
				Err(error) => {
					let _ = fs::remove_dir_all(&stage_dir);
					return Err(error);
				}
			};
			Ok(NamespaceStaging::Staged(Box::new(StagedNamespaceOutput {
				namespace,
				stage_dir,
				merge_output,
				materialization,
			})))
		}
		Ok(Err(StructuralMergeFailure::Unresolved(conflict))) => {
			let disposition = if conflict.explicitly_deferred {
				MergeDisposition::Deferred
			} else {
				MergeDisposition::NeedsUserChoice
			};
			let summary = if conflict.explicitly_deferred {
				"definition module explicitly deferred by resolution".to_string()
			} else {
				conflict.reason.clone()
			};
			Ok(NamespaceStaging::Conflict(disposition, summary, conflict))
		}
		Ok(Err(StructuralMergeFailure::Merge(error))) => Ok(NamespaceStaging::Failed(
			DeferredUnitReason::EngineFailure,
			format!("cross-file module merge failed: {error}"),
		)),
		Err(_) => Ok(NamespaceStaging::Failed(
			DeferredUnitReason::EngineFailure,
			"cross-file module merge panicked".to_string(),
		)),
	}
}

/// Report a definition name that two of a database's directories both define
/// when nothing establishes what the game does with the repeat.
///
/// Files bound to one database share one name-to-object registry, so the same
/// name in two of its directories is the same game object. What that means for
/// output depends on how the database registers the repeat: it either composes
/// the two as different aspects of one object, or the directory read later
/// replaces the one read earlier. The extracted loading rules record neither
/// that registration behavior nor the directory read order.
///
/// The analyzed vanilla snapshot answers it per database. If vanilla itself
/// declares a name in two of the database's directories, the game composes them
/// — in the installed 1.37.5, `common/country_tags` and `common/country_colors`
/// both declare all 278 country tags (`SWE = "countries/Sweden.txt"` against
/// `SWE = { color1 = ... }`), and `common/prices` and `common/tradegoods` both
/// declare all 32 goods. Where vanilla never repeats a name — static and event
/// modifiers share none of their 375 and 3055 names — nothing shows what a
/// mod-introduced repeat would do, so it is reported instead of guessed.
/// A name the merged output defines in more than one directory of one
/// database, with the directory the engine resolves that repeat to.
struct ShadowedName {
	name: String,
	/// The directory whose entry every lookup of the name returns.
	winner: GamePathBuf,
	/// The directories whose entries the engine never returns for the name.
	shadowed: Vec<GamePathBuf>,
}

/// What the merged output does with a name two directories of one database
/// both define.
enum CrossNamespaceRepeat {
	/// Nothing repeats, or vanilla itself repeats a name across the
	/// directories, which proves the database composes them.
	Composed,
	/// The loading rules record the database's registration order, so every
	/// repeat resolves to its last-registered directory. The entries the
	/// engine never returns stay in the output, exactly as the game would
	/// read the mods unmerged, and the shadowing is reported for review.
	Resolved(Vec<ShadowedName>),
	/// A repeat whose resolution the loading rules record nothing about.
	Unsupported(String),
}

fn cross_namespace_repeat(
	entry: &MergePlanEntry,
	input: &ResolvedInput,
	staged: &[StagedNamespaceOutput<'_>],
) -> CrossNamespaceRepeat {
	if staged.len() < 2 {
		return CrossNamespaceRepeat::Composed;
	}
	let Some(database) = entry.target.module_id() else {
		return CrossNamespaceRepeat::Composed;
	};
	let database: &str = database.family_id.as_str();
	let namespaces: Vec<&GamePath> = staged
		.iter()
		.map(|output| output.namespace.namespace_prefix())
		.collect();
	// Vanilla's own arrangement comes from the base snapshot, but the collision
	// itself is read from each namespace's merged bytes: a `replace_path` reset
	// or a dependency override can hide a contributor, and a name that no longer
	// survives into the output is not a collision in it.
	let merged_keys: BTreeMap<&GamePath, BTreeSet<String>> = staged
		.iter()
		.map(|output| {
			(
				output.namespace.namespace_prefix(),
				rendered_definition_keys(&output.merge_output.rendered),
			)
		})
		.collect();
	let keys_for = |namespace: &GamePath, base_game_only: bool| {
		if base_game_only {
			declared_definition_keys(entry.target.namespace_input_paths(namespace), input, true)
		} else {
			merged_keys.get(namespace).cloned().unwrap_or_default()
		}
	};
	// Vanilla repeating a name across these directories proves the database
	// composes them, so no repeat is a conflict.
	if !repeated_definitions(&namespaces, &keys_for, true).is_empty() {
		return CrossNamespaceRepeat::Composed;
	}
	let collisions: BTreeMap<String, Vec<&GamePath>> =
		repeated_definitions(&namespaces, &keys_for, false);
	if collisions.is_empty() {
		return CrossNamespaceRepeat::Composed;
	}
	let Some(order) = input
		.game_version
		.as_deref()
		.and_then(crate::game::eu4::content::load_rules::load_rules_for_version)
		.and_then(|rules| rules.same_name_registration_order(database))
	else {
		return CrossNamespaceRepeat::Unsupported(collision_detail(database, &collisions));
	};
	let mut resolved: Vec<ShadowedName> = Vec::new();
	for (name, owners) in &collisions {
		let mut ranked: Vec<(usize, &GamePath)> = owners
			.iter()
			.filter_map(|owner| {
				order
					.iter()
					.position(|directory| directory.as_game_path() == *owner)
					.map(|position| (position, *owner))
			})
			.collect();
		// A staged directory the recorded order does not place leaves the
		// repeat as unresolvable as a database with no rule at all.
		if ranked.len() != owners.len() {
			return CrossNamespaceRepeat::Unsupported(collision_detail(database, &collisions));
		}
		ranked.sort_by_key(|(position, _)| *position);
		let (_, winner) = ranked.pop().expect("a collision has at least two owners");
		resolved.push(ShadowedName {
			name: name.clone(),
			winner: winner.to_owned(),
			shadowed: ranked
				.iter()
				.map(|(_, owner)| (*owner).to_owned())
				.collect(),
		});
	}
	CrossNamespaceRepeat::Resolved(resolved)
}

/// The names more than one of `namespaces` defines, and the namespaces
/// holding them, either as vanilla does (`base_game_only`) or as the merged
/// output would.
fn repeated_definitions<N: Copy>(
	namespaces: &[N],
	keys_for: &impl Fn(N, bool) -> BTreeSet<String>,
	base_game_only: bool,
) -> BTreeMap<String, Vec<N>> {
	let mut owners: BTreeMap<String, Vec<N>> = BTreeMap::new();
	for &namespace in namespaces {
		for definition in keys_for(namespace, base_game_only) {
			owners.entry(definition).or_default().push(namespace);
		}
	}
	owners.retain(|_, owners| owners.len() > 1);
	owners
}

/// Top-level definition names in one namespace's merged output.
fn rendered_definition_keys(rendered: &str) -> BTreeSet<String> {
	crate::game::eu4::script::parser::parse_clausewitz_statements(
		crate::game::eu4::script::parser::ScriptSyntax::Clausewitz,
		rendered,
	)
	.statements
	.iter()
	.filter_map(|statement| match statement {
		crate::game::eu4::script::parser::AstStatement::Assignment { key, .. }
			if !key.trim().is_empty() =>
		{
			Some(key.clone())
		}
		_ => None,
	})
	.collect()
}

fn collision_detail<N: std::fmt::Display>(
	database: &str,
	collisions: &BTreeMap<String, Vec<N>>,
) -> String {
	let detail: Vec<String> = collisions
		.iter()
		.map(|(definition, owners)| {
			let owners: Vec<String> = owners.iter().map(ToString::to_string).collect();
			format!("{definition} (in {})", owners.join(" and "))
		})
		.collect();
	format!(
		"database {database} defines {} in more than one directory. The analyzed base game never repeats a name across those directories, so nothing establishes whether the game composes the two or lets one directory replace the other, and the extracted loading rules record neither the registration behavior nor the directory read order",
		detail.join(", ")
	)
}

fn cross_namespace_collision_detail<N: Copy + std::fmt::Display>(
	database: &str,
	namespaces: &[N],
	keys_for: impl Fn(N, bool) -> BTreeSet<String>,
) -> Option<String> {
	// Vanilla repeating a name across these directories proves the database
	// composes them, so no repeat is a conflict.
	if !repeated_definitions(namespaces, &keys_for, true).is_empty() {
		return None;
	}
	let collisions: BTreeMap<String, Vec<N>> = repeated_definitions(namespaces, &keys_for, false);
	(!collisions.is_empty()).then(|| collision_detail(database, &collisions))
}

/// A private staging directory for one namespace's output, named by the
/// digest of the output's game-path text.
fn prepare_module_stage_dir(out_dir: &Path, output_path: &GamePath) -> Result<PathBuf, MergeError> {
	let digest = blake3::hash(output_path.as_str().as_bytes()).to_hex();
	let stage_dir = out_dir
		.join(".foch")
		.join(format!("module-stage-{}", &digest[..16]));
	if stage_dir.exists() {
		fs::remove_dir_all(&stage_dir)?;
	}
	fs::create_dir_all(&stage_dir)?;
	Ok(stage_dir)
}

fn commit_staged_module_output(
	stage_dir: &Path,
	out_dir: &Path,
	output_path: &GamePath,
) -> Result<(), MergeError> {
	let staged = output_path.to_path(stage_dir);
	if !staged.is_file() {
		return Err(MergeError::Validation {
			subject: Some(MergeErrorSubject::Game(output_path.to_owned())),
			message: "definition module staging completed without an output file".to_string(),
		});
	}
	let target = output_path.to_path(out_dir);
	if let Some(parent) = target.parent() {
		fs::create_dir_all(parent)?;
	}
	match fs::rename(&staged, &target) {
		Ok(()) => Ok(()),
		Err(first_error) if target.is_file() => {
			fs::remove_file(&target)?;
			fs::rename(&staged, &target).map_err(|second_error| {
				MergeError::Io(std::io::Error::new(
					second_error.kind(),
					format!(
						"failed to commit staged definition module after replacing {}: first rename: {first_error}; second rename: {second_error}",
						target.display()
					),
				))
			})
		}
		Err(error) => Err(MergeError::Io(error)),
	}
}

fn resolve_cross_file_module_failure(
	entry: &MergePlanEntry,
	out_dir: &Path,
	options: &MergeMaterializeOptions,
	report: &mut MergeReport,
	generated_paths: &mut BTreeSet<GamePathBuf>,
	deferred_reason: DeferredUnitReason,
	reason: String,
) -> Result<CrossFileModuleOutcome, MergeError> {
	let summary = reason.clone();
	resolve_cross_file_module_conflict(
		entry,
		out_dir,
		options,
		report,
		generated_paths,
		deferred_reason,
		StructuralConflictReport::without_details(reason),
	)?;
	Ok(CrossFileModuleOutcome {
		conflicts: None,
		disposition: match deferred_reason {
			DeferredUnitReason::NeedsUserChoice => MergeDisposition::NeedsUserChoice,
			DeferredUnitReason::UnsupportedInput => MergeDisposition::UnsupportedInput,
			DeferredUnitReason::EngineFailure => MergeDisposition::EngineFailure,
		},
		summary,
	})
}

fn resolve_cross_file_module_conflict(
	entry: &MergePlanEntry,
	out_dir: &Path,
	options: &MergeMaterializeOptions,
	report: &mut MergeReport,
	generated_paths: &mut BTreeSet<GamePathBuf>,
	deferred_reason: DeferredUnitReason,
	conflict: StructuralConflictReport,
) -> Result<(), MergeError> {
	discard_module_output(entry, out_dir, generated_paths)?;
	let explicitly_deferred = conflict.explicitly_deferred;
	let reason = conflict.reason;
	record_deferred_unit(report, deferred_reason);
	report
		.handler_resolutions
		.extend(conflict.handler_resolutions);
	let force_note = if options.force && !explicitly_deferred {
		"; --force cannot commit a malformed complete module"
	} else {
		""
	};
	report.warnings.push(format!(
		"{} for {}; skipped complete module output{}",
		reason,
		entry.output_path(),
		force_note
	));
	report
		.conflict_resolutions
		.push(input_conflict_skipped_resolution(
			entry,
			&reason,
			deferred_reason,
			conflict.leaf_conflicts,
		));
	Ok(())
}

fn discard_module_output(
	entry: &MergePlanEntry,
	out_dir: &Path,
	generated_paths: &mut BTreeSet<GamePathBuf>,
) -> Result<(), MergeError> {
	// A unit writes one file per contributing directory and commits them in
	// order, so a failure in a later directory can leave earlier ones already
	// installed. Withdrawing the unit must withdraw every file it wrote, not
	// just the primary one.
	for output_path in entry.target.output_paths() {
		generated_paths.remove(output_path);
		match fs::remove_file(output_path.to_path(out_dir)) {
			Ok(()) => {}
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
			Err(error) => return Err(MergeError::Io(error)),
		}
	}
	Ok(())
}

fn should_skip_base_passthrough(
	contributors: Option<&[ResolvedInputContributor]>,
	include_base: bool,
) -> bool {
	if include_base {
		return false;
	}
	contributors
		.and_then(|contributors| contributors.last())
		.is_some_and(|winner| winner.is_base_game && !winner.is_synthetic_base)
}

fn materialize_copy_through(
	input: &ResolvedInput,
	entry: &MergePlanEntry,
	_out_dir: &Path,
	include_base: bool,
	report: &mut MergeReport,
	retained_paths: Option<&BTreeSet<GamePathBuf>>,
	pending_copy_through: &mut Vec<MergePlanEntry>,
) -> Result<(), MergeError> {
	let contributors = input.file_inventory.get(entry.output_path());
	if !input.script_cache.has_overlay_for_path(entry.output_path())
		&& should_skip_base_passthrough(contributors.map(Vec::as_slice), include_base)
	{
		report.base_passthrough_skipped_file_count += 1;
	} else if retained_paths.is_some_and(|paths| !paths.contains(entry.output_path())) {
		return Ok(());
	} else {
		pending_copy_through.push(entry.clone());
		report.copied_file_count += 1;
	}
	Ok(())
}

fn flush_pending_copy_through(
	input: &ResolvedInput,
	out_dir: &Path,
	pending_copy_through: &[MergePlanEntry],
) -> Result<(), MergeError> {
	let started = Instant::now();
	let mut last_progress = started;
	let mut cloned = 0_usize;
	let total = pending_copy_through.len();
	eprintln!("[merge] copy_through_flush: start files={total}");
	for (index, entry) in pending_copy_through.iter().enumerate() {
		cloned += usize::from(copy_winner_file(input, entry, out_dir)?);
		let processed = index + 1;
		if processed < total
			&& (processed.is_multiple_of(5_000)
				|| last_progress.elapsed() >= Duration::from_secs(2))
		{
			let elapsed = started.elapsed().as_secs_f64().max(f64::EPSILON);
			let rate = processed as f64 / elapsed;
			let eta_seconds = (total - processed) as f64 / rate;
			eprintln!(
				"[merge] copy_through_flush: progress processed={processed} total={total} cloned={cloned} copied={} elapsed_ms={} rate_files_per_second={rate:.1} eta_seconds={eta_seconds:.1}",
				processed.saturating_sub(cloned),
				started.elapsed().as_millis(),
			);
			last_progress = Instant::now();
		}
	}
	eprintln!(
		"[merge] copy_through_flush: done elapsed_ms={} files={} cloned={} copied={}",
		started.elapsed().as_millis(),
		total,
		cloned,
		total.saturating_sub(cloned),
	);
	Ok(())
}

fn build_surviving_output_manifest(
	input: &ResolvedInput,
	out_dir: &Path,
	pending_copy_through: &[MergePlanEntry],
	generated_paths: BTreeSet<GamePathBuf>,
	profile: &Eu4,
	report: &mut MergeReport,
) -> Result<CrossFilePruneResult, MergeError> {
	flush_pending_copy_through(input, out_dir, pending_copy_through)?;
	prune_cross_file_noop_duplicates(out_dir, generated_paths, input, profile, report)
}

fn dependency_misuse_context(input: &ResolvedInput) -> CheckContext {
	CheckContext {
		playlist_path: input.playlist_path.clone(),
		playlist: input.playlist.clone(),
		mods: input.mods.clone(),
		semantic_index: input_mod_semantic_index(input),
	}
}

fn input_game_version(input: &ResolvedInput) -> Option<&str> {
	input
		.installed_base_snapshot
		.as_ref()
		.map(|installed| installed.snapshot.game_version.as_str())
}

fn input_cache_game_version(input: &ResolvedInput) -> String {
	input
		.cache_game_version
		.clone()
		.unwrap_or_else(|| format!("{} unknown", input.playlist.game.key()))
}

fn cache_game_version_with_resolution_salt(base: &str, resolution_map: &ResolutionMap) -> String {
	let Some(salt) = resolution_map_cache_salt(resolution_map) else {
		return base.to_string();
	};
	format!("{base} resolutions:{salt}")
}

/// A digest of the resolutions that can change merged output, or `None` when
/// there are none. Every entry is hashed from explicit fields, game paths as
/// their canonical text and host paths as their encoded bytes, so the salt
/// does not depend on how a type prints itself. Each section is prefixed by
/// its entry count and each field by its length, so two different maps never
/// hash the same byte stream.
fn resolution_map_cache_salt(resolution_map: &ResolutionMap) -> Option<String> {
	if resolution_map.by_file.is_empty()
		&& resolution_map.by_conflict_id.is_empty()
		&& resolution_map.mod_priority_boost.is_empty()
		&& resolution_map.pattern_rules.is_empty()
	{
		return None;
	}

	let mut hasher = blake3::Hasher::new();
	hasher.update(b"foch-resolution-cache-salt-v2\0");
	hash_salt_section(&mut hasher, b"by_file", resolution_map.by_file.len());
	for (file, decision) in &resolution_map.by_file {
		hash_salt_part(&mut hasher, file.as_str().as_bytes());
		hash_resolution_decision(&mut hasher, decision);
	}
	hash_salt_section(
		&mut hasher,
		b"by_conflict_id",
		resolution_map.by_conflict_id.len(),
	);
	for (conflict_id, decision) in &resolution_map.by_conflict_id {
		hash_salt_part(&mut hasher, conflict_id.as_bytes());
		hash_resolution_decision(&mut hasher, decision);
	}
	hash_salt_section(
		&mut hasher,
		b"mod_priority_boost",
		resolution_map.mod_priority_boost.len(),
	);
	for (mod_id, boost) in &resolution_map.mod_priority_boost {
		hash_salt_part(&mut hasher, mod_id.as_bytes());
		hash_salt_part(&mut hasher, &boost.to_le_bytes());
	}
	hash_salt_section(
		&mut hasher,
		b"pattern_rules",
		resolution_map.pattern_rules.len(),
	);
	for rule in &resolution_map.pattern_rules {
		hash_salt_part(&mut hasher, rule.dsl.as_bytes());
		hash_resolution_decision(&mut hasher, &rule.decision);
	}
	Some(hasher.finalize().to_hex().to_string())
}

fn hash_resolution_decision(hasher: &mut blake3::Hasher, decision: &ResolutionDecision) {
	match decision {
		ResolutionDecision::PreferMod(mod_id) => {
			hash_salt_part(hasher, b"prefer_mod");
			hash_salt_part(hasher, mod_id.as_bytes());
		}
		ResolutionDecision::PreferCandidate(candidate) => {
			hash_salt_part(hasher, b"prefer_candidate");
			hash_salt_part(hasher, &(*candidate as u64).to_le_bytes());
		}
		ResolutionDecision::UseFile(path) => {
			hash_salt_part(hasher, b"use_file");
			hash_salt_part(hasher, path.as_os_str().as_encoded_bytes());
		}
		ResolutionDecision::UseLiveFile(path) => {
			hash_salt_part(hasher, b"use_live_file");
			hash_salt_part(hasher, path.as_os_str().as_encoded_bytes());
		}
		ResolutionDecision::KeepExisting => hash_salt_part(hasher, b"keep_existing"),
		ResolutionDecision::Handler(name) => {
			hash_salt_part(hasher, b"handler");
			hash_salt_part(hasher, name.as_bytes());
		}
	}
}

fn hash_salt_section(hasher: &mut blake3::Hasher, name: &[u8], entries: usize) {
	hash_salt_part(hasher, name);
	hasher.update(&(entries as u64).to_le_bytes());
}

fn hash_salt_part(hasher: &mut blake3::Hasher, bytes: &[u8]) {
	hasher.update(&(bytes.len() as u64).to_le_bytes());
	hasher.update(bytes);
}

fn input_mod_versions(input: &ResolvedInput) -> HashMap<String, String> {
	input
		.mods
		.iter()
		.map(|candidate| {
			let version = candidate
				.descriptor
				.as_ref()
				.and_then(|descriptor| descriptor.version.as_deref())
				.map(str::trim)
				.filter(|version| !version.is_empty())
				.unwrap_or("unknown")
				.to_string();
			(candidate.mod_id.clone(), version)
		})
		.collect()
}

fn input_mod_display_names(input: &ResolvedInput) -> HashMap<String, String> {
	input
		.mods
		.iter()
		.map(|candidate| {
			let display_name = candidate
				.descriptor
				.as_ref()
				.map(|descriptor| descriptor.name.trim())
				.filter(|name| !name.is_empty())
				.map(str::to_string)
				.or_else(|| {
					candidate
						.entry
						.display_name
						.as_deref()
						.map(str::trim)
						.filter(|name| !name.is_empty())
						.map(str::to_string)
				})
				.unwrap_or_else(|| candidate.mod_id.clone());
			(candidate.mod_id.clone(), display_name)
		})
		.collect()
}

fn input_mod_semantic_index(input: &ResolvedInput) -> SemanticIndex {
	let mut merged = SemanticIndex::default();
	for snapshot in input.mod_snapshots.iter().flatten() {
		merged.append(snapshot.semantic_index.clone());
	}
	merged
}

fn record_dag_diagnostics(report: &mut MergeReport, diagnostics: &[DagDiagnostic]) {
	for diagnostic in diagnostics {
		if let Some(warning) = dag_diagnostic_warning(diagnostic) {
			report.warnings.push(warning);
		}
	}
}

fn filter_applied_dep_overrides(
	mod_dag: &ModDag,
	overrides: &[AppliedDepOverride],
) -> Vec<AppliedDepOverride> {
	let mut applied = Vec::new();
	for dep_override in overrides {
		let child = ModId(dep_override.mod_id.clone());
		let has_edge = mod_dag
			.parents_of(&child)
			.iter()
			.any(|parent| parent.as_str() == dep_override.dep_id);
		if has_edge && !applied.contains(dep_override) {
			applied.push(dep_override.clone());
		}
	}
	applied
}

fn dag_diagnostic_warning(diagnostic: &DagDiagnostic) -> Option<String> {
	match &diagnostic.kind {
		DagDiagnosticKind::MissingDependency { mod_id, dep_token } => Some(format!(
			"Mod {} declares dep on {} not in playset; treating as absent",
			mod_id.as_str(),
			dep_token
		)),
		DagDiagnosticKind::DependencyCycle { members } => {
			let mods = members
				.iter()
				.map(|mod_id| mod_id.as_str())
				.collect::<Vec<_>>()
				.join(", ");
			Some(format!(
				"Dependency cycle detected among mods {mods}; breaking deterministically by playlist position"
			))
		}
		DagDiagnosticKind::BrokenCycleEdge { .. } => None,
	}
}

fn validate_structured_merge_entry(
	entry: &MergePlanEntry,
	contributors: Option<&[ResolvedInputContributor]>,
	vanilla_base_mode: VanillaBaseMode,
	profile: &Eu4,
) -> Result<(), MergeError> {
	let descriptor = profile
		.classify_content_family(entry.output_path())
		.ok_or_else(|| {
			structured_merge_unsupported(entry, "the path has no ContentFamily descriptor")
		})?;
	if !descriptor.capabilities.merge_ready {
		return Err(structured_merge_unsupported(
			entry,
			"the ContentFamily is not marked merge-ready",
		));
	}

	match &entry.target {
		MergePlanTarget::File { .. } => {
			let contributors = contributors.ok_or_else(|| {
				structured_merge_unsupported(entry, "the merge unit has no file contributors")
			})?;
			let source_mods = contributors
				.iter()
				.filter(|contributor| !contributor.is_base_game && !contributor.is_synthetic_base)
				.map(|contributor| contributor.mod_id.as_str())
				.collect::<BTreeSet<_>>();
			if source_mods.len() < 2 {
				return Ok(());
			}
			if vanilla_base_mode.requires_non_empty()
				&& !contributors
					.iter()
					.any(|contributor| contributor.is_base_game && !contributor.is_synthetic_base)
			{
				return Err(structured_merge_unsupported(
					entry,
					"a real vanilla file is required as the semantic merge base",
				));
			}
			if descriptor.merge_key_source.is_none() {
				return Err(structured_merge_unsupported(
					entry,
					"the ContentFamily has no merge-key contract",
				));
			}
		}
		MergePlanTarget::Module { .. } => {
			let source_mods = entry
				.contributors
				.iter()
				.filter(|contributor| !contributor.is_base_game)
				.map(|contributor| contributor.mod_id.as_str())
				.collect::<BTreeSet<_>>();
			if source_mods.len() < 2 {
				return Ok(());
			}
			if !matches!(
				descriptor.load_policy,
				ContentLoadPolicy::DefinitionModule(_)
			) {
				return Err(structured_merge_unsupported(
					entry,
					"the target is not a definition module",
				));
			}
			if descriptor.merge_key_source.is_none() {
				return Err(structured_merge_unsupported(
					entry,
					"the ContentFamily has no merge-key contract",
				));
			}
			if vanilla_base_mode.requires_non_empty()
				&& !entry
					.contributors
					.iter()
					.any(|contributor| contributor.is_base_game)
			{
				return Err(structured_merge_unsupported(
					entry,
					"a vanilla definition module is required as the semantic merge base",
				));
			}
		}
	}
	Ok(())
}

fn effective_vanilla_base_mode(
	descriptor: Option<&ContentFamilyDescriptor>,
	contributors: Option<&[ResolvedInputContributor]>,
	configured: VanillaBaseMode,
	base_path_verified_absent: bool,
) -> VanillaBaseMode {
	if configured != VanillaBaseMode::Required
		|| !base_path_verified_absent
		|| !descriptor.is_some_and(ContentFamilyDescriptor::supports_verified_empty_file_base)
	{
		return configured;
	}

	let has_real_vanilla = contributors.is_some_and(|contributors| {
		contributors
			.iter()
			.any(|contributor| contributor.is_base_game && !contributor.is_synthetic_base)
	});
	if has_real_vanilla {
		VanillaBaseMode::Required
	} else {
		VanillaBaseMode::KnownAbsent
	}
}

fn validate_structured_plan_selection(
	plan: &MergePlanResult,
	retained_paths: Option<&BTreeSet<GamePathBuf>>,
) -> Result<(), MergeError> {
	let Some(retained_paths) = retained_paths.filter(|paths| !paths.is_empty()) else {
		return Ok(());
	};
	for retained_path in retained_paths {
		let entry = plan
			.paths
			.iter()
			.find(|entry| {
				entry.output_path() == retained_path
					|| entry
						.target
						.input_paths()
						.iter()
						.any(|path| path == retained_path)
			})
			.ok_or_else(|| MergeError::Validation {
				subject: Some(MergeErrorSubject::Game(retained_path.to_owned())),
				message: "structured merge unsupported: retained path has no analysis-plan unit"
					.to_string(),
			})?;
		let is_base_only_runtime_fallback = entry.strategy == MergePlanStrategy::CopyThrough
			&& !entry.contributors.is_empty()
			&& entry
				.contributors
				.iter()
				.all(|contributor| contributor.is_base_game);
		if entry.strategy != MergePlanStrategy::StructuralMerge && !is_base_only_runtime_fallback {
			return Err(structured_merge_unsupported(
				entry,
				&format!(
					"retained path planned as {}; the candidate kernel was not invoked",
					merge_plan_strategy_name(entry.strategy)
				),
			));
		}
	}
	Ok(())
}

fn merge_plan_strategy_name(strategy: MergePlanStrategy) -> &'static str {
	match strategy {
		MergePlanStrategy::CopyThrough => "copy_through",
		MergePlanStrategy::LastWriterOverlay => "last_writer_overlay",
		MergePlanStrategy::StructuralMerge => "structural_merge",
		MergePlanStrategy::LocalisationMerge => "localisation_merge",
		MergePlanStrategy::ManualConflict => "manual_conflict",
		MergePlanStrategy::Generated => "generated",
	}
}

fn structured_merge_unsupported(entry: &MergePlanEntry, reason: &str) -> MergeError {
	MergeError::Validation {
		subject: Some(MergeErrorSubject::Game(entry.output_path().to_owned())),
		message: format!("structured merge unsupported: {reason}"),
	}
}

/// Warns once per group of input game paths that differ only in case. The
/// merge keeps them as separate units, but committing them to a
/// case-insensitive filesystem leaves one file for the whole group, and a
/// spelling that misses its family or vanilla ancestor merges without them.
fn record_case_only_path_collisions(report: &mut MergeReport, input: &ResolvedInput) {
	for group in
		crate::model::case_only_path_groups(input.file_inventory.keys().map(|path| &**path))
	{
		let spellings = group
			.iter()
			.map(|path| {
				let mods = input.file_inventory[*path]
					.iter()
					.map(|contributor| contributor.mod_id.as_str())
					.collect::<Vec<_>>()
					.join(", ");
				format!("{path} [{mods}]")
			})
			.collect::<Vec<_>>()
			.join("; ");
		report.warnings.push(format!(
			"case_only_path_collision: {spellings}; these paths differ only in letter case, so a case-insensitive filesystem keeps one file for all of them"
		));
	}
}

fn record_plan_unsupported_inputs(report: &mut MergeReport, plan: &MergePlanResult) {
	for entry in &plan.paths {
		if entry.strategy != MergePlanStrategy::ManualConflict {
			continue;
		}
		let reason = if entry.notes.is_empty() {
			"input is not supported by a safe merge strategy".to_string()
		} else {
			entry.notes.join("; ")
		};
		report
			.conflict_resolutions
			.push(plan_conflict_skipped_resolution(entry, &reason));
	}
}

struct StructuralMergeFailureCtx<'a> {
	entry: &'a MergePlanEntry,
	out_dir: &'a Path,
	conflict: StructuralConflictReport,
	deferred_reason: DeferredUnitReason,
	options: &'a MergeMaterializeOptions,
	report: &'a mut MergeReport,
	generated_paths: &'a mut BTreeSet<GamePathBuf>,
	counted_generated_paths: &'a mut BTreeSet<GamePathBuf>,
	allow_force: bool,
}

fn resolve_structural_merge_failure(ctx: StructuralMergeFailureCtx<'_>) -> Result<(), MergeError> {
	let StructuralMergeFailureCtx {
		entry,
		out_dir,
		conflict,
		deferred_reason,
		options,
		report,
		generated_paths,
		counted_generated_paths,
		allow_force,
	} = ctx;
	let reason = conflict.reason;
	record_deferred_unit(report, deferred_reason);
	report
		.handler_resolutions
		.extend(conflict.handler_resolutions);
	if deferred_reason == DeferredUnitReason::NeedsUserChoice
		&& options.force
		&& allow_force
		&& is_text_placeholder_path(entry.output_path())
	{
		let mut marker_entry = entry.clone();
		marker_entry.notes.push(reason.clone());
		write_conflict_placeholder(&marker_entry, out_dir)?;
		record_counted_generated_output(
			entry.output_path(),
			generated_paths,
			counted_generated_paths,
			report,
		);
		report.warnings.push(format!(
			"{} for {}; wrote manual conflict marker",
			reason,
			entry.output_path()
		));
	} else {
		report.warnings.push(format!(
			"{} for {}; {} deferred, skipping output",
			reason,
			entry.output_path(),
			deferred_reason.as_str()
		));
	}
	report
		.conflict_resolutions
		.push(input_conflict_skipped_resolution(
			entry,
			&reason,
			deferred_reason,
			conflict.leaf_conflicts,
		));
	Ok(())
}

fn input_conflict_skipped_resolution(
	entry: &MergePlanEntry,
	reason: &str,
	deferred_reason: DeferredUnitReason,
	leaf_conflicts: Vec<LeafConflictDetail>,
) -> MergeReportConflictResolution {
	MergeReportConflictResolution {
		path: entry.output_path().to_owned(),
		reason: reason.to_string(),
		deferred_reason,
		kind: summarize_conflict_kind(&leaf_conflicts),
		leaf_conflicts,
	}
}

fn plan_conflict_skipped_resolution(
	entry: &MergePlanEntry,
	reason: &str,
) -> MergeReportConflictResolution {
	MergeReportConflictResolution {
		path: entry.output_path().to_owned(),
		reason: reason.to_string(),
		deferred_reason: DeferredUnitReason::UnsupportedInput,
		kind: None,
		leaf_conflicts: Vec::new(),
	}
}

fn summarize_conflict_kind(leaf_conflicts: &[LeafConflictDetail]) -> Option<ConflictKind> {
	let mut kinds = leaf_conflicts.iter().filter_map(|leaf| leaf.kind);
	let first = kinds.next()?;
	kinds.all(|kind| kind == first).then_some(first)
}

fn record_deferred_unit(report: &mut MergeReport, reason: DeferredUnitReason) {
	match reason {
		DeferredUnitReason::NeedsUserChoice => report.manual_conflict_count += 1,
		DeferredUnitReason::UnsupportedInput => report.unsupported_input_count += 1,
		DeferredUnitReason::EngineFailure => report.engine_failure_count += 1,
	}
}

#[derive(Clone, Debug)]
pub(crate) struct StructuralMergeOutput {
	rendered: String,
	dep_remove_counts: Vec<DepMisuseRemoveCount>,
	stale_vanilla_targets: Vec<StaleVanillaTargetDescriptor>,
	handler_resolutions: Vec<HandlerResolutionRecord>,
	external_file_resolutions: HashMap<GamePathBuf, ExternalFileResolution>,
	keep_existing_paths: HashSet<GamePathBuf>,
	/// True when the merged statement list is AST-equal (modulo
	/// span / comment trivia) to the vanilla base — shipping the file
	/// would just shadow the game's own copy with the same content.
	noop_vs_vanilla: bool,
	/// Entries removed because an opted-in family already has an identical
	/// vanilla definition at the same key in the same file.
	per_entry_noop_skipped_count: usize,
	/// Per top-level definition key → adopted-contributor mods (precedence
	/// order). Always computed; surfaced only when `--provenance` is enabled.
	definition_provenance: BTreeMap<String, Vec<String>>,
	/// Per top-level definition key → merge audit trail.
	merge_trace: BTreeMap<String, MergeTraceEntry>,
	/// Eu4-loadable localisation entries for condition tooltip wrappers. These
	/// are committed only when this exact rendered output survives materialization.
	provenance_localisation: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub(crate) struct StructuralConflictReport {
	reason: String,
	leaf_conflicts: Vec<LeafConflictDetail>,
	handler_resolutions: Vec<HandlerResolutionRecord>,
	explicitly_deferred: bool,
	/// Each leaf conflict's competing candidates, rendered for review. They
	/// never enter the report, so its bytes do not depend on them.
	conflict_views: Vec<ConflictView>,
}

impl StructuralConflictReport {
	fn without_details(reason: String) -> Self {
		Self {
			reason,
			leaf_conflicts: Vec::new(),
			handler_resolutions: Vec::new(),
			explicitly_deferred: false,
			conflict_views: Vec::new(),
		}
	}
}

#[derive(Debug)]
pub(crate) enum StructuralMergeFailure {
	Merge(MergeError),
	Unresolved(StructuralConflictReport),
}

impl From<MergeError> for StructuralMergeFailure {
	fn from(err: MergeError) -> Self {
		Self::Merge(err)
	}
}

#[derive(Clone, Debug)]
struct DepMisuseRemoveCount {
	mod_id: String,
	dep_id: String,
	count: u32,
}

#[derive(Clone)]
pub(crate) struct StructuralMergeContext<'a> {
	entity_transform: Option<&'a dyn crate::merge::transform::tree::EntityTransform>,
	descriptor: &'a ContentFamilyDescriptor,
	merge_key_source: MergeKeySource,
	gui_scroll_merge: bool,
	load_order_default: bool,
	mod_dag: &'a ModDag,
	ignore_replace_path: &'a IgnoreReplacePath,
	dep_overrides: &'a [DepOverride],
	dep_misuse_findings: &'a [DepMisuseFinding],
	resolution_map: &'a crate::project::ResolutionMap,
	mod_versions: &'a HashMap<String, String>,
	mod_display_names: &'a HashMap<String, String>,
	cache_game_version: &'a str,
	emit_options: &'a EmitOptions,
	provenance: bool,
	script_cache: &'a InputScriptCache,
	vanilla_base_mode: VanillaBaseMode,
}

/// In-place per-file counter for the materialize loop. On a TTY, refreshes the
/// same line via `\r`; off a TTY, prints a fresh line every `TICK_EVERY` items
/// so piped logs stay readable.
struct MaterializeProgress<'a> {
	total: usize,
	current: usize,
	tty: bool,
	last_tick: Instant,
	progress: Option<(&'a dyn ProgressObserver, Instant)>,
}

impl<'a> MaterializeProgress<'a> {
	const TICK_EVERY: usize = 200;
	const TICK_INTERVAL_MS: u128 = 200;

	fn new(total: usize, progress: Option<(&'a dyn ProgressObserver, Instant)>) -> Self {
		Self {
			total,
			current: 0,
			tty: std::io::stderr().is_terminal(),
			last_tick: Instant::now(),
			progress,
		}
	}

	fn tick(&mut self) {
		self.current += 1;
		if let Some((observer, started)) = self.progress {
			observer.update(MergeProgress {
				stage: MergeAnalysisStage::SemanticMerge,
				completed: false,
				completed_units: Some(self.current as u64),
				total_units: Some(self.total as u64),
				elapsed: started.elapsed(),
			});
			// The same count as a review event, so a journal records the run's
			// progress even when nothing reads the legacy progress channel.
			observer.review_event(&ReviewEvent::Progress {
				stage: MergeAnalysisStage::SemanticMerge,
				completed: false,
				completed_units: Some(self.current as u64),
				total_units: Some(self.total as u64),
			});
		}
		let last_ms = self.last_tick.elapsed().as_millis();
		let due_by_count = self.current.is_multiple_of(Self::TICK_EVERY);
		let due_by_time = last_ms >= Self::TICK_INTERVAL_MS;
		if !(due_by_count || due_by_time) {
			return;
		}
		self.last_tick = Instant::now();
		let pct = (self.current * 100).checked_div(self.total).unwrap_or(100);
		let stderr = std::io::stderr();
		let mut handle = stderr.lock();
		if self.tty {
			let _ = write!(
				handle,
				"\r[merge] materialize: {}/{} files ({pct}%)        ",
				self.current, self.total
			);
		} else {
			let _ = writeln!(
				handle,
				"[merge] materialize: {}/{} files ({pct}%)",
				self.current, self.total
			);
		}
		let _ = handle.flush();
	}

	fn finish(&mut self) {
		if self.tty {
			// Clear the in-place line so the trailing `done` line starts fresh.
			let _ = writeln!(std::io::stderr());
		}
	}
}

#[cfg(test)]
mod tests {
	mod parallel;

	use super::{
		MaterializeOutput, MaterializedMerge, MergeMaterializeOptions, materialize_analyzed_input,
		materialize_with_resolved_input, run_materialization_test,
	};
	use crate::game::eu4::Eu4;
	use crate::game::eu4::content::{ContentFamilyDescriptor, MergeKeySource, eu4};
	use crate::game::eu4::script::emit::EmitOptions;
	use crate::game::eu4::script::parser::{AstStatement, parse_clausewitz_content};
	use crate::input::config::Config;
	use crate::input::request::InputRequest;
	use crate::input::{
		InputResolveError, InputResolveErrorKind, ResolvedInput, ResolvedInputContributor,
	};
	use crate::merge::MergeUnitKind;
	use crate::merge::analyze::CancellationToken;
	use crate::merge::model::{ExternalFileResolution, VanillaBaseMode};
	use crate::merge::{MergeDisposition, MergeError};
	use crate::model::{
		DeferredUnitReason, GamePath, GamePathBuf, HandlerResolutionRecord,
		MERGE_PLAN_ARTIFACT_PATH, MERGE_REPORT_ARTIFACT_PATH, MERGED_MOD_DESCRIPTOR_PATH,
		MergeModuleOutput, MergeModuleOutputs, MergePlanContributor, MergePlanEntry,
		MergePlanResult, MergePlanStrategy, MergePlanTarget, MergeReport, MergeReportStatus,
		MergeTraceDecision, MergeTraceEntry, MergeTracePolicy, MergeUnitId,
	};

	fn game_path(text: &str) -> GamePathBuf {
		GamePathBuf::parse(text).expect("valid game path")
	}

	fn single_output(output_path: &str, replace_prefix: Option<&str>) -> MergeModuleOutputs {
		MergeModuleOutputs::new(vec![
			MergeModuleOutput::new(game_path(output_path), replace_prefix.map(game_path))
				.expect("output inside a namespace directory"),
		])
		.expect("one output")
	}

	fn texts<'a>(paths: impl IntoIterator<Item = &'a GamePath>) -> Vec<&'a str> {
		paths.into_iter().map(GamePath::as_str).collect()
	}
	use crate::playset::Playset;
	use crate::project::{ResolutionDecision, ResolutionMap};
	use serde_json::json;
	use std::cell::Cell;
	use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
	use std::fs;
	use std::path::{Path, PathBuf};
	use tempfile::TempDir;

	#[derive(Clone)]
	struct FixedStructuralBackend {
		output: super::StructuralMergeOutput,
	}

	impl crate::merge::backend::MergeBackend for FixedStructuralBackend {
		fn descriptor(&self) -> crate::merge::backend::MergeBackendDescriptor {
			crate::merge::backend::MergeBackendId::GumtreePcsNway.descriptor()
		}

		fn profile(&self) -> crate::merge::backend::BackendProfile {
			crate::merge::backend::BackendProfile {
				validate_semantic_units: false,
				duplicate_definition_override: None,
			}
		}

		fn analyze(
			&self,
			request: crate::merge::backend::BackendRequest<'_, '_>,
		) -> crate::merge::backend::BackendOutcome {
			match request.unit {
				crate::merge::backend::BackendUnit::File(_) => Ok(self.output.clone()),
				crate::merge::backend::BackendUnit::DefinitionModule(_) => {
					panic!("ordinary structural regression must not use the module branch")
				}
			}
		}
	}

	#[derive(Clone, Copy)]
	struct FailingStructuralBackend {
		panic: bool,
	}

	impl crate::merge::backend::MergeBackend for FailingStructuralBackend {
		fn descriptor(&self) -> crate::merge::backend::MergeBackendDescriptor {
			crate::merge::backend::MergeBackendId::GumtreePcsNway.descriptor()
		}

		fn profile(&self) -> crate::merge::backend::BackendProfile {
			crate::merge::backend::BackendProfile {
				validate_semantic_units: false,
				duplicate_definition_override: None,
			}
		}

		fn analyze(
			&self,
			request: crate::merge::backend::BackendRequest<'_, '_>,
		) -> crate::merge::backend::BackendOutcome {
			if self.panic {
				panic!(
					"controlled structural backend panic for {}",
					request.target_path
				);
			}
			Err(super::StructuralMergeFailure::Merge(
				MergeError::Validation {
					subject: Some(super::MergeErrorSubject::Game(
						request.target_path.to_owned(),
					)),
					message: "controlled structural backend failure".to_string(),
				},
			))
		}
	}

	#[derive(Clone, Copy)]
	struct UnresolvedStructuralBackend;

	impl crate::merge::backend::MergeBackend for UnresolvedStructuralBackend {
		fn descriptor(&self) -> crate::merge::backend::MergeBackendDescriptor {
			crate::merge::backend::MergeBackendId::GumtreePcsNway.descriptor()
		}

		fn profile(&self) -> crate::merge::backend::BackendProfile {
			crate::merge::backend::BackendProfile {
				validate_semantic_units: false,
				duplicate_definition_override: None,
			}
		}

		fn analyze(
			&self,
			_request: crate::merge::backend::BackendRequest<'_, '_>,
		) -> crate::merge::backend::BackendOutcome {
			Err(super::StructuralMergeFailure::Unresolved(
				super::StructuralConflictReport {
					reason: "controlled unresolved structural conflict".to_string(),
					leaf_conflicts: Vec::new(),
					handler_resolutions: Vec::new(),
					explicitly_deferred: false,
					conflict_views: Vec::new(),
				},
			))
		}
	}

	#[test]
	fn stage_log_with_invokes_closure_exactly_once_and_returns_value() {
		let calls = Cell::new(0u32);
		let value = crate::merge::timing::stage_log_with("test_stage", || {
			calls.set(calls.get() + 1);
			(42i32, Some("k=v".to_string()))
		});
		assert_eq!(calls.get(), 1, "closure must run exactly once");
		assert_eq!(value, 42, "stage_log_with must return the closure's value");
	}

	#[test]
	fn failed_input_is_not_resolved_again_while_building_plan() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("dlc_load.json");
		let mod_root = temp.path().join("9701");
		write_dlc_load(&playlist_path, &[("9701", "A")]);
		write_descriptor(&mod_root, "A");
		write_file(
			&mod_root,
			"events/test.txt",
			"namespace = test\ncountry_event = { id = test.1 }\n",
		);

		let report = materialize_with_resolved_input(
			request_for(&playlist_path),
			&temp.path().join("staging"),
			None,
			&temp.path().join("committed"),
			no_base_options(false),
			Err(InputResolveError {
				kind: InputResolveErrorKind::Io,
				path: temp.path().join("sentinel"),
				message: "sentinel resolution failure".to_string(),
			}),
		)
		.expect("resolution failure should produce a fatal report")
		.report;

		assert_eq!(report.status, MergeReportStatus::Fatal);
		assert_eq!(
			report.fatal_reason.as_deref(),
			Some("sentinel resolution failure")
		);
	}

	#[test]
	fn base_passthrough_skip_only_applies_to_true_base_without_include_base() {
		let true_base = test_contributor("base", 0, true, false);
		let synthetic_base = test_contributor("synthetic", 0, false, true);
		let mod_winner = test_contributor("mod", 1, false, false);

		assert!(super::should_skip_base_passthrough(
			Some(&[true_base]),
			false
		));
		assert!(!super::should_skip_base_passthrough(
			Some(&[test_contributor("base", 0, true, false)]),
			true
		));
		assert!(!super::should_skip_base_passthrough(
			Some(&[synthetic_base]),
			false
		));
		assert!(!super::should_skip_base_passthrough(
			Some(&[test_contributor("base", 0, true, false), mod_winner]),
			false
		));
		assert!(!super::should_skip_base_passthrough(None, false));
	}

	#[test]
	fn copy_through_skips_true_base_by_default_but_writes_opted_in_or_synthetic_base() {
		let temp = TempDir::new().expect("temp dir");
		let path = "common/vanilla.txt";
		let true_base =
			test_contributor_with_path("base", temp.path().join("game"), path, 0, true, false);
		let synthetic_base = test_contributor_with_path(
			"synthetic",
			temp.path().join("synthetic"),
			path,
			0,
			false,
			true,
		);
		let true_base_source = true_base.absolute_path();
		let synthetic_source = synthetic_base.absolute_path();
		fs::create_dir_all(true_base_source.parent().expect("true base parent"))
			.expect("create true base parent");
		fs::create_dir_all(synthetic_source.parent().expect("synthetic parent"))
			.expect("create synthetic parent");
		fs::write(&true_base_source, "vanilla\n").expect("write true base source");
		fs::write(&synthetic_source, "synthetic\n").expect("write synthetic source");

		let mut skipped_report = MergeReport::default();
		let mut skipped_pending = Vec::new();
		super::materialize_copy_through(
			&input_with_contributor(path, true_base.clone()),
			&copy_through_entry(path, &true_base),
			&temp.path().join("skip"),
			false,
			&mut skipped_report,
			None,
			&mut skipped_pending,
		)
		.expect("skip true base");
		assert!(!temp.path().join("skip").join(path).exists());
		assert!(skipped_pending.is_empty());
		assert_eq!(skipped_report.base_passthrough_skipped_file_count, 1);
		assert_eq!(skipped_report.copied_file_count, 0);

		let mut included_report = MergeReport::default();
		let mut included_pending = Vec::new();
		let included_input = input_with_contributor(path, true_base.clone());
		let included_out = temp.path().join("include");
		super::materialize_copy_through(
			&included_input,
			&copy_through_entry(path, &true_base),
			&included_out,
			true,
			&mut included_report,
			None,
			&mut included_pending,
		)
		.expect("include true base");
		assert!(
			!included_out.join(path).exists(),
			"copy-through is deferred until flush"
		);
		super::flush_pending_copy_through(&included_input, &included_out, &included_pending)
			.expect("flush included copy-through");
		assert_eq!(
			fs::read_to_string(included_out.join(path)).expect("read included"),
			"vanilla\n"
		);
		assert_eq!(included_report.base_passthrough_skipped_file_count, 0);
		assert_eq!(included_report.copied_file_count, 1);

		let mut synthetic_report = MergeReport::default();
		let mut synthetic_pending = Vec::new();
		let synthetic_input = input_with_contributor(path, synthetic_base.clone());
		let synthetic_out = temp.path().join("synthetic-out");
		super::materialize_copy_through(
			&synthetic_input,
			&copy_through_entry(path, &synthetic_base),
			&synthetic_out,
			false,
			&mut synthetic_report,
			None,
			&mut synthetic_pending,
		)
		.expect("write synthetic base");
		super::flush_pending_copy_through(&synthetic_input, &synthetic_out, &synthetic_pending)
			.expect("flush synthetic copy-through");
		assert_eq!(
			fs::read_to_string(synthetic_out.join(path)).expect("read synthetic"),
			"synthetic\n"
		);
		assert_eq!(synthetic_report.base_passthrough_skipped_file_count, 0);
		assert_eq!(synthetic_report.copied_file_count, 1);
	}

	#[test]
	fn copy_through_retained_paths_filters_deferred_copies() {
		let temp = TempDir::new().expect("temp dir");
		let contributor = test_contributor_with_path(
			"mod",
			temp.path().join("mod"),
			"common/keep.txt",
			1,
			false,
			false,
		);
		let source = contributor.absolute_path();
		fs::create_dir_all(source.parent().expect("source parent")).expect("create source parent");
		fs::write(&source, "kept\n").expect("write source");
		let input = input_with_contributor("common/keep.txt", contributor.clone());
		let mut report = MergeReport::default();
		let mut pending = Vec::new();
		let retained = BTreeSet::from([game_path("common/other.txt")]);

		super::materialize_copy_through(
			&input,
			&copy_through_entry("common/keep.txt", &contributor),
			&temp.path().join("out"),
			false,
			&mut report,
			Some(&retained),
			&mut pending,
		)
		.expect("filter copy-through");

		assert!(pending.is_empty());
		assert_eq!(report.copied_file_count, 0);
	}

	#[test]
	fn structured_validation_accepts_an_explicit_definition_module() {
		let entry = structured_definition_module_entry(true);
		let plan = MergePlanResult {
			paths: vec![entry.clone()],
			..MergePlanResult::default()
		};
		let retained = BTreeSet::from([game_path("common/institutions/zzz_foch_institutions.txt")]);

		super::validate_structured_plan_selection(&plan, Some(&retained))
			.expect("select definition module");
		super::validate_structured_merge_entry(&entry, None, VanillaBaseMode::Required, eu4())
			.expect("validate definition module");
	}

	#[test]
	fn structured_validation_allows_a_retained_base_only_runtime_fallback() {
		let base = test_contributor("base", 0, true, false);
		let entry = copy_through_entry("common/powerprojection/00_static.txt", &base);
		let plan = MergePlanResult {
			paths: vec![entry],
			..MergePlanResult::default()
		};
		let retained = BTreeSet::from([game_path("common/powerprojection/00_static.txt")]);

		super::validate_structured_plan_selection(&plan, Some(&retained))
			.expect("base-only retained paths use the unchanged runtime base");
	}

	#[test]
	fn structured_validation_rejects_a_retained_mod_copy_through() {
		let contributor = test_contributor("mod", 1, false, false);
		let entry = copy_through_entry("common/powerprojection/00_static.txt", &contributor);
		let plan = MergePlanResult {
			paths: vec![entry],
			..MergePlanResult::default()
		};
		let retained = BTreeSet::from([game_path("common/powerprojection/00_static.txt")]);

		let error = super::validate_structured_plan_selection(&plan, Some(&retained))
			.expect_err("mod input must exercise the candidate structural kernel");
		assert!(
			error
				.to_string()
				.contains("candidate kernel was not invoked")
		);
	}

	#[test]
	fn structured_definition_module_requires_a_vanilla_base() {
		let entry = structured_definition_module_entry(false);

		let error =
			super::validate_structured_merge_entry(&entry, None, VanillaBaseMode::Required, eu4())
				.expect_err("module without vanilla must be rejected");

		assert!(error.to_string().contains("vanilla definition module"));
	}

	#[test]
	fn structured_definition_module_allows_an_explicitly_disabled_vanilla_base() {
		let entry = structured_definition_module_entry(false);

		super::validate_structured_merge_entry(
			&entry,
			None,
			VanillaBaseMode::ExplicitlyDisabled,
			eu4(),
		)
		.expect("explicit empty base is allowed");
	}

	#[test]
	fn supported_file_families_treat_verified_missing_vanilla_as_known_absent() {
		let profile = eu4();
		let defines = profile.classify_content_family(
			crate::model::GamePath::new("common/defines/es_defines.lua").expect("valid game path"),
		);
		let events = profile.classify_content_family(
			crate::model::GamePath::new("events/test.txt").expect("valid game path"),
		);
		let gfx = profile.classify_content_family(
			crate::model::GamePath::new("interface/000_expanded_mod_family.gfx")
				.expect("valid game path"),
		);
		let governments = profile.classify_content_family(
			crate::model::GamePath::new("common/governments/test.txt").expect("valid game path"),
		);
		let contributors = [
			test_contributor("left", 1, false, false),
			test_contributor("right", 2, false, false),
		];

		assert_eq!(
			super::effective_vanilla_base_mode(
				defines,
				Some(&contributors),
				VanillaBaseMode::Required,
				true,
			),
			VanillaBaseMode::KnownAbsent
		);
		assert_eq!(
			super::effective_vanilla_base_mode(
				gfx,
				Some(&contributors),
				VanillaBaseMode::Required,
				true,
			),
			VanillaBaseMode::KnownAbsent
		);
		assert_eq!(
			super::effective_vanilla_base_mode(
				events,
				Some(&contributors),
				VanillaBaseMode::Required,
				true,
			),
			VanillaBaseMode::KnownAbsent
		);
		assert_eq!(
			super::effective_vanilla_base_mode(
				governments,
				Some(&contributors),
				VanillaBaseMode::Required,
				true,
			),
			VanillaBaseMode::Required
		);
		assert_eq!(
			super::effective_vanilla_base_mode(
				defines,
				Some(&contributors),
				VanillaBaseMode::ExplicitlyDisabled,
				false,
			),
			VanillaBaseMode::ExplicitlyDisabled
		);
		assert_eq!(
			super::effective_vanilla_base_mode(
				defines,
				Some(&contributors),
				VanillaBaseMode::Required,
				false,
			),
			VanillaBaseMode::Required
		);
	}

	fn structured_definition_module_entry(include_base: bool) -> MergePlanEntry {
		let mut contributors = [
			("left", "common/institutions/left.txt", 1, false),
			("right", "common/institutions/right.txt", 2, false),
		]
		.into_iter()
		.map(
			|(mod_id, source_path, precedence, is_base_game)| MergePlanContributor {
				mod_id: mod_id.to_string(),
				source_path: source_path.to_string(),
				precedence,
				is_base_game,
			},
		)
		.collect::<Vec<_>>();
		if include_base {
			contributors.insert(
				0,
				MergePlanContributor {
					mod_id: "__game__".to_string(),
					source_path: "common/institutions/00_core.txt".to_string(),
					precedence: 0,
					is_base_game: true,
				},
			);
		}
		MergePlanEntry {
			target: MergePlanTarget::Module {
				id: MergeUnitId {
					family_id: "institutions".to_string(),
					module_name: "institutions".to_string(),
				},
				input_paths: vec![
					game_path("common/institutions/00_core.txt"),
					game_path("common/institutions/left.txt"),
					game_path("common/institutions/right.txt"),
				],
				outputs: single_output("common/institutions/zzz_foch_institutions.txt", None),
			},
			strategy: MergePlanStrategy::StructuralMerge,
			contributors,
			winner: None,
			notes: Vec::new(),
		}
	}

	fn test_contributor(
		mod_id: &str,
		precedence: usize,
		is_base_game: bool,
		is_synthetic_base: bool,
	) -> ResolvedInputContributor {
		test_contributor_with_path(
			mod_id,
			PathBuf::from(mod_id),
			"common/test.txt",
			precedence,
			is_base_game,
			is_synthetic_base,
		)
	}

	fn test_contributor_with_path(
		mod_id: &str,
		root_path: PathBuf,
		relative_path: &str,
		precedence: usize,
		is_base_game: bool,
		is_synthetic_base: bool,
	) -> ResolvedInputContributor {
		ResolvedInputContributor {
			mod_id: mod_id.to_string(),
			root_path,
			relative_path: GamePathBuf::parse(relative_path).expect("valid game path"),
			precedence,
			is_base_game,
			is_synthetic_base,
			parse_ok_hint: None,
			mod_hash: if is_base_game {
				None
			} else {
				Some(format!("hash-{mod_id}"))
			},
		}
	}

	fn copy_through_entry(path: &str, contributor: &ResolvedInputContributor) -> MergePlanEntry {
		let plan_contributor = MergePlanContributor {
			mod_id: contributor.mod_id.clone(),
			source_path: contributor.absolute_path().display().to_string(),
			precedence: contributor.precedence,
			is_base_game: contributor.is_base_game,
		};
		MergePlanEntry {
			target: MergePlanTarget::File {
				path: game_path(path),
			},
			strategy: MergePlanStrategy::CopyThrough,
			contributors: vec![plan_contributor.clone()],
			winner: Some(plan_contributor),
			notes: Vec::new(),
		}
	}

	fn input_with_contributor(path: &str, contributor: ResolvedInputContributor) -> ResolvedInput {
		let mut file_inventory = BTreeMap::new();
		file_inventory.insert(game_path(path), vec![contributor]);
		ResolvedInput {
			playlist_path: PathBuf::from("playlist.json"),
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

	#[test]
	fn generic_transforms_withhold_connected_outputs_and_keep_independent_output_even_with_force() {
		use crate::merge::transform::{OutputValidation, PreparedTransform, TransformPlan};
		use std::sync::Arc;

		#[derive(Debug)]
		struct UnresolvedReference;
		impl OutputValidation for UnresolvedReference {
			fn validate_emitted(
				&self,
				output: &crate::merge::transform::EmittedOutput,
			) -> Vec<String> {
				assert_eq!(
					output.scripts.len(),
					3,
					"audit sees the complete connected output component"
				);
				vec!["test entity reference has no destination".into()]
			}
		}

		for force in [false, true] {
			let temp = TempDir::new().unwrap();
			let paths = [
				"history/provinces/1.txt",
				"history/provinces/2.txt",
				"history/provinces/3.txt",
				"history/provinces/4.txt",
			];
			let contributors = paths
				.iter()
				.map(|path| ("mod", *path, "base_tax = 1\n", 1, false))
				.collect::<Vec<_>>();
			let mut input = cross_file_input(temp.path(), &contributors);
			for contributors in input.file_inventory.values() {
				let source = &contributors[0];
				let bytes = fs::read(source.absolute_path()).unwrap();
				let document = crate::game::eu4::script::parse_script_bytes_cached(
					&source.mod_id,
					&source.root_path,
					&source.relative_path,
					&bytes,
				);
				input.script_cache.insert_overlay(document, bytes);
			}
			let mut transforms = TransformPlan::default();
			for (id, related, invalid) in [
				("ab", vec![paths[0], paths[1]], true),
				("bc", vec![paths[1], paths[2]], false),
				("independent", vec![paths[3]], false),
			] {
				let overlays = related
					.iter()
					.map(|path| {
						let contributor = &input.file_inventory[&game_path(path)][0];
						let bytes = b"base_tax = 2\n".to_vec();
						let document = crate::game::eu4::script::parse_script_bytes_cached(
							&contributor.mod_id,
							&contributor.root_path,
							&contributor.relative_path,
							&bytes,
						);
						crate::merge::transform::ScriptTransform::new(
							input.script_cache.load(contributor).unwrap(),
							document.ast,
							bytes,
						)
					})
					.collect();
				transforms
					.push(
						&mut input,
						PreparedTransform {
							id: id.into(),
							identity: id.into(),
							overlays,
							paths: related.into_iter().map(game_path).collect(),
							validator: invalid.then(|| {
								Arc::new(UnresolvedReference) as Arc<dyn OutputValidation>
							}),
							..Default::default()
						},
					)
					.unwrap();
			}
			let plan = MergePlanResult {
				paths: paths
					.iter()
					.map(|path| {
						copy_through_entry(path, &input.file_inventory[&game_path(path)][0])
					})
					.collect(),
				..Default::default()
			};
			let out = temp.path().join("out");
			let result = super::materialize_with_adaptations(
				InputRequest::from_playset_path(
					temp.path().join("playlist.json"),
					Config::default(),
				),
				MaterializeOutput {
					artifacts_dir: &out,
					prior_dir: None,
					target_dir: &out,
				},
				MergeMaterializeOptions {
					force,
					..Default::default()
				},
				Ok(input),
				plan,
				None,
				&transforms,
			)
			.unwrap();
			for path in &paths[..3] {
				assert!(
					!out.join(path).exists(),
					"connected output must be withheld, force={force}: {path}"
				);
				assert_eq!(
					result
						.review
						.units()
						.iter()
						.find(|unit| unit.path.as_str() == *path)
						.unwrap()
						.disposition,
					MergeDisposition::NeedsUserChoice
				);
			}
			assert_eq!(
				fs::read_to_string(out.join(paths[3])).unwrap(),
				"base_tax = 2\n"
			);
			for path in paths {
				assert_eq!(
					fs::read_to_string(temp.path().join("mod").join(path)).unwrap(),
					"base_tax = 1\n"
				);
			}
			assert_eq!(result.report.copied_file_count, 1);
			assert_eq!(
				result
					.review
					.units()
					.iter()
					.find(|unit| unit.path.as_str() == paths[3])
					.unwrap()
					.disposition,
				MergeDisposition::Copy
			);
		}
	}

	#[test]
	fn generated_transform_outputs_commit_or_withhold_with_their_group() {
		use crate::merge::transform::{
			EmittedOutput, GeneratedArtifact, OutputValidation, PreparedTransform, ScriptTransform,
			TransformPlan,
		};
		use std::sync::Arc;

		#[derive(Debug)]
		struct RequiresTitle(&'static str);
		impl OutputValidation for RequiresTitle {
			fn validate_emitted(&self, output: &EmittedOutput) -> Vec<String> {
				let decision = output
					.scripts
					.iter()
					.any(|(path, _)| path.as_str() == "decisions/foch_test.txt");
				let title = output
					.localisation
					.iter()
					.flat_map(|(_, file)| &file.entries)
					.any(|entry| entry.definition.key == self.0);
				if decision && title {
					Vec::new()
				} else {
					vec![format!("generated decision has no `{}` text", self.0)]
				}
			}
		}

		let decision = "decisions/foch_test.txt";
		let text = "localisation/foch_test_l_english.yml";
		for (required_key, force) in [
			("foch_test_title", false),
			("missing_title", false),
			("missing_title", true),
		] {
			let temp = TempDir::new().unwrap();
			let source = "history/provinces/1.txt";
			let independent = "history/provinces/2.txt";
			let mut input = cross_file_input(
				temp.path(),
				&[
					("mod", source, "base_tax = 1\n", 1, false),
					("mod", independent, "base_tax = 1\n", 1, false),
				],
			);
			let contributor = input.file_inventory[&game_path(source)][0].clone();
			let original = crate::game::eu4::script::parse_script_bytes_cached(
				&contributor.mod_id,
				&contributor.root_path,
				&contributor.relative_path,
				b"base_tax = 1\n",
			);
			input
				.script_cache
				.insert_overlay(original, b"base_tax = 1\n".to_vec());
			let edited = parse_clausewitz_content(&game_path(source), "base_tax = 2\n");
			let overlay = ScriptTransform::new(
				input.script_cache.load(&contributor).unwrap(),
				edited.ast,
				b"base_tax = 2\n".to_vec(),
			);
			let mut transforms = TransformPlan::default();
			transforms
				.push(
					&mut input,
					PreparedTransform {
						id: "migration".into(),
						identity: "migration-v1".into(),
						paths: [game_path(source)].into(),
						overlays: vec![overlay],
						generated: vec![
							GeneratedArtifact {
								path: game_path(decision),
								bytes: Arc::from(b"foch_test = { }\n".as_slice()),
							},
							GeneratedArtifact {
								path: game_path(text),
								bytes: Arc::from(
									"\u{feff}l_english:\n foch_test_title:0 \"Test\"\n".as_bytes(),
								),
							},
						],
						validator: Some(Arc::new(RequiresTitle(required_key))),
						..Default::default()
					},
				)
				.unwrap();
			let mut plan = MergePlanResult {
				paths: [source, independent]
					.iter()
					.map(|path| {
						copy_through_entry(path, &input.file_inventory[&game_path(path)][0])
					})
					.collect(),
				..Default::default()
			};
			transforms.register_generated(&input.file_inventory, &mut plan);
			let out = temp.path().join("out");
			let result = super::materialize_with_adaptations(
				InputRequest::from_playset_path(
					temp.path().join("playlist.json"),
					Config::default(),
				),
				MaterializeOutput {
					artifacts_dir: &out,
					prior_dir: None,
					target_dir: &out,
				},
				MergeMaterializeOptions {
					force,
					..Default::default()
				},
				Ok(input),
				plan,
				None,
				&transforms,
			)
			.unwrap();
			let disposition = |path: &str| {
				result
					.review
					.units()
					.iter()
					.find(|unit| unit.path.as_str() == path)
					.unwrap()
					.disposition
			};
			let valid = required_key == "foch_test_title";
			for path in [source, decision, text] {
				assert_eq!(out.join(path).exists(), valid, "{path}, force={force}");
			}
			if valid {
				assert_eq!(
					fs::read_to_string(out.join(source)).unwrap(),
					"base_tax = 2\n"
				);
				assert_eq!(
					fs::read_to_string(out.join(decision)).unwrap(),
					"foch_test = { }\n"
				);
				assert_eq!(disposition(decision), MergeDisposition::Safe);
				assert_eq!(disposition(text), MergeDisposition::Safe);
			} else {
				for path in [source, decision, text] {
					assert_eq!(disposition(path), MergeDisposition::NeedsUserChoice);
				}
			}
			assert_eq!(
				fs::read_to_string(out.join(independent)).unwrap(),
				"base_tax = 1\n"
			);
			assert_eq!(
				fs::read_to_string(temp.path().join("mod").join(source)).unwrap(),
				"base_tax = 1\n",
				"source mods stay read-only"
			);
		}
	}

	#[test]
	fn transform_findings_without_a_review_unit_reach_the_report() {
		use crate::merge::transform::{GeneratedArtifact, PreparedTransform, TransformPlan};
		use std::sync::Arc;

		let temp = TempDir::new().unwrap();
		let existing = "decisions/Existing.txt";
		let mut input = cross_file_input(temp.path(), &[("mod", existing, "a = { }\n", 1, false)]);
		let mut transforms = TransformPlan::default();
		transforms
			.push(
				&mut input,
				PreparedTransform {
					id: "migration".into(),
					generated: vec![GeneratedArtifact {
						path: game_path("decisions/existing.txt"),
						bytes: Arc::from(b"b = { }\n".as_slice()),
					}],
					..Default::default()
				},
			)
			.unwrap();
		let mut plan = MergePlanResult {
			paths: vec![copy_through_entry(
				existing,
				&input.file_inventory[&game_path(existing)][0],
			)],
			..Default::default()
		};
		transforms.register_generated(&input.file_inventory, &mut plan);
		let out = temp.path().join("out");
		let result = super::materialize_with_adaptations(
			InputRequest::from_playset_path(temp.path().join("playlist.json"), Config::default()),
			MaterializeOutput {
				artifacts_dir: &out,
				prior_dir: None,
				target_dir: &out,
			},
			MergeMaterializeOptions::default(),
			Ok(input),
			plan,
			None,
			&transforms,
		)
		.unwrap();
		assert!(result.report.warnings.iter().any(|warning| warning
			== "generated output `decisions/existing.txt` collides with `decisions/Existing.txt`"));
		assert_eq!(fs::read_to_string(out.join(existing)).unwrap(), "a = { }\n");
	}

	#[test]
	fn generic_transform_rejects_stale_overlays_and_composes_edits_from_current_input() {
		use crate::merge::transform::{PreparedTransform, ScriptTransform, TransformPlan};
		let temp = TempDir::new().unwrap();
		let path = "history/provinces/1.txt";
		let mut input = cross_file_input(temp.path(), &[("mod", path, "base_tax = 1\n", 1, false)]);
		let source = input.file_inventory[&game_path(path)][0].clone();
		let document = crate::game::eu4::script::parse_script_bytes_cached(
			&source.mod_id,
			&source.root_path,
			&source.relative_path,
			b"base_tax = 1\n",
		);
		input
			.script_cache
			.insert_overlay(document, b"base_tax = 1\n".to_vec());
		let original = input.script_cache.load(&source).unwrap();
		let edit = |before, text: &str| PreparedTransform {
			overlays: vec![ScriptTransform::new(
				before,
				parse_clausewitz_content(&game_path(path), text).ast,
				text.as_bytes().to_vec(),
			)],
			..Default::default()
		};
		let mut transforms = TransformPlan::default();
		transforms
			.push(&mut input, edit(original.clone(), "base_tax = 2\n"))
			.unwrap();
		let error = transforms
			.push(
				&mut input,
				edit(original, "base_tax = 1\nbase_production = 3\n"),
			)
			.unwrap_err();
		assert!(error.to_string().contains("current frozen document"));
		let current = input.script_cache.load(&source).unwrap();
		assert_eq!(
			input
				.script_cache
				.overlay_bytes("mod", &game_path(path))
				.unwrap(),
			b"base_tax = 2\n"
		);
		transforms
			.push(
				&mut input,
				edit(current, "base_tax = 2\nbase_production = 3\n"),
			)
			.unwrap();
		assert_eq!(
			input
				.script_cache
				.overlay_bytes("mod", &game_path(path))
				.unwrap(),
			b"base_tax = 2\nbase_production = 3\n"
		);
		assert_eq!(
			fs::read_to_string(source.absolute_path()).unwrap(),
			"base_tax = 1\n"
		);
	}

	fn per_entry_noop_descriptor(opted_in: bool) -> ContentFamilyDescriptor {
		let builder = ContentFamilyDescriptor::prefix("test", "test")
			.merge_key(MergeKeySource::AssignmentKey);
		if opted_in {
			builder.per_entry_dedup_safe().build()
		} else {
			builder.build()
		}
	}

	fn parse_test_statements(content: &str) -> Vec<AstStatement> {
		let parsed = parse_clausewitz_content(
			&crate::model::GamePathBuf::parse("test.txt").expect("valid game path"),
			content,
		);
		assert!(
			parsed.diagnostics.is_empty(),
			"test content should parse without diagnostics: {:?}",
			parsed.diagnostics
		);
		parsed.ast.statements
	}

	fn assignment_keys(statements: &[AstStatement]) -> Vec<String> {
		statements
			.iter()
			.filter_map(|statement| match statement {
				AstStatement::Assignment { key, .. } => Some(key.clone()),
				_ => None,
			})
			.collect()
	}

	#[test]
	fn per_entry_noop_drops_entries_equal_to_vanilla_when_opted_in() {
		let descriptor = per_entry_noop_descriptor(true);
		let vanilla = parse_test_statements(
			"same = {\n\tadd_prestige = 1\n}\nchanged = {\n\tadd_legitimacy = 1\n}\n",
		);
		let merged = parse_test_statements(
			"same = {\n\tadd_prestige = 1\n}\nchanged = {\n\tadd_legitimacy = 2\n}\n",
		);

		let (filtered, count) = super::per_entry_noop::drop_per_entry_noop_duplicates(
			merged,
			&vanilla,
			&descriptor,
			crate::model::GamePath::new("test/test.txt").expect("valid game path"),
		);

		assert_eq!(count, 1);
		assert_eq!(assignment_keys(&filtered), vec!["changed".to_string()]);
	}

	#[test]
	fn per_entry_noop_keeps_entries_with_different_value() {
		let descriptor = per_entry_noop_descriptor(true);
		let vanilla = parse_test_statements("same = {\n\tadd_prestige = 1\n}\n");
		let merged = parse_test_statements("same = {\n\tadd_prestige = 2\n}\n");

		let (filtered, count) = super::per_entry_noop::drop_per_entry_noop_duplicates(
			merged,
			&vanilla,
			&descriptor,
			crate::model::GamePath::new("test/test.txt").expect("valid game path"),
		);

		assert_eq!(count, 0);
		assert_eq!(assignment_keys(&filtered), vec!["same".to_string()]);
	}

	#[test]
	fn per_entry_noop_keeps_entries_when_family_not_opted_in() {
		let descriptor = per_entry_noop_descriptor(false);
		let vanilla = parse_test_statements("same = {\n\tadd_prestige = 1\n}\n");
		let merged = parse_test_statements("same = {\n\tadd_prestige = 1\n}\n");

		let (filtered, count) = super::per_entry_noop::drop_per_entry_noop_duplicates(
			merged,
			&vanilla,
			&descriptor,
			crate::model::GamePath::new("test/test.txt").expect("valid game path"),
		);

		assert_eq!(count, 0);
		assert_eq!(assignment_keys(&filtered), vec!["same".to_string()]);
	}

	#[test]
	fn per_entry_noop_keeps_entries_with_no_vanilla_counterpart() {
		let descriptor = per_entry_noop_descriptor(true);
		let vanilla = parse_test_statements("same = {\n\tadd_prestige = 1\n}\n");
		let merged = parse_test_statements("unique = {\n\tadd_legitimacy = 1\n}\n");

		let (filtered, count) = super::per_entry_noop::drop_per_entry_noop_duplicates(
			merged,
			&vanilla,
			&descriptor,
			crate::model::GamePath::new("test/test.txt").expect("valid game path"),
		);

		assert_eq!(count, 0);
		assert_eq!(assignment_keys(&filtered), vec!["unique".to_string()]);
	}

	/// P-658: the per-entry no-op decision runs under the target's content family.
	///
	/// `common/scripted_triggers` canonicalizes trigger bodies with
	/// `BooleanMergePolicy::Or`, but `custom_trigger_tooltip` only counts as a
	/// trigger container once the path classifies into that family. A mod that
	/// re-ships vanilla's definition in the explicit `OR`/`AND` shape therefore
	/// adds nothing, and the merged output must not carry the duplicate.
	#[test]
	fn per_entry_noop_drops_a_vanilla_equivalent_definition_under_its_content_family() {
		let path = crate::model::GamePath::new("common/scripted_triggers/00_scripted_triggers.txt")
			.expect("valid game path");
		let descriptor = eu4()
			.classify_content_family(path)
			.expect("scripted_triggers family");
		let vanilla = parse_test_statements(
			"byz_is_not_latin_empire = {
	tag = LAE
	always = no
}
",
		);
		let merged = parse_test_statements(
			"byz_is_not_latin_empire = {
	OR = {
		AND = {
			tag = LAE
			always = no
		}
	}
}
",
		);

		let (filtered, count) = super::per_entry_noop::drop_per_entry_noop_duplicates(
			merged, &vanilla, descriptor, path,
		);

		assert_eq!(count, 1);
		assert!(
			filtered.is_empty(),
			"a vanilla-equivalent trigger must not be re-shipped: {:?}",
			assignment_keys(&filtered)
		);
	}

	/// The same comparison must still keep a real change to the same definition.
	#[test]
	fn per_entry_noop_keeps_a_changed_definition_under_its_content_family() {
		let path = crate::model::GamePath::new("common/scripted_triggers/00_scripted_triggers.txt")
			.expect("valid game path");
		let descriptor = eu4()
			.classify_content_family(path)
			.expect("scripted_triggers family");
		let vanilla = parse_test_statements(
			"byz_is_not_latin_empire = {\n\tif = {\n\t\tlimit = {\n\t\t\ttag = LAE\n\t\t}\n\t\tcustom_trigger_tooltip = {\n\t\t\ttooltip = byz_tt\n\t\t\talways = no\n\t\t}\n\t}\n}\n",
		);
		let merged = parse_test_statements(
			"byz_is_not_latin_empire = {\n\tif = {\n\t\tlimit = {\n\t\t\ttag = LAE\n\t\t\treligion = catholic\n\t\t}\n\t\tcustom_trigger_tooltip = {\n\t\t\ttooltip = byz_tt\n\t\t\talways = no\n\t\t}\n\t}\n}\n",
		);

		let (filtered, count) = super::per_entry_noop::drop_per_entry_noop_duplicates(
			merged, &vanilla, descriptor, path,
		);

		assert_eq!(count, 0);
		assert_eq!(
			assignment_keys(&filtered),
			vec!["byz_is_not_latin_empire".to_string()]
		);
	}

	fn descriptor_path_value(path: &Path) -> String {
		crate::playset::descriptor::descriptor_path_text(path)
			.expect("a test directory has descriptor text")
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

	fn write_descriptor(mod_root: &Path, name: &str) {
		write_descriptor_with_dependencies(mod_root, name, &[]);
	}

	fn write_descriptor_with_dependencies(mod_root: &Path, name: &str, dependencies: &[&str]) {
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

	fn write_file(mod_root: &Path, relative: &str, content: impl AsRef<[u8]>) {
		let path = mod_root.join(relative);
		if let Some(parent) = path.parent() {
			fs::create_dir_all(parent).expect("create parent");
		}
		fs::write(path, content).expect("write file");
	}

	fn request_for(playlist_path: &Path) -> InputRequest {
		let game_root = playlist_path
			.parent()
			.expect("playlist parent")
			.join("eu4-game");
		fs::create_dir_all(&game_root).expect("create game root");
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

	fn no_base_options(force: bool) -> MergeMaterializeOptions {
		MergeMaterializeOptions {
			include_game_base: false,
			include_base: false,
			gui_scroll_merge: false,
			force,
			load_order_default: false,
			ignore_replace_path: false,
			dep_overrides: Vec::new(),
			resolution_map: crate::project::ResolutionMap::default(),
			emit_options: EmitOptions::default(),
			frozen_external_files: BTreeMap::new(),
			interactive_conflict_handler: None,
			interactive_resolution_config_path: None,
			provenance: false,
			backend: Box::new(crate::merge::backend::AddressPatchBackend),
			retained_paths: None,
			cancellation: CancellationToken::new(),
			// Existing fixtures double as coverage of the parallel path.
			workers: std::num::NonZeroUsize::new(4).unwrap(),
			// Tests never depend on the memory of the machine running them.
			memory_budget: Some(u64::MAX),
		}
	}

	fn run_materialization_with_review(
		request: InputRequest,
		out_dir: &Path,
		options: MergeMaterializeOptions,
	) -> MaterializedMerge {
		let input_result = crate::input::resolve_input(&request, options.include_game_base);
		let transaction =
			super::OutputTransaction::begin(out_dir).expect("begin output transaction");
		let staging_dir = transaction.staging_dir().to_path_buf();
		let prior_out_dir = transaction.prior_dir().map(Path::to_path_buf);
		let materialized = materialize_with_resolved_input(
			request,
			&staging_dir,
			prior_out_dir.as_deref(),
			out_dir,
			options,
			input_result,
		)
		.expect("materialize merge with review");
		transaction.commit().expect("commit output transaction");
		materialized
	}

	fn assert_single_review_unit(
		materialized: &MaterializedMerge,
		path: &str,
		disposition: MergeDisposition,
		output_path: Option<&str>,
		summary: &str,
	) {
		let units = materialized.review.units();
		assert_eq!(units.len(), 1, "review must contain exactly one plan unit");
		let unit = &units[0];
		assert_eq!(unit.path.as_str(), path);
		assert_eq!(unit.disposition, disposition);
		assert_eq!(
			unit.output_path.as_ref().map(|path| path.as_str()),
			output_path
		);
		assert_eq!(unit.summary, summary);
		assert_eq!(materialized.review.summary().total, 1);
	}

	fn read_plan(out_dir: &Path) -> MergePlanResult {
		let bytes =
			fs::read(out_dir.join(MERGE_PLAN_ARTIFACT_PATH)).expect("read merge plan artifact");
		serde_json::from_slice(&bytes).expect("deserialize merge plan artifact")
	}

	fn read_report(out_dir: &Path) -> MergeReport {
		let bytes =
			fs::read(out_dir.join(MERGE_REPORT_ARTIFACT_PATH)).expect("read merge report artifact");
		serde_json::from_slice(&bytes).expect("deserialize merge report artifact")
	}

	#[test]
	fn materialize_records_names_only_for_surviving_provenance() {
		for with_scripts in [false, true] {
			let temp = TempDir::new().expect("temp dir");
			let playlist_path = temp.path().join("playlist.json");
			let out_dir = temp.path().join("out");
			write_dlc_load(
				&playlist_path,
				&[("111", "A"), ("222", "B"), ("333", "Unused")],
			);
			for (id, name) in [("111", "Effect A"), ("222", "Effect B"), ("333", "Texture")] {
				write_descriptor(&temp.path().join(id), name);
			}
			write_file(&temp.path().join("333"), "gfx/test.dds", b"texture");
			if with_scripts {
				write_file(
					&temp.path().join("111"),
					"common/scripted_effects/a.txt",
					"test_effect = { add_prestige = 1 }\n",
				);
				write_file(
					&temp.path().join("222"),
					"common/scripted_effects/b.txt",
					"test_effect = { add_legitimacy = 1 }\n",
				);
			}
			let mut options = no_base_options(false);
			options.provenance = true;
			let materialized =
				run_materialization_with_review(request_for(&playlist_path), &out_dir, options);
			let expected = if with_scripts {
				BTreeMap::from([
					("111".to_string(), "Effect A".to_string()),
					("222".to_string(), "Effect B".to_string()),
				])
			} else {
				BTreeMap::new()
			};
			assert_eq!(materialized.report.provenance_mod_names, expected);
			assert_eq!(
				materialized.report.definition_provenance.is_empty(),
				!with_scripts
			);
		}
	}

	/// Spellings that differ only in case stay separate inputs, but the report
	/// names them: committed to a case-insensitive filesystem they are one
	/// file, and one spelling's output would replace the other's.
	#[test]
	fn the_report_warns_about_paths_that_differ_only_in_case() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("playlist.json");
		let out_dir = temp.path().join("out");
		write_dlc_load(&playlist_path, &[("111", "A"), ("222", "B")]);
		for (id, relative) in [("111", "Gfx/test.dds"), ("222", "gfx/test.dds")] {
			write_descriptor(&temp.path().join(id), id);
			write_file(&temp.path().join(id), relative, b"texture");
		}

		let materialized = run_materialization_with_review(
			request_for(&playlist_path),
			&out_dir,
			no_base_options(false),
		);

		let warnings = materialized
			.report
			.warnings
			.iter()
			.filter(|warning| warning.starts_with("case_only_path_collision:"))
			.collect::<Vec<_>>();
		assert_eq!(warnings.len(), 1, "{:?}", materialized.report.warnings);
		assert!(
			warnings[0].contains("Gfx/test.dds [111]; gfx/test.dds [222]"),
			"{}",
			warnings[0]
		);
	}

	fn plan_entry_for<'a>(plan: &'a MergePlanResult, path: &str) -> &'a MergePlanEntry {
		plan.paths
			.iter()
			.find(|entry| entry.output_path().as_str() == path)
			.expect("merge plan entry exists")
	}

	fn structural_merge_output(rendered: &str) -> super::StructuralMergeOutput {
		super::StructuralMergeOutput {
			rendered: rendered.to_string(),
			dep_remove_counts: Vec::new(),
			stale_vanilla_targets: Vec::new(),
			handler_resolutions: Vec::new(),
			external_file_resolutions: HashMap::new(),
			keep_existing_paths: HashSet::new(),
			noop_vs_vanilla: false,
			per_entry_noop_skipped_count: 0,
			definition_provenance: BTreeMap::new(),
			merge_trace: BTreeMap::new(),
			provenance_localisation: BTreeMap::new(),
		}
	}

	fn cross_file_input(
		test_root: &Path,
		contributors: &[(&str, &str, &str, usize, bool)],
	) -> ResolvedInput {
		let mut file_inventory = BTreeMap::new();
		for (mod_id, relative_path, content, precedence, is_base_game) in contributors {
			let root = test_root.join(mod_id);
			write_file(&root, relative_path, content);
			let relative_path = GamePathBuf::parse(relative_path).expect("valid game path");
			file_inventory
				.entry(relative_path.clone())
				.or_insert_with(Vec::new)
				.push(ResolvedInputContributor {
					mod_id: (*mod_id).to_string(),
					root_path: root.clone(),
					relative_path,
					precedence: *precedence,
					is_base_game: *is_base_game,
					is_synthetic_base: false,
					parse_ok_hint: None,
					mod_hash: None,
				});
		}

		ResolvedInput {
			playlist_path: test_root.join("playlist.json"),
			playlist: Playset {
				game: Eu4,
				name: "cross-file-noop".to_string(),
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

	fn structural_fixture_with_backend(
		test_root: &Path,
		target: &str,
		backend: Box<dyn crate::merge::backend::MergeBackend>,
		force: bool,
	) -> (MaterializedMerge, PathBuf) {
		let input = cross_file_input(
			test_root,
			&[
				("mod_a", target, "from a\n", 10, false),
				("mod_b", target, "from b\n", 20, false),
			],
		);
		let contributors = input.file_inventory[GamePath::new(target).expect("valid game path")]
			.iter()
			.map(|contributor| MergePlanContributor {
				mod_id: contributor.mod_id.clone(),
				source_path: contributor.absolute_path().display().to_string(),
				precedence: contributor.precedence,
				is_base_game: contributor.is_base_game,
			})
			.collect::<Vec<_>>();
		let plan = MergePlanResult {
			playset_name: "ordinary-structural-provenance".to_string(),
			paths: vec![MergePlanEntry {
				target: MergePlanTarget::File {
					path: game_path(target),
				},
				strategy: MergePlanStrategy::StructuralMerge,
				contributors,
				winner: None,
				notes: Vec::new(),
			}],
			..MergePlanResult::default()
		};
		let out_dir = test_root.join("out");
		let mut options = no_base_options(force);
		options.provenance = true;
		options.backend = backend;
		let materialized = materialize_analyzed_input(
			request_for(&input.playlist_path),
			MaterializeOutput {
				artifacts_dir: &out_dir,
				prior_dir: None,
				target_dir: &out_dir,
			},
			options,
			Ok(input),
			plan,
			None,
		)
		.expect("materialize structural fixture");
		(materialized, out_dir)
	}

	fn ordinary_structural_fixture(
		test_root: &Path,
		output: super::StructuralMergeOutput,
	) -> (MaterializedMerge, PathBuf) {
		structural_fixture_with_backend(
			test_root,
			"common/diplomatic_actions/ordinary.txt",
			Box::new(FixedStructuralBackend { output }),
			false,
		)
	}

	fn structural_output_with_provenance(target: &str) -> super::StructuralMergeOutput {
		let mut output = structural_merge_output(
			"send_warning = { condition = { tooltip = FOCH_PROVENANCE_fixed } }\n",
		);
		output.provenance_localisation.insert(
			"FOCH_PROVENANCE_fixed".to_string(),
			"$ORIGINAL_TT$\\n\\nBase: Mod A".to_string(),
		);
		output
			.definition_provenance
			.insert("send_warning".to_string(), vec!["mod_a".to_string()]);
		output.merge_trace.insert(
			"send_warning".to_string(),
			MergeTraceEntry {
				contributors: Vec::new(),
				policy: MergeTracePolicy::Union,
				decision: MergeTraceDecision::Unioned,
			},
		);
		assert!(target.starts_with("common/diplomatic_actions/"));
		output
	}

	#[test]
	fn database_plans_materialize_one_output_per_contributing_directory() {
		// Both directories feed CStaticModifierDataBase. Whether the second mod
		// writes into the same directory or the other one, every contribution
		// survives; only the number of generated files differs.
		for (second_directory, expected_outputs) in [
			(
				"static_modifiers",
				vec!["common/static_modifiers/zzz_foch_static_modifiers.txt"],
			),
			(
				"event_modifiers",
				vec![
					"common/event_modifiers/zzz_foch_event_modifiers.txt",
					"common/static_modifiers/zzz_foch_static_modifiers.txt",
				],
			),
		] {
			let temp: TempDir = TempDir::new().unwrap();
			let playlist_path: PathBuf = temp.path().join("playlist.json");
			let out_dir: PathBuf = temp.path().join("out");
			write_dlc_load(&playlist_path, &[("mod-a", "A"), ("mod-b", "B")]);
			let first: &str = "common/static_modifiers/a.txt";
			let second: String = format!("common/{second_directory}/b.txt");
			for (mod_id, path, content) in [
				("mod-a", first, "from_a = { tax_income = 1 }\n"),
				("mod-b", second.as_str(), "from_b = { tax_income = 2 }\n"),
			] {
				let root: PathBuf = temp.path().join(mod_id);
				write_descriptor(&root, mod_id);
				write_file(&root, path, content);
			}
			let request: InputRequest = request_for(&playlist_path);
			write_file(temp.path(), "eu4-game/version.txt", "1.37.5\n");
			let mut input = crate::input::resolve_input(&request, false);
			assert_eq!(
				input.as_ref().unwrap().game_version.as_deref(),
				Some("1.37.5")
			);
			let plan: MergePlanResult =
				super::freeze_path_plan(&mut input, false, &ResolutionMap::default());
			assert!(!plan.has_fatal_errors(), "{:?}", plan.fatal_errors);
			assert_eq!(plan.paths.len(), 1);
			assert_eq!(plan.paths[0].target.input_paths().len(), 2);
			assert_eq!(texts(plan.paths[0].target.output_paths()), expected_outputs);
			let materialized: MaterializedMerge = materialize_analyzed_input(
				request,
				MaterializeOutput {
					artifacts_dir: &out_dir,
					prior_dir: None,
					target_dir: &out_dir,
				},
				no_base_options(true),
				input,
				plan,
				None,
			)
			.unwrap();
			let units = materialized.review.units();
			assert_eq!(units.len(), 1);
			assert_eq!(
				units[0].disposition,
				MergeDisposition::Safe,
				"{:?}",
				units[0]
			);
			assert_eq!(
				units[0].id,
				"module:CStaticModifierDataBase/CStaticModifierDataBase"
			);
			assert_eq!(
				texts(units[0].output_paths.iter().map(GamePathBuf::as_game_path)),
				expected_outputs
			);
			// Each contribution lands in the file for its own directory.
			let merged_first: String = fs::read_to_string(
				out_dir.join("common/static_modifiers/zzz_foch_static_modifiers.txt"),
			)
			.unwrap();
			assert!(merged_first.contains("from_a"), "{merged_first}");
			let merged_second: String = fs::read_to_string(out_dir.join(format!(
				"common/{second_directory}/zzz_foch_{second_directory}.txt"
			)))
			.unwrap();
			assert!(merged_second.contains("from_b"), "{merged_second}");
			// Source mods stay read-only.
			assert_eq!(
				fs::read_to_string(temp.path().join("mod-a").join(first)).unwrap(),
				"from_a = { tax_income = 1 }\n"
			);
		}
	}

	#[test]
	fn same_definition_in_two_directories_resolves_by_the_recorded_registration_order() {
		// The extracted rules record that the game registers static_modifiers
		// before event_modifiers and answers the first chain match, so a name
		// both directories define resolves to event_modifiers — exactly how the
		// game reads the mods unmerged. The unit commits and the shadowing is
		// reported; nothing is offered as a gameplay choice.
		let temp: TempDir = TempDir::new().unwrap();
		let playlist_path: PathBuf = temp.path().join("playlist.json");
		let out_dir: PathBuf = temp.path().join("out");
		write_dlc_load(&playlist_path, &[("mod-a", "A"), ("mod-b", "B")]);
		let first: &str = "common/static_modifiers/a.txt";
		let second: &str = "common/event_modifiers/b.txt";
		for (mod_id, path, content) in [
			("mod-a", first, "shared_name = { tax_income = 1 }\n"),
			("mod-b", second, "shared_name = { tax_income = 2 }\n"),
		] {
			let root: PathBuf = temp.path().join(mod_id);
			write_descriptor(&root, mod_id);
			write_file(&root, path, content);
		}
		let request: InputRequest = request_for(&playlist_path);
		write_file(temp.path(), "eu4-game/version.txt", "1.37.5\n");
		let mut input = crate::input::resolve_input(&request, false);
		let plan: MergePlanResult =
			super::freeze_path_plan(&mut input, false, &ResolutionMap::default());
		let materialized: MaterializedMerge = materialize_analyzed_input(
			request,
			MaterializeOutput {
				artifacts_dir: &out_dir,
				prior_dir: None,
				target_dir: &out_dir,
			},
			no_base_options(true),
			input,
			plan,
			None,
		)
		.unwrap();
		let units = materialized.review.units();
		assert_eq!(units.len(), 1);
		assert_eq!(units[0].disposition, MergeDisposition::Safe);
		// Each contribution lands in the file for its own directory; the game
		// reads the event_modifiers one and never the static_modifiers one.
		for (directory, contributor) in [
			("static_modifiers", "tax_income = 1"),
			("event_modifiers", "tax_income = 2"),
		] {
			let merged: String = fs::read_to_string(
				out_dir.join(format!("common/{directory}/zzz_foch_{directory}.txt")),
			)
			.unwrap();
			assert!(
				merged.contains("shared_name") && merged.contains(contributor),
				"{merged}"
			);
		}
		assert!(
			materialized.report.warnings.iter().any(|warning| warning
				.contains("`shared_name` resolves to common/event_modifiers")
				&& warning.contains("common/static_modifiers")),
			"{:?}",
			materialized.report.warnings
		);
	}

	#[test]
	fn vanilla_repeating_a_name_across_directories_proves_the_database_composes_them() {
		// common/country_tags and common/country_colors both declare every tag
		// in the installed 1.37.5 and the game runs, so a repeat there is one
		// object's two aspects and never a conflict — including when mods add
		// their own tag to both.
		let namespaces: [&str; 2] = ["common/country_colors", "common/country_tags"];
		let composing = |namespace: &str, _base_only: bool| {
			BTreeSet::from([namespace.to_string(), "SWE".to_string()])
		};
		assert_eq!(
			super::cross_namespace_collision_detail("CCountryDataBase", &namespaces, composing),
			None
		);

		// Static and event modifiers share none of their names in vanilla, so a
		// mod-introduced repeat has nothing establishing what the game does.
		let namespaces: [&str; 2] = ["common/event_modifiers", "common/static_modifiers"];
		let only_a_mod_repeats = |namespace: &str, base_only: bool| {
			if base_only {
				BTreeSet::from([format!("vanilla_{namespace}")])
			} else {
				BTreeSet::from([format!("vanilla_{namespace}"), "shared_name".to_string()])
			}
		};
		let detail = super::cross_namespace_collision_detail(
			"CStaticModifierDataBase",
			&namespaces,
			only_a_mod_repeats,
		)
		.expect("a repeat with no vanilla precedent is reported");
		assert!(detail.contains("shared_name"), "{detail}");
		assert!(detail.contains("never repeats a name"), "{detail}");

		// One directory alone can never collide with itself.
		assert_eq!(
			super::cross_namespace_collision_detail(
				"CStaticModifierDataBase",
				&["common/static_modifiers"],
				only_a_mod_repeats
			),
			None
		);
	}

	#[test]
	fn every_namespace_replace_path_reaches_the_generated_descriptor() {
		// Outputs sort by path, so a reset declared on the LATER directory is
		// not the unit's primary output. Reading only the primary would emit a
		// descriptor without that replace_path, and the merged mod would
		// overlay a namespace it merged as replaced.
		let temp: TempDir = TempDir::new().unwrap();
		let playlist_path: PathBuf = temp.path().join("playlist.json");
		let out_dir: PathBuf = temp.path().join("out");
		write_dlc_load(&playlist_path, &[("mod-a", "A"), ("mod-b", "B")]);
		let root_a: PathBuf = temp.path().join("mod-a");
		fs::create_dir_all(&root_a).unwrap();
		fs::write(
			root_a.join("descriptor.mod"),
			"name=\"mod-a\"\nversion=\"1.0.0\"\nreplace_path=\"common/static_modifiers\"\n",
		)
		.unwrap();
		write_file(
			&root_a,
			"common/static_modifiers/a.txt",
			"from_a = { tax_income = 1 }\n",
		);
		let root_b: PathBuf = temp.path().join("mod-b");
		write_descriptor(&root_b, "mod-b");
		write_file(
			&root_b,
			"common/event_modifiers/b.txt",
			"from_b = { tax_income = 2 }\n",
		);
		let request: InputRequest = request_for(&playlist_path);
		write_file(temp.path(), "eu4-game/version.txt", "1.37.5\n");
		let mut input = crate::input::resolve_input(&request, false);
		let plan: MergePlanResult =
			super::freeze_path_plan(&mut input, false, &ResolutionMap::default());
		// The reset is on the non-primary output.
		let outputs = plan.paths[0].target.module_outputs();
		assert_eq!(outputs[0].replace_prefix(), None);
		assert_eq!(
			outputs[1].replace_prefix(),
			Some(game_path("common/static_modifiers").as_game_path())
		);
		materialize_analyzed_input(
			request,
			MaterializeOutput {
				artifacts_dir: &out_dir,
				prior_dir: None,
				target_dir: &out_dir,
			},
			no_base_options(true),
			input,
			plan,
			None,
		)
		.unwrap();
		let descriptor: String =
			fs::read_to_string(out_dir.join(MERGED_MOD_DESCRIPTOR_PATH)).unwrap();
		assert!(
			descriptor.contains("replace_path=\"common/static_modifiers\""),
			"{descriptor}"
		);
	}

	#[test]
	fn a_subdirectory_file_keeps_its_own_handling_instead_of_blocking_the_module() {
		// A mod shipping common/<family>/backup/x.txt must not withhold every
		// mod's contribution to that family. EU4 reads the directory itself, so
		// the nested file is not one of the module's inputs.
		let temp: TempDir = TempDir::new().unwrap();
		let playlist_path: PathBuf = temp.path().join("playlist.json");
		let out_dir: PathBuf = temp.path().join("out");
		write_dlc_load(&playlist_path, &[("mod-a", "A"), ("mod-b", "B")]);
		for (mod_id, path, content) in [
			(
				"mod-a",
				"common/government_names/a.txt",
				"from_a = { ruler_male = { NAME } }\n",
			),
			(
				"mod-b",
				"common/government_names/backup/old.txt",
				"from_backup = { ruler_male = { NAME } }\n",
			),
		] {
			let root: PathBuf = temp.path().join(mod_id);
			write_descriptor(&root, mod_id);
			write_file(&root, path, content);
		}
		let request: InputRequest = request_for(&playlist_path);
		// No embedded rules for this version, so the module branch plans it.
		write_file(temp.path(), "eu4-game/version.txt", "1.36.0\n");
		let mut input = crate::input::resolve_input(&request, false);
		let plan: MergePlanResult =
			super::freeze_path_plan(&mut input, false, &ResolutionMap::default());
		let module = plan
			.paths
			.iter()
			.find(|entry| entry.target.module_id().is_some())
			.expect("the direct-child file still forms a module");
		assert_eq!(
			module.target.input_paths(),
			&[game_path("common/government_names/a.txt")]
		);
		let materialized: MaterializedMerge = materialize_analyzed_input(
			request,
			MaterializeOutput {
				artifacts_dir: &out_dir,
				prior_dir: None,
				target_dir: &out_dir,
			},
			no_base_options(true),
			input,
			plan,
			None,
		)
		.unwrap();
		let module_unit = materialized
			.review
			.units()
			.iter()
			.find(|unit| unit.kind == MergeUnitKind::DefinitionModule)
			.expect("module unit")
			.clone();
		assert_ne!(
			module_unit.disposition,
			MergeDisposition::EngineFailure,
			"{module_unit:?}"
		);
	}

	#[test]
	fn the_review_records_only_the_directories_a_unit_actually_wrote() {
		// mod-b's event_modifiers contribution is byte-identical to what the
		// merge would produce from vanilla alone, so that directory is a no-op
		// and writes nothing while static_modifiers commits. The review must
		// name the file that exists and not the one that does not.
		let temp: TempDir = TempDir::new().unwrap();
		let playlist_path: PathBuf = temp.path().join("playlist.json");
		let out_dir: PathBuf = temp.path().join("out");
		write_dlc_load(&playlist_path, &[("mod-a", "A"), ("mod-b", "B")]);
		for (mod_id, path, content) in [
			(
				"mod-a",
				"common/event_modifiers/shared.txt",
				"from_base = { tax_income = 1 }\n",
			),
			(
				"mod-b",
				"common/event_modifiers/shared.txt",
				"from_base = { tax_income = 1 }\n",
			),
			(
				"mod-b",
				"common/static_modifiers/b.txt",
				"from_b = { tax_income = 2 }\n",
			),
		] {
			let root: PathBuf = temp.path().join(mod_id);
			write_descriptor(&root, mod_id);
			write_file(&root, path, content);
		}
		let request: InputRequest = request_for(&playlist_path);
		write_file(temp.path(), "eu4-game/version.txt", "1.37.5\n");
		let mut input = crate::input::resolve_input(&request, false);
		let plan: MergePlanResult =
			super::freeze_path_plan(&mut input, false, &ResolutionMap::default());
		let materialized: MaterializedMerge = materialize_analyzed_input(
			request,
			MaterializeOutput {
				artifacts_dir: &out_dir,
				prior_dir: None,
				target_dir: &out_dir,
			},
			no_base_options(true),
			input,
			plan,
			None,
		)
		.unwrap();
		let unit = materialized
			.review
			.units()
			.iter()
			.find(|unit| unit.kind == MergeUnitKind::DefinitionModule)
			.expect("module unit")
			.clone();
		// Whatever the review claims was written must exist, and every file
		// that exists must be claimed.
		for path in &unit.output_paths {
			assert!(path.to_path(&out_dir).is_file(), "review claims {path}");
		}
		for directory in ["static_modifiers", "event_modifiers"] {
			let path: GamePathBuf =
				game_path(&format!("common/{directory}/zzz_foch_{directory}.txt"));
			assert_eq!(
				path.to_path(&out_dir).is_file(),
				unit.output_paths.contains(&path),
				"{path} on disk vs review {:?}",
				unit.output_paths
			);
		}
	}

	#[test]
	fn ordinary_structural_output_commits_its_surviving_tooltip_localisation() {
		let temp = TempDir::new().expect("temp dir");
		let target = "common/diplomatic_actions/ordinary.txt";
		let output = structural_output_with_provenance(target);

		let (materialized, out_dir) = ordinary_structural_fixture(temp.path(), output);
		let report = &materialized.report;
		assert_single_review_unit(
			&materialized,
			target,
			MergeDisposition::Safe,
			Some(target),
			"structural merge completed safely",
		);

		let script = fs::read_to_string(out_dir.join(target)).expect("read ordinary script");
		assert!(
			script.contains("tooltip = FOCH_PROVENANCE_fixed"),
			"{script}"
		);
		let localisation_paths = fs::read_dir(out_dir.join("localisation"))
			.expect("ordinary output must commit localisation")
			.map(|entry| entry.expect("localisation entry").path())
			.collect::<Vec<_>>();
		assert_eq!(localisation_paths.len(), 1, "{localisation_paths:?}");
		let localisation =
			fs::read_to_string(&localisation_paths[0]).expect("read provenance localisation");
		for language in ["l_english:", "l_german:", "l_french:", "l_spanish:"] {
			assert!(localisation.contains(language), "{localisation}");
		}
		assert_eq!(localisation.matches("FOCH_PROVENANCE_fixed").count(), 4);
		assert!(
			report
				.definition_provenance
				.contains_key(&game_path(target))
		);
		assert!(report.merge_trace.contains_key(&game_path(target)));
	}

	#[test]
	fn ordinary_external_write_commits_no_stale_semantic_facts_or_tooltip_localisation() {
		let temp = TempDir::new().expect("temp dir");
		let target = "common/diplomatic_actions/ordinary.txt";
		let external_path = temp.path().join("external.txt");
		fs::write(&external_path, "external = yes\n").expect("write external payload");
		let mut output = structural_output_with_provenance(target);
		output.external_file_resolutions.insert(
			game_path(target),
			ExternalFileResolution::Live(external_path),
		);

		let (materialized, out_dir) = ordinary_structural_fixture(temp.path(), output);
		let report = &materialized.report;

		assert_eq!(
			fs::read_to_string(out_dir.join(target)).expect("read external output"),
			"external = yes\n",
		);
		assert!(!out_dir.join("localisation").exists());
		assert!(
			!report
				.definition_provenance
				.contains_key(&game_path(target))
		);
		assert!(!report.merge_trace.contains_key(&game_path(target)));
	}

	#[test]
	fn structural_backend_failure_and_panic_are_reviewed_as_engine_failures() {
		for (name, panic, expected_summary) in [
			(
				"failure",
				false,
				"structural merge failed: validation error in common/diplomatic_actions/ordinary.txt: controlled structural backend failure",
			),
			("panic", true, "structural backend panicked"),
		] {
			let temp = TempDir::new().expect("temp dir");
			let test_root = temp.path().join(name);
			let target = "common/diplomatic_actions/ordinary.txt";
			let (materialized, out_dir) = structural_fixture_with_backend(
				&test_root,
				target,
				Box::new(FailingStructuralBackend { panic }),
				false,
			);

			assert_single_review_unit(
				&materialized,
				target,
				MergeDisposition::EngineFailure,
				None,
				expected_summary,
			);
			assert!(!out_dir.join(target).exists());
			assert_eq!(materialized.report.engine_failure_count, 1);
		}
	}

	#[test]
	fn force_does_not_claim_an_output_for_a_non_placeholder_conflict() {
		let temp = TempDir::new().expect("temp dir");
		let target = "common/diplomatic_actions/ordinary.bin";
		let (materialized, out_dir) = structural_fixture_with_backend(
			temp.path(),
			target,
			Box::new(UnresolvedStructuralBackend),
			true,
		);

		assert_single_review_unit(
			&materialized,
			target,
			MergeDisposition::NeedsUserChoice,
			None,
			"controlled unresolved structural conflict",
		);
		assert!(!out_dir.join(target).exists());
		assert_eq!(materialized.report.generated_file_count, 0);
	}

	#[test]
	fn mod_priority_boost_reorders_input_contributors_by_effective_precedence() {
		let temp = TempDir::new().expect("temp dir");
		let mut input = cross_file_input(
			temp.path(),
			&[
				("mod_a", "events/test.txt", "a", 1, false),
				("mod_b", "events/test.txt", "b", 2, false),
			],
		);
		let mut boosts = BTreeMap::new();
		boosts.insert("mod_a".to_string(), 100);

		super::apply_mod_priority_boosts(&mut input, &boosts);

		let contributors =
			&input.file_inventory[GamePath::new("events/test.txt").expect("valid game path")];
		assert_eq!(contributors[0].mod_id, "mod_b");
		assert_eq!(contributors[0].precedence, 2);
		assert_eq!(contributors[1].mod_id, "mod_a");
		assert_eq!(contributors[1].precedence, 101);
	}

	fn prune_single_generated_path(
		out_dir: &Path,
		input: &ResolvedInput,
		generated_path: &str,
	) -> (BTreeSet<GamePathBuf>, MergeReport) {
		let generated_paths = BTreeSet::from([game_path(generated_path)]);
		let mut counted_generated_paths = generated_paths.clone();
		let mut report = MergeReport {
			generated_file_count: 1,
			..MergeReport::default()
		};
		let prune_result = super::prune_cross_file_noop_duplicates(
			out_dir,
			generated_paths,
			input,
			eu4(),
			&mut report,
		)
		.expect("cross-file noop prune succeeds");
		let mut provenance_localisation = BTreeMap::new();
		super::reconcile_surviving_output_facts(
			&MergePlanResult::default(),
			&prune_result,
			&mut counted_generated_paths,
			&mut provenance_localisation,
			&mut report,
		);
		(prune_result.surviving_generated_paths, report)
	}

	#[test]
	fn cross_file_noop_drops_fully_covered_file() {
		let temp = TempDir::new().expect("temp dir");
		let out_dir = temp.path().join("out");
		let vanilla_path = "common/scripted_effects/00_vanilla.txt";
		let generated_path = "common/scripted_effects/zz_generated.txt";
		let content = "shared_effect = {\n\tadd_prestige = 1\n}\n";
		let input = cross_file_input(
			temp.path(),
			&[
				("base_game", vanilla_path, content, 0, true),
				("mod_a", generated_path, content, 1, false),
			],
		);
		write_file(&out_dir, generated_path, content);

		let (generated_paths, report) =
			prune_single_generated_path(&out_dir, &input, generated_path);

		assert!(!out_dir.join(generated_path).exists());
		assert!(generated_paths.is_empty());
		assert_eq!(report.generated_file_count, 0);
		assert_eq!(report.cross_file_noop_skipped_file_count, 1);
		assert_eq!(
			report.handler_resolutions[0].action,
			"cross_file_noop_skipped"
		);
	}

	#[test]
	fn cross_file_noop_observes_pending_copy_through_mod_winner() {
		let temp = TempDir::new().expect("temp dir");
		let out_dir = temp.path().join("out");
		let copied_path = "common/scripted_effects/00_mod_winner.txt";
		let generated_path = "common/scripted_effects/zz_generated.txt";
		let content = "shared_effect = {\n\tadd_prestige = 1\n}\n";
		let input = cross_file_input(
			temp.path(),
			&[
				("mod_winner", copied_path, content, 1, false),
				("merged_input", generated_path, content, 2, false),
			],
		);
		let copied_entry = copy_through_entry(
			copied_path,
			&input.file_inventory[GamePath::new(copied_path).expect("valid game path")][0],
		);
		let mut pending_copy_through = Vec::new();
		let mut report = MergeReport {
			generated_file_count: 1,
			..MergeReport::default()
		};
		super::materialize_copy_through(
			&input,
			&copied_entry,
			&out_dir,
			false,
			&mut report,
			None,
			&mut pending_copy_through,
		)
		.expect("queue copy-through winner");
		write_file(&out_dir, generated_path, content);
		assert!(!out_dir.join(copied_path).exists());

		let prune_result = super::build_surviving_output_manifest(
			&input,
			&out_dir,
			&pending_copy_through,
			BTreeSet::from([game_path(generated_path)]),
			eu4(),
			&mut report,
		)
		.expect("flush pending winner before cross-file pruning");
		let mut counted_generated_paths = BTreeSet::from([game_path(generated_path)]);
		let mut provenance_localisation = BTreeMap::new();
		super::reconcile_surviving_output_facts(
			&MergePlanResult::default(),
			&prune_result,
			&mut counted_generated_paths,
			&mut provenance_localisation,
			&mut report,
		);

		assert_eq!(
			fs::read_to_string(out_dir.join(copied_path)).expect("read copied winner"),
			content
		);
		assert!(!out_dir.join(generated_path).exists());
		assert!(prune_result.surviving_generated_paths.is_empty());
		assert_eq!(
			prune_result.pruned_paths,
			BTreeSet::from([game_path(generated_path)])
		);
		assert_eq!(report.generated_file_count, 0);
		assert_eq!(report.copied_file_count, 1);
		assert_eq!(report.overlay_file_count, 0);
		assert_eq!(report.cross_file_noop_skipped_file_count, 1);
	}

	#[test]
	fn review_retains_the_disposition_but_clears_a_pruned_output_path() {
		let temp = TempDir::new().expect("temp dir");
		let copied_path = "common/scripted_effects/00_mod_winner.txt";
		let generated_path = "common/scripted_effects/zz_generated.txt";
		let content = "shared_effect = {\n\tadd_prestige = 1\n}\n";
		let input = cross_file_input(
			temp.path(),
			&[
				("mod_winner", copied_path, content, 1, false),
				("base_game", generated_path, "", 0, true),
				("merge_a", generated_path, "from_a = yes\n", 2, false),
				("merge_b", generated_path, "from_b = yes\n", 3, false),
			],
		);
		let copied_entry = copy_through_entry(
			copied_path,
			&input.file_inventory[GamePath::new(copied_path).expect("valid game path")][0],
		);
		let contributors = input.file_inventory
			[GamePath::new(generated_path).expect("valid game path")]
		.iter()
		.map(|contributor| MergePlanContributor {
			mod_id: contributor.mod_id.clone(),
			source_path: contributor.absolute_path().display().to_string(),
			precedence: contributor.precedence,
			is_base_game: contributor.is_base_game,
		})
		.collect();
		let plan = MergePlanResult {
			playset_name: "cross-file-review".to_string(),
			paths: vec![
				copied_entry,
				MergePlanEntry {
					target: MergePlanTarget::File {
						path: game_path(generated_path),
					},
					strategy: MergePlanStrategy::StructuralMerge,
					contributors,
					winner: None,
					notes: Vec::new(),
				},
			],
			..MergePlanResult::default()
		};
		let out_dir = temp.path().join("out");
		let mut options = no_base_options(false);
		options.backend = Box::new(FixedStructuralBackend {
			output: structural_merge_output(content),
		});

		let materialized = materialize_analyzed_input(
			request_for(&input.playlist_path),
			MaterializeOutput {
				artifacts_dir: &out_dir,
				prior_dir: None,
				target_dir: &out_dir,
			},
			options,
			Ok(input),
			plan,
			None,
		)
		.expect("materialize cross-file prune review");

		assert_eq!(materialized.review.units().len(), 2);
		let pruned = materialized
			.review
			.units()
			.iter()
			.filter(|unit| unit.path.as_str() == generated_path)
			.collect::<Vec<_>>();
		assert_eq!(pruned.len(), 1);
		assert_eq!(pruned[0].disposition, MergeDisposition::Safe);
		assert_eq!(pruned[0].output_path, None);
		assert!(
			pruned[0]
				.notes
				.iter()
				.any(|note| note.contains("pruned from output"))
		);
		let copied = materialized
			.review
			.units()
			.iter()
			.find(|unit| unit.path.as_str() == copied_path)
			.expect("copied review unit");
		assert_eq!(copied.disposition, MergeDisposition::Copy);
		assert_eq!(copied.output_path, Some(game_path(copied_path)));
		assert!(!out_dir.join(generated_path).exists());
		assert!(out_dir.join(copied_path).is_file());
	}

	#[test]
	fn surviving_manifest_removes_pruned_module_commit_facts() {
		let temp = TempDir::new().expect("temp dir");
		let vanilla_path = "common/scripted_effects/00_vanilla.txt";
		let dropped_path = "common/scripted_effects/zzz_foch_dropped.txt";
		let kept_path = "common/scripted_triggers/zzz_foch_kept.txt";
		let duplicated_effect = "shared_effect = {\n\tadd_prestige = 1\n}\n";
		let kept_trigger = "kept_trigger = {\n\talways = yes\n}\n";
		let module_entry = |family: &str, path: &str, prefix: &str| MergePlanEntry {
			target: MergePlanTarget::Module {
				id: MergeUnitId {
					family_id: family.to_string(),
					module_name: family.to_string(),
				},
				input_paths: Vec::new(),
				outputs: single_output(path, Some(prefix)),
			},
			strategy: MergePlanStrategy::StructuralMerge,
			contributors: Vec::new(),
			winner: None,
			notes: Vec::new(),
		};
		let plan = MergePlanResult {
			paths: vec![
				module_entry("scripted_effects", dropped_path, "common/scripted_effects"),
				module_entry("scripted_triggers", kept_path, "common/scripted_triggers"),
			],
			..MergePlanResult::default()
		};
		let trace = MergeTraceEntry {
			contributors: Vec::new(),
			policy: MergeTracePolicy::Union,
			decision: MergeTraceDecision::Unioned,
		};
		let mut report = MergeReport {
			generated_file_count: 2,
			copied_file_count: 3,
			overlay_file_count: 4,
			definition_module_generated_count: 2,
			definition_provenance: BTreeMap::from([
				(
					game_path(dropped_path),
					BTreeMap::from([("dropped".to_string(), vec!["mod_a".to_string()])]),
				),
				(
					game_path(kept_path),
					BTreeMap::from([("kept".to_string(), vec!["mod_b".to_string()])]),
				),
			]),
			merge_trace: BTreeMap::from([
				(
					game_path(dropped_path),
					BTreeMap::from([("dropped".to_string(), trace.clone())]),
				),
				(
					game_path(kept_path),
					BTreeMap::from([("kept".to_string(), trace)]),
				),
			]),
			..MergeReport::default()
		};
		let mut counted_generated_paths =
			BTreeSet::from([game_path(dropped_path), game_path(kept_path)]);
		let mut localisation_by_script = BTreeMap::from([
			(
				game_path(dropped_path),
				BTreeMap::from([("FOCH_DROPPED".to_string(), "dropped".to_string())]),
			),
			(
				game_path(kept_path),
				BTreeMap::from([("FOCH_KEPT".to_string(), "kept".to_string())]),
			),
		]);
		let input = cross_file_input(
			temp.path(),
			&[
				("base_game", vanilla_path, duplicated_effect, 0, true),
				("merged_effects", dropped_path, duplicated_effect, 1, false),
				("merged_triggers", kept_path, kept_trigger, 2, false),
			],
		);
		write_file(temp.path(), dropped_path, duplicated_effect);
		write_file(temp.path(), kept_path, kept_trigger);
		let prune_result = super::prune_cross_file_noop_duplicates(
			temp.path(),
			BTreeSet::from([game_path(dropped_path), game_path(kept_path)]),
			&input,
			eu4(),
			&mut report,
		)
		.expect("prune covered replacement module output");

		let replacement_prefixes = super::reconcile_surviving_output_facts(
			&plan,
			&prune_result,
			&mut counted_generated_paths,
			&mut localisation_by_script,
			&mut report,
		);
		let mut generated_paths = prune_result.surviving_generated_paths.clone();
		let localisation_path = super::write_surviving_provenance_localisation(
			temp.path(),
			&localisation_by_script,
			&generated_paths,
		)
		.expect("write surviving provenance localisation")
		.expect("kept script owns localisation");
		super::record_counted_generated_output(
			&localisation_path,
			&mut generated_paths,
			&mut counted_generated_paths,
			&mut report,
		);
		let descriptor_path = temp.path().join("descriptor.mod");
		super::io::write_generated_descriptor(
			temp.path(),
			&temp.path().join("playlist.json"),
			"test",
			&replacement_prefixes,
			&descriptor_path,
		)
		.expect("write descriptor from surviving module entries");
		let descriptor = fs::read_to_string(descriptor_path).expect("read descriptor");

		let localisation =
			fs::read_to_string(localisation_path.to_path(temp.path())).expect("read localisation");
		assert!(localisation.contains("FOCH_KEPT"));
		assert!(!localisation.contains("FOCH_DROPPED"));
		assert!(!temp.path().join(dropped_path).exists());
		assert!(temp.path().join(kept_path).is_file());
		assert_eq!(report.generated_file_count, 2);
		assert_eq!(report.copied_file_count, 3);
		assert_eq!(report.overlay_file_count, 4);
		assert_eq!(report.cross_file_noop_skipped_file_count, 1);
		assert_eq!(report.definition_module_generated_count, 1);
		assert!(!report.merge_trace.contains_key(&game_path(dropped_path)));
		assert!(
			!report
				.definition_provenance
				.contains_key(&game_path(dropped_path))
		);
		assert!(!localisation_by_script.contains_key(&game_path(dropped_path)));
		assert!(report.merge_trace.contains_key(&game_path(kept_path)));
		assert!(
			report
				.definition_provenance
				.contains_key(&game_path(kept_path))
		);
		assert!(localisation_by_script.contains_key(&game_path(kept_path)));
		assert!(!descriptor.contains("replace_path=\"common/scripted_effects\""));
		assert!(descriptor.contains("replace_path=\"common/scripted_triggers\""));
	}

	#[test]
	fn cross_file_noop_keeps_file_when_one_key_unique() {
		let temp = TempDir::new().expect("temp dir");
		let out_dir = temp.path().join("out");
		let vanilla_path = "common/scripted_effects/00_vanilla.txt";
		let generated_path = "common/scripted_effects/zz_generated.txt";
		let vanilla = "shared_effect = {\n\tadd_prestige = 1\n}\n";
		let generated = "shared_effect = {\n\tadd_prestige = 1\n}\nunique_effect = {\n\tadd_legitimacy = 1\n}\n";
		let input = cross_file_input(
			temp.path(),
			&[
				("base_game", vanilla_path, vanilla, 0, true),
				("mod_a", generated_path, generated, 1, false),
			],
		);
		write_file(&out_dir, generated_path, generated);

		let (generated_paths, report) =
			prune_single_generated_path(&out_dir, &input, generated_path);

		assert!(out_dir.join(generated_path).exists());
		assert!(generated_paths.contains(&game_path(generated_path)));
		assert_eq!(report.generated_file_count, 1);
		assert_eq!(report.cross_file_noop_skipped_file_count, 0);
	}

	#[test]
	fn cross_file_noop_keeps_file_when_value_differs() {
		let temp = TempDir::new().expect("temp dir");
		let out_dir = temp.path().join("out");
		let vanilla_path = "common/scripted_effects/00_vanilla.txt";
		let generated_path = "common/scripted_effects/zz_generated.txt";
		let vanilla = "shared_effect = {\n\tadd_prestige = 1\n}\n";
		let generated = "shared_effect = {\n\tadd_prestige = 2\n}\n";
		let input = cross_file_input(
			temp.path(),
			&[
				("base_game", vanilla_path, vanilla, 0, true),
				("mod_a", generated_path, generated, 1, false),
			],
		);
		write_file(&out_dir, generated_path, generated);

		let (generated_paths, report) =
			prune_single_generated_path(&out_dir, &input, generated_path);

		assert!(out_dir.join(generated_path).exists());
		assert!(generated_paths.contains(&game_path(generated_path)));
		assert_eq!(report.generated_file_count, 1);
		assert_eq!(report.cross_file_noop_skipped_file_count, 0);
	}

	#[test]
	fn cross_file_noop_only_runs_on_opted_in_families() {
		let temp = TempDir::new().expect("temp dir");
		let out_dir = temp.path().join("out");
		let vanilla_path = "common/ideas/00_vanilla.txt";
		let generated_path = "common/ideas/zz_generated.txt";
		let content = "idea_group = {\n\tstart = {\n\t\tinfantry_power = 0.1\n\t}\n}\n";
		let input = cross_file_input(
			temp.path(),
			&[
				("base_game", vanilla_path, content, 0, true),
				("mod_a", generated_path, content, 1, false),
			],
		);
		write_file(&out_dir, generated_path, content);

		let (generated_paths, report) =
			prune_single_generated_path(&out_dir, &input, generated_path);

		assert!(out_dir.join(generated_path).exists());
		assert!(generated_paths.contains(&game_path(generated_path)));
		assert_eq!(report.generated_file_count, 1);
		assert_eq!(report.cross_file_noop_skipped_file_count, 0);
	}

	const DAG_CONFLICT_PATH: &str = "history/countries/conflict.txt";

	fn idea_file(cost: &str) -> String {
		format!("group = {{\n\tidea = {{\n\t\tcost = {cost}\n\t}}\n}}\n")
	}

	#[test]
	fn materialize_keep_existing_carries_only_the_explicit_prior_file_into_staging() {
		let temp = TempDir::new().expect("temp dir");
		let prior_out_dir = temp.path().join("prior-out");
		let staging_dir = temp.path().join("staging");
		let relative_path = "common/ideas/handler.txt";
		write_file(&prior_out_dir, relative_path, "existing\n");
		write_file(
			&prior_out_dir,
			"common/ideas/unrelated-stale.txt",
			"unrelated\n",
		);

		let mut merge_output = structural_merge_output("merged\n");
		merge_output
			.keep_existing_paths
			.insert(game_path(relative_path));
		let mut report = MergeReport::default();

		let materialization = super::write_structural_merge_output(
			&game_path(relative_path),
			&mut merge_output,
			&staging_dir,
			Some(&prior_out_dir),
			&ResolutionMap::default(),
			&BTreeMap::new(),
			&mut report,
		)
		.expect("materialize keep existing");

		assert_eq!(
			materialization,
			super::StructuralOutputMaterialization::KeptExisting
		);
		assert_eq!(
			fs::read_to_string(staging_dir.join(relative_path)).expect("read output"),
			"existing\n"
		);
		assert!(
			!staging_dir
				.join("common/ideas/unrelated-stale.txt")
				.exists()
		);
		assert!(report.warnings.is_empty());
		assert_eq!(report.handler_resolutions.len(), 1);
		assert_eq!(report.handler_resolutions[0].path.as_str(), relative_path);
		assert_eq!(report.handler_resolutions[0].action, "kept_existing");
		assert_eq!(report.handler_resolutions[0].source.as_deref(), None);
	}

	#[test]
	fn materialize_keep_existing_rejects_uncarried_provenance_localisation_dependencies() {
		let temp = TempDir::new().expect("temp dir");
		let prior_out_dir = temp.path().join("prior-out");
		let staging_dir = temp.path().join("staging");
		let relative_path = "common/diplomatic_actions/handler.txt";
		write_file(
			&prior_out_dir,
			relative_path,
			"send_warning = { condition = { tooltip = FOCH_PROVENANCE_deadbeef } }\n",
		);
		let mut merge_output = structural_merge_output("merged\n");
		merge_output
			.keep_existing_paths
			.insert(game_path(relative_path));
		let mut report = MergeReport::default();

		let error = super::write_structural_merge_output(
			&game_path(relative_path),
			&mut merge_output,
			&staging_dir,
			Some(&prior_out_dir),
			&ResolutionMap::default(),
			&BTreeMap::new(),
			&mut report,
		)
		.expect_err("keep_existing must not orphan generated tooltip keys");

		assert!(
			error
				.to_string()
				.contains("without its exact generated localisation dependencies"),
			"{error}",
		);
		assert!(!staging_dir.join(relative_path).exists());
		assert!(report.handler_resolutions.is_empty());
	}

	/// A generated file lands at its game path's components under the output
	/// root, and a kept file is read from the same components under the prior
	/// output.
	#[test]
	fn structural_outputs_are_written_and_kept_at_the_components_of_their_game_path() {
		let temp = TempDir::new().expect("temp dir");
		let prior_out_dir = temp.path().join("prior-out");
		let staging_dir = temp.path().join("staging");
		let written = game_path("common/ideas/00 national ideas.txt");
		let kept = game_path("history/countries/FRA - France.txt");
		fs::create_dir_all(prior_out_dir.join("history").join("countries"))
			.expect("create prior output");
		fs::write(
			prior_out_dir
				.join("history")
				.join("countries")
				.join("FRA - France.txt"),
			"kept = yes\n",
		)
		.expect("write prior output");
		let mut report = MergeReport::default();

		let mut merge_output = structural_merge_output("merged = yes\n");
		super::write_structural_merge_output(
			&written,
			&mut merge_output,
			&staging_dir,
			Some(&prior_out_dir),
			&ResolutionMap::default(),
			&BTreeMap::new(),
			&mut report,
		)
		.expect("write merged output");
		let mut merge_output = structural_merge_output("merged = yes\n");
		merge_output.keep_existing_paths.insert(kept.clone());
		super::write_structural_merge_output(
			&kept,
			&mut merge_output,
			&staging_dir,
			Some(&prior_out_dir),
			&ResolutionMap::default(),
			&BTreeMap::new(),
			&mut report,
		)
		.expect("carry kept output");

		assert_eq!(
			fs::read_to_string(
				staging_dir
					.join("common")
					.join("ideas")
					.join("00 national ideas.txt")
			)
			.expect("read merged output"),
			"merged = yes\n"
		);
		assert_eq!(
			fs::read_to_string(
				staging_dir
					.join("history")
					.join("countries")
					.join("FRA - France.txt")
			)
			.expect("read kept output"),
			"kept = yes\n"
		);
		assert_eq!(report.handler_resolutions.len(), 1);
		assert_eq!(report.handler_resolutions[0].path, kept);
		assert_eq!(report.handler_resolutions[0].action, "kept_existing");
	}

	#[test]
	fn materialize_file_level_keep_existing_resolution_skips_write_when_output_exists() {
		let temp = TempDir::new().expect("temp dir");
		let out_dir = temp.path().join("out");
		let relative_path = "common/ideas/file-level-handler.txt";
		write_file(&out_dir, relative_path, "existing\n");

		let mut merge_output = structural_merge_output("merged\n");
		let mut resolution_map = ResolutionMap::default();
		resolution_map
			.by_file
			.insert(game_path(relative_path), ResolutionDecision::KeepExisting);
		let mut report = MergeReport::default();

		let materialization = super::write_structural_merge_output(
			&game_path(relative_path),
			&mut merge_output,
			&out_dir,
			Some(&out_dir),
			&resolution_map,
			&BTreeMap::new(),
			&mut report,
		)
		.expect("materialize file-level keep existing");

		assert_eq!(
			materialization,
			super::StructuralOutputMaterialization::KeptExisting
		);
		assert_eq!(
			fs::read_to_string(out_dir.join(relative_path)).expect("read output"),
			"existing\n"
		);
		assert!(
			merge_output
				.keep_existing_paths
				.contains(&game_path(relative_path))
		);
		assert_eq!(report.handler_resolutions.len(), 1);
		assert_eq!(report.handler_resolutions[0].action, "kept_existing");
	}

	#[test]
	fn materialize_keep_existing_falls_through_when_output_missing() {
		let temp = TempDir::new().expect("temp dir");
		let out_dir = temp.path().join("out");
		let relative_path = "common/ideas/missing.txt";
		let mut merge_output = structural_merge_output("merged\n");
		merge_output
			.keep_existing_paths
			.insert(game_path(relative_path));
		let mut report = MergeReport::default();

		let materialization = super::write_structural_merge_output(
			&game_path(relative_path),
			&mut merge_output,
			&out_dir,
			Some(&out_dir),
			&ResolutionMap::default(),
			&BTreeMap::new(),
			&mut report,
		)
		.expect("materialize normal write");

		assert_eq!(
			materialization,
			super::StructuralOutputMaterialization::NormalWrite
		);
		assert_eq!(
			fs::read_to_string(out_dir.join(relative_path)).expect("read output"),
			"merged\n"
		);
		assert_eq!(report.handler_resolutions.len(), 0);
		assert_eq!(report.warnings.len(), 1);
		assert!(report.warnings[0].contains("keep_existing_failed"));
		// The warning names the missing prior-output file in host spelling.
		let missing = game_path(relative_path).to_path(&out_dir);
		assert!(
			report.warnings[0].contains(&missing.display().to_string()),
			"{}",
			report.warnings[0]
		);
	}

	#[test]
	fn materialize_normal_write_records_handler_resolutions() {
		let temp = TempDir::new().expect("temp dir");
		let out_dir = temp.path().join("out");
		let relative_path = "common/ideas/dep.txt";
		let mut merge_output = structural_merge_output("merged\n");
		merge_output
			.handler_resolutions
			.push(HandlerResolutionRecord {
				path: game_path(relative_path),
				action: "dep_implied".to_string(),
				source: Some("mod_a".to_string()),
				rationale: Some("mod mod_a declares dep on mod_b".to_string()),
			});
		let mut report = MergeReport::default();

		let materialization = super::write_structural_merge_output(
			&game_path(relative_path),
			&mut merge_output,
			&out_dir,
			None,
			&ResolutionMap::default(),
			&BTreeMap::new(),
			&mut report,
		)
		.expect("materialize normal write");

		assert_eq!(
			materialization,
			super::StructuralOutputMaterialization::NormalWrite
		);
		assert_eq!(
			fs::read_to_string(out_dir.join(relative_path)).expect("read output"),
			"merged\n"
		);
		assert_eq!(report.handler_resolutions.len(), 1);
		assert_eq!(report.handler_resolutions[0].action, "dep_implied");
		assert_eq!(
			report.handler_resolutions[0].rationale.as_deref(),
			Some("mod mod_a declares dep on mod_b")
		);
	}

	#[test]
	fn materialize_external_file_writes_external_content() {
		let temp = TempDir::new().expect("temp dir");
		let out_dir = temp.path().join("out");
		let external_path = temp.path().join("external.txt");
		let relative_path = "common/ideas/external.txt";
		fs::write(&external_path, "external\n").expect("write external source");

		let mut merge_output = structural_merge_output("merged\n");
		merge_output.external_file_resolutions.insert(
			game_path(relative_path),
			ExternalFileResolution::Frozen(external_path.clone()),
		);
		let frozen_external_files =
			BTreeMap::from([(external_path.clone(), b"external\n".to_vec())]);
		fs::write(&external_path, "changed after analysis\n").expect("mutate external source");
		let mut report = MergeReport::default();

		let materialization = super::write_structural_merge_output(
			&game_path(relative_path),
			&mut merge_output,
			&out_dir,
			None,
			&ResolutionMap::default(),
			&frozen_external_files,
			&mut report,
		)
		.expect("materialize external file");

		assert_eq!(
			materialization,
			super::StructuralOutputMaterialization::ExternalWrite
		);
		assert_eq!(
			fs::read_to_string(out_dir.join(relative_path)).expect("read output"),
			"external\n"
		);
		assert!(report.warnings.is_empty());
		assert_eq!(report.handler_resolutions.len(), 1);
		assert_eq!(report.handler_resolutions[0].path.as_str(), relative_path);
		assert_eq!(report.handler_resolutions[0].action, "external");
		let external_source = external_path.display().to_string();
		assert_eq!(
			report.handler_resolutions[0].source.as_deref(),
			Some(external_source.as_str())
		);
	}

	#[test]
	fn materialize_live_external_file_ignores_frozen_payload_for_same_path() {
		let temp = TempDir::new().expect("temp dir");
		let out_dir = temp.path().join("out");
		let external_path = temp.path().join("external.txt");
		let relative_path = "common/ideas/external.txt";
		fs::write(&external_path, "live interactive bytes\n").expect("write live source");

		let mut merge_output = structural_merge_output("merged\n");
		merge_output.external_file_resolutions.insert(
			game_path(relative_path),
			ExternalFileResolution::Live(external_path.clone()),
		);
		let frozen_external_files =
			BTreeMap::from([(external_path, b"stale configured bytes\n".to_vec())]);
		let mut report = MergeReport::default();

		super::write_structural_merge_output(
			&game_path(relative_path),
			&mut merge_output,
			&out_dir,
			None,
			&ResolutionMap::default(),
			&frozen_external_files,
			&mut report,
		)
		.expect("materialize live external file");

		assert_eq!(
			fs::read_to_string(out_dir.join(relative_path)).expect("read output"),
			"live interactive bytes\n"
		);
	}

	#[test]
	fn materialize_external_file_errors_when_external_missing() {
		let temp = TempDir::new().expect("temp dir");
		let out_dir = temp.path().join("out");
		let external_path = temp.path().join("missing-external.txt");
		let relative_path = "common/ideas/missing-external.txt";
		let mut merge_output = structural_merge_output("merged\n");
		merge_output.external_file_resolutions.insert(
			game_path(relative_path),
			ExternalFileResolution::Live(external_path.clone()),
		);
		let mut report = MergeReport::default();

		let err = super::write_structural_merge_output(
			&game_path(relative_path),
			&mut merge_output,
			&out_dir,
			None,
			&ResolutionMap::default(),
			&BTreeMap::new(),
			&mut report,
		)
		.expect_err("missing external source should error");

		assert!(
			err.to_string()
				.contains("failed to read external resolution source")
		);
		assert!(!out_dir.join(relative_path).exists());
		assert!(report.handler_resolutions.is_empty());
	}

	fn stage_dag_downstream_conflict(
		playlist_path: &Path,
		mod_base: &Path,
		mod_a: &Path,
		mod_b: &Path,
		mod_c: &Path,
	) {
		write_dlc_load(
			playlist_path,
			&[
				("9101", "Base"),
				("9102", "A"),
				("9103", "B"),
				("9104", "C"),
			],
		);
		write_descriptor(mod_base, "conflict-base");
		write_descriptor_with_dependencies(mod_a, "conflict-a", &["conflict-base"]);
		write_descriptor_with_dependencies(mod_b, "conflict-b", &["conflict-base"]);
		write_descriptor_with_dependencies(mod_c, "conflict-c", &["conflict-a", "conflict-b"]);
		write_file(mod_base, DAG_CONFLICT_PATH, idea_file("old"));
		write_file(mod_a, DAG_CONFLICT_PATH, idea_file("alpha"));
		write_file(mod_b, DAG_CONFLICT_PATH, idea_file("beta"));
		write_file(mod_c, DAG_CONFLICT_PATH, idea_file("gamma"));
	}

	/// Same as `stage_dag_downstream_conflict` but without the downstream resolver
	/// mod C. Yields a genuine sibling-overwrite conflict between mods A and B
	/// that the DAG topo walk cannot auto-resolve.
	fn stage_dag_genuine_conflict(
		playlist_path: &Path,
		mod_base: &Path,
		mod_a: &Path,
		mod_b: &Path,
	) {
		write_dlc_load(
			playlist_path,
			&[("9101", "Base"), ("9102", "A"), ("9103", "B")],
		);
		write_descriptor(mod_base, "conflict-base");
		write_descriptor_with_dependencies(mod_a, "conflict-a", &["conflict-base"]);
		write_descriptor_with_dependencies(mod_b, "conflict-b", &["conflict-base"]);
		write_file(mod_base, DAG_CONFLICT_PATH, idea_file("old"));
		write_file(mod_a, DAG_CONFLICT_PATH, idea_file("alpha"));
		write_file(mod_b, DAG_CONFLICT_PATH, idea_file("beta"));
	}

	#[test]
	fn copy_through_materialization_writes_descriptor_sidecars_and_source_file() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("playlist.json");
		let mod_root = temp.path().join("1001");
		let out_dir = temp.path().join("out");

		write_dlc_load(&playlist_path, &[("1001", "A")]);
		write_descriptor(&mod_root, "mod-a");
		write_file(&mod_root, "common/only.txt", "from-a\n");

		let materialized = run_materialization_with_review(
			request_for(&playlist_path),
			&out_dir,
			no_base_options(false),
		);
		let report = &materialized.report;
		assert_single_review_unit(
			&materialized,
			"common/only.txt",
			MergeDisposition::Copy,
			Some("common/only.txt"),
			"copied unchanged from the selected contributor",
		);
		assert_eq!(report.status, MergeReportStatus::Ready);
		assert_eq!(report.manual_conflict_count, 0);
		assert_eq!(report.generated_file_count, 0);
		assert_eq!(report.copied_file_count, 1);
		assert_eq!(report.overlay_file_count, 0);

		let descriptor =
			fs::read_to_string(out_dir.join(MERGED_MOD_DESCRIPTOR_PATH)).expect("read descriptor");
		assert!(descriptor.contains("name=\"playlist (active) (Merged)\""));
		assert!(descriptor.contains("# Source playset: "));
		assert!(!descriptor.contains("remote_file_id"));
		assert!(!descriptor.contains("supported_version"));
		assert_eq!(
			fs::read_to_string(out_dir.join("common/only.txt")).expect("read copied file"),
			"from-a\n"
		);

		let persisted_report = read_report(&out_dir);
		assert_eq!(persisted_report.status, report.status);
		assert_eq!(persisted_report.copied_file_count, 1);
	}

	#[test]
	fn generated_descriptor_emits_sorted_unique_module_replacement_prefixes() {
		let temp = TempDir::new().expect("temp dir");
		let descriptor_path = temp.path().join("descriptor.mod");
		let replace_prefixes = BTreeSet::from([
			game_path("common/governments"),
			game_path("common/advisortypes"),
		]);

		super::io::write_generated_descriptor(
			temp.path(),
			&temp.path().join("playlist.json"),
			"test",
			&replace_prefixes,
			&descriptor_path,
		)
		.expect("write generated descriptor");

		let descriptor = fs::read_to_string(descriptor_path).expect("read descriptor");
		let replace_lines = descriptor
			.lines()
			.filter(|line| line.starts_with("replace_path="))
			.collect::<Vec<_>>();
		assert_eq!(
			replace_lines,
			vec![
				"replace_path=\"common/advisortypes\"",
				"replace_path=\"common/governments\"",
			]
		);
	}

	#[test]
	fn force_never_commits_a_malformed_definition_module_placeholder() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("playlist.json");
		let mod_a = temp.path().join("government-a");
		let mod_b = temp.path().join("government-b");
		let out_dir = temp.path().join("out");
		write_dlc_load(
			&playlist_path,
			&[("government-a", "A"), ("government-b", "B")],
		);
		write_descriptor(&mod_a, "government-a");
		write_descriptor(&mod_b, "government-b");
		write_file(
			&mod_a,
			"common/governments/a.txt",
			"government_a = { basic_reform = reform_a }\n",
		);
		write_file(
			&mod_b,
			"common/governments/b.txt",
			"unexpected_item\ngovernment_b = { basic_reform = reform_b }\n",
		);

		let materialized = run_materialization_with_review(
			request_for(&playlist_path),
			&out_dir,
			no_base_options(true),
		);
		let report = &materialized.report;
		let module_path = "common/governments/zzz_foch_governments.txt";
		let unit = &materialized.review.units()[0];
		assert_eq!(materialized.review.units().len(), 1);
		assert_eq!(unit.path.as_str(), module_path);
		assert_eq!(unit.disposition, MergeDisposition::UnsupportedInput);
		assert_eq!(unit.output_path, None);
		assert!(
			unit.summary
				.starts_with("failed to load definition module:"),
			"module review must expose the real failure: {}",
			unit.summary
		);

		assert_eq!(report.status, MergeReportStatus::PartialSuccess);
		assert_eq!(report.manual_conflict_count, 0);
		assert_eq!(report.unsupported_input_count, 1);
		assert_eq!(report.engine_failure_count, 0);
		assert_eq!(
			report.conflict_resolutions[0].deferred_reason,
			DeferredUnitReason::UnsupportedInput
		);
		assert_eq!(report.definition_module_count, 1);
		assert_eq!(report.definition_module_generated_count, 0);
		assert_eq!(report.definition_module_blocked_count, 1);
		assert!(
			!out_dir
				.join("common/governments/zzz_foch_governments.txt")
				.exists()
		);
		let descriptor =
			fs::read_to_string(out_dir.join(MERGED_MOD_DESCRIPTOR_PATH)).expect("read descriptor");
		assert!(!descriptor.contains("replace_path=\"common/governments\""));
	}

	#[test]
	fn definition_module_backend_failure_exposes_its_failure_summary() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("playlist.json");
		let mod_a = temp.path().join("government-a");
		let mod_b = temp.path().join("government-b");
		let out_dir = temp.path().join("out");
		write_dlc_load(
			&playlist_path,
			&[("government-a", "A"), ("government-b", "B")],
		);
		write_descriptor(&mod_a, "government-a");
		write_descriptor(&mod_b, "government-b");
		write_file(
			&mod_a,
			"common/governments/a.txt",
			"government_a = { basic_reform = reform_a }\n",
		);
		write_file(
			&mod_b,
			"common/governments/b.txt",
			"government_b = { basic_reform = reform_b }\n",
		);
		let mut options = no_base_options(false);
		options.backend = Box::new(FailingStructuralBackend { panic: false });

		let materialized =
			run_materialization_with_review(request_for(&playlist_path), &out_dir, options);
		let units = materialized.review.units();
		assert_eq!(units.len(), 1);
		let unit = &units[0];
		assert_eq!(unit.disposition, MergeDisposition::EngineFailure);
		assert_eq!(unit.output_path, None);
		assert!(
			unit.summary
				.contains("controlled structural backend failure"),
			"module review must expose the backend failure: {}",
			unit.summary
		);
		assert_eq!(materialized.report.engine_failure_count, 1);
	}

	#[cfg(not(any(target_os = "windows", target_os = "redox")))]
	#[test]
	fn database_reset_only_mod_participates_in_definition_module_merge() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("playlist.json");
		let mod_a = temp.path().join("government-a");
		let reset_mod = temp.path().join("government-reset");
		let mod_c = temp.path().join("government-c");
		let out_dir = temp.path().join("out");
		write_dlc_load(
			&playlist_path,
			&[
				("government-a", "A"),
				("government-reset", "Reset"),
				("government-c", "C"),
			],
		);
		write_descriptor(&mod_a, "government-a");
		write_descriptor(&reset_mod, "government-reset");
		fs::write(
			reset_mod.join("descriptor.mod"),
			"name=\"government-reset\"\nreplace_path=\"common/governments\"\n",
		)
		.expect("write reset descriptor");
		write_descriptor(&mod_c, "government-c");
		write_file(
			&mod_a,
			"common/governments/a.txt",
			"removed_by_reset = { basic_reform = old_reform }\n",
		);
		write_file(
			&mod_c,
			"common/governments/c.txt",
			"survives_reset = { basic_reform = new_reform }\n",
		);
		write_file(
			&out_dir,
			"common/governments/stale-sibling.txt",
			"stale = yes\n",
		);
		fs::write(
			out_dir.join(MERGED_MOD_DESCRIPTOR_PATH),
			"stale descriptor\n",
		)
		.expect("write stale descriptor");
		write_file(temp.path(), "eu4-game/version.txt", "1.37.5\n");

		let materialized = run_materialization_with_review(
			request_for(&playlist_path),
			&out_dir,
			no_base_options(false),
		);
		let report = &materialized.report;
		assert_eq!(
			materialized.review.units()[0].id,
			"module:CGovernmentDataBase/CGovernmentDataBase"
		);
		assert_single_review_unit(
			&materialized,
			"common/governments/zzz_foch_governments.txt",
			MergeDisposition::Safe,
			Some("common/governments/zzz_foch_governments.txt"),
			"merged the complete definition module safely",
		);

		assert_eq!(report.status, MergeReportStatus::Ready);
		assert_eq!(report.definition_module_count, 1);
		assert_eq!(report.definition_module_generated_count, 1);
		assert_eq!(report.definition_module_blocked_count, 0);
		let output =
			fs::read_to_string(out_dir.join("common/governments/zzz_foch_governments.txt"))
				.expect("read module output");
		assert!(output.contains("survives_reset"), "output: {output}");
		assert!(!output.contains("removed_by_reset"), "output: {output}");
		assert!(
			!out_dir
				.join("common/governments/stale-sibling.txt")
				.exists()
		);
		let descriptor =
			fs::read_to_string(out_dir.join(MERGED_MOD_DESCRIPTOR_PATH)).expect("read descriptor");
		assert!(descriptor.contains("replace_path=\"common/governments\""));
		assert!(
			descriptor.contains(&format!("path=\"{}\"", descriptor_path_value(&out_dir))),
			"descriptor must identify the final output directory: {descriptor}"
		);
		assert!(!descriptor.contains("foch-staging"));
	}

	#[cfg(not(any(target_os = "windows", target_os = "redox")))]
	#[test]
	fn reset_only_mod_commits_overlay_module_replacement() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("playlist.json");
		let mod_a = temp.path().join("powerprojection-a");
		let reset_mod = temp.path().join("powerprojection-reset");
		let mod_c = temp.path().join("powerprojection-c");
		let out_dir = temp.path().join("out");
		write_dlc_load(
			&playlist_path,
			&[
				("powerprojection-a", "A"),
				("powerprojection-reset", "Reset"),
				("powerprojection-c", "C"),
			],
		);
		write_descriptor(&mod_a, "powerprojection-a");
		write_descriptor(&reset_mod, "powerprojection-reset");
		fs::write(
			reset_mod.join("descriptor.mod"),
			"name=\"powerprojection-reset\"\nreplace_path=\"common/powerprojection\"\n",
		)
		.expect("write reset descriptor");
		write_descriptor(&mod_c, "powerprojection-c");
		write_file(
			&mod_a,
			"common/powerprojection/a.txt",
			"removed_by_reset = { yearly_decay = 1 }\n",
		);
		write_file(
			&mod_c,
			"common/powerprojection/c.txt",
			"survives_reset = { yearly_decay = 2 }\n",
		);

		let report = run_materialization_test(
			request_for(&playlist_path),
			&out_dir,
			no_base_options(false),
		)
		.expect("materialize reset overlay module");

		assert_eq!(report.status, MergeReportStatus::Ready);
		assert_eq!(report.definition_module_count, 1);
		assert_eq!(report.definition_module_generated_count, 1);
		let output =
			fs::read_to_string(out_dir.join("common/powerprojection/zzz_foch_powerprojection.txt"))
				.expect("read overlay module output");
		assert!(output.contains("survives_reset"), "output: {output}");
		assert!(!output.contains("removed_by_reset"), "output: {output}");
		let descriptor =
			fs::read_to_string(out_dir.join(MERGED_MOD_DESCRIPTOR_PATH)).expect("read descriptor");
		assert!(
			descriptor.contains("replace_path=\"common/powerprojection\""),
			"descriptor: {descriptor}"
		);
		let plan = read_plan(&out_dir);
		assert!(matches!(
			&plan_entry_for(
				&plan,
				"common/powerprojection/zzz_foch_powerprojection.txt"
			)
			.target,
			MergePlanTarget::Module { outputs, .. }
				if outputs[0].replace_prefix().map(GamePath::as_str) == Some("common/powerprojection")
		));
	}

	#[test]
	fn ignore_replace_path_keeps_pre_reset_definition_module_content() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("playlist.json");
		let mod_a = temp.path().join("government-a");
		let reset_mod = temp.path().join("government-reset");
		let mod_c = temp.path().join("government-c");
		let out_dir = temp.path().join("out");
		write_dlc_load(
			&playlist_path,
			&[
				("government-a", "A"),
				("government-reset", "Reset"),
				("government-c", "C"),
			],
		);
		write_descriptor(&mod_a, "government-a");
		write_descriptor(&reset_mod, "government-reset");
		fs::write(
			reset_mod.join("descriptor.mod"),
			"name=\"government-reset\"\nreplace_path=\"common/governments\"\n",
		)
		.expect("write reset descriptor");
		write_descriptor(&mod_c, "government-c");
		write_file(
			&mod_a,
			"common/governments/a.txt",
			"kept_when_ignored = { basic_reform = old_reform }\n",
		);
		write_file(
			&mod_c,
			"common/governments/c.txt",
			"later_definition = { basic_reform = new_reform }\n",
		);
		let mut options = no_base_options(false);
		options.ignore_replace_path = true;

		let report = run_materialization_test(request_for(&playlist_path), &out_dir, options)
			.expect("materialize ignored reset module");

		assert_eq!(report.status, MergeReportStatus::Ready);
		let output =
			fs::read_to_string(out_dir.join("common/governments/zzz_foch_governments.txt"))
				.expect("read module output");
		assert!(output.contains("kept_when_ignored"), "output: {output}");
		assert!(output.contains("later_definition"), "output: {output}");
	}

	#[test]
	fn overlay_materialization_copies_only_the_highest_precedence_file() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("playlist.json");
		let mod_a = temp.path().join("2001");
		let mod_b = temp.path().join("2002");
		let out_dir = temp.path().join("out");

		write_dlc_load(&playlist_path, &[("2001", "A"), ("2002", "B")]);
		write_descriptor(&mod_a, "mod-a");
		write_descriptor(&mod_b, "mod-b");
		write_file(&mod_a, "common/overlay.txt", "from-a\n");
		write_file(&mod_b, "common/overlay.txt", "from-b\n");

		let materialized = run_materialization_with_review(
			request_for(&playlist_path),
			&out_dir,
			no_base_options(false),
		);
		let report = &materialized.report;
		assert_single_review_unit(
			&materialized,
			"common/overlay.txt",
			MergeDisposition::Copy,
			Some("common/overlay.txt"),
			"copied the highest-precedence contributor",
		);
		assert_eq!(report.status, MergeReportStatus::Ready);
		assert_eq!(report.overlay_file_count, 1);
		assert_eq!(report.copied_file_count, 0);
		assert_eq!(report.generated_file_count, 0);
		assert_eq!(
			fs::read_to_string(out_dir.join("common/overlay.txt")).expect("read overlay output"),
			"from-b\n"
		);
	}

	#[test]
	fn localisation_language_mismatch_is_reviewed_as_a_winner_copy() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("playlist.json");
		let mod_a = temp.path().join("localisation-a");
		let mod_b = temp.path().join("localisation-b");
		let out_dir = temp.path().join("out");
		let target = "localisation/review_l_english.yml";

		write_dlc_load(
			&playlist_path,
			&[("localisation-a", "A"), ("localisation-b", "B")],
		);
		write_descriptor(&mod_a, "localisation-a");
		write_descriptor(&mod_b, "localisation-b");
		write_file(&mod_a, target, "l_english:\n review_key:0 \"English\"\n");
		write_file(&mod_b, target, "l_french:\n review_key:0 \"French\"\n");

		let materialized = run_materialization_with_review(
			request_for(&playlist_path),
			&out_dir,
			no_base_options(false),
		);
		assert_single_review_unit(
			&materialized,
			target,
			MergeDisposition::Copy,
			Some(target),
			"localisation languages differed; copied the highest-precedence contributor",
		);
		assert_eq!(
			fs::read_to_string(out_dir.join(target)).expect("read localisation fallback"),
			"l_french:\n review_key:0 \"French\"\n"
		);
	}

	#[test]
	fn binary_overlap_resolved_by_last_writer_overlay() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("playlist.json");
		let mod_a = temp.path().join("4001");
		let mod_b = temp.path().join("4002");
		let out_dir = temp.path().join("out");

		write_dlc_load(&playlist_path, &[("4001", "A"), ("4002", "B")]);
		write_descriptor(&mod_a, "mod-a");
		write_descriptor(&mod_b, "mod-b");
		// Binary overlap → LastWriterOverlay (highest-precedence wins, mirroring
		// the game's runtime load order)
		write_file(&mod_a, "pdx_browser/overlap.bin", [0u8, 1, 2, 3]);
		write_file(&mod_b, "pdx_browser/overlap.bin", [4u8, 5, 6, 7]);

		let report = run_materialization_test(
			request_for(&playlist_path),
			&out_dir,
			no_base_options(false),
		)
		.expect("materialize");
		assert_eq!(report.manual_conflict_count, 0);
		assert_eq!(report.overlay_file_count, 1);
		assert!(out_dir.join(MERGED_MOD_DESCRIPTOR_PATH).exists());
		// Last-writer wins: mod B's bytes
		let copied = fs::read(out_dir.join("pdx_browser/overlap.bin")).expect("read overlay");
		assert_eq!(copied, vec![4u8, 5, 6, 7]);
		assert!(out_dir.join(MERGE_PLAN_ARTIFACT_PATH).exists());
		assert!(out_dir.join(MERGE_REPORT_ARTIFACT_PATH).exists());

		let plan = read_plan(&out_dir);
		let entry = plan_entry_for(&plan, "pdx_browser/overlap.bin");
		assert!(entry.winner.is_some());
	}

	#[cfg(not(any(target_os = "windows", target_os = "redox")))]
	#[test]
	fn unresolved_structural_merge_defers_conflict_and_commits_partial_output() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("playlist.json");
		let out_dir = temp.path().join("out");
		stage_dag_genuine_conflict(
			&playlist_path,
			&temp.path().join("9101"),
			&temp.path().join("9102"),
			&temp.path().join("9103"),
		);
		write_file(
			&out_dir,
			"common/governments/stale-module.txt",
			"stale = yes\n",
		);
		fs::write(
			out_dir.join(MERGED_MOD_DESCRIPTOR_PATH),
			"stale descriptor\n",
		)
		.expect("write stale descriptor");

		let report = run_materialization_test(
			request_for(&playlist_path),
			&out_dir,
			no_base_options(false),
		)
		.expect("materialize");

		assert_eq!(report.status, MergeReportStatus::PartialSuccess);
		assert_eq!(report.manual_conflict_count, 1);
		assert!(!out_dir.join(DAG_CONFLICT_PATH).exists());
		assert!(out_dir.join(MERGED_MOD_DESCRIPTOR_PATH).exists());
		assert!(!out_dir.join("common/governments/stale-module.txt").exists());
		assert!(out_dir.join(MERGE_PLAN_ARTIFACT_PATH).is_file());
		assert!(out_dir.join(MERGE_REPORT_ARTIFACT_PATH).is_file());
		assert_eq!(report.conflict_resolutions.len(), 1);
		let resolution = &report.conflict_resolutions[0];
		assert!(resolution.reason.contains("unresolved conflict"));
		assert_eq!(resolution.leaf_conflicts.len(), 1);
		assert_eq!(resolution.leaf_conflicts[0].address_key, "group");
	}

	#[cfg(not(any(target_os = "windows", target_os = "redox")))]
	#[test]
	fn fatal_materialization_replaces_old_output_with_metadata_only() {
		let temp = TempDir::new().expect("temp dir");
		let missing_playlist = temp.path().join("missing-playlist.json");
		let out_dir = temp.path().join("out");
		write_file(
			&out_dir,
			"common/governments/stale-module.txt",
			"stale = yes\n",
		);
		fs::write(
			out_dir.join(MERGED_MOD_DESCRIPTOR_PATH),
			"stale descriptor\n",
		)
		.expect("write stale descriptor");

		let report = run_materialization_test(
			request_for(&missing_playlist),
			&out_dir,
			no_base_options(false),
		)
		.expect("commit fatal metadata");

		assert_eq!(report.status, MergeReportStatus::Fatal);
		assert!(!out_dir.join(MERGED_MOD_DESCRIPTOR_PATH).exists());
		assert!(!out_dir.join("common/governments/stale-module.txt").exists());
		assert!(out_dir.join(MERGE_PLAN_ARTIFACT_PATH).is_file());
		assert!(out_dir.join(MERGE_REPORT_ARTIFACT_PATH).is_file());
	}

	#[test]
	fn force_mode_writes_manual_marker_for_unresolved_structural_merge() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("playlist.json");
		let out_dir = temp.path().join("out");
		stage_dag_genuine_conflict(
			&playlist_path,
			&temp.path().join("9101"),
			&temp.path().join("9102"),
			&temp.path().join("9103"),
		);

		let report =
			run_materialization_test(request_for(&playlist_path), &out_dir, no_base_options(true))
				.expect("materialize");

		assert_eq!(report.status, MergeReportStatus::PartialSuccess);
		assert_eq!(report.manual_conflict_count, 1);
		assert_eq!(report.generated_file_count, 1);
		let marker = fs::read_to_string(out_dir.join(DAG_CONFLICT_PATH)).expect("read marker");
		assert!(marker.starts_with("FOCH_MERGE_CONFLICT"));
		assert!(marker.contains("unresolved conflict"));
	}

	#[test]
	fn downstream_mod_resolves_upstream_sibling_conflict() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("playlist.json");
		let out_dir = temp.path().join("out");
		// Mod C declares deps on both A and B and writes its own value at the
		// same address. The DAG topo walk should recognize C as a downstream
		// override of the A/B sibling-overwrite conflict and emit C's value
		// without invoking a manual marker.
		stage_dag_downstream_conflict(
			&playlist_path,
			&temp.path().join("9101"),
			&temp.path().join("9102"),
			&temp.path().join("9103"),
			&temp.path().join("9104"),
		);

		let report = run_materialization_test(
			request_for(&playlist_path),
			&out_dir,
			no_base_options(false),
		)
		.expect("materialize");

		assert_eq!(report.status, MergeReportStatus::Ready);
		assert_eq!(report.manual_conflict_count, 0);
		assert_eq!(report.generated_file_count, 1);
		let output =
			fs::read_to_string(out_dir.join(DAG_CONFLICT_PATH)).expect("read merged output");
		// C's value wins via downstream override, no foch:conflict marker.
		assert!(
			output.contains("cost = gamma"),
			"expected mod C's gamma value to win, got:\n{output}"
		);
		assert!(!output.contains("# foch:conflict"));
		// One downstream-override resolution should be recorded.
		let downstream = report
			.handler_resolutions
			.iter()
			.find(|r| r.action == "downstream_override");
		assert!(
			downstream.is_some(),
			"expected downstream_override handler resolution, got {:?}",
			report.handler_resolutions
		);
	}

	#[test]
	fn force_mode_with_only_safe_overlaps_succeeds() {
		let temp = TempDir::new().expect("temp dir");
		let playlist_path = temp.path().join("playlist.json");
		let mod_a = temp.path().join("5001");
		let mod_b = temp.path().join("5002");
		let out_dir = temp.path().join("out");

		write_dlc_load(&playlist_path, &[("5001", "A"), ("5002", "B")]);
		write_descriptor(&mod_a, "mod-a");
		write_descriptor(&mod_b, "mod-b");
		// Binary overlaps now resolve cleanly via LastWriterOverlay → no manual
		// conflicts left for --force to handle.
		write_file(&mod_a, "pdx_browser/overlap.bin", [0u8, 1, 2, 3]);
		write_file(&mod_b, "pdx_browser/overlap.bin", [4u8, 5, 6, 7]);
		write_file(&mod_a, "pdx_browser/icon.png", [8u8, 9, 10]);
		write_file(&mod_b, "pdx_browser/icon.png", [11u8, 12, 13]);
		write_file(&mod_b, "common/safe.txt", "safe\n");

		let report =
			run_materialization_test(request_for(&playlist_path), &out_dir, no_base_options(true))
				.expect("materialize");
		assert_eq!(report.manual_conflict_count, 0);
		assert_eq!(report.overlay_file_count, 2);
		assert!(out_dir.join(MERGED_MOD_DESCRIPTOR_PATH).exists());
		assert_eq!(
			fs::read_to_string(out_dir.join("common/safe.txt")).expect("read copied safe file"),
			"safe\n"
		);
		assert!(out_dir.join("pdx_browser/overlap.bin").exists());
		assert!(out_dir.join("pdx_browser/icon.png").exists());
	}

	fn salt_of(map: &ResolutionMap) -> String {
		super::resolution_map_cache_salt(map).expect("a salted resolution map")
	}

	fn by_file_salt(file: &str, decision: ResolutionDecision) -> String {
		salt_of(&ResolutionMap {
			by_file: BTreeMap::from([(game_path(file), decision)]),
			..ResolutionMap::default()
		})
	}

	/// The resolution salt keys the base and diff caches, so resolutions
	/// that differ must never share one, and a map with no resolutions must
	/// leave the cache key as it is.
	#[test]
	fn the_resolution_cache_salt_separates_every_resolution() {
		assert_eq!(
			super::resolution_map_cache_salt(&ResolutionMap::default()),
			None
		);
		assert_eq!(
			super::cache_game_version_with_resolution_salt("1.37", &ResolutionMap::default()),
			"1.37"
		);

		let keep = || ResolutionDecision::KeepExisting;
		// A `-` in a name against a directory: distinct game paths.
		assert_ne!(
			by_file_salt("events/a-b.txt", keep()),
			by_file_salt("events/a/b.txt", keep())
		);
		let manual = PathBuf::from("manual/x.txt");
		assert_ne!(
			by_file_salt("events/a.txt", ResolutionDecision::UseFile(manual.clone())),
			by_file_salt("events/a.txt", ResolutionDecision::UseLiveFile(manual))
		);
		assert_ne!(
			by_file_salt("events/a.txt", ResolutionDecision::PreferCandidate(1)),
			by_file_salt("events/a.txt", ResolutionDecision::PreferCandidate(2))
		);
		// On Unix `manual\x.txt` is one name, another file than `manual/x.txt`.
		#[cfg(unix)]
		assert_ne!(
			by_file_salt(
				"events/a.txt",
				ResolutionDecision::UseFile(PathBuf::from(r"manual\x.txt"))
			),
			by_file_salt(
				"events/a.txt",
				ResolutionDecision::UseFile(PathBuf::from("manual/x.txt"))
			)
		);
		// The same selector text in another section is another resolution.
		assert_ne!(
			by_file_salt("ab12cd34", keep()),
			salt_of(&ResolutionMap {
				by_conflict_id: BTreeMap::from([("ab12cd34".to_string(), keep())]),
				..ResolutionMap::default()
			})
		);

		let salted = super::cache_game_version_with_resolution_salt(
			"1.37",
			&ResolutionMap {
				by_file: BTreeMap::from([(
					game_path("events/PirateEvents.txt"),
					ResolutionDecision::PreferMod("1234567890".to_string()),
				)]),
				by_conflict_id: BTreeMap::from([(
					"ab12cd34".to_string(),
					ResolutionDecision::PreferCandidate(0),
				)]),
				mod_priority_boost: BTreeMap::from([("1234567890".to_string(), 100)]),
				..ResolutionMap::default()
			},
		);
		assert_eq!(
			salted,
			"1.37 resolutions:04f30d8a20c2d53af9d9e1522c787606ff5923db746f5628e3976bde57b4a86a"
		);
	}

	fn copy_contributor(
		mod_id: &str,
		root: PathBuf,
		precedence: usize,
	) -> ResolvedInputContributor {
		test_contributor_with_path(mod_id, root, "events/a.txt", precedence, false, false)
	}

	fn planned_as(
		contributor: &ResolvedInputContributor,
		source_path: &str,
	) -> MergePlanContributor {
		MergePlanContributor {
			mod_id: contributor.mod_id.clone(),
			source_path: source_path.to_string(),
			precedence: contributor.precedence,
			is_base_game: contributor.is_base_game,
		}
	}

	fn copy_entry(winner: MergePlanContributor) -> MergePlanEntry {
		MergePlanEntry {
			target: MergePlanTarget::File {
				path: game_path("events/a.txt"),
			},
			strategy: MergePlanStrategy::CopyThrough,
			contributors: vec![winner.clone()],
			winner: Some(winner),
			notes: Vec::new(),
		}
	}

	/// On disk: two contributor roots, `a\b` as one Unix name and `a/b` as
	/// two, hold different bytes for one game path and render as the same
	/// text. Each planned winner's own bytes are copied, whatever the plan
	/// displays as its source.
	#[cfg(unix)]
	#[test]
	fn copy_winner_file_copies_the_planned_contributor_when_physical_spellings_fold_together() {
		let temp = TempDir::new().expect("temp dir");
		let contributors = [
			copy_contributor("backslash", temp.path().join(r"a\b"), 1),
			copy_contributor("nested", temp.path().join("a").join("b"), 2),
		];
		for (contributor, content) in contributors.iter().zip(["backslash\n", "nested\n"]) {
			let source = contributor.absolute_path();
			fs::create_dir_all(source.parent().expect("source parent")).expect("create source");
			fs::write(&source, content).expect("write source");
		}
		let folded_source = temp.path().join("a/b/events/a.txt").display().to_string();
		let mut input = input_with_contributor("events/a.txt", contributors[0].clone());
		input
			.file_inventory
			.insert(game_path("events/a.txt"), contributors.to_vec());

		for (contributor, content) in contributors.iter().zip(["backslash\n", "nested\n"]) {
			let out_dir = temp.path().join(format!("out-{}", contributor.mod_id));
			super::io::copy_winner_file(
				&input,
				&copy_entry(planned_as(contributor, &folded_source)),
				&out_dir,
			)
			.expect("copy the planned winner");
			assert_eq!(
				fs::read_to_string(out_dir.join("events").join("a.txt")).expect("read copy"),
				content,
				"{}",
				contributor.mod_id
			);
		}
	}

	/// A plan whose winner no inventory contributor answers to fails, and the
	/// message names the selector that did not match and the output path.
	#[test]
	fn copy_winner_file_names_a_winner_missing_from_the_inventory() {
		let temp = TempDir::new().expect("temp dir");
		let present = copy_contributor("present", temp.path().join("present"), 1);
		let input = input_with_contributor("events/a.txt", present.clone());
		let mut missing = planned_as(&present, "/mods/present/events/a.txt");
		missing.mod_id = "absent".to_string();
		missing.precedence = 7;

		let error = super::io::copy_winner_file(&input, &copy_entry(missing), temp.path())
			.expect_err("no contributor answers to the winner");
		let MergeError::Validation { message, .. } = &error else {
			panic!("expected a validation error, got {error}");
		};
		assert!(
			message.contains("winner absent at precedence 7"),
			"{message}"
		);
		assert!(message.contains("events/a.txt"), "{message}");
		assert!(!temp.path().join("events").exists());
	}
}
