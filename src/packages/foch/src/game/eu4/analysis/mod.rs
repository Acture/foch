pub mod reference;
pub mod report;
pub mod rules;

use super::base::VanillaSymbolIndex;
use super::content::eu4;
use super::cwt::{is_schema_effect, is_schema_trigger, rule_engine};
use super::scope::{should_flag_duplicates, should_flag_unresolved};
use super::script::{
	EFFECT_KEY_DEFINITION, LOCALISATION_REFERENCE, SymbolTable, TRIGGER_KEY_DEFINITION,
	build_inferred_callable_scope_map, collect_inferred_callable_masks,
	effective_alias_scope_mask_with_overrides, effective_scope_mask_with_overrides,
};
use crate::game::schema::query::{CompiledAliasCategory, CompiledRuleValue};
use crate::model::{
	AnalysisMode, Finding, FindingChannel, GamePathBuf, ScopeSet, SemanticDiagnostics,
	SemanticIndex, Severity, SymbolKind, base_scope,
};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Default)]
pub struct AnalyzeOptions {
	pub mode: AnalysisMode,
}

pub fn analyze_visibility(index: &SemanticIndex, options: &AnalyzeOptions) -> SemanticDiagnostics {
	analyze_visibility_with_vanilla_index(index, options, None)
}

pub fn analyze_visibility_with_vanilla_index(
	index: &SemanticIndex,
	_options: &AnalyzeOptions,
	vanilla_index: Option<&VanillaSymbolIndex>,
) -> SemanticDiagnostics {
	let mut diagnostics = SemanticDiagnostics::default();
	let context = AnalysisCheckContext {
		index,
		vanilla_index,
	};
	for check in ANALYSIS_CHECKS {
		debug_assert!(!check.rule_ids.is_empty());
		let findings = (check.run)(&context);
		diagnostics.strict.extend(findings.strict);
		diagnostics.advisory.extend(findings.advisory);
	}
	diagnostics
}

struct AnalysisCheck {
	rule_ids: &'static [&'static str],
	run: fn(&AnalysisCheckContext<'_>) -> AnalysisCheckFindings,
}

struct AnalysisCheckContext<'a> {
	index: &'a SemanticIndex,
	vanilla_index: Option<&'a VanillaSymbolIndex>,
}

#[derive(Default)]
struct AnalysisCheckFindings {
	strict: Vec<Finding>,
	advisory: Vec<Finding>,
}

const ANALYSIS_CHECKS: &[AnalysisCheck] = &[
	AnalysisCheck {
		rule_ids: &["cross-mod-overshadow"],
		run: run_duplicate_definitions_check,
	},
	AnalysisCheck {
		rule_ids: &["unresolved-call-target", "call-in-wrong-position"],
		run: run_unresolved_call_targets_check,
	},
	AnalysisCheck {
		rule_ids: &["invisible-scope-alias"],
		run: run_invisible_scope_aliases_check,
	},
	AnalysisCheck {
		rule_ids: &["missing-effect-parameter"],
		run: run_missing_effect_parameters_check,
	},
	AnalysisCheck {
		rule_ids: &["unknown-scope-type"],
		run: run_unknown_scope_type_check,
	},
	AnalysisCheck {
		rule_ids: &["scope-type-mismatch"],
		run: run_scope_type_mismatch_check,
	},
	AnalysisCheck {
		rule_ids: &["effect-field-shape"],
		run: run_effect_field_shape_check,
	},
	AnalysisCheck {
		rule_ids: &["schema-scope-mismatch"],
		run: run_schema_scope_mismatch_check,
	},
	AnalysisCheck {
		rule_ids: &["cross-callable-scope"],
		run: run_cross_callable_scope_check,
	},
	AnalysisCheck {
		rule_ids: &["mergeable-overlap"],
		run: run_cross_mod_overlap_advisories_check,
	},
	AnalysisCheck {
		rule_ids: &["unresolved-flag-reference"],
		run: run_unresolved_flag_references_check,
	},
	AnalysisCheck {
		rule_ids: &["missing-localisation"],
		run: run_missing_localisation_keys_check,
	},
	AnalysisCheck {
		rule_ids: &["duplicate-localisation"],
		run: run_duplicate_localisation_keys_check,
	},
];

fn run_duplicate_definitions_check(context: &AnalysisCheckContext<'_>) -> AnalysisCheckFindings {
	AnalysisCheckFindings {
		strict: check_duplicate_definitions(context.index),
		..Default::default()
	}
}

fn run_unresolved_call_targets_check(context: &AnalysisCheckContext<'_>) -> AnalysisCheckFindings {
	AnalysisCheckFindings {
		strict: check_unresolved_call_targets(context.index, context.vanilla_index),
		..Default::default()
	}
}

fn run_invisible_scope_aliases_check(context: &AnalysisCheckContext<'_>) -> AnalysisCheckFindings {
	let (strict, advisory) = check_invisible_scope_aliases(context.index);
	AnalysisCheckFindings { strict, advisory }
}

fn run_missing_effect_parameters_check(
	context: &AnalysisCheckContext<'_>,
) -> AnalysisCheckFindings {
	AnalysisCheckFindings {
		strict: check_missing_effect_parameters(context.index),
		..Default::default()
	}
}

fn run_unknown_scope_type_check(context: &AnalysisCheckContext<'_>) -> AnalysisCheckFindings {
	AnalysisCheckFindings {
		advisory: check_unknown_scope_type(context.index),
		..Default::default()
	}
}

fn run_scope_type_mismatch_check(context: &AnalysisCheckContext<'_>) -> AnalysisCheckFindings {
	AnalysisCheckFindings {
		advisory: check_scope_type_mismatch(context.index),
		..Default::default()
	}
}

fn run_effect_field_shape_check(context: &AnalysisCheckContext<'_>) -> AnalysisCheckFindings {
	AnalysisCheckFindings {
		advisory: check_effect_field_shape(context.index),
		..Default::default()
	}
}

fn run_schema_scope_mismatch_check(context: &AnalysisCheckContext<'_>) -> AnalysisCheckFindings {
	AnalysisCheckFindings {
		advisory: check_schema_scope_mismatch(context.index),
		..Default::default()
	}
}

fn run_cross_callable_scope_check(context: &AnalysisCheckContext<'_>) -> AnalysisCheckFindings {
	AnalysisCheckFindings {
		advisory: check_cross_callable_scope(context.index),
		..Default::default()
	}
}

fn run_cross_mod_overlap_advisories_check(
	context: &AnalysisCheckContext<'_>,
) -> AnalysisCheckFindings {
	AnalysisCheckFindings {
		advisory: check_cross_mod_overlap_advisories(context.index),
		..Default::default()
	}
}

fn run_unresolved_flag_references_check(
	context: &AnalysisCheckContext<'_>,
) -> AnalysisCheckFindings {
	AnalysisCheckFindings {
		advisory: check_unresolved_flag_references(context.index),
		..Default::default()
	}
}

fn run_missing_localisation_keys_check(
	context: &AnalysisCheckContext<'_>,
) -> AnalysisCheckFindings {
	AnalysisCheckFindings {
		advisory: check_missing_localisation_keys(context.index),
		..Default::default()
	}
}

fn run_duplicate_localisation_keys_check(
	context: &AnalysisCheckContext<'_>,
) -> AnalysisCheckFindings {
	AnalysisCheckFindings {
		advisory: check_duplicate_localisation_keys(context.index),
		..Default::default()
	}
}

fn check_duplicate_definitions(index: &SemanticIndex) -> Vec<Finding> {
	let mut grouped: HashMap<(SymbolKind, String), Vec<_>> = HashMap::new();
	for def in &index.definitions {
		if !should_flag_duplicates(def.kind) {
			continue;
		}
		grouped
			.entry((def.kind, def.name.clone()))
			.or_default()
			.push(def);
	}

	let mut findings = Vec::new();
	for ((kind, name), defs) in grouped {
		if defs.len() < 2 {
			continue;
		}
		let evidence = defs
			.iter()
			.map(|item| {
				format!(
					"{}:{}:{}:{}",
					item.mod_id, item.path, item.line, item.column
				)
			})
			.collect::<Vec<_>>()
			.join("; ");
		let Some(last) = defs.last() else {
			continue;
		};
		findings.push(Finding {
			rule_id: "cross-mod-overshadow".to_string(),
			severity: Severity::Error,
			channel: FindingChannel::Strict,
			message: format!("duplicate definition: {} {}", symbol_kind_text(kind), name),
			mod_id: Some(last.mod_id.clone()),
			path: Some(last.path.clone()),
			source_file: None,
			evidence: Some(evidence),
			line: Some(last.line),
			column: Some(last.column),
			confidence: Some(1.0),
		});
	}
	findings
}

fn check_unresolved_call_targets(
	index: &SemanticIndex,
	vanilla_index: Option<&VanillaSymbolIndex>,
) -> Vec<Finding> {
	let mut seen = HashSet::new();
	let mut findings = Vec::new();
	// The names of some definitions are trigger or effect keys themselves:
	// the schema makes every trade good a trigger (`tin = 1`), every advisor
	// type one (`treasurer = 2`). Each file's index records the names it
	// defines, mods' included, stored lowercased to match the engine's
	// case-insensitive keys.
	let table = SymbolTable::new(index);
	let mut definition_trigger_keys: HashSet<String> = HashSet::new();
	let mut definition_effect_keys: HashSet<String> = HashSet::new();
	for resource in &index.resource_references {
		if resource.key == TRIGGER_KEY_DEFINITION {
			definition_trigger_keys.insert(resource.value.to_ascii_lowercase());
		} else if resource.key == EFFECT_KEY_DEFINITION {
			definition_effect_keys.insert(resource.value.to_ascii_lowercase());
		}
	}
	for reference in &index.references {
		if !should_flag_unresolved(reference.kind) {
			continue;
		}
		// Skip template parameters — they resolve at runtime
		if reference.name.contains('$') || reference.name.contains('[') {
			continue;
		}
		// Event references resolve via a dedicated lookup; if it produces
		// any target the call is satisfied. Handling Event before the main
		// match keeps the per-kind dispatch focused on the multi-step
		// scripted-effect / scripted-trigger logic below.
		if reference.kind == SymbolKind::Event && !table.events(reference).is_empty() {
			continue;
		}
		// A key the schema declares names the engine's effect or trigger,
		// and a scripted definition of that name where the index holds one.
		if reference.schema_alias {
			continue;
		}
		let lower_name = reference.name.to_ascii_lowercase();
		let is_scripted_effect = || {
			!table
				.of_kind(index, reference, SymbolKind::ScriptedEffect)
				.is_empty()
		};
		let is_scripted_trigger = || {
			!table
				.of_kind(index, reference, SymbolKind::ScriptedTrigger)
				.is_empty()
		};
		let is_any_effect = || {
			is_scripted_effect()
				|| definition_effect_keys.contains(&lower_name)
				|| is_schema_effect(&reference.name)
		};
		let is_any_trigger = || {
			is_scripted_trigger()
				|| definition_trigger_keys.contains(&lower_name)
				|| is_schema_trigger(&reference.name)
		};
		// Schema triggers can legitimately appear inside effect bodies
		// (scripted_effect definitions commonly use trigger-like commands),
		// so suppress both `call-in-wrong-position` and
		// `unresolved-call-target` for that direction. The reverse —
		// effects inside trigger-only blocks — IS wrong and stays flagged.
		let is_schema_trig = is_schema_trigger(&reference.name);
		let (resolves, other_kind) = match reference.kind {
			SymbolKind::ScriptedEffect => {
				(is_any_effect() || is_schema_trig, is_scripted_trigger())
			}
			SymbolKind::ScriptedTrigger => (
				is_any_trigger(),
				is_scripted_effect() || is_schema_effect(&reference.name),
			),
			_ => (false, false),
		};
		if resolves {
			continue;
		}

		let dedup_key = (
			reference.mod_id.as_str(),
			reference.kind,
			&reference.path,
			reference.line,
			reference.column,
			reference.name.as_str(),
		);
		if !seen.insert(dedup_key) {
			continue;
		}

		if other_kind {
			let (wanted, found) = match reference.kind {
				SymbolKind::ScriptedTrigger => ("triggers", "an effect"),
				_ => ("effects", "a trigger"),
			};
			findings.push(Finding {
				rule_id: "call-in-wrong-position".to_string(),
				severity: Severity::Error,
				channel: FindingChannel::Strict,
				message: format!(
					"`{}` is {found}, written where {wanted} are",
					reference.name
				),
				mod_id: Some(reference.mod_id.clone()),
				path: Some(reference.path.clone()),
				source_file: None,
				evidence: None,
				line: Some(reference.line),
				column: Some(reference.column),
				confidence: Some(0.95),
			});
			continue;
		}

		if vanilla_index
			.is_some_and(|index| index.contains(reference.kind, reference.name.as_str()))
		{
			findings.push(Finding::stale_vanilla_fallback(
				reference.mod_id.clone(),
				reference.path.clone(),
				reference.kind,
				reference.name.clone(),
				reference.line,
				reference.column,
				"resolves to vanilla symbol; would break if vanilla file is removed",
			));
			continue;
		}

		findings.push(Finding {
			rule_id: "unresolved-call-target".to_string(),
			severity: Severity::Error,
			channel: FindingChannel::Strict,
			message: format!(
				"unresolved call: {} {}",
				symbol_kind_text(reference.kind),
				reference.name
			),
			mod_id: Some(reference.mod_id.clone()),
			path: Some(reference.path.clone()),
			source_file: None,
			evidence: None,
			line: Some(reference.line),
			column: Some(reference.column),
			confidence: Some(0.95),
		});
	}
	findings
}

fn check_invisible_scope_aliases(index: &SemanticIndex) -> (Vec<Finding>, Vec<Finding>) {
	let mut seen = HashSet::new();
	let mut strict = Vec::new();
	let mut advisory = Vec::new();
	let profile = eu4();
	for usage in &index.alias_usages {
		if is_alias_visible(index, usage.scope_id, usage.alias.as_str()) {
			continue;
		}
		// Files belonging to a dynamic-scope content family (callables,
		// scripted_effects/triggers/functions, on_actions, custom_gui,
		// customizable_localization, UI) have no statically-known root or
		// caller scope. THIS/ROOT/FROM/PREV are all by-design absent from
		// the alias map there, so flagging them — even as advisory — is pure
		// noise. The same skip is applied by `unknown-scope-type` and
		// `scope-type-mismatch`.
		if profile
			.classify_content_family(&usage.path)
			.is_some_and(|descriptor| descriptor.scope_policy.dynamic_scope)
		{
			continue;
		}
		let dedup_key = (
			usage.mod_id.as_str(),
			&usage.path,
			usage.line,
			usage.column,
			usage.alias.as_str(),
		);
		if !seen.insert(dedup_key) {
			continue;
		}
		// FROM and PREV are runtime-bound scope aliases. They are injected by
		// callers (events, on_actions, scripted_effects/triggers invoked with an
		// explicit scope, decision potentials/effects, mission triggers,
		// custom_gui callbacks, ...). Static analysis cannot reliably determine
		// their visibility without context-sensitive flow analysis, so flagging
		// them as strict errors produces high-volume false positives. Demote
		// such usages to advisory with low confidence; reserve strict
		// `invisible-scope-alias` for THIS/ROOT, which are populated at file
		// scope unconditionally and so only become invisible due to genuine
		// indexing bugs.
		let is_runtime_bound = matches!(usage.alias.as_str(), "FROM" | "PREV");
		let (channel, severity, confidence) = if is_runtime_bound {
			(FindingChannel::Advisory, Severity::Info, 0.3)
		} else {
			(FindingChannel::Strict, Severity::Error, 0.9)
		};
		let finding = Finding {
			rule_id: "invisible-scope-alias".to_string(),
			severity,
			channel,
			message: format!("invisible alias reference: {}", usage.alias),
			mod_id: Some(usage.mod_id.clone()),
			path: Some(usage.path.clone()),
			source_file: None,
			evidence: Some(format!("scope_id={}", usage.scope_id)),
			line: Some(usage.line),
			column: Some(usage.column),
			confidence: Some(confidence),
		};
		if is_runtime_bound {
			advisory.push(finding);
		} else {
			strict.push(finding);
		}
	}
	(strict, advisory)
}

fn check_missing_effect_parameters(index: &SemanticIndex) -> Vec<Finding> {
	let table = SymbolTable::new(index);
	let mut findings = Vec::new();
	let mut seen = HashSet::new();
	for reference in &index.references {
		// The schema checks the parameters of a key it declares itself.
		if reference.kind != SymbolKind::ScriptedEffect || reference.schema_alias {
			continue;
		}
		// The definition loaded last is the one the game runs.
		let targets = table.scripted(index, reference, SymbolKind::ScriptedEffect);
		let Some(def_idx) = targets.last().copied() else {
			continue;
		};
		let Some(def) = index.definitions.get(def_idx) else {
			continue;
		};

		let provided: HashSet<&str> = reference
			.provided_params
			.iter()
			.map(String::as_str)
			.collect();
		let optional: HashSet<&str> = def.optional_params.iter().map(String::as_str).collect();
		let missing_messages = def
			.required_params
			.iter()
			.filter(|required| {
				!provided.contains(required.as_str()) && !optional.contains(required.as_str())
			})
			.map(|required| format!("unbound parameter: {} missing {}", reference.name, required))
			.collect::<Vec<_>>();
		for message in missing_messages {
			let dedup_key = (
				reference.mod_id.as_str(),
				&reference.path,
				reference.line,
				reference.column,
				message.clone(),
			);
			if !seen.insert(dedup_key) {
				continue;
			}
			findings.push(Finding {
				rule_id: "missing-effect-parameter".to_string(),
				severity: Severity::Error,
				channel: FindingChannel::Strict,
				message,
				mod_id: Some(reference.mod_id.clone()),
				path: Some(reference.path.clone()),
				source_file: None,
				evidence: Some(format!("definition location {}:{}", def.path, def.line)),
				line: Some(reference.line),
				column: Some(reference.column),
				confidence: Some(0.88),
			});
		}
	}
	findings
}

fn check_unknown_scope_type(index: &SemanticIndex) -> Vec<Finding> {
	let type_sensitive_keys: HashSet<&str> = [
		"ROOT",
		"FROM",
		"THIS",
		"PREV",
		"country_event",
		"every_owned_province",
		"owner",
		"capital_scope",
	]
	.into_iter()
	.collect();

	let callable_scope_map = build_inferred_callable_scope_map(index);
	let inferred_masks = collect_inferred_callable_masks(index);
	let profile = eu4();
	let mut findings = Vec::new();
	for usage in &index.key_usages {
		if !type_sensitive_keys.contains(usage.key.as_str()) {
			continue;
		}
		// Skip files whose content family has no statically determinable
		// implicit scope (callables, UI, customizable_localization,
		// on_actions, scripted_functions). Unknown is by-design there.
		if profile
			.classify_content_family(&usage.path)
			.is_some_and(|descriptor| descriptor.scope_policy.dynamic_scope)
		{
			continue;
		}
		let scope_mask = match usage.key.as_str() {
			"THIS" | "ROOT" | "FROM" | "PREV" => effective_alias_scope_mask_with_overrides(
				index,
				&callable_scope_map,
				&inferred_masks,
				usage.scope_id,
				usage.key.as_str(),
			),
			_ => effective_scope_mask_with_overrides(
				index,
				&callable_scope_map,
				&inferred_masks,
				usage.scope_id,
			),
		};
		if !scope_mask.is_empty() {
			continue;
		}
		findings.push(Finding {
			rule_id: "unknown-scope-type".to_string(),
			severity: Severity::Warning,
			channel: FindingChannel::Advisory,
			message: format!("unknown-scope path: key={} in Unknown scope", usage.key),
			mod_id: Some(usage.mod_id.clone()),
			path: Some(usage.path.clone()),
			source_file: None,
			evidence: Some(format!("scope_id={}", usage.scope_id)),
			line: Some(usage.line),
			column: Some(usage.column),
			confidence: Some(0.6),
		});
	}
	findings
}

fn check_scope_type_mismatch(index: &SemanticIndex) -> Vec<Finding> {
	let country_only_keys: HashSet<&str> = [
		"country_event",
		"set_country_flag",
		"has_country_flag",
		"add_prestige",
		"add_stability",
	]
	.into_iter()
	.collect();

	let callable_scope_map = build_inferred_callable_scope_map(index);
	let inferred_masks = collect_inferred_callable_masks(index);
	let profile = eu4();
	let mut findings = Vec::new();
	for usage in &index.key_usages {
		if !country_only_keys.contains(usage.key.as_str()) {
			continue;
		}
		// Skip files whose content family has no statically determinable
		// implicit scope (callables, UI, customizable_localization,
		// on_actions, scripted_functions). The runtime caller's scope is
		// unknown there, so flagging Province usage of country effects is
		// noise — same skip applied by unknown-scope-type.
		if profile
			.classify_content_family(&usage.path)
			.is_some_and(|descriptor| descriptor.scope_policy.dynamic_scope)
		{
			continue;
		}
		if effective_scope_mask_with_overrides(
			index,
			&callable_scope_map,
			&inferred_masks,
			usage.scope_id,
		) != scope_mask(base_scope::province())
		{
			continue;
		}
		findings.push(Finding {
			rule_id: "scope-type-mismatch".to_string(),
			severity: Severity::Warning,
			channel: FindingChannel::Advisory,
			message: format!(
				"potential weak type conflict: Province scope uses {}",
				usage.key
			),
			mod_id: Some(usage.mod_id.clone()),
			path: Some(usage.path.clone()),
			source_file: None,
			evidence: Some(format!("scope_id={}", usage.scope_id)),
			line: Some(usage.line),
			column: Some(usage.column),
			confidence: Some(0.55),
		});
	}
	findings
}

/// Check for scalar values assigned where the schema expects a block, and
/// vice versa. Mirrors the editor's V006 (`SCHEMA_SHAPE_CODE`) at the CLI
/// level, using the same CWT schema to determine expected value shapes.
fn check_effect_field_shape(index: &SemanticIndex) -> Vec<Finding> {
	let engine = rule_engine();
	let profile = eu4();
	let mut findings = Vec::new();

	// Build a quick lookup: (mod_id, path, line, column, key) → true if scalar
	let scalar_set: HashSet<(&str, &GamePathBuf, usize, usize, &str)> = index
		.scalar_assignments
		.iter()
		.map(|sa| {
			(
				sa.mod_id.as_str(),
				&sa.path,
				sa.line,
				sa.column,
				sa.key.as_str(),
			)
		})
		.collect();

	// For each key usage, check if the schema declares an expected shape and
	// whether the actual shape matches.
	let mut seen = HashSet::new();
	for usage in &index.key_usages {
		// Skip files whose content family has no statically determinable
		// shape expectations (callables, UI, etc.).
		if profile
			.classify_content_family(&usage.path)
			.is_some_and(|descriptor| descriptor.scope_policy.dynamic_scope)
		{
			continue;
		}

		let key_lower = usage.key.to_ascii_lowercase();
		// Try both trigger and effect aliases — a key may be declared in
		// either category.
		let alias = engine
			.alias(CompiledAliasCategory::Effect, &key_lower)
			.or_else(|| engine.alias(CompiledAliasCategory::Trigger, &key_lower));
		let Some(alias) = alias else {
			continue;
		};

		let expects_block = matches!(alias.value, CompiledRuleValue::Block(_));
		let is_scalar = scalar_set.contains(&(
			usage.mod_id.as_str(),
			&usage.path,
			usage.line,
			usage.column,
			usage.key.as_str(),
		));

		// If the schema expects a block but the assignment is a scalar, flag it.
		if expects_block && is_scalar {
			let dedup_key = (
				usage.mod_id.as_str(),
				&usage.path,
				usage.line,
				usage.column,
				usage.key.as_str(),
			);
			if !seen.insert(dedup_key) {
				continue;
			}
			findings.push(Finding {
				rule_id: "effect-field-shape".to_string(),
				severity: Severity::Error,
				channel: FindingChannel::Advisory,
				message: format!(
					"value for `{}` is a schema block, but this assignment uses a scalar",
					usage.key
				),
				mod_id: Some(usage.mod_id.clone()),
				path: Some(usage.path.clone()),
				source_file: None,
				evidence: Some(format!("schema expects block; scope_id={}", usage.scope_id)),
				line: Some(usage.line),
				column: Some(usage.column),
				confidence: Some(0.90),
			});
		}
	}
	findings
}

/// Schema-aware scope match: for every key usage whose key is a
/// scope-constrained schema alias (trigger or effect), check whether the
/// effective scope at the usage site is compatible with the schema's declared
/// scope.  Complements the hardcoded `check_scope_type_mismatch` by covering
/// any key the schema itself declares scope for.
fn check_schema_scope_mismatch(index: &SemanticIndex) -> Vec<Finding> {
	let engine = rule_engine();
	let callable_scope_map = build_inferred_callable_scope_map(index);
	let inferred_masks = collect_inferred_callable_masks(index);
	let profile = eu4();
	let mut findings = Vec::new();
	let mut seen = HashSet::new();

	for usage in &index.key_usages {
		if profile
			.classify_content_family(&usage.path)
			.is_some_and(|descriptor| descriptor.scope_policy.dynamic_scope)
		{
			continue;
		}

		let key_lower = usage.key.to_ascii_lowercase();
		let alias = engine
			.alias(CompiledAliasCategory::Effect, &key_lower)
			.or_else(|| engine.alias(CompiledAliasCategory::Trigger, &key_lower));
		let Some(alias) = alias else {
			continue;
		};

		// Aliases scoped to "any" are universal — skip.
		if alias.attributes.scope.is_empty() || alias.attributes.scope.iter().any(|s| s == "any") {
			continue;
		}

		let effective = effective_scope_mask_with_overrides(
			index,
			&callable_scope_map,
			&inferred_masks,
			usage.scope_id,
		);
		if effective.is_empty() {
			// `unknown-scope-type` already covers these.
			continue;
		}

		// Check if the effective scope type name matches any declared scope.
		let scope_name = scope_type_name(&effective);
		if scope_name.is_none()
			|| alias
				.attributes
				.scope
				.iter()
				.any(|declared| Some(declared.as_str()) == scope_name)
		{
			continue;
		}

		let dedup_key = (
			usage.mod_id.as_str(),
			&usage.path,
			usage.line,
			usage.column,
			usage.key.as_str(),
		);
		if !seen.insert(dedup_key) {
			continue;
		}

		let expected = alias.attributes.scope.join(", ");
		let actual = scope_name.unwrap_or("unknown");
		findings.push(Finding {
			rule_id: "schema-scope-mismatch".to_string(),
			severity: Severity::Warning,
			channel: FindingChannel::Advisory,
			message: format!(
				"`{}` is scoped to [{}], but current scope is `{}`",
				usage.key, expected, actual
			),
			mod_id: Some(usage.mod_id.clone()),
			path: Some(usage.path.clone()),
			source_file: None,
			evidence: Some(format!(
				"schema declares scope [{}]; scope_id={}",
				expected, usage.scope_id
			)),
			line: Some(usage.line),
			column: Some(usage.column),
			confidence: Some(0.70),
		});
	}
	findings
}

/// Map a scope set to its primary type name for display.
fn scope_type_name(set: &ScopeSet) -> Option<&'static str> {
	if *set == scope_mask(base_scope::country()) {
		Some("country")
	} else if *set == scope_mask(base_scope::province()) {
		Some("province")
	} else {
		None
	}
}

/// Cross-callable scope tracing: when a scripted trigger or effect is called
/// from a scope that is incompatible with the commands inside its definition,
/// flag the mismatch with the call chain.
///
/// Walks into scripted_trigger and scripted_effect definitions reachable from
/// key_usage call sites, checking each internal command against the caller's
/// effective scope. Bounded by a recursion limit to prevent infinite loops.
fn check_cross_callable_scope(index: &SemanticIndex) -> Vec<Finding> {
	let engine = rule_engine();
	let callable_scope_map = build_inferred_callable_scope_map(index);
	let inferred_masks = collect_inferred_callable_masks(index);
	let mut findings = Vec::new();
	let mut seen = HashSet::new();
	const MAX_DEPTH: usize = 16;

	/// Resolve a reference name to definition indices. Returns empty if
	/// not found.
	fn resolve_def_ids(index: &SemanticIndex, kind: SymbolKind, name: &str) -> Vec<usize> {
		// Build a minimal synthetic reference for lookup.
		let synthetic_ref = crate::model::SymbolReference {
			kind,
			name: name.to_string(),
			module: String::new(),
			mod_id: String::new(),
			path: crate::model::GamePathBuf::parse("_synthetic.txt").expect("valid game path"),
			line: 0,
			column: 0,
			scope_id: 0,
			provided_params: Vec::new(),
			param_bindings: Vec::new(),
			schema_alias: false,
		};
		if kind == SymbolKind::ScriptedEffect {
			crate::game::eu4::script::resolve_scripted_effect_reference_targets(
				index,
				&synthetic_ref,
			)
		} else {
			crate::game::eu4::script::resolve_scripted_trigger_reference_targets(
				index,
				&synthetic_ref,
			)
		}
	}

	let def_by_id: HashMap<usize, &crate::model::SymbolDefinition> =
		index.definitions.iter().enumerate().collect();

	// Stack: (caller_scope_id, definition_id, depth, call_chain)
	struct Pending<'a> {
		def_id: usize,
		caller_scope_id: usize,
		depth: usize,
		call_chain: Vec<&'a str>,
	}

	let mut pending_stack: Vec<Pending<'_>> = Vec::new();

	// Phase 1: seed from references (scripted_effect/trigger calls).
	for reference in &index.references {
		if !matches!(
			reference.kind,
			SymbolKind::ScriptedEffect | SymbolKind::ScriptedTrigger
		) {
			continue;
		}
		let def_ids = resolve_def_ids(index, reference.kind, reference.name.as_str());
		for &def_id in &def_ids {
			pending_stack.push(Pending {
				def_id,
				caller_scope_id: reference.scope_id,
				depth: 1,
				call_chain: vec![reference.name.as_str()],
			});
		}
	}

	// Phase 2: seed from key_usages (direct callable invocations).
	for usage in &index.key_usages {
		// Skip schema-declared commands.
		let key_lower = usage.key.to_ascii_lowercase();
		if engine
			.alias(CompiledAliasCategory::Effect, &key_lower)
			.or_else(|| engine.alias(CompiledAliasCategory::Trigger, &key_lower))
			.is_some()
		{
			continue;
		}

		for kind in [SymbolKind::ScriptedEffect, SymbolKind::ScriptedTrigger] {
			let def_ids = resolve_def_ids(index, kind, usage.key.as_str());
			for &def_id in &def_ids {
				pending_stack.push(Pending {
					def_id,
					caller_scope_id: usage.scope_id,
					depth: 1,
					call_chain: vec![usage.key.as_str()],
				});
			}
		}
	}

	while let Some(pending) = pending_stack.pop() {
		if pending.depth > MAX_DEPTH {
			continue;
		}

		let Some(def) = def_by_id.get(&pending.def_id) else {
			continue;
		};
		let def_scope_id = def.scope_id;

		// Compute the effective scope at the call site. When the key_usage
		// has root scope (0) — a definition body rather than a call site —
		// walk up the scope chain to find the nearest scope ancestor with a
		// non-empty effective mask.
		let caller_scope = {
			let mut sid = pending.caller_scope_id;
			loop {
				let scope = effective_scope_mask_with_overrides(
					index,
					&callable_scope_map,
					&inferred_masks,
					sid,
				);
				if !scope.is_empty() || sid == 0 {
					break scope;
				}
				if let Some(parent) = index.scopes.get(sid).and_then(|s| s.parent) {
					sid = parent;
				} else {
					break scope;
				}
			}
		};

		// Check each key_usage inside this definition's direct scope.
		for inner_usage in &index.key_usages {
			if inner_usage.scope_id != def_scope_id {
				continue;
			}

			// DO NOT skip dynamic-scope families here — the whole point of
			// cross-callable tracing is to validate definition bodies
			// against the caller's concrete scope context.

			let key_lower = inner_usage.key.to_ascii_lowercase();

			// Check if this inner key is a schema alias with scope constraints.
			let alias = engine
				.alias(CompiledAliasCategory::Effect, &key_lower)
				.or_else(|| engine.alias(CompiledAliasCategory::Trigger, &key_lower));
			let Some(alias) = alias else {
				// Not a schema-declared key — may be a nested callable.
				// Push it onto the stack for recursive tracing.
				for kind in [SymbolKind::ScriptedEffect, SymbolKind::ScriptedTrigger] {
					let inner_def_ids = resolve_def_ids(index, kind, inner_usage.key.as_str());
					for &target_id in &inner_def_ids {
						if target_id == pending.def_id {
							continue;
						}
						let mut chain = pending.call_chain.clone();
						chain.push(inner_usage.key.as_str());
						pending_stack.push(Pending {
							def_id: target_id,
							caller_scope_id: pending.caller_scope_id,
							depth: pending.depth + 1,
							call_chain: chain,
						});
					}
				}
				continue;
			};

			if alias.attributes.scope.is_empty()
				|| alias.attributes.scope.iter().any(|s| s == "any")
			{
				continue;
			}

			if caller_scope.is_empty() {
				continue;
			}

			let scope_name = scope_type_name(&caller_scope);
			if scope_name.is_none()
				|| alias
					.attributes
					.scope
					.iter()
					.any(|declared| Some(declared.as_str()) == scope_name)
			{
				continue;
			}

			let expected = alias.attributes.scope.join(", ");
			let actual = scope_name.unwrap_or("unknown");
			let chain_display: Vec<String> =
				pending.call_chain.iter().map(|s| s.to_string()).collect();
			let dedup_key = (
				inner_usage.mod_id.as_str(),
				&inner_usage.path,
				inner_usage.line,
				inner_usage.column,
				inner_usage.key.as_str(),
				pending.def_id,
			);
			if !seen.insert(dedup_key) {
				continue;
			}

			findings.push(Finding {
				rule_id: "cross-callable-scope".to_string(),
				severity: Severity::Warning,
				channel: FindingChannel::Advisory,
				message: format!(
					"`{}` is scoped to [{}], but called through {} in `{}` scope",
					inner_usage.key,
					expected,
					chain_display.join(" → "),
					actual
				),
				mod_id: Some(inner_usage.mod_id.clone()),
				path: Some(inner_usage.path.clone()),
				source_file: None,
				evidence: Some(format!(
					"scope mismatch through callable chain: {}; scope_id={}",
					chain_display.join(" → "),
					pending.caller_scope_id
				)),
				line: Some(inner_usage.line),
				column: Some(inner_usage.column),
				confidence: Some(0.65),
			});
		}
	}

	findings
}

fn check_cross_mod_overlap_advisories(index: &SemanticIndex) -> Vec<Finding> {
	let mut grouped: HashMap<(SymbolKind, String), Vec<_>> = HashMap::new();
	for def in &index.definitions {
		grouped
			.entry((def.kind, def.name.clone()))
			.or_default()
			.push(def);
	}

	let mut findings = Vec::new();
	for ((kind, name), defs) in grouped {
		let mut mods = HashSet::new();
		for def in &defs {
			mods.insert(def.mod_id.as_str());
		}
		if mods.len() < 2 {
			continue;
		}
		let Some(last) = defs.last() else {
			continue;
		};
		let evidence = defs
			.iter()
			.map(|item| item.mod_id.as_str())
			.collect::<Vec<_>>()
			.join(" -> ");
		findings.push(Finding {
			rule_id: "mergeable-overlap".to_string(),
			severity: Severity::Info,
			channel: FindingChannel::Advisory,
			message: format!(
				"cross-mod same-name definition may change resolution target: {} {}",
				symbol_kind_text(kind),
				name
			),
			mod_id: Some(last.mod_id.clone()),
			path: Some(last.path.clone()),
			source_file: None,
			evidence: Some(evidence),
			line: Some(last.line),
			column: Some(last.column),
			confidence: Some(0.7),
		});
	}
	findings
}

#[derive(Clone, Copy)]
enum FlagUsageKind {
	Definition,
	Reference,
}

#[derive(Clone, Copy)]
struct FlagOpSpec {
	kind: &'static str,
	usage: FlagUsageKind,
}

#[derive(Clone)]
struct FlagTemplateUsage {
	kind: &'static str,
	op_key: String,
	param_name: String,
	prefix: String,
	suffix: String,
	path: GamePathBuf,
	line: usize,
	column: usize,
}

/// Flags that are set or maintained by the EU4 engine itself (not via script
/// `set_*_flag = ...`). Reading these via `has_*_flag` is legitimate even when
/// no script setter exists, so we pre-seed them as defined to suppress
/// `unresolved-flag-reference` false positives.
const ENGINE_SET_FLAGS: &[(&str, &str)] = &[
	("country", "vanilla_achievements_enabled"),
	("country", "have_diploannexed"),
	("country", "conquered_province"),
	("country", "has_won_war"),
	("country", "religious_league_war_on_winning_side"),
	("country", "force_converted"),
	("country", "gives_enlightenment_to_neighbors"),
];

/// Pattern derived from a `set_*_flag = prefix_$param$_suffix` setter inside
/// some scripted_effect. Any read whose value matches `<prefix><alphanum_or_._->+<suffix>`
/// is treated as possibly defined: we cannot always pin down every binding
/// site (deeply-nested call chains, optional parameters, base-game callers
/// the indexer does not capture), so suppressing the read is safer than
/// emitting noise.
#[derive(Clone)]
struct TemplatedFlagPattern {
	kind: &'static str,
	prefix: String,
	suffix: String,
}

impl TemplatedFlagPattern {
	fn matches(&self, kind: &str, flag: &str) -> bool {
		if self.kind != kind {
			return false;
		}
		let Some(rest) = flag.strip_prefix(self.prefix.as_str()) else {
			return false;
		};
		let Some(middle) = rest.strip_suffix(self.suffix.as_str()) else {
			return false;
		};
		!middle.is_empty()
			&& middle
				.chars()
				.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-' | ':'))
	}
}

/// A templated setter is allowlist-eligible only if the surrounding literal
/// fragments are specific enough that the resulting pattern is unlikely to
/// match unrelated flags. Without this guard a setter like
/// `set_country_flag = $param$` would silently allow every read.
fn templated_pattern_is_specific(prefix: &str, suffix: &str) -> bool {
	let literal = prefix.len() + suffix.len();
	if literal < 4 {
		return false;
	}
	let alpha = prefix.chars().filter(|ch| ch.is_ascii_alphabetic()).count()
		+ suffix.chars().filter(|ch| ch.is_ascii_alphabetic()).count();
	alpha >= 3
}

fn check_unresolved_flag_references(index: &SemanticIndex) -> Vec<Finding> {
	let table = SymbolTable::new(index);
	let mut defined_flags: HashSet<(String, String)> = HashSet::new();
	for (kind, flag) in ENGINE_SET_FLAGS {
		defined_flags.insert(((*kind).to_string(), (*flag).to_string()));
	}
	let mut findings = Vec::new();
	let mut seen = HashSet::new();

	for usage in &index.scalar_assignments {
		if let Some(spec) = flag_op_spec(usage.key.as_str())
			&& matches!(spec.usage, FlagUsageKind::Definition)
			&& let Some(flag) = normalized_static_symbol(usage.value.as_str())
		{
			defined_flags.insert((spec.kind.to_string(), flag));
		}
	}

	let mut templated_flag_defs: HashMap<usize, Vec<FlagTemplateUsage>> = HashMap::new();
	let mut templated_flag_refs: HashMap<usize, Vec<FlagTemplateUsage>> = HashMap::new();
	let scripted_effect_scope_map: HashMap<usize, usize> = index
		.definitions
		.iter()
		.enumerate()
		.filter_map(|(idx, definition)| {
			if definition.kind == SymbolKind::ScriptedEffect {
				Some((definition.scope_id, idx))
			} else {
				None
			}
		})
		.collect();

	for usage in &index.scalar_assignments {
		let Some(spec) = flag_op_spec(usage.key.as_str()) else {
			continue;
		};
		let Some((param_name, prefix, suffix)) = extract_param_template(usage.value.as_str())
		else {
			continue;
		};
		let Some(def_idx) =
			enclosing_scripted_effect_definition(index, &scripted_effect_scope_map, usage.scope_id)
		else {
			continue;
		};
		let template = FlagTemplateUsage {
			kind: spec.kind,
			op_key: usage.key.clone(),
			param_name: param_name.to_string(),
			prefix,
			suffix,
			path: usage.path.clone(),
			line: usage.line,
			column: usage.column,
		};
		match spec.usage {
			FlagUsageKind::Definition => templated_flag_defs
				.entry(def_idx)
				.or_default()
				.push(template),
			FlagUsageKind::Reference => templated_flag_refs
				.entry(def_idx)
				.or_default()
				.push(template),
		}
	}

	// Build a pattern allowlist from every templated setter found inside a
	// scripted_effect body. We do not require the call site to be present in
	// the index — base-game effects are sometimes invoked through optional
	// parameters or nested scopes the indexer does not cross, so the binding
	// expansion below misses those callers. The pattern check keeps reads of
	// flags shaped like `<prefix><value><suffix>` from being flagged when a
	// matching setter exists somewhere in the resolved input.
	let mut templated_flag_patterns: Vec<TemplatedFlagPattern> = Vec::new();
	let mut seen_patterns: HashSet<(&'static str, String, String)> = HashSet::new();
	for templates in templated_flag_defs.values() {
		for template in templates {
			if !templated_pattern_is_specific(&template.prefix, &template.suffix) {
				continue;
			}
			let key = (
				template.kind,
				template.prefix.clone(),
				template.suffix.clone(),
			);
			if !seen_patterns.insert(key) {
				continue;
			}
			templated_flag_patterns.push(TemplatedFlagPattern {
				kind: template.kind,
				prefix: template.prefix.clone(),
				suffix: template.suffix.clone(),
			});
		}
	}
	let flag_is_allowlisted = |kind: &str, flag: &str| -> bool {
		templated_flag_patterns
			.iter()
			.any(|pattern| pattern.matches(kind, flag))
	};

	for reference in &index.references {
		if reference.kind != SymbolKind::ScriptedEffect {
			continue;
		}
		let bindings: HashMap<&str, &str> = reference
			.param_bindings
			.iter()
			.map(|binding| (binding.name.as_str(), binding.value.as_str()))
			.collect();
		if bindings.is_empty() {
			continue;
		}
		for target in table.scripted(index, reference, SymbolKind::ScriptedEffect) {
			let Some(templates) = templated_flag_defs.get(&target) else {
				if let Some(ref_templates) = templated_flag_refs.get(&target) {
					for template in ref_templates {
						let Some(bound_value) = bindings.get(template.param_name.as_str()) else {
							continue;
						};
						let Some(flag) = apply_flag_template(template, bound_value) else {
							continue;
						};
						let dedup_key = (
							reference.mod_id.as_str(),
							&reference.path,
							reference.line,
							reference.column,
							template.kind,
							flag.clone(),
						);
						if defined_flags.contains(&(template.kind.to_string(), flag.clone())) {
							continue;
						}
						if flag_is_allowlisted(template.kind, flag.as_str()) {
							continue;
						}
						if !seen.insert(dedup_key) {
							continue;
						}
						let def_name = index
							.definitions
							.get(target)
							.map(|item| item.name.as_str())
							.unwrap_or(reference.name.as_str());
						findings.push(Finding {
							rule_id: "unresolved-flag-reference".to_string(),
							severity: Severity::Warning,
							channel: FindingChannel::Advisory,
							message: format!(
								"flag may be undeclared: {}({}) references {}",
								template.op_key, template.kind, flag
							),
							mod_id: Some(reference.mod_id.clone()),
							path: Some(reference.path.clone()),
							source_file: None,
							evidence: Some(format!(
								"call {} binds {}={}; template {}:{}:{} has {} = {}${}${}; inferred value {}",
								def_name,
								template.param_name,
								bound_value,
								template.path,
								template.line,
								template.column,
								template.op_key,
								template.prefix,
								template.param_name,
								template.suffix,
								flag
							)),
							line: Some(reference.line),
							column: Some(reference.column),
							confidence: Some(0.78),
						});
					}
				}
				continue;
			};
			for template in templates {
				let Some(bound_value) = bindings.get(template.param_name.as_str()) else {
					continue;
				};
				let Some(flag) = apply_flag_template(template, bound_value) else {
					continue;
				};
				defined_flags.insert((template.kind.to_string(), flag));
			}
			if let Some(ref_templates) = templated_flag_refs.get(&target) {
				for template in ref_templates {
					let Some(bound_value) = bindings.get(template.param_name.as_str()) else {
						continue;
					};
					let Some(flag) = apply_flag_template(template, bound_value) else {
						continue;
					};
					if defined_flags.contains(&(template.kind.to_string(), flag.clone())) {
						continue;
					}
					if flag_is_allowlisted(template.kind, flag.as_str()) {
						continue;
					}
					let dedup_key = (
						reference.mod_id.as_str(),
						&reference.path,
						reference.line,
						reference.column,
						template.kind,
						flag.clone(),
					);
					if !seen.insert(dedup_key) {
						continue;
					}
					let def_name = index
						.definitions
						.get(target)
						.map(|item| item.name.as_str())
						.unwrap_or(reference.name.as_str());
					findings.push(Finding {
						rule_id: "unresolved-flag-reference".to_string(),
						severity: Severity::Warning,
						channel: FindingChannel::Advisory,
						message: format!(
							"flag may be undeclared: {}({}) references {}",
							template.op_key, template.kind, flag
						),
						mod_id: Some(reference.mod_id.clone()),
						path: Some(reference.path.clone()),
						source_file: None,
						evidence: Some(format!(
							"call {} binds {}={}; template {}:{}:{} has {} = {}${}${}; inferred value {}",
							def_name,
							template.param_name,
							bound_value,
							template.path,
							template.line,
							template.column,
							template.op_key,
							template.prefix,
							template.param_name,
							template.suffix,
							flag
						)),
						line: Some(reference.line),
						column: Some(reference.column),
						confidence: Some(0.78),
					});
				}
			}
		}
	}

	// NOTE: We deliberately do NOT scan `index.scalar_assignments` for
	// literal `has_*_flag` / `had_*_flag` / `clr_*_flag` reads of unknown
	// flags. By Clausewitz syntax these reads are only legal in trigger
	// position (or, for `clr_*_flag`, in effect position), and an unresolved
	// literal read is benign engine semantics: the gate stays closed, or the
	// clear is a no-op. The canonical examples are cross-mod compat gates
	// (`has_global_flag = extended_timeline_mod`) and dead-code branches.
	// Real bugs surface through the templated-derivation paths above (sites
	// 1 and 2), where a parameterized setter is expected by construction but
	// missing.

	findings
}

fn check_missing_localisation_keys(index: &SemanticIndex) -> Vec<Finding> {
	let defined_keys: HashSet<&str> = index
		.localisation_definitions
		.iter()
		.map(|item| item.key.as_str())
		.collect();

	let mut findings = Vec::new();
	let mut seen = HashSet::new();
	for usage in &index.resource_references {
		if usage.key != LOCALISATION_REFERENCE {
			continue;
		}
		let Some(key) = normalized_static_symbol(usage.value.as_str()) else {
			continue;
		};
		if defined_keys.contains(key.as_str()) {
			continue;
		}
		let dedup_key = (
			usage.mod_id.as_str(),
			&usage.path,
			usage.line,
			usage.column,
			key.clone(),
		);
		if !seen.insert(dedup_key) {
			continue;
		}
		findings.push(Finding {
			rule_id: "missing-localisation".to_string(),
			severity: Severity::Warning,
			channel: FindingChannel::Advisory,
			message: format!("localisation key not found: {}", key),
			mod_id: Some(usage.mod_id.clone()),
			path: Some(usage.path.clone()),
			source_file: None,
			evidence: None,
			line: Some(usage.line),
			column: Some(usage.column),
			confidence: Some(0.68),
		});
	}
	findings
}

fn check_duplicate_localisation_keys(index: &SemanticIndex) -> Vec<Finding> {
	let mut findings = Vec::new();
	let mut seen = HashSet::new();
	for duplicate in &index.localisation_duplicates {
		let dedup_key = (
			duplicate.mod_id.as_str(),
			&duplicate.path,
			duplicate.key.as_str(),
			duplicate.duplicate_line,
		);
		if !seen.insert(dedup_key) {
			continue;
		}
		findings.push(Finding {
			rule_id: "duplicate-localisation".to_string(),
			severity: Severity::Warning,
			channel: FindingChannel::Advisory,
			message: format!("duplicate localisation key: {}", duplicate.key),
			mod_id: Some(duplicate.mod_id.clone()),
			path: Some(duplicate.path.clone()),
			source_file: None,
			evidence: Some(format!(
				"first defined at line {}, duplicate at line {}",
				duplicate.first_line, duplicate.duplicate_line
			)),
			line: Some(duplicate.duplicate_line),
			column: Some(1),
			confidence: Some(0.84),
		});
	}
	findings
}

fn flag_op_spec(key: &str) -> Option<FlagOpSpec> {
	let spec = match key {
		"set_global_flag" => FlagOpSpec {
			kind: "global",
			usage: FlagUsageKind::Definition,
		},
		"set_country_flag" => FlagOpSpec {
			kind: "country",
			usage: FlagUsageKind::Definition,
		},
		"set_province_flag" | "set_permanent_province_flag" => FlagOpSpec {
			kind: "province",
			usage: FlagUsageKind::Definition,
		},
		"set_ruler_flag" => FlagOpSpec {
			kind: "ruler",
			usage: FlagUsageKind::Definition,
		},
		"set_heir_flag" => FlagOpSpec {
			kind: "heir",
			usage: FlagUsageKind::Definition,
		},
		"set_consort_flag" => FlagOpSpec {
			kind: "consort",
			usage: FlagUsageKind::Definition,
		},
		"has_global_flag" | "clr_global_flag" | "had_global_flag" => FlagOpSpec {
			kind: "global",
			usage: FlagUsageKind::Reference,
		},
		"has_country_flag" | "clr_country_flag" | "had_country_flag" => FlagOpSpec {
			kind: "country",
			usage: FlagUsageKind::Reference,
		},
		"has_province_flag" | "clr_province_flag" | "had_province_flag" => FlagOpSpec {
			kind: "province",
			usage: FlagUsageKind::Reference,
		},
		"has_ruler_flag" | "clr_ruler_flag" | "had_ruler_flag" => FlagOpSpec {
			kind: "ruler",
			usage: FlagUsageKind::Reference,
		},
		"has_heir_flag" | "clr_heir_flag" | "had_heir_flag" => FlagOpSpec {
			kind: "heir",
			usage: FlagUsageKind::Reference,
		},
		"has_consort_flag" | "clr_consort_flag" | "had_consort_flag" => FlagOpSpec {
			kind: "consort",
			usage: FlagUsageKind::Reference,
		},
		_ => return None,
	};
	Some(spec)
}

fn enclosing_scripted_effect_definition(
	index: &SemanticIndex,
	scope_to_definition: &HashMap<usize, usize>,
	mut scope_id: usize,
) -> Option<usize> {
	loop {
		if let Some(def_idx) = scope_to_definition.get(&scope_id) {
			return Some(*def_idx);
		}
		let parent = index.scopes.get(scope_id).and_then(|scope| scope.parent)?;
		scope_id = parent;
	}
}

fn scope_mask(scope_type: impl Into<ScopeSet>) -> ScopeSet {
	scope_type.into()
}

fn extract_param_template(value: &str) -> Option<(&str, String, String)> {
	let value = value.trim();
	let bytes = value.as_bytes();
	let mut idx = 0;
	let mut found: Option<(usize, usize, &str)> = None;
	while idx < bytes.len() {
		if bytes[idx] == b'$' {
			let start = idx;
			let name_start = idx + 1;
			let mut end = name_start;
			while end < bytes.len() {
				let ch = bytes[end];
				if ch.is_ascii_alphanumeric() || ch == b'_' {
					end += 1;
				} else {
					break;
				}
			}
			if end < bytes.len() && bytes[end] == b'$' && end > name_start {
				if found.is_some() {
					return None;
				}
				let name = &value[name_start..end];
				found = Some((start, end + 1, name));
				idx = end + 1;
				continue;
			}
			return None;
		}
		idx += 1;
	}
	let (start, after_end, name) = found?;
	let prefix = &value[..start];
	let suffix = &value[after_end..];
	if !is_valid_flag_literal(prefix) || !is_valid_flag_literal(suffix) {
		return None;
	}
	Some((name, prefix.to_string(), suffix.to_string()))
}

fn is_valid_flag_literal(part: &str) -> bool {
	part.chars()
		.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-' | ':'))
}

fn apply_flag_template(template: &FlagTemplateUsage, bound_value: &str) -> Option<String> {
	let bound = normalized_static_symbol(bound_value)?;
	let candidate = format!("{}{}{}", template.prefix, bound, template.suffix);
	normalized_static_symbol(&candidate)
}

fn normalized_static_symbol(value: &str) -> Option<String> {
	let value = value.trim();
	if value.is_empty() || value.contains(char::is_whitespace) {
		return None;
	}
	if value.contains('$') || value.contains('[') || value.contains(']') {
		return None;
	}
	if value.contains('@') || value.contains("event_target:") || value.contains("trigger_value:") {
		return None;
	}
	if value
		.chars()
		.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-' | ':'))
	{
		Some(value.to_string())
	} else {
		None
	}
}

fn is_alias_visible(index: &SemanticIndex, mut scope_id: usize, alias: &str) -> bool {
	loop {
		let Some(scope) = index.scopes.get(scope_id) else {
			return false;
		};
		if scope.aliases.contains_key(alias) {
			return true;
		}
		let Some(parent) = scope.parent else {
			return false;
		};
		scope_id = parent;
	}
}

fn symbol_kind_text(kind: SymbolKind) -> &'static str {
	kind.as_str()
}

#[cfg(test)]
mod tests {
	use super::ANALYSIS_CHECKS;
	use std::collections::HashSet;

	#[test]
	fn analysis_checks_keep_explicit_order() {
		let rules = ANALYSIS_CHECKS
			.iter()
			.flat_map(|check| check.rule_ids.iter().copied())
			.collect::<Vec<_>>();
		assert_eq!(
			rules,
			[
				"cross-mod-overshadow",
				"unresolved-call-target",
				"call-in-wrong-position",
				"invisible-scope-alias",
				"missing-effect-parameter",
				"unknown-scope-type",
				"scope-type-mismatch",
				"effect-field-shape",
				"schema-scope-mismatch",
				"cross-callable-scope",
				"mergeable-overlap",
				"unresolved-flag-reference",
				"missing-localisation",
				"duplicate-localisation",
			]
		);
	}

	#[test]
	fn analysis_check_rule_ids_are_unique() {
		let mut seen = HashSet::new();
		for check in ANALYSIS_CHECKS {
			assert!(!check.rule_ids.is_empty());
			for rule_id in check.rule_ids {
				assert!(
					seen.insert(*rule_id),
					"duplicate analysis rule id {rule_id}"
				);
			}
		}
	}
}
