//! The button context a GUI visibility override is written in.
//!
//! An override replaces a province button's own condition, written in the
//! button's original context: under a province window `ROOT` is the clicked
//! province and `FROM` the clicking country. Foch rebinds the two when the
//! action moves to a new entry point, so an override written in the rebound
//! form names the wrong object and the game reads it without complaining.
//!
//! The check reads the CWT schema: it knows in which scope a trigger runs,
//! which scope its argument has to name, and which object each reference
//! names in the button's context. What it cannot know — which button the
//! override is for — it leaves to the mod.

use crate::game::eu4::cwt::{Eu4Dialect, rule_engine};
use crate::game::eu4::script::parser::{AstStatement, AstValue};
use crate::game::schema::bind::{BoundContext, SchemaBinder};
use crate::game::schema::query::{CompiledAlias, CompiledAliasCategory, CompiledRuleValue};
use crate::model::GamePath;

use super::problems::{ProblemAnchor, ProjectProblem};

/// The scope a province button's own condition runs in.
const BUTTON_SCOPE: &str = "province";

/// The scope of the country that clicked the button.
const ACTOR_SCOPE: &str = "country";

/// The scope a trigger compares in, when the schema names one the check can
/// compare.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScopeKind {
	Province,
	Country,
}

/// The problems a visibility override's trigger raises in the button's own
/// context. Every problem is a doubt, not a refusal: the trigger may well be
/// right, and only the mod's button can tell.
pub fn trigger_problems(statements: &[AstStatement], anchor: ProblemAnchor) -> Vec<ProjectProblem> {
	let mut problems = Vec::new();
	let binder = SchemaBinder::new(rule_engine(), &Eu4Dialect, None, trigger_path());
	let Some(bound) = binder.alias_block(&CompiledAliasCategory::Trigger, statements) else {
		return problems;
	};
	// The button's own condition runs in the province scope, whatever the
	// trigger switches to further in.
	let bound = bound.with_scopes(vec![BUTTON_SCOPE.to_string()]);
	walk(&binder, statements, &bound, &mut problems, &anchor);
	problems
}

fn trigger_path() -> &'static GamePath {
	GamePath::new("gui_visibility.txt").expect("synthetic game path")
}

/// Walk the trigger's statements, following the scope every block runs in.
fn walk<'a>(
	binder: &SchemaBinder<'a>,
	statements: &'a [AstStatement],
	bound: &BoundContext<'a, AstStatement>,
	problems: &mut Vec<ProjectProblem>,
	anchor: &ProblemAnchor,
) {
	for statement in statements {
		let AstStatement::Assignment { key, value, .. } = statement else {
			continue;
		};
		let binding = binder.bind(bound, key, value);
		let Some(alias) = binding.matched.and_then(|matched| matched.alias()) else {
			continue;
		};
		match value {
			AstValue::Scalar { value, .. } => {
				check_alias(binder, alias, &value.as_text(), bound, problems, anchor);
			}
			AstValue::Block { items, .. } => {
				let child = binder.child(bound, statement, key, &binding);
				walk(binder, items, &child, problems, anchor);
			}
		}
	}
}

/// Check one trigger against the scope it runs in and the object its
/// argument names.
fn check_alias(
	binder: &SchemaBinder<'_>,
	alias: &CompiledAlias,
	argument: &str,
	bound: &BoundContext<'_, AstStatement>,
	problems: &mut Vec<ProjectProblem>,
	anchor: &ProblemAnchor,
) {
	let active = bound.scopes();
	// A trigger of one scope does not read in another: `alliance_with` is a
	// country trigger and reads nothing under a province window.
	if !binder.alias_scope_matches(alias, active)
		&& let Some(own) = own_scope(alias)
	{
		problems.push(ProjectProblem::warning(
			anchor.clone(),
			format!(
				"`{}` is a {} trigger and reads nothing in the {} scope a province button's condition runs in. Put it in a scope switch, such as `controller = {{ ... }}`.",
				alias.name,
				scope_name(own),
				active
					.first()
					.and_then(|scope| scope_kind(scope))
					.map(scope_name)
					.unwrap_or(BUTTON_SCOPE),
			),
		));
	}
	// The trigger compares its scope against the object its argument names.
	let Some(expected) = expected_scope(binder, alias) else {
		return;
	};
	let Some(named) = named_scope(argument, active) else {
		return;
	};
	if expected == named {
		return;
	}
	let expected_name = scope_name(expected);
	let named_name = scope_name(named);
	let mut message = format!(
		"`{}` compares in the {expected_name} scope, but `{argument}` names the {named_name} here.",
		alias.name
	);
	match argument.trim().to_ascii_uppercase().as_str() {
		"ROOT" if named == ScopeKind::Province => {
			message.push_str(
				" In a province button's own context `ROOT` is the clicked province and `FROM` the clicking country; write `FROM` to name the country.",
			);
		}
		"FROM" if named == ScopeKind::Country => {
			message.push_str(
				" In a province button's own context `FROM` is the clicking country and `ROOT` the clicked province; write `ROOT` to name the province.",
			);
		}
		_ => {}
	}
	problems.push(ProjectProblem::warning(anchor.clone(), message));
}

/// The scope the alias itself compares in, when the schema names one.
fn own_scope(alias: &CompiledAlias) -> Option<ScopeKind> {
	alias
		.attributes
		.scope
		.iter()
		.find_map(|scope| scope_kind(scope))
}

/// The scope the alias expects its argument to name: what the alias declares
/// it takes, or the scope the alias compares in.
fn expected_scope(binder: &SchemaBinder<'_>, alias: &CompiledAlias) -> Option<ScopeKind> {
	let declared = binder
		.engine
		.alias_overloads(alias.category.clone(), &alias.name)
		.filter_map(|overload| match &overload.value {
			CompiledRuleValue::Scalar(text) => scope_type(text),
			_ => None,
		})
		.next();
	declared.or_else(|| own_scope(alias))
}

/// The scope a `scope[...]` value names.
fn scope_type(text: &str) -> Option<ScopeKind> {
	let inner = text.strip_prefix("scope[")?.strip_suffix(']')?;
	scope_kind(inner)
}

/// The scope a schema scope name stands for, when the check can compare it.
fn scope_kind(scope: &str) -> Option<ScopeKind> {
	match scope {
		"province" => Some(ScopeKind::Province),
		"country" => Some(ScopeKind::Country),
		_ => None,
	}
}

/// The scope the object an argument names is in, in the button's context.
fn named_scope(argument: &str, active: &[String]) -> Option<ScopeKind> {
	match argument.trim().to_ascii_uppercase().as_str() {
		// The clicked province.
		"ROOT" => Some(ScopeKind::Province),
		// The country that clicked the button.
		"FROM" => Some(ScopeKind::Country),
		// The scope the block runs in.
		"THIS" => active.first().and_then(|scope| scope_kind(scope)),
		_ => None,
	}
}

/// The name of a scope, as the schema writes it.
fn scope_name(kind: ScopeKind) -> &'static str {
	match kind {
		ScopeKind::Province => "province",
		ScopeKind::Country => ACTOR_SCOPE,
	}
}
