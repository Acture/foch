//! Merge analysis, review, and commit lifecycle.

pub(crate) mod address_patch;
pub(crate) mod analyze;
#[cfg(test)]
mod architecture_tests;
pub(crate) mod backend;
pub(crate) mod boolean;
pub(crate) mod combined_text;
mod commit;
pub(crate) mod error;
mod events;
pub(crate) mod gui;
pub(crate) mod kernel;
pub(crate) mod kernel_adapter;
pub(crate) mod model;
pub(crate) mod namespace;
pub mod numeric;
pub(crate) mod output;
#[cfg(test)]
mod patch_real_mods;
pub(crate) mod path_plan;
pub(crate) mod planning;
pub(crate) mod progress;
pub(crate) mod resolution;
mod review;
pub(crate) mod semantic_fingerprint;
pub(crate) mod structured;
pub mod timing;
pub(crate) mod transform;
pub mod translation;

#[cfg(test)]
pub(crate) use address_patch::patch_apply;
pub(crate) use address_patch::{normalize, patch, patch_merge};
pub use analyze::{
	AnalysisStatusView, AnalyzedMerge, CancellationToken, MergeAnalysis, MergeAnalysisOptions,
	MergeAnalysisStage, MergeAnalysisStatus, MergeProgress, MergeStatusView, NoopProgressObserver,
	ProgressObserver, analyze_merge, default_merge_workers, run_merge_for_evaluation,
	run_merge_with_options,
};
pub use commit::{CommitAuthorization, CommitResult, ReplacementTarget};
pub use error::{MergeError, MergeErrorSubject};
pub use events::{
	GraphAccumulator, GraphQuery, RELATIONSHIP_GRAPH_SCHEMA, REVIEW_EVENT_SCHEMA,
	RelationshipGraph, ReviewEvent, ReviewStream, relationship_graph,
	relationship_graph_from_events, relationship_graph_of_review_parts, render_relationship_graph,
	replay_review,
};
pub use kernel_adapter::{MergeBackendDescriptor, MergeBackendId};
#[allow(unused_imports)]
pub(crate) use output::{localisation_merge, materialize, stale_vanilla};
pub(crate) use planning::dag;
#[allow(unused_imports)]
pub use resolution::conflict_handler::{
	ConflictDecision, ConflictHandler, ConflictMetadataCandidate, ConflictMetadataView,
	ConflictViewRequirement, InteractiveCliHandler, MetadataConflictDecision,
};
pub use resolution::conflict_view::{CandidateView, ConflictView};
pub(crate) use resolution::{conflict_handler, conflict_view, handler_registry};
pub use review::{
	AddressNode, ConflictCandidate, ConflictChoice, ConflictContributor, ConflictLeaf,
	DecisionAction, DecisionOption, DecisionPoint, DecisionScope, DependencyStatus,
	MERGE_REVIEW_SCHEMA, MergeDisposition, MergeReview, MergeReviewContributor,
	MergeReviewDependency, MergeReviewMod, MergeReviewSummary, MergeUnitKind, MergeUnitOutcome,
	UnitConflicts,
};
