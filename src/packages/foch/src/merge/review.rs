mod conflicts;
mod provenance;

use super::conflict_view::ConflictView;
use super::error::{MergeError, MergeErrorSubject};
use super::events::{PlannedUnit, ReviewEvent, ReviewFinish, ValidationPatch};
use crate::game::eu4::content::eu4;
use crate::model::{
	GamePath, GamePathBuf, HandlerResolutionRecord, MergePlanContributor, MergePlanEntry,
	MergePlanResult, MergePlanStrategy, MergePlanTarget, MergeReport,
	MergeReportConflictResolution,
};
pub use conflicts::{
	AddressNode, ConflictCandidate, ConflictChoice, ConflictContributor, ConflictLeaf,
	DecisionAction, DecisionOption, DecisionPoint, DecisionScope, UnitConflicts,
};
pub(crate) use provenance::PlaysetProvenance;
pub use provenance::{DependencyStatus, MergeReviewDependency, MergeReviewMod};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub const MERGE_REVIEW_SCHEMA: &str = "foch.merge_review.v1";

/// The name the review gives the base-game contributor.
pub(crate) const BASE_GAME_DISPLAY_NAME: &str = "Europa Universalis IV";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeDisposition {
	Safe,
	Copy,
	NeedsUserChoice,
	UnsupportedInput,
	EngineFailure,
	Deferred,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeUnitKind {
	File,
	DefinitionModule,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MergeReviewContributor {
	pub mod_id: String,
	pub name: String,
	/// The contributor's physical files, rendered for display.
	pub source_paths: Vec<String>,
	pub precedence: usize,
	pub is_base_game: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MergeUnitOutcome {
	/// The unit's stable key: `file:{path}` for a file, or
	/// `module:{family}/{module}` for a definition module.
	pub id: String,
	pub path: GamePathBuf,
	pub family: String,
	pub kind: MergeUnitKind,
	pub disposition: MergeDisposition,
	pub strategy: String,
	pub summary: String,
	pub output_path: Option<GamePathBuf>,
	/// Every file this unit wrote, in plan order. A unit that writes several
	/// files — an EU4 database fed by more than one directory — commits all of
	/// them or none, so this is empty exactly when `output_path` is `None`.
	pub output_paths: Vec<GamePathBuf>,
	/// Contributors in ascending precedence: the last one wins where nothing
	/// merges them.
	pub contributors: Vec<MergeReviewContributor>,
	pub notes: Vec<String>,
	/// Ids of this unit's leaf conflicts, each one decision point.
	pub conflict_ids: Vec<String>,
	/// Decisions a configured resolution or handler already made here.
	pub handler_resolutions: Vec<HandlerResolutionRecord>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct MergeReviewSummary {
	pub total: usize,
	pub safe: usize,
	pub copy: usize,
	pub needs_user_choice: usize,
	pub unsupported_input: usize,
	pub engine_failure: usize,
	pub deferred: usize,
}

/// The review of an analyzed merge: every unit with its ordered contributors
/// and outcome, the playset's mods and the dependency edges that order them,
/// each deferred unit's conflict tree with the competing candidates, and
/// every decision point. Its JSON is what exports and review frontends read.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MergeReview {
	schema: String,
	summary: MergeReviewSummary,
	/// Playset mods in playset order, then any base game contributor.
	mods: Vec<MergeReviewMod>,
	dependencies: Vec<MergeReviewDependency>,
	units: Vec<MergeUnitOutcome>,
	/// One entry per unit with leaf conflicts, in review order.
	conflicts: Vec<UnitConflicts>,
	/// Every decision point, in review order and then address order.
	decisions: Vec<DecisionPoint>,
	#[serde(skip)]
	by_id: BTreeMap<String, usize>,
}

impl MergeReview {
	pub fn schema(&self) -> &str {
		&self.schema
	}

	pub fn summary(&self) -> &MergeReviewSummary {
		&self.summary
	}

	pub fn mods(&self) -> &[MergeReviewMod] {
		&self.mods
	}

	pub fn dependencies(&self) -> &[MergeReviewDependency] {
		&self.dependencies
	}

	pub fn units(&self) -> &[MergeUnitOutcome] {
		&self.units
	}

	pub fn unit(&self, id: &str) -> Option<&MergeUnitOutcome> {
		self.by_id.get(id).map(|index| &self.units[*index])
	}

	pub fn conflicts(&self) -> &[UnitConflicts] {
		&self.conflicts
	}

	pub fn decisions(&self) -> &[DecisionPoint] {
		&self.decisions
	}
}

impl<'de> Deserialize<'de> for MergeReview {
	fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		#[derive(Deserialize)]
		struct Fields {
			schema: String,
			summary: MergeReviewSummary,
			mods: Vec<MergeReviewMod>,
			dependencies: Vec<MergeReviewDependency>,
			units: Vec<MergeUnitOutcome>,
			conflicts: Vec<UnitConflicts>,
			decisions: Vec<DecisionPoint>,
		}
		let fields = Fields::deserialize(deserializer)?;
		let mut by_id = BTreeMap::new();
		for (index, unit) in fields.units.iter().enumerate() {
			if by_id.insert(unit.id.clone(), index).is_some() {
				return Err(serde::de::Error::custom(format!(
					"duplicate review unit id `{}`",
					unit.id
				)));
			}
		}
		Ok(Self {
			schema: fields.schema,
			summary: fields.summary,
			mods: fields.mods,
			dependencies: fields.dependencies,
			units: fields.units,
			conflicts: fields.conflicts,
			decisions: fields.decisions,
			by_id,
		})
	}
}

pub(super) struct UnitOutcomeLedger {
	units: Vec<Option<MergeUnitOutcome>>,
	by_id: BTreeMap<String, usize>,
	conflicts: BTreeMap<String, AttachedConflicts>,
	log: Vec<ReviewEvent>,
	published: usize,
}

/// Where a deferred unit's leaf conflicts sit and their rendered candidates.
/// A definition module reports its conflicts under its primary output, but
/// they belong to the namespace that conflicted, whose path their ids and any
/// file or directory resolution are keyed by.
struct AttachedConflicts {
	file: GamePathBuf,
	views: Vec<ConflictView>,
}

impl UnitOutcomeLedger {
	pub(super) fn outcome(&self, entry: &MergePlanEntry) -> Result<&MergeUnitOutcome, MergeError> {
		let id = stable_unit_id(entry)?;
		self.by_id
			.get(&id)
			.and_then(|index| self.units[*index].as_ref())
			.ok_or_else(|| {
				invariant(
					entry.output_path(),
					"adaptation requires a resolved review unit",
				)
			})
	}

	/// Withdraw a locally resolved unit when its cross-unit prerequisites fail.
	/// Preserve original failures, while safe dependent units become reviewable.
	pub(super) fn withhold_dependency(
		&mut self,
		entry: &MergePlanEntry,
		reason: &str,
	) -> Result<(), MergeError> {
		let id = stable_unit_id(entry)?;
		if !self.by_id.contains_key(&id) {
			return Err(invariant(
				entry.output_path(),
				"unknown adaptation review unit",
			));
		}
		self.apply_withhold(&id, reason)?;
		self.log.push(ReviewEvent::Withheld {
			id,
			reason: reason.to_owned(),
		});
		Ok(())
	}

	/// Keep the file a deferred unit's conflicts sit in and their rendered
	/// candidates for review.
	pub(super) fn attach_conflicts(
		&mut self,
		entry: &MergePlanEntry,
		file: GamePathBuf,
		views: Vec<ConflictView>,
	) -> Result<(), MergeError> {
		let id = stable_unit_id(entry)?;
		if !self.by_id.contains_key(&id) {
			return Err(invariant(
				entry.output_path(),
				format!("unknown review unit `{id}`"),
			));
		}
		self.conflicts.insert(
			id.clone(),
			AttachedConflicts {
				file: file.clone(),
				views: views.clone(),
			},
		);
		self.log.push(ReviewEvent::Conflicts { id, file, views });
		Ok(())
	}

	pub(super) fn from_plan(plan: &MergePlanResult) -> Result<Self, MergeError> {
		let mut by_id = BTreeMap::new();
		let mut output_paths = BTreeSet::new();
		let mut units = Vec::with_capacity(plan.paths.len());
		let mut planned = Vec::with_capacity(plan.paths.len());
		for (index, entry) in plan.paths.iter().enumerate() {
			let id = stable_unit_id(entry)?;
			let index_u32 = u32::try_from(index).map_err(|_| {
				invariant(entry.output_path(), "review plan is too large to record")
			})?;
			planned.push(PlannedUnit {
				index: index_u32,
				id: id.clone(),
				contributors: review_contributors(&entry.contributors),
			});
			if by_id.insert(id.clone(), index).is_some() {
				return Err(invariant(
					entry.output_path(),
					format!("duplicate review unit id `{id}`"),
				));
			}
			// A unit can write more than one file: an EU4 database fed by
			// several directories keeps one output per directory. Every one of
			// them must be unique across the plan, not just the primary.
			for output_path in entry.target.output_paths() {
				if !output_paths.insert(output_path) {
					return Err(invariant(
						output_path,
						format!("duplicate review output path `{output_path}`"),
					));
				}
			}
			units.push(None);
		}
		Ok(Self {
			units,
			by_id,
			conflicts: BTreeMap::new(),
			log: vec![ReviewEvent::Planned { units: planned }],
			published: 0,
		})
	}

	pub(super) fn resolve(
		&mut self,
		entry: &MergePlanEntry,
		disposition: MergeDisposition,
		summary: impl Into<String>,
		output_path: Option<GamePathBuf>,
		additional_notes: impl IntoIterator<Item = String>,
	) -> Result<(), MergeError> {
		self.resolve_written(
			entry,
			disposition,
			summary,
			output_path.into_iter().collect(),
			additional_notes,
		)
	}

	/// Record a unit against the files it actually wrote.
	///
	/// A unit can write one file per contributing directory, and a directory
	/// whose merge is a no-op against vanilla writes none, so what was written
	/// is not derivable from the plan.
	pub(super) fn resolve_written(
		&mut self,
		entry: &MergePlanEntry,
		disposition: MergeDisposition,
		summary: impl Into<String>,
		written_paths: Vec<GamePathBuf>,
		additional_notes: impl IntoIterator<Item = String>,
	) -> Result<(), MergeError> {
		let id = stable_unit_id(entry)?;
		let Some(index) = self.by_id.get(&id).copied() else {
			return Err(invariant(
				entry.output_path(),
				format!("unknown review unit `{id}`"),
			));
		};
		if self.units[index].is_some() {
			return Err(invariant(
				entry.output_path(),
				format!("review unit `{id}` resolved twice"),
			));
		}
		let (kind, family) = unit_kind_and_family(entry);
		let mut notes = entry.notes.clone();
		notes.extend(additional_notes);
		let planned_paths: Vec<&GamePath> = entry.target.output_paths();
		for path in &written_paths {
			if !planned_paths.contains(&path.as_game_path()) {
				return Err(invariant(
					entry.output_path(),
					format!(
						"review output path `{path}` is not one of this unit's planned outputs `{}`",
						planned_paths
							.iter()
							.map(|planned| planned.as_str())
							.collect::<Vec<_>>()
							.join(", ")
					),
				));
			}
		}
		let output_paths: Vec<GamePathBuf> = written_paths;
		let output_path: Option<GamePathBuf> = output_paths.first().cloned();
		let index_u32 = u32::try_from(index)
			.map_err(|_| invariant(entry.output_path(), "review plan is too large to record"))?;
		let outcome = MergeUnitOutcome {
			id: id.clone(),
			path: entry.output_path().to_owned(),
			family,
			kind,
			disposition,
			strategy: strategy_name(entry.strategy).to_string(),
			summary: summary.into(),
			output_paths,
			output_path,
			contributors: review_contributors(&entry.contributors),
			notes,
			conflict_ids: Vec::new(),
			handler_resolutions: Vec::new(),
		};
		self.log.push(ReviewEvent::Unit {
			index: index_u32,
			outcome: Box::new(outcome.clone()),
		});
		self.units[index] = Some(outcome);
		Ok(())
	}

	/// Add notes to a unit that is already resolved.
	pub(super) fn add_notes(
		&mut self,
		entry: &MergePlanEntry,
		notes: impl IntoIterator<Item = String>,
	) -> Result<(), MergeError> {
		let id = stable_unit_id(entry)?;
		let notes = notes.into_iter().collect::<Vec<_>>();
		self.append_notes(&id, &notes)?;
		if !notes.is_empty() {
			self.log.push(ReviewEvent::Notes { id, notes });
		}
		Ok(())
	}

	/// Close the ledger once every unit is resolved and `report` holds the
	/// analysis' conflicts and handler decisions. Production publishes through
	/// [`Self::finish_recording`]; tests use this when they ignore the stream.
	#[cfg(test)]
	pub(super) fn finish(
		self,
		mod_display_names: &HashMap<String, String>,
		report: &MergeReport,
		playset: PlaysetProvenance,
	) -> Result<MergeReview, MergeError> {
		self.finish_recording(mod_display_names, report, playset, &mut |_| {})
	}

	pub(super) fn finish_recording(
		mut self,
		mod_display_names: &HashMap<String, String>,
		report: &MergeReport,
		playset: PlaysetProvenance,
		publish: &mut dyn FnMut(&ReviewEvent),
	) -> Result<MergeReview, MergeError> {
		self.log.push(ReviewEvent::Finish(Box::new(ReviewFinish {
			display_names: mod_display_names
				.iter()
				.map(|(id, name)| (id.clone(), name.clone()))
				.collect(),
			mods: playset.mods.clone(),
			dependencies: playset.dependencies.clone(),
			handler_resolutions: report.handler_resolutions.clone(),
			conflict_resolutions: report.conflict_resolutions.clone(),
		})));
		self.publish_with(publish);
		self.finish_inner(
			mod_display_names,
			&report.handler_resolutions,
			&report.conflict_resolutions,
			playset,
		)
	}

	pub(super) fn publish_with(&mut self, publish: &mut dyn FnMut(&ReviewEvent)) {
		while self.published < self.log.len() {
			publish(&self.log[self.published]);
			self.published += 1;
		}
	}

	fn finish_inner(
		mut self,
		mod_display_names: &HashMap<String, String>,
		handler_resolutions: &[HandlerResolutionRecord],
		conflict_resolutions: &[MergeReportConflictResolution],
		playset: PlaysetProvenance,
	) -> Result<MergeReview, MergeError> {
		for unit in self.units.iter_mut().flatten() {
			for contributor in &mut unit.contributors {
				contributor.name = if contributor.is_base_game {
					BASE_GAME_DISPLAY_NAME.to_string()
				} else {
					mod_display_names
						.get(&contributor.mod_id)
						.cloned()
						.unwrap_or_else(|| contributor.mod_id.clone())
				};
			}
		}
		let mut resolved = Vec::<MergeUnitOutcome>::with_capacity(self.units.len());
		for (index, unit) in self.units.into_iter().enumerate() {
			let Some(unit) = unit else {
				let id = self
					.by_id
					.iter()
					.find_map(|(id, candidate)| (*candidate == index).then_some(id.as_str()))
					.unwrap_or("<unknown>");
				return Err(invariant(
					MergeErrorSubject::Named(id.to_string()),
					format!("review unit `{id}` is still pending"),
				));
			};
			resolved.push(unit);
		}
		let summary = summarize(&resolved);
		let disposition_total = summary.safe
			+ summary.copy
			+ summary.needs_user_choice
			+ summary.unsupported_input
			+ summary.engine_failure
			+ summary.deferred;
		if summary.total != resolved.len() || disposition_total != summary.total {
			return Err(invariant(
				MergeErrorSubject::Named("review".to_string()),
				"review summary does not cover every unit",
			));
		}
		let mut mods = playset.mods;
		let mut base_games = BTreeSet::new();
		for contributor in resolved.iter().flat_map(|unit| &unit.contributors) {
			if contributor.is_base_game && base_games.insert(contributor.mod_id.clone()) {
				mods.push(MergeReviewMod {
					mod_id: contributor.mod_id.clone(),
					name: contributor.name.clone(),
					position: None,
					is_base_game: true,
				});
			}
		}
		let (conflicts, decisions) = link_conflicts(
			&mut resolved,
			handler_resolutions,
			conflict_resolutions,
			&self.conflicts,
		);
		Ok(MergeReview {
			schema: MERGE_REVIEW_SCHEMA.to_string(),
			summary,
			mods,
			dependencies: playset.dependencies,
			units: resolved,
			conflicts,
			decisions,
			by_id: self.by_id,
		})
	}

	pub(super) fn mark_output_pruned(
		&mut self,
		paths: &BTreeSet<GamePathBuf>,
	) -> Result<(), MergeError> {
		for path in paths {
			let Some(unit) = self
				.units
				.iter_mut()
				.flatten()
				.find(|unit| unit.output_paths.contains(path))
			else {
				return Err(invariant(
					path.as_game_path(),
					"pruned output does not match a resolved review unit",
				));
			};
			// A unit that writes several files keeps the rest: pruning one
			// directory's duplicate does not withdraw the others.
			unit.output_paths.retain(|written| written != path);
			if unit.output_path.as_ref() == Some(path) {
				unit.output_path = unit.output_paths.first().cloned();
			}
			unit.notes
				.push("cross-file semantic duplicate pruned from output".to_string());
			self.log.push(ReviewEvent::Pruned { path: path.clone() });
		}
		Ok(())
	}
}

/// Attach the report's handler decisions and deferred leaf conflicts to their
/// units, returning each unit's conflict tree and every decision point.
fn link_conflicts(
	units: &mut [MergeUnitOutcome],
	handler_records: &[HandlerResolutionRecord],
	conflict_resolutions: &[MergeReportConflictResolution],
	attached: &BTreeMap<String, AttachedConflicts>,
) -> (Vec<UnitConflicts>, Vec<DecisionPoint>) {
	let mut handler_resolutions = BTreeMap::<&GamePath, Vec<HandlerResolutionRecord>>::new();
	for record in handler_records {
		handler_resolutions
			.entry(record.path.as_game_path())
			.or_default()
			.push(record.clone());
	}
	let mut deferred = BTreeMap::<&GamePath, Vec<_>>::new();
	for resolution in conflict_resolutions {
		deferred
			.entry(resolution.path.as_game_path())
			.or_default()
			.push(resolution);
	}
	let mut conflicts = Vec::new();
	let mut decisions = Vec::new();
	for unit in units {
		let path = unit.path.clone();
		unit.handler_resolutions = handler_resolutions
			.remove(path.as_game_path())
			.unwrap_or_default();
		let attached = attached.get(&unit.id);
		let views = attached.map_or(&[][..], |attached| attached.views.as_slice());
		for resolution in deferred.get(path.as_game_path()).into_iter().flatten() {
			let file = attached.map_or(&resolution.path, |attached| &attached.file);
			let unit_conflicts = conflicts::unit_conflicts(unit, resolution, file, views);
			for node in &unit_conflicts.nodes {
				for leaf in &node.conflicts {
					unit.conflict_ids.push(leaf.conflict_id.clone());
					decisions.push(conflicts::decision_point(
						unit,
						&unit_conflicts.file_path,
						node,
						leaf,
					));
				}
			}
			if !unit_conflicts.nodes.is_empty() {
				conflicts.push(unit_conflicts);
			}
		}
	}
	(conflicts, decisions)
}

impl UnitOutcomeLedger {
	fn apply_withhold(&mut self, id: &str, reason: &str) -> Result<(), MergeError> {
		let index = *self.by_id.get(id).ok_or_else(|| {
			invariant(
				MergeErrorSubject::Named(id.to_string()),
				format!("unknown review unit `{id}`"),
			)
		})?;
		let unit = self.units[index].as_mut().ok_or_else(|| {
			invariant(
				MergeErrorSubject::Named(id.to_string()),
				format!("unresolved review unit `{id}`"),
			)
		})?;
		if matches!(
			unit.disposition,
			MergeDisposition::Safe | MergeDisposition::Copy
		) {
			unit.disposition = MergeDisposition::NeedsUserChoice;
			unit.summary = reason.to_owned();
		}
		unit.output_path = None;
		unit.output_paths.clear();
		unit.notes.push(reason.to_owned());
		Ok(())
	}

	fn append_notes(&mut self, id: &str, notes: &[String]) -> Result<(), MergeError> {
		let unit = self
			.by_id
			.get(id)
			.and_then(|index| self.units[*index].as_mut())
			.ok_or_else(|| {
				invariant(
					MergeErrorSubject::Named(id.to_string()),
					"notes require a resolved review unit",
				)
			})?;
		unit.notes.extend(notes.iter().cloned());
		Ok(())
	}

	fn attach_recorded(
		&mut self,
		id: &str,
		file: GamePathBuf,
		views: Vec<ConflictView>,
	) -> Result<(), MergeError> {
		if !self.by_id.contains_key(id) {
			return Err(invariant(
				MergeErrorSubject::Named(id.to_string()),
				format!("unknown review unit `{id}`"),
			));
		}
		self.conflicts
			.insert(id.to_string(), AttachedConflicts { file, views });
		Ok(())
	}

	fn prune_one(&mut self, path: &GamePathBuf) -> Result<(), MergeError> {
		let mut paths = BTreeSet::new();
		paths.insert(path.clone());
		let before = self.log.len();
		self.mark_output_pruned(&paths)?;
		self.log.truncate(before);
		Ok(())
	}

	fn from_planned(planned: &[PlannedUnit]) -> Result<Self, MergeError> {
		let mut ordered = planned.to_vec();
		ordered.sort_by_key(|unit| unit.index);
		let mut by_id = BTreeMap::new();
		let mut units = Vec::with_capacity(ordered.len());
		for (expected, unit) in ordered.iter().enumerate() {
			let index = usize::try_from(unit.index).map_err(|_| {
				invariant(
					MergeErrorSubject::Named(unit.id.clone()),
					"review unit index does not fit",
				)
			})?;
			if index != expected {
				return Err(invariant(
					MergeErrorSubject::Named(unit.id.clone()),
					"planned review units are not a contiguous plan",
				));
			}
			if by_id.insert(unit.id.clone(), index).is_some() {
				return Err(invariant(
					MergeErrorSubject::Named(unit.id.clone()),
					format!("duplicate review unit id `{}`", unit.id),
				));
			}
			units.push(None);
		}
		Ok(Self {
			units,
			by_id,
			conflicts: BTreeMap::new(),
			log: Vec::new(),
			published: 0,
		})
	}

	fn insert_recorded(&mut self, index: u32, outcome: MergeUnitOutcome) -> Result<(), MergeError> {
		let index = usize::try_from(index).map_err(|_| {
			invariant(
				MergeErrorSubject::Named(outcome.id.clone()),
				"review unit index does not fit",
			)
		})?;
		let Some(slot) = self.by_id.get(&outcome.id).copied() else {
			return Err(invariant(
				MergeErrorSubject::Named(outcome.id.clone()),
				format!("unknown review unit `{}`", outcome.id),
			));
		};
		if slot != index {
			return Err(invariant(
				MergeErrorSubject::Named(outcome.id.clone()),
				format!("review unit `{}` is not at plan index {index}", outcome.id),
			));
		}
		if self.units[slot].is_some() {
			return Err(invariant(
				MergeErrorSubject::Named(outcome.id.clone()),
				format!("review unit `{}` resolved twice", outcome.id),
			));
		}
		self.units[slot] = Some(outcome);
		Ok(())
	}
}

pub fn replay_review(events: &[ReviewEvent]) -> Result<MergeReview, MergeError> {
	let mut planned = None;
	let mut units = BTreeMap::<u32, MergeUnitOutcome>::new();
	let mut revisions = Vec::new();
	let mut finish = None;
	let mut patches = Vec::new();
	for event in events {
		match event {
			ReviewEvent::Progress { .. } => {}
			ReviewEvent::Planned {
				units: planned_units,
			} => {
				if planned.is_some() {
					return Err(invariant(
						MergeErrorSubject::Named("review".to_string()),
						"review event stream plans twice",
					));
				}
				planned = Some(planned_units.clone());
			}
			ReviewEvent::Unit { index, outcome } => {
				if units.insert(*index, (**outcome).clone()).is_some() {
					return Err(invariant(
						MergeErrorSubject::Named(outcome.id.clone()),
						format!("review unit `{}` resolved twice", outcome.id),
					));
				}
			}
			ReviewEvent::Notes { .. }
			| ReviewEvent::Withheld { .. }
			| ReviewEvent::Conflicts { .. }
			| ReviewEvent::Pruned { .. } => revisions.push(event),
			ReviewEvent::Validation {
				patches: event_patches,
				..
			} => patches.extend(event_patches.iter().cloned()),
			ReviewEvent::Finish(recorded) => {
				if finish.is_some() {
					return Err(invariant(
						MergeErrorSubject::Named("review".to_string()),
						"review event stream finishes twice",
					));
				}
				finish = Some(recorded);
			}
		}
	}
	let Some(planned) = planned else {
		return Err(invariant(
			MergeErrorSubject::Named("review".to_string()),
			"review event stream has no plan",
		));
	};
	let Some(finish) = finish else {
		return Err(invariant(
			MergeErrorSubject::Named("review".to_string()),
			"review event stream has no finish",
		));
	};
	let mut ledger = UnitOutcomeLedger::from_planned(&planned)?;
	for (index, outcome) in units {
		ledger.insert_recorded(index, outcome)?;
	}
	for event in revisions {
		match event {
			ReviewEvent::Notes { id, notes } => ledger.append_notes(id, notes)?,
			ReviewEvent::Withheld { id, reason } => ledger.apply_withhold(id, reason)?,
			ReviewEvent::Conflicts { id, file, views } => {
				ledger.attach_recorded(id, file.clone(), views.clone())?;
			}
			ReviewEvent::Pruned { path } => ledger.prune_one(path)?,
			_ => {}
		}
	}
	let names = finish
		.display_names
		.iter()
		.map(|(id, name)| (id.clone(), name.clone()))
		.collect::<HashMap<_, _>>();
	let mut review = ledger.finish_inner(
		&names,
		&finish.handler_resolutions,
		&finish.conflict_resolutions,
		PlaysetProvenance {
			mods: finish.mods.clone(),
			dependencies: finish.dependencies.clone(),
		},
	)?;
	apply_validation_patches(&mut review, &patches)?;
	Ok(review)
}

fn apply_validation_patches(
	review: &mut MergeReview,
	patches: &[ValidationPatch],
) -> Result<(), MergeError> {
	if patches.is_empty() {
		return Ok(());
	}
	for patch in patches {
		let Some(index) = review.by_id.get(&patch.id).copied() else {
			return Err(invariant(
				MergeErrorSubject::Named(patch.id.clone()),
				format!("validation patch names unknown unit `{}`", patch.id),
			));
		};
		let unit = &mut review.units[index];
		if let Some(disposition) = patch.disposition {
			unit.disposition = disposition;
		}
		if let Some(summary) = &patch.summary {
			unit.summary = summary.clone();
		}
		if let Some(note) = &patch.note {
			unit.notes.push(note.clone());
		}
		if patch.clear_output {
			unit.output_path = None;
			unit.output_paths.clear();
		}
	}
	review.summary = summarize(&review.units);
	Ok(())
}

/// The unit's review id. A file id is its game path's canonical text; a
/// module id joins its family and module names, which are identifiers rather
/// than paths and only need to be present.
pub(crate) fn review_unit_id(entry: &MergePlanEntry) -> Result<String, MergeError> {
	stable_unit_id(entry)
}

fn stable_unit_id(entry: &MergePlanEntry) -> Result<String, MergeError> {
	match &entry.target {
		MergePlanTarget::File { path } => Ok(format!("file:{path}")),
		MergePlanTarget::Module { id, .. } => {
			for part in [&id.family_id, &id.module_name] {
				if part.is_empty() {
					return Err(invariant(
						entry.output_path(),
						"a module review id needs a family and a module name",
					));
				}
			}
			Ok(format!("module:{}/{}", id.family_id, id.module_name))
		}
	}
}

fn unit_kind_and_family(entry: &MergePlanEntry) -> (MergeUnitKind, String) {
	match &entry.target {
		MergePlanTarget::File { path } => (
			MergeUnitKind::File,
			eu4().classify_content_family(path).map_or_else(
				|| "unclassified".to_string(),
				|descriptor| descriptor.id.as_str().to_string(),
			),
		),
		MergePlanTarget::Module { id, .. } => {
			(MergeUnitKind::DefinitionModule, id.family_id.clone())
		}
	}
}

/// One review contributor per mod, identified by mod id and base-game flag.
/// Its source list is display text: a file a plan lists twice for one mod (a
/// synthetic base and the seed it copies) is shown once.
fn review_contributors(contributors: &[MergePlanContributor]) -> Vec<MergeReviewContributor> {
	let mut output = Vec::<MergeReviewContributor>::new();
	let mut by_identity = BTreeMap::<(bool, String), usize>::new();
	for contributor in contributors {
		let identity = (contributor.is_base_game, contributor.mod_id.clone());
		if let Some(index) = by_identity.get(&identity).copied() {
			output[index].precedence = output[index].precedence.max(contributor.precedence);
			if !output[index]
				.source_paths
				.contains(&contributor.source_path)
			{
				output[index]
					.source_paths
					.push(contributor.source_path.clone());
			}
			continue;
		}
		let index = output.len();
		by_identity.insert(identity, index);
		output.push(MergeReviewContributor {
			mod_id: contributor.mod_id.clone(),
			name: contributor.mod_id.clone(),
			source_paths: vec![contributor.source_path.clone()],
			precedence: contributor.precedence,
			is_base_game: contributor.is_base_game,
		});
	}
	output.sort_by(|left, right| {
		left.precedence
			.cmp(&right.precedence)
			.then_with(|| right.is_base_game.cmp(&left.is_base_game))
			.then_with(|| left.mod_id.cmp(&right.mod_id))
	});
	output
}

fn strategy_name(strategy: MergePlanStrategy) -> &'static str {
	match strategy {
		MergePlanStrategy::CopyThrough => "copy_through",
		MergePlanStrategy::LastWriterOverlay => "last_writer_overlay",
		MergePlanStrategy::StructuralMerge => "structural_merge",
		MergePlanStrategy::LocalisationMerge => "localisation_merge",
		MergePlanStrategy::ManualConflict => "manual_conflict",
		MergePlanStrategy::Generated => "generated",
	}
}

fn summarize(units: &[MergeUnitOutcome]) -> MergeReviewSummary {
	let mut summary = MergeReviewSummary {
		total: units.len(),
		..MergeReviewSummary::default()
	};
	for unit in units {
		match unit.disposition {
			MergeDisposition::Safe => summary.safe += 1,
			MergeDisposition::Copy => summary.copy += 1,
			MergeDisposition::NeedsUserChoice => summary.needs_user_choice += 1,
			MergeDisposition::UnsupportedInput => summary.unsupported_input += 1,
			MergeDisposition::EngineFailure => summary.engine_failure += 1,
			MergeDisposition::Deferred => summary.deferred += 1,
		}
	}
	summary
}

fn invariant(subject: impl Into<MergeErrorSubject>, message: impl Into<String>) -> MergeError {
	MergeError::Validation {
		subject: Some(subject.into()),
		message: message.into(),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::model::{MergeModuleOutput, MergeModuleOutputs, MergePlanStrategies, MergeUnitId};

	fn game_path(text: &str) -> GamePathBuf {
		GamePathBuf::parse(text).expect("valid game path")
	}

	fn entry(path: &str, strategy: MergePlanStrategy) -> MergePlanEntry {
		MergePlanEntry {
			target: MergePlanTarget::File {
				path: game_path(path),
			},
			strategy,
			contributors: Vec::new(),
			winner: None,
			notes: Vec::new(),
		}
	}

	#[test]
	fn ledger_preserves_order_and_indexes_all_six_dispositions() {
		let dispositions = [
			MergeDisposition::Safe,
			MergeDisposition::Copy,
			MergeDisposition::NeedsUserChoice,
			MergeDisposition::UnsupportedInput,
			MergeDisposition::EngineFailure,
			MergeDisposition::Deferred,
		];
		let paths = dispositions
			.iter()
			.enumerate()
			.map(|(index, _)| {
				entry(
					&format!("common/test/{index}.txt"),
					MergePlanStrategy::StructuralMerge,
				)
			})
			.collect::<Vec<_>>();
		let plan = MergePlanResult {
			paths,
			strategies: MergePlanStrategies {
				total_paths: 6,
				..Default::default()
			},
			..Default::default()
		};
		let mut ledger = UnitOutcomeLedger::from_plan(&plan).unwrap();
		for (entry, disposition) in plan.paths.iter().zip(dispositions) {
			ledger
				.resolve(
					entry,
					disposition,
					"done",
					Some(entry.output_path().to_owned()),
					[],
				)
				.unwrap();
		}
		let review = ledger
			.finish(
				&HashMap::new(),
				&MergeReport::default(),
				PlaysetProvenance::default(),
			)
			.unwrap();
		assert_eq!(
			review.summary(),
			&MergeReviewSummary {
				total: 6,
				safe: 1,
				copy: 1,
				needs_user_choice: 1,
				unsupported_input: 1,
				engine_failure: 1,
				deferred: 1
			}
		);
		assert_eq!(review.units()[0].id, "file:common/test/0.txt");
		assert_eq!(
			review.unit("file:common/test/5.txt"),
			Some(&review.units()[5])
		);
	}

	#[test]
	fn replay_matches_finish_after_withhold_notes_conflicts_and_prune() {
		use crate::merge::conflict_view::{CandidateView, ConflictView};
		use crate::model::{
			DeferredUnitReason, HandlerResolutionRecord, LeafConflictDetail,
			MergeReportConflictContributor, MergeReportConflictResolution,
		};

		let mut paths = Vec::new();
		for index in 0..3 {
			let mut plan_entry = entry(
				&format!("common/test/{index}.txt"),
				MergePlanStrategy::StructuralMerge,
			);
			plan_entry.contributors.push(MergePlanContributor {
				mod_id: "mod-a".into(),
				source_path: format!("common/test/{index}.txt"),
				precedence: 1,
				is_base_game: false,
			});
			plan_entry.contributors.push(MergePlanContributor {
				mod_id: "mod-b".into(),
				source_path: format!("common/test/{index}.txt"),
				precedence: 2,
				is_base_game: false,
			});
			paths.push(plan_entry);
		}
		let plan = MergePlanResult {
			paths,
			strategies: MergePlanStrategies {
				total_paths: 3,
				..Default::default()
			},
			..Default::default()
		};
		let mut ledger = UnitOutcomeLedger::from_plan(&plan).unwrap();
		let dispositions = [
			MergeDisposition::Safe,
			MergeDisposition::Copy,
			MergeDisposition::Deferred,
		];
		for (plan_entry, disposition) in plan.paths.iter().zip(dispositions) {
			ledger
				.resolve(
					plan_entry,
					disposition,
					"done",
					Some(plan_entry.output_path().to_owned()),
					[],
				)
				.unwrap();
		}
		ledger
			.withhold_dependency(
				&plan.paths[0],
				"transformation withheld because related units require review: other",
			)
			.unwrap();
		ledger
			.add_notes(&plan.paths[1], ["source repair".to_string()])
			.unwrap();
		ledger
			.attach_conflicts(
				&plan.paths[2],
				plan.paths[2].output_path().to_owned(),
				vec![ConflictView {
					file_path: plan.paths[2].output_path().to_owned(),
					address_path: vec!["root".to_string()],
					address_key: "cost".to_string(),
					conflict_id: "cost".to_string(),
					reason: "both set cost".to_string(),
					vanilla_snippet: Some("cost = 1".to_string()),
					candidates: vec![CandidateView {
						mod_id: "mod-a".to_string(),
						mod_display_name: "Mod A".to_string(),
						precedence: 1,
						change_summary: vec!["set cost".to_string()],
						candidate_rendered: "cost = 2".to_string(),
					}],
				}],
			)
			.unwrap();
		let mut pruned = BTreeSet::new();
		pruned.insert(plan.paths[1].output_path().to_owned());
		ledger.mark_output_pruned(&pruned).unwrap();
		let mut names = HashMap::new();
		names.insert("mod-a".to_string(), "Mod A".to_string());
		names.insert("mod-b".to_string(), "Mod B".to_string());
		let mut report = MergeReport::default();
		report.handler_resolutions.push(HandlerResolutionRecord {
			path: plan.paths[1].output_path().to_owned(),
			action: "prefer".to_string(),
			source: None,
			rationale: Some("recorded".to_string()),
		});
		report
			.conflict_resolutions
			.push(MergeReportConflictResolution {
				path: plan.paths[2].output_path().to_owned(),
				reason: "needs a choice".to_string(),
				deferred_reason: DeferredUnitReason::NeedsUserChoice,
				kind: None,
				leaf_conflicts: vec![LeafConflictDetail {
					address_path: "root".to_string(),
					address_key: "cost".to_string(),
					conflict_id: "cost".to_string(),
					kind: None,
					contributors: vec![MergeReportConflictContributor {
						mod_id: "mod-a".to_string(),
						mod_version: String::new(),
						precedence: 1,
					}],
				}],
			});
		let playset = PlaysetProvenance {
			mods: vec![MergeReviewMod {
				mod_id: "mod-a".to_string(),
				name: "Mod A".to_string(),
				position: Some(0),
				is_base_game: false,
			}],
			dependencies: vec![MergeReviewDependency {
				child: "mod-a".to_string(),
				parent: "mod-b".to_string(),
				status: DependencyStatus::Active,
			}],
		};
		let mut seen = Vec::new();
		let review = ledger
			.finish_recording(&names, &report, playset, &mut |event| {
				seen.push(event.clone());
			})
			.unwrap();
		assert_eq!(replay_review(&seen).unwrap(), review);
		let mut shuffled = seen.clone();
		let first = shuffled
			.iter()
			.position(|event| matches!(event, ReviewEvent::Unit { .. }))
			.unwrap();
		let last = shuffled
			.iter()
			.rposition(|event| matches!(event, ReviewEvent::Unit { .. }))
			.unwrap();
		shuffled.swap(first, last);
		assert_eq!(replay_review(&shuffled).unwrap(), review);
		assert_eq!(
			review.unit("file:common/test/0.txt").unwrap().disposition,
			MergeDisposition::NeedsUserChoice
		);
		assert!(
			review
				.unit("file:common/test/1.txt")
				.unwrap()
				.notes
				.iter()
				.any(|note| note.contains("pruned"))
		);
		assert_eq!(review.conflicts().len(), 1);
		assert_eq!(review.decisions().len(), 1);
	}

	#[test]
	fn module_id_and_contributors_are_stable_and_deduplicated() {
		let contributor = MergePlanContributor {
			mod_id: "mod-a".into(),
			source_path: "common/ideas/a.txt".into(),
			precedence: 2,
			is_base_game: false,
		};
		let mut second = contributor.clone();
		second.source_path = "common/ideas/b.txt".into();
		let entry = MergePlanEntry {
			target: MergePlanTarget::Module {
				id: MergeUnitId {
					family_id: "ideas".into(),
					module_name: "ideas".into(),
				},
				input_paths: vec![],
				outputs: MergeModuleOutputs::new(vec![
					MergeModuleOutput::new(game_path("common/ideas/zzz_foch_ideas.txt"), None)
						.expect("output inside a namespace directory"),
				])
				.expect("one output"),
			},
			strategy: MergePlanStrategy::StructuralMerge,
			contributors: vec![contributor, second],
			winner: None,
			notes: vec![],
		};
		let plan = MergePlanResult {
			paths: vec![entry],
			..Default::default()
		};
		let mut ledger = UnitOutcomeLedger::from_plan(&plan).unwrap();
		ledger
			.resolve(
				&plan.paths[0],
				MergeDisposition::Safe,
				"merged",
				Some(plan.paths[0].output_path().to_owned()),
				[],
			)
			.unwrap();
		let review = ledger
			.finish(
				&HashMap::from([("mod-a".to_string(), "Mod A".to_string())]),
				&MergeReport::default(),
				PlaysetProvenance::default(),
			)
			.unwrap();
		assert_eq!(review.units()[0].id, "module:ideas/ideas");
		assert_eq!(review.units()[0].contributors[0].source_paths.len(), 2);
	}

	/// A file unit's id is its game path, so a path that escapes the output
	/// or names a drive cannot even enter a plan: reading one back fails. A
	/// module id needs both of its names.
	#[test]
	fn ledger_rejects_invalid_ids_duplicate_paths_double_resolution_and_pending_finish() {
		for invalid in ["../bad.txt", r"C:\absolute\bad.txt"] {
			let json = format!(
				r#"{{"target":{{"kind":"file","path":{}}},"strategy":"copy_through","contributors":[],"winner":null}}"#,
				serde_json::to_string(invalid).expect("encode path text")
			);
			let error = serde_json::from_str::<MergePlanEntry>(&json).expect_err(invalid);
			assert!(error.to_string().contains("invalid game path"), "{error}");
		}
		let mut unnamed = entry("common/ideas/a.txt", MergePlanStrategy::StructuralMerge);
		unnamed.target = MergePlanTarget::Module {
			id: MergeUnitId {
				family_id: String::new(),
				module_name: "ideas".to_string(),
			},
			input_paths: Vec::new(),
			outputs: MergeModuleOutputs::new(vec![
				MergeModuleOutput::new(game_path("common/ideas/zzz_foch_ideas.txt"), None)
					.expect("output inside a namespace directory"),
			])
			.expect("one output"),
		};
		let unnamed = MergePlanResult {
			paths: vec![unnamed],
			..Default::default()
		};
		assert!(UnitOutcomeLedger::from_plan(&unnamed).is_err());
		let duplicate = MergePlanResult {
			paths: vec![
				entry("a.txt", MergePlanStrategy::CopyThrough),
				entry("a.txt", MergePlanStrategy::CopyThrough),
			],
			..Default::default()
		};
		assert!(UnitOutcomeLedger::from_plan(&duplicate).is_err());
		let plan = MergePlanResult {
			paths: vec![entry("a.txt", MergePlanStrategy::CopyThrough)],
			..Default::default()
		};
		let mut ledger = UnitOutcomeLedger::from_plan(&plan).unwrap();
		ledger
			.resolve(
				&plan.paths[0],
				MergeDisposition::Copy,
				"copied",
				Some(game_path("a.txt")),
				[],
			)
			.unwrap();
		assert!(
			ledger
				.resolve(
					&plan.paths[0],
					MergeDisposition::Copy,
					"copied",
					Some(game_path("a.txt")),
					[]
				)
				.is_err()
		);
		let pending = UnitOutcomeLedger::from_plan(&plan).unwrap();
		assert!(
			pending
				.finish(
					&HashMap::new(),
					&MergeReport::default(),
					PlaysetProvenance::default()
				)
				.is_err()
		);

		let mut wrong_output = UnitOutcomeLedger::from_plan(&plan).unwrap();
		assert!(
			wrong_output
				.resolve(
					&plan.paths[0],
					MergeDisposition::Copy,
					"copied",
					Some(game_path("different.txt")),
					[]
				)
				.is_err()
		);
	}

	/// Review ids used to fold `\` into `/`. A unit's path is a game path now,
	/// which has no `\` spelling at all, so its id is simply the canonical
	/// text: the same id every valid path had before. Contributors still show
	/// product names.
	#[test]
	fn ids_are_the_canonical_game_path_text_and_contributors_use_product_names() {
		assert!(GamePathBuf::parse("common\\test\\one.txt").is_err());
		let base = MergePlanContributor {
			mod_id: "base:eu4".into(),
			source_path: "common\\test\\base.txt".into(),
			precedence: 0,
			is_base_game: true,
		};
		let mut low = MergePlanContributor {
			mod_id: "mod-a".into(),
			source_path: "common/test/low.txt".into(),
			precedence: 1,
			is_base_game: false,
		};
		let mut high = low.clone();
		high.source_path = "common/test/high.txt".into();
		high.precedence = 5;
		let mut planned = entry("common/test/one.txt", MergePlanStrategy::CopyThrough);
		planned.contributors = vec![base, low.clone(), high];
		low.source_path = "unused".into();
		let plan = MergePlanResult {
			paths: vec![planned],
			..Default::default()
		};
		let mut ledger = UnitOutcomeLedger::from_plan(&plan).unwrap();
		ledger
			.resolve(
				&plan.paths[0],
				MergeDisposition::Copy,
				"copied",
				Some(game_path("common/test/one.txt")),
				[],
			)
			.unwrap();
		let review = ledger
			.finish(
				&HashMap::from([("mod-a".into(), "Example Mod".into())]),
				&MergeReport::default(),
				PlaysetProvenance::default(),
			)
			.unwrap();
		let unit = &review.units()[0];
		assert_eq!(unit.id, "file:common/test/one.txt");
		assert_eq!(unit.path.as_str(), "common/test/one.txt");
		assert_eq!(unit.output_path, Some(game_path("common/test/one.txt")));
		assert_eq!(review.unit("file:common/test/one.txt"), Some(unit));
		assert_eq!(unit.family, "unclassified");
		assert_eq!(unit.strategy, "copy_through");
		assert_eq!(unit.contributors[0].name, "Europa Universalis IV");
		assert_eq!(unit.contributors[1].name, "Example Mod");
		assert_eq!(unit.contributors[1].precedence, 5);
		assert_eq!(unit.contributors[1].source_paths.len(), 2);
	}
}
