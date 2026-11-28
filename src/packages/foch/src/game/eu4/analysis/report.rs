use crate::model::{
	ChannelMode, CheckResult, ConflictKind, DepMisuseFinding, Finding, FindingChannel,
	MergePlanEntry, MergePlanResult, MergePlanStrategy, MergeReport, MergeReportStatus,
	STALE_VANILLA_FALLBACK_RULE_ID, Severity,
};
use std::collections::{BTreeMap, BTreeSet};

pub fn render_text(result: &CheckResult, color: bool, channel: ChannelMode) -> String {
	let findings = result.filtered_findings(channel);
	let mut lines = Vec::new();
	lines.push("Foch Check Report".to_string());
	lines.push(format!("fatal_errors: {}", result.fatal_errors.len()));
	lines.push(format!("findings: {}", findings.len()));
	lines.push(format!("strict_findings: {}", result.strict_findings.len()));
	lines.push(format!(
		"advisory_findings: {}",
		result.advisory_findings.len()
	));
	lines.push(format!(
		"analysis: text_documents={} parsed_files={} parse_errors={} scopes={} defs={} refs={} aliases={} windows_1252_files={}",
		result.analysis_meta.text_documents,
		result.analysis_meta.parsed_files,
		result.analysis_meta.parse_errors,
		result.analysis_meta.scopes,
		result.analysis_meta.symbol_definitions,
		result.analysis_meta.symbol_references,
		result.analysis_meta.alias_usages,
		result.analysis_meta.windows_1252_files
	));
	lines.push(format!(
		"parse_families: clausewitz_mainline={{documents:{} failed:{} issues:{}}} localisation={{documents:{} failed:{} issues:{}}} csv={{documents:{} failed:{} issues:{}}} json={{documents:{} failed:{} issues:{}}}",
		result.analysis_meta.parse_stats.clausewitz_mainline.documents,
		result
			.analysis_meta
			.parse_stats
			.clausewitz_mainline
			.parse_failed_documents,
		result
			.analysis_meta
			.parse_stats
			.clausewitz_mainline
			.parse_issue_count,
		result.analysis_meta.parse_stats.localisation.documents,
		result
			.analysis_meta
			.parse_stats
			.localisation
			.parse_failed_documents,
		result
			.analysis_meta
			.parse_stats
			.localisation
			.parse_issue_count,
		result.analysis_meta.parse_stats.csv.documents,
		result.analysis_meta.parse_stats.csv.parse_failed_documents,
		result.analysis_meta.parse_stats.csv.parse_issue_count,
		result.analysis_meta.parse_stats.json.documents,
		result.analysis_meta.parse_stats.json.parse_failed_documents,
		result.analysis_meta.parse_stats.json.parse_issue_count
	));

	for fatal in &result.fatal_errors {
		lines.push(format!("[FATAL] {fatal}"));
	}

	for finding in &findings {
		lines.push(render_finding(finding, color));
	}

	append_findings_by_rule_summary(&mut lines, &findings, color);

	lines.join("\n")
}

fn append_findings_by_rule_summary(lines: &mut Vec<String>, findings: &[Finding], color: bool) {
	lines.push(String::new());

	if findings.is_empty() {
		lines.push("Findings by rule: (no findings)".to_string());
		return;
	}

	let mut counts: BTreeMap<(String, u8, u8), usize> = BTreeMap::new();
	for finding in findings {
		*counts
			.entry((
				finding.rule_id.clone(),
				severity_order(finding.severity),
				channel_order(finding.channel),
			))
			.or_insert(0) += 1;
	}

	let mut sorted = counts.into_iter().collect::<Vec<_>>();
	sorted.sort_by(
		|((rule_a, severity_a, channel_a), count_a), ((rule_b, severity_b, channel_b), count_b)| {
			count_b
				.cmp(count_a)
				.then_with(|| rule_a.cmp(rule_b))
				.then_with(|| severity_a.cmp(severity_b))
				.then_with(|| channel_a.cmp(channel_b))
		},
	);

	let count_width = sorted
		.iter()
		.map(|(_, count)| count.to_string().len())
		.max()
		.unwrap_or("count".len())
		.max("count".len());

	lines.push("Findings by rule:".to_string());
	lines.push(format!(
		"  {:>count_width$}  {:<7}  {:<9}  {}",
		"count", "severity", "channel", "rule_id"
	));
	lines.push(format!(
		"  {:>count_width$}  {:<7}  {:<9}  {}",
		"-".repeat(count_width),
		"--------",
		"---------",
		"-------"
	));

	for ((rule_id, severity, channel), count) in sorted {
		lines.push(format!(
			"  {:>count_width$}  {}  {:<9}  {}",
			count,
			render_summary_severity(severity_from_order(severity), color),
			channel_label(channel_from_order(channel)),
			summary_rule_label(rule_id.as_str())
		));
	}
	lines.push(format!("  (total: {})", findings.len()));
}

fn summary_rule_label(rule_id: &str) -> String {
	match rule_id {
		STALE_VANILLA_FALLBACK_RULE_ID => "S002B  stale-vanilla-fallback".to_string(),
		_ => rule_id.to_string(),
	}
}

fn severity_order(severity: Severity) -> u8 {
	match severity {
		Severity::Error => 0,
		Severity::Warning => 1,
		Severity::Info => 2,
	}
}

fn severity_from_order(order: u8) -> Severity {
	match order {
		0 => Severity::Error,
		1 => Severity::Warning,
		_ => Severity::Info,
	}
}

fn channel_order(channel: FindingChannel) -> u8 {
	match channel {
		FindingChannel::Strict => 0,
		FindingChannel::Advisory => 1,
	}
}

fn channel_from_order(order: u8) -> FindingChannel {
	match order {
		0 => FindingChannel::Strict,
		_ => FindingChannel::Advisory,
	}
}

fn severity_label(severity: Severity) -> &'static str {
	match severity {
		Severity::Error => "Error",
		Severity::Warning => "Warning",
		Severity::Info => "Info",
	}
}

fn channel_label(channel: FindingChannel) -> &'static str {
	match channel {
		FindingChannel::Strict => "Strict",
		FindingChannel::Advisory => "Advisory",
	}
}

fn render_summary_severity(severity: Severity, color: bool) -> String {
	let padded = format!("{:<7}", severity_label(severity));
	if color {
		match severity {
			Severity::Error => console::style(padded).red().bold().to_string(),
			Severity::Warning => console::style(padded).yellow().bold().to_string(),
			Severity::Info => console::style(padded).cyan().bold().to_string(),
		}
	} else {
		padded
	}
}

pub fn render_merge_plan_text(result: &MergePlanResult) -> String {
	let mut lines = Vec::new();
	lines.push("Foch Merge Plan".to_string());
	lines.push(format!("game: {}", result.game));
	lines.push(format!("playset_name: {}", result.playset_name));
	lines.push(format!("generated_at: {}", result.generated_at));
	lines.push(format!("include_game_base: {}", result.include_game_base));
	lines.push(format!("fatal_errors: {}", result.fatal_errors.len()));
	lines.push(format!("total_paths: {}", result.strategies.total_paths));
	lines.push(format!("copy_through: {}", result.strategies.copy_through));
	lines.push(format!(
		"last_writer_overlay: {}",
		result.strategies.last_writer_overlay
	));
	lines.push(format!(
		"structural_merge: {}",
		result.strategies.structural_merge
	));
	lines.push(format!(
		"localisation_merge: {}",
		result.strategies.localisation_merge
	));
	lines.push(format!(
		"manual_conflict: {}",
		result.strategies.manual_conflict
	));

	for fatal in &result.fatal_errors {
		lines.push(format!("[FATAL] {fatal}"));
	}

	for strategy in [
		MergePlanStrategy::ManualConflict,
		MergePlanStrategy::StructuralMerge,
		MergePlanStrategy::LocalisationMerge,
		MergePlanStrategy::Generated,
		MergePlanStrategy::LastWriterOverlay,
	] {
		for entry in result
			.paths
			.iter()
			.filter(|entry| entry.strategy == strategy)
		{
			lines.push(render_merge_plan_entry(entry));
		}
	}

	lines.join("\n")
}

pub fn merge_plan_exit_code(result: &MergePlanResult) -> i32 {
	if result.has_fatal_errors() {
		1
	} else if result.has_manual_conflicts() {
		2
	} else {
		0
	}
}

/// Returns the set of mod_ids that have both a V1 stale-target finding
/// and a V2 version-mismatch finding in the same merge report.
pub fn cross_tagged_mod_ids(report: &MergeReport) -> BTreeSet<String> {
	let v1_mods: BTreeSet<&str> = report
		.stale_vanilla_targets
		.iter()
		.map(|target| target.mod_id.as_str())
		.collect();
	let v2_mods: BTreeSet<&str> = report
		.version_mismatch
		.iter()
		.map(|finding| finding.mod_id.as_str())
		.collect();
	v1_mods
		.intersection(&v2_mods)
		.map(|mod_id| (*mod_id).to_string())
		.collect()
}

pub fn render_merge_report_text(report: &MergeReport) -> String {
	let cross_tagged_mods = cross_tagged_mod_ids(report);
	let mut lines = Vec::new();
	lines.push("Foch Merge Report".to_string());
	lines.push(format!(
		"status: {}",
		render_merge_report_status(report.status)
	));
	if let Some(reason) = report.fatal_reason.as_deref() {
		lines.push(format!("[FATAL] {reason}"));
	}
	if let Some(cache_source) = report.cache_source.as_deref() {
		lines.push(format!("cache_source: {cache_source}"));
	}
	if !cross_tagged_mods.is_empty() {
		lines.push(format!(
			"cross_tagged_mods: {} (mods with both V1 stale-target AND V2 version-mismatch — likely outdated or unmaintained)",
			cross_tagged_mods.len()
		));
	}
	lines.push(format!(
		"manual_conflict_count: {}",
		report.manual_conflict_count
	));
	lines.push(format!(
		"unsupported_input_count: {}",
		report.unsupported_input_count
	));
	lines.push(format!(
		"engine_failure_count: {}",
		report.engine_failure_count
	));
	lines.push(format!(
		"generated_file_count: {}",
		report.generated_file_count
	));
	lines.push(format!("copied_file_count: {}", report.copied_file_count));
	lines.push(format!("overlay_file_count: {}", report.overlay_file_count));
	lines.push(format!(
		"base_passthrough_skipped_file_count: {}",
		report.base_passthrough_skipped_file_count
	));
	lines.push(format!(
		"noop_skipped_file_count: {}",
		report.noop_skipped_file_count
	));
	lines.push(format!(
		"cross_file_noop_skipped_file_count: {}",
		report.cross_file_noop_skipped_file_count
	));
	lines.push(format!(
		"per_entry_noop_skipped_count: {}",
		report.per_entry_noop_skipped_count
	));
	lines.push(format!(
		"validation: fatal_errors={} strict_findings={} advisory_findings={} parse_errors={} unresolved_references={} missing_localisation={}",
		report.validation.fatal_errors,
		report.validation.strict_findings,
		report.validation.advisory_findings,
		report.validation.parse_errors,
		report.validation.unresolved_references,
		report.validation.missing_localisation
	));
	append_conflict_resolutions_section(&mut lines, report);
	append_translation_adoptions_section(&mut lines, report);
	append_dep_misuse_section(&mut lines, report);
	append_version_mismatch_section(&mut lines, report);
	append_cross_tagged_mods_section(&mut lines, &cross_tagged_mods);
	lines.join("\n")
}

fn append_translation_adoptions_section(lines: &mut Vec<String>, report: &MergeReport) {
	if report.translation_adoptions.is_empty() {
		return;
	}
	lines.push(String::new());
	lines.push(format!(
		"translation_adoptions: {}",
		report.translation_adoptions.len()
	));
	for adoption in &report.translation_adoptions {
		let basis = match adoption.basis {
			crate::model::TranslationAdoptionBasis::Explicit => "explicit",
			crate::model::TranslationAdoptionBasis::TagAndDependency => "tag_and_dependency",
		};
		lines.push(format!(
			"  - path: {} field: {} translator: {} source: {} basis: {basis} adopted: {}",
			adoption.path,
			adoption.field,
			adoption.translator_mod_id,
			adoption.source_mod_id,
			adoption.adopted,
		));
	}
}

fn append_conflict_resolutions_section(lines: &mut Vec<String>, report: &MergeReport) {
	if report.conflict_resolutions.is_empty() {
		return;
	}

	lines.push(String::new());
	lines.push(format!(
		"conflict_resolutions: {}",
		report.conflict_resolutions.len()
	));
	for resolution in &report.conflict_resolutions {
		lines.push(format!("  - path: {}", resolution.path));
		lines.push(format!("    reason: {}", resolution.reason));
		lines.push(format!(
			"    deferred_reason: {}",
			resolution.deferred_reason.as_str()
		));
		if let Some(kind) = resolution.kind {
			lines.push(format!("    kind: {}", render_conflict_kind(kind)));
		}
		if resolution.leaf_conflicts.is_empty() {
			continue;
		}
		lines.push("    leaf_conflicts:".to_string());
		for leaf in &resolution.leaf_conflicts {
			let address = if leaf.address_path.is_empty() {
				leaf.address_key.clone()
			} else {
				format!("{}/{}", leaf.address_path, leaf.address_key)
			};
			lines.push(format!(
				"      - address: {} conflict_id: {}",
				address, leaf.conflict_id
			));
			if let Some(kind) = leaf.kind {
				lines.push(format!("        kind: {}", render_conflict_kind(kind)));
			}
			for contributor in &leaf.contributors {
				lines.push(format!(
					"          - {}:{} precedence={}",
					contributor.mod_id, contributor.mod_version, contributor.precedence
				));
			}
		}
	}
}

fn render_conflict_kind(kind: ConflictKind) -> &'static str {
	kind.as_str()
}

fn append_version_mismatch_section(lines: &mut Vec<String>, report: &MergeReport) {
	if report.version_mismatch.is_empty() {
		return;
	}

	lines.push(String::new());
	lines.push(format!(
		"⚠ Mod supported_version mismatch detected ({} findings):",
		report.version_mismatch.len()
	));
	for finding in &report.version_mismatch {
		let marker = match finding.severity {
			Severity::Info => "ℹ",
			Severity::Warning => "⚠",
			Severity::Error => "✖",
		};
		lines.push(String::new());
		lines.push(format!(
			"  {marker} mod {} ({}) declares supported_version = {}",
			finding.mod_id,
			quote(&finding.mod_display_name),
			quote(&finding.supported_version)
		));
		lines.push(format!(
			"  but vanilla game version is {}.",
			quote(&finding.game_version)
		));
		lines.push(format!("  {}", finding.message));
	}
}

fn append_cross_tagged_mods_section(lines: &mut Vec<String>, mod_ids: &BTreeSet<String>) {
	if mod_ids.is_empty() {
		return;
	}

	let mod_label = if mod_ids.len() == 1 { "mod" } else { "mods" };
	lines.push(String::new());
	lines.push(format!(
		"⚠ Cross-tagged mods ({} {} with both V1 stale-target AND V2 version-mismatch):",
		mod_ids.len(),
		mod_label
	));
	for mod_id in mod_ids {
		lines.push(format!(
			"  - {mod_id}: has both V1 stale-target and V2 version-mismatch findings in this report"
		));
	}
}

fn append_dep_misuse_section(lines: &mut Vec<String>, report: &MergeReport) {
	if report.dep_misuse.is_empty() {
		return;
	}

	let mut groups: BTreeMap<String, Vec<&DepMisuseFinding>> = BTreeMap::new();
	for finding in &report.dep_misuse {
		groups
			.entry(finding.suspicious_dep_id.clone())
			.or_default()
			.push(finding);
	}
	for findings in groups.values_mut() {
		findings.sort_by(|left, right| {
			left.mod_id
				.cmp(&right.mod_id)
				.then_with(|| left.mod_display_name.cmp(&right.mod_display_name))
		});
	}

	lines.push(String::new());
	lines.push(format!(
		"⚠ Dependency misuse detected ({} declarations to non-referenced mods):",
		report.dep_misuse.len()
	));

	let mut singleton_findings = Vec::new();
	let mut rendered_findings = Vec::new();
	for (dep_id, findings) in &groups {
		if findings.len() == 1 {
			singleton_findings.push(findings[0]);
			continue;
		}

		let dep_display = &findings[0].suspicious_dep_display_name;
		let (mod_id_width, mod_name_width) = dep_misuse_mod_widths(findings);
		lines.push(String::new());
		lines.push(format!(
			"  {} mods declare dependencies on {} ({}):",
			findings.len(),
			quote(dep_display),
			dep_id
		));
		for finding in findings.iter().copied() {
			lines.push(format!(
				"    {:<mod_id_width$}  {:<mod_name_width$}  {}",
				finding.mod_id,
				finding.mod_display_name,
				dep_misuse_false_delete_annotation(finding.evidence.false_remove_count)
			));
			rendered_findings.push(finding);
		}
	}

	if !singleton_findings.is_empty() {
		let (mod_id_width, mod_name_width, dep_width) =
			dep_misuse_other_widths(&singleton_findings);
		lines.push(String::new());
		lines.push("  Other declarations:".to_string());
		for finding in singleton_findings {
			let dep_display = format!(
				"{} {}",
				finding.suspicious_dep_id, finding.suspicious_dep_display_name
			);
			lines.push(format!(
				"    {:<mod_id_width$}  {:<mod_name_width$}  → {:<dep_width$}  {}",
				finding.mod_id,
				finding.mod_display_name,
				dep_display,
				dep_misuse_false_delete_annotation(finding.evidence.false_remove_count)
			));
			rendered_findings.push(finding);
		}
	}

	lines.push(String::new());
	lines.push(
		"  Override locally — copy this block into foch.toml at your playset root:".to_string(),
	);
	for finding in rendered_findings {
		lines.push(String::new());
		lines.push("  [[overrides]]".to_string());
		lines.push(format!("  mod = {}", quote(&finding.mod_id)));
		lines.push(format!("  dep = {}", quote(&finding.suspicious_dep_id)));
	}
}

fn dep_misuse_mod_widths(findings: &[&DepMisuseFinding]) -> (usize, usize) {
	let mod_id_width = findings
		.iter()
		.map(|finding| finding.mod_id.len())
		.max()
		.unwrap_or(0);
	let mod_name_width = findings
		.iter()
		.map(|finding| finding.mod_display_name.len())
		.max()
		.unwrap_or(0);
	(mod_id_width, mod_name_width)
}

fn dep_misuse_other_widths(findings: &[&DepMisuseFinding]) -> (usize, usize, usize) {
	let (mod_id_width, mod_name_width) = dep_misuse_mod_widths(findings);
	let dep_width = findings
		.iter()
		.map(|finding| {
			finding.suspicious_dep_id.len() + 1 + finding.suspicious_dep_display_name.len()
		})
		.max()
		.unwrap_or(0);
	(mod_id_width, mod_name_width, dep_width)
}

fn dep_misuse_false_delete_annotation(false_remove_count: u32) -> String {
	match false_remove_count {
		0 => "(no false-positive deletes)".to_string(),
		1 => "(1 false-positive delete!)".to_string(),
		count => format!("({count} false-positive deletes!)"),
	}
}

fn quote(value: &str) -> String {
	format!("\"{}\"", value.replace('"', "\\\""))
}

pub fn merge_report_exit_code(report: &MergeReport) -> i32 {
	match report.status {
		MergeReportStatus::Ready => 0,
		MergeReportStatus::PartialSuccess => 0,
		MergeReportStatus::Blocked => 2,
		MergeReportStatus::Fatal => 1,
	}
}

fn render_finding(finding: &Finding, color: bool) -> String {
	let level = match finding.severity {
		Severity::Error => "ERROR",
		Severity::Warning => "WARN",
		Severity::Info => "INFO",
	};
	let level = if color {
		match finding.severity {
			Severity::Error => console::style(level).red().bold().to_string(),
			Severity::Warning => console::style(level).yellow().bold().to_string(),
			Severity::Info => console::style(level).cyan().bold().to_string(),
		}
	} else {
		level.to_string()
	};

	let path = finding
		.path
		.as_ref()
		.map(ToString::to_string)
		.or_else(|| {
			finding
				.source_file
				.as_ref()
				.map(|value| value.display().to_string())
		})
		.unwrap_or_else(|| "<none>".to_string());
	let mod_id = finding
		.mod_id
		.clone()
		.unwrap_or_else(|| "<none>".to_string());
	let evidence = finding.evidence.clone().unwrap_or_default();
	let line = finding
		.line
		.map(|value| value.to_string())
		.unwrap_or_else(|| "-".to_string());
	let column = finding
		.column
		.map(|value| value.to_string())
		.unwrap_or_else(|| "-".to_string());

	format!(
		"[{level}] {} {} channel={:?} mod={} path={} line={} col={} {}",
		finding.rule_id, finding.message, finding.channel, mod_id, path, line, column, evidence
	)
}

fn render_merge_plan_entry(entry: &MergePlanEntry) -> String {
	let strategy = match entry.strategy {
		MergePlanStrategy::CopyThrough => "COPY_THROUGH",
		MergePlanStrategy::LastWriterOverlay => "LAST_WRITER_OVERLAY",
		MergePlanStrategy::StructuralMerge => "STRUCTURAL_MERGE",
		MergePlanStrategy::LocalisationMerge => "LOCALISATION_MERGE",
		MergePlanStrategy::ManualConflict => "MANUAL_CONFLICT",
		MergePlanStrategy::Generated => "GENERATED",
	};
	let contributors = entry
		.contributors
		.iter()
		.map(|item| item.mod_id.clone())
		.collect::<Vec<_>>()
		.join(" -> ");
	let winner = entry
		.winner
		.as_ref()
		.map(|item| item.mod_id.clone())
		.unwrap_or_else(|| "<none>".to_string());
	let notes = if entry.notes.is_empty() {
		String::new()
	} else {
		format!(" notes={}", entry.notes.join(" | "))
	};

	// A unit can write one file per contributing directory; showing only the
	// primary would understate the plan.
	format!(
		"[{strategy}] path={} winner={} contributors={}{}",
		entry
			.target
			.output_paths()
			.iter()
			.map(|path| path.as_str())
			.collect::<Vec<_>>()
			.join(", "),
		winner,
		contributors,
		notes
	)
}

fn render_merge_report_status(status: MergeReportStatus) -> &'static str {
	match status {
		MergeReportStatus::Ready => "READY",
		MergeReportStatus::PartialSuccess => "PARTIAL_SUCCESS",
		MergeReportStatus::Blocked => "BLOCKED",
		MergeReportStatus::Fatal => "FATAL",
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn finding(rule_id: &str, severity: Severity, channel: FindingChannel) -> Finding {
		Finding {
			rule_id: rule_id.to_string(),
			severity,
			channel,
			message: "synthetic finding".to_string(),
			mod_id: None,
			path: None,
			source_file: None,
			evidence: None,
			line: None,
			column: None,
			confidence: None,
		}
	}

	#[test]
	fn render_text_appends_findings_by_rule_summary() {
		let mut result = CheckResult {
			findings: vec![
				finding("alpha-rule", Severity::Warning, FindingChannel::Advisory),
				finding("beta-rule", Severity::Error, FindingChannel::Strict),
				finding("alpha-rule", Severity::Warning, FindingChannel::Advisory),
			],
			..Default::default()
		};
		result.recompute_channels();

		let output = render_text(&result, false, ChannelMode::All);
		let summary = output
			.split("Findings by rule:")
			.nth(1)
			.expect("summary section should be present");

		assert!(summary.contains("alpha-rule"));
		assert!(summary.contains("beta-rule"));
		assert!(summary.contains("Warning"));
		assert!(summary.contains("Advisory"));
		assert!(summary.contains("Error"));
		assert!(summary.contains("Strict"));
		assert!(summary.contains("(total: 3)"));
		assert!(summary.lines().any(|line| {
			line.contains('2')
				&& line.contains("Warning")
				&& line.contains("Advisory")
				&& line.contains("alpha-rule")
		}));
		assert!(summary.lines().any(|line| {
			line.contains('1')
				&& line.contains("Error")
				&& line.contains("Strict")
				&& line.contains("beta-rule")
		}));
		assert!(summary.find("alpha-rule") < summary.find("beta-rule"));
	}

	/// A script finding shows its game path; a finding about an input file
	/// shows that file's physical path, as it did before `path` split.
	#[test]
	fn rendered_findings_name_the_game_path_or_else_the_input_file() {
		let mut script = finding("script-rule", Severity::Warning, FindingChannel::Advisory);
		script.path = Some(crate::model::GamePathBuf::parse("events/x.txt").expect("valid"));
		assert!(
			render_finding(&script, false).contains(" path=events/x.txt "),
			"{}",
			render_finding(&script, false)
		);

		let playlist = std::env::temp_dir().join("playlist.json");
		let mut input = finding("input-rule", Severity::Error, FindingChannel::Strict);
		input.source_file = Some(playlist.clone());
		let rendered = render_finding(&input, false);
		assert!(
			rendered.contains(&format!(" path={} ", playlist.display())),
			"{rendered}"
		);

		let rendered = render_finding(
			&finding("bare-rule", Severity::Info, FindingChannel::Advisory),
			false,
		);
		assert!(rendered.contains(" path=<none> "), "{rendered}");
	}

	#[test]
	fn render_text_appends_empty_findings_summary() {
		let output = render_text(&CheckResult::default(), false, ChannelMode::All);

		assert!(output.contains("\nFindings by rule: (no findings)"));
		assert!(!output.contains("  count  severity"));
	}

	#[test]
	fn render_text_labels_stale_vanilla_fallback_summary_row() {
		let mut result = CheckResult {
			findings: vec![finding(
				STALE_VANILLA_FALLBACK_RULE_ID,
				Severity::Error,
				FindingChannel::Strict,
			)],
			..Default::default()
		};
		result.recompute_channels();

		let output = render_text(&result, false, ChannelMode::All);

		assert!(output.contains("S002B  stale-vanilla-fallback"));
	}

	fn stale_vanilla_target(mod_id: &str) -> crate::model::StaleVanillaTargetDescriptor {
		crate::model::StaleVanillaTargetDescriptor {
			mod_id: mod_id.to_string(),
			mod_version: "1.0".to_string(),
			file_path: crate::model::GamePathBuf::parse("common/example.txt")
				.expect("valid game path"),
			patch_kind: "replace".to_string(),
			target_path: vec!["root".to_string()],
			target_key: None,
			note: None,
		}
	}

	fn version_mismatch_finding(mod_id: &str) -> crate::model::VersionMismatchFinding {
		crate::model::VersionMismatchFinding {
			tag: "version_mismatch".to_string(),
			severity: Severity::Warning,
			mod_id: mod_id.to_string(),
			mod_display_name: format!("Mod {mod_id}"),
			supported_version: "1.36.*".to_string(),
			game_version: "1.37.5".to_string(),
			message: "supported_version does not match game version".to_string(),
		}
	}

	fn mod_set(mod_ids: &[&str]) -> BTreeSet<String> {
		mod_ids.iter().map(|mod_id| (*mod_id).to_string()).collect()
	}

	#[test]
	fn cross_tagged_mod_ids_empty_when_disjoint() {
		let report = MergeReport {
			stale_vanilla_targets: vec![stale_vanilla_target("A"), stale_vanilla_target("B")],
			version_mismatch: vec![version_mismatch_finding("C"), version_mismatch_finding("D")],
			..MergeReport::default()
		};

		assert!(cross_tagged_mod_ids(&report).is_empty());
	}

	#[test]
	fn cross_tagged_mod_ids_returns_intersection() {
		let report = MergeReport {
			stale_vanilla_targets: vec![
				stale_vanilla_target("A"),
				stale_vanilla_target("B"),
				stale_vanilla_target("C"),
			],
			version_mismatch: vec![
				version_mismatch_finding("B"),
				version_mismatch_finding("C"),
				version_mismatch_finding("D"),
			],
			..MergeReport::default()
		};

		assert_eq!(cross_tagged_mod_ids(&report), mod_set(&["B", "C"]));
	}

	#[test]
	fn cross_tagged_mod_ids_dedups_per_mod() {
		let report = MergeReport {
			stale_vanilla_targets: vec![
				stale_vanilla_target("A"),
				stale_vanilla_target("A"),
				stale_vanilla_target("B"),
			],
			version_mismatch: vec![version_mismatch_finding("A"), version_mismatch_finding("C")],
			..MergeReport::default()
		};

		assert_eq!(cross_tagged_mod_ids(&report), mod_set(&["A"]));
	}

	#[test]
	fn render_merge_report_text_emits_cross_tag_section_when_intersection_nonempty() {
		let report = MergeReport {
			stale_vanilla_targets: vec![stale_vanilla_target("A"), stale_vanilla_target("B")],
			version_mismatch: vec![version_mismatch_finding("B"), version_mismatch_finding("C")],
			..MergeReport::default()
		};

		let output = render_merge_report_text(&report);

		assert!(output.contains(
			"cross_tagged_mods: 1 (mods with both V1 stale-target AND V2 version-mismatch"
		));
		assert!(output.contains(
			"⚠ Cross-tagged mods (1 mod with both V1 stale-target AND V2 version-mismatch):"
		));
		assert!(output.contains("  - B:"));
	}

	#[test]
	fn render_merge_report_text_emits_fatal_reason_line_when_present() {
		let report = MergeReport {
			status: MergeReportStatus::Fatal,
			fatal_reason: Some(
				"missing installed base data for eu4 1.37.0; run `foch data install eu4`"
					.to_string(),
			),
			..MergeReport::default()
		};

		let output = render_merge_report_text(&report);

		assert!(output.contains("status: FATAL"));
		assert!(output.contains(
			"[FATAL] missing installed base data for eu4 1.37.0; run `foch data install eu4`"
		));
	}

	#[test]
	fn render_merge_report_text_omits_fatal_reason_line_when_absent() {
		let output = render_merge_report_text(&MergeReport::default());
		assert!(!output.contains("[FATAL]"));
	}

	#[test]
	fn render_merge_report_text_lists_translation_adoptions() {
		let report = MergeReport {
			translation_adoptions: vec![crate::model::MergeReportTranslationAdoption {
				path: crate::model::GamePathBuf::parse("common/custom_gui/buttons.txt")
					.expect("path"),
				field: "custom_button/tooltip".to_string(),
				translator_mod_id: "2411504869".to_string(),
				source_mod_id: "2164202838".to_string(),
				basis: crate::model::TranslationAdoptionBasis::TagAndDependency,
				adopted: "译文".to_string(),
			}],
			..MergeReport::default()
		};
		let output = render_merge_report_text(&report);
		assert!(output.contains("translation_adoptions: 1"));
		assert!(output.contains("translator: 2411504869"));
		assert!(output.contains("source: 2164202838"));
		assert!(output.contains("basis: tag_and_dependency"));
		assert!(output.contains("adopted: 译文"));
		assert!(
			!render_merge_report_text(&MergeReport::default()).contains("translation_adoptions")
		);
	}

	fn dep_misuse_finding(
		mod_id: &str,
		mod_display_name: &str,
		dep_id: &str,
		dep_display_name: &str,
		false_remove_count: u32,
	) -> DepMisuseFinding {
		DepMisuseFinding {
			mod_id: mod_id.to_string(),
			mod_display_name: mod_display_name.to_string(),
			suspicious_dep_id: dep_id.to_string(),
			suspicious_dep_display_name: dep_display_name.to_string(),
			evidence: crate::model::DepMisuseEvidence {
				semantic_refs_to_dep: 0,
				false_remove_count,
			},
		}
	}

	#[test]
	fn render_merge_report_text_includes_conflict_kinds() {
		let report = MergeReport {
			conflict_resolutions: vec![crate::model::MergeReportConflictResolution {
				path: crate::model::GamePathBuf::parse("history/countries/TES - Test.txt")
					.expect("valid game path"),
				reason: "manual resolution required".to_string(),
				deferred_reason: crate::model::DeferredUnitReason::NeedsUserChoice,
				kind: Some(ConflictKind::SchemaCardinalityViolation),
				leaf_conflicts: vec![crate::model::LeafConflictDetail {
					address_path: String::new(),
					address_key: "religion".to_string(),
					conflict_id: "deadbeef".to_string(),
					kind: Some(ConflictKind::SchemaCardinalityViolation),
					contributors: Vec::new(),
				}],
			}],
			..MergeReport::default()
		};

		let output = render_merge_report_text(&report);

		assert!(output.contains("deferred_reason: needs_user_choice"));
		assert!(output.contains("kind: schema_cardinality_violation"));
		assert!(output.contains("address: religion conflict_id: deadbeef"));
	}

	#[test]
	fn render_merge_report_clusters_dep_misuse_by_target_dep() {
		let report = MergeReport {
			dep_misuse: vec![
				dep_misuse_finding("200", "Mod B", "100", "Shared Mod", 0),
				dep_misuse_finding("300", "Mod C", "100", "Shared Mod", 2),
				dep_misuse_finding("400", "Mod D", "150", "Solo Mod", 1),
			],
			..MergeReport::default()
		};

		let output = render_merge_report_text(&report);

		assert!(
			output
				.contains("⚠ Dependency misuse detected (3 declarations to non-referenced mods):")
		);
		assert!(output.contains("  2 mods declare dependencies on \"Shared Mod\" (100):"));
		assert!(output.contains("    200  Mod B  (no false-positive deletes)"));
		assert!(output.contains("    300  Mod C  (2 false-positive deletes!)"));
		assert!(output.contains("  Other declarations:"));
		assert!(output.contains("400  Mod D  → 150 Solo Mod  (1 false-positive delete!)"));
		assert!(
			output.contains(
				"  Override locally — copy this block into foch.toml at your playset root:"
			)
		);
		assert_eq!(output.matches("[[overrides]]").count(), 3);
		assert_eq!(output.matches("Override locally").count(), 1);
		assert!(!output.contains("symbols defined by that mod"));
		assert!(output.find("Shared Mod").unwrap() < output.find("Other declarations").unwrap());
		assert!(output.find("Other declarations").unwrap() < output.find("[[overrides]]").unwrap());
	}
}
