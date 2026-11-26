//! The project manifest's own problems, as the command line reports them.
//!
//! The editor reads the same findings through the same core call, so the
//! two never disagree about what a manifest says.

use foch::project::{ProblemSeverity, diagnose_manifest};
use serde::Serialize;

use crate::cli::arg::{CheckOutputFormat, ManifestArgs};
use crate::cli::handler::HandlerResult;

/// Report the problems of a project manifest.
pub fn handle_manifest(args: &ManifestArgs) -> HandlerResult {
	let text = std::fs::read_to_string(&args.path)?;
	let problems = diagnose_manifest(&text);
	match args.format {
		CheckOutputFormat::Text => {
			for problem in &problems {
				let (line, column) = position(&text, problem.range.start);
				let (end_line, end_column) = position(&text, problem.range.end);
				println!(
					"{}:{}:{}: {}: {} (to {}:{})",
					args.path.display(),
					line,
					column,
					label(problem.severity),
					problem.message,
					end_line,
					end_column
				);
			}
		}
		CheckOutputFormat::Json => {
			let report = ManifestReport {
				path: args.path.display().to_string(),
				problems: problems
					.iter()
					.map(|problem| {
						let (line, column) = position(&text, problem.range.start);
						let (end_line, end_column) = position(&text, problem.range.end);
						ManifestProblemReport {
							message: problem.message.clone(),
							severity: label(problem.severity).to_string(),
							line,
							column,
							end_line,
							end_column,
						}
					})
					.collect(),
			};
			println!("{}", serde_json::to_string_pretty(&report)?);
		}
	}
	let errors = problems
		.iter()
		.filter(|problem| problem.severity == ProblemSeverity::Error)
		.count();
	if errors > 0 {
		return Ok(1);
	}
	if args.strict
		&& problems
			.iter()
			.any(|problem| problem.severity == ProblemSeverity::Warning)
	{
		return Ok(2);
	}
	Ok(0)
}

/// The problems of a manifest, as the command line reports them.
#[derive(Serialize)]
struct ManifestReport {
	path: String,
	problems: Vec<ManifestProblemReport>,
}

/// One problem of a manifest, with the place it sits at.
#[derive(Serialize)]
struct ManifestProblemReport {
	message: String,
	severity: String,
	line: usize,
	column: usize,
	end_line: usize,
	end_column: usize,
}

/// How a problem is named.
fn label(severity: ProblemSeverity) -> &'static str {
	match severity {
		ProblemSeverity::Error => "error",
		ProblemSeverity::Warning => "warning",
	}
}

/// The line and column of a byte offset, counted from one.
fn position(text: &str, offset: usize) -> (usize, usize) {
	let offset = offset.min(text.len());
	let before = &text[..offset];
	let line = before.bytes().filter(|byte| *byte == b'\n').count() + 1;
	let column = before
		.rsplit('\n')
		.next()
		.unwrap_or_default()
		.chars()
		.count()
		+ 1;
	(line, column)
}
