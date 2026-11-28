//! Problems a project manifest can hold, and where in the manifest they sit.
//!
//! A validator reports what is wrong with the configuration it was given.
//! The editor needs the same findings with a source range, so every problem
//! carries the anchor it sits at: the section, the entry inside a section, or
//! the field of one entry.

use serde::Serialize;

/// How serious a problem is.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProblemSeverity {
	/// The manifest cannot be used as written.
	Error,
	/// The manifest is used as written, but something about it is doubtful.
	Warning,
}

/// Where a problem sits in a project manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProblemAnchor {
	/// The whole manifest.
	Document,
	/// A section, by its path from the root: `gui`, `gui.visibility`.
	Section(&'static str),
	/// A field of a section: `gui.mode`.
	Field {
		section: &'static str,
		field: &'static str,
	},
	/// One entry of an array section: `gui.visibility[2]`.
	Entry { section: &'static str, index: usize },
	/// One field of one entry: `gui.visibility[2].button`.
	EntryField {
		section: &'static str,
		index: usize,
		field: &'static str,
	},
}

/// One problem of a project manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectProblem {
	pub message: String,
	pub severity: ProblemSeverity,
	pub anchor: ProblemAnchor,
}

impl ProjectProblem {
	/// A problem that keeps the manifest from being used.
	pub fn error(anchor: ProblemAnchor, message: impl Into<String>) -> Self {
		Self {
			message: message.into(),
			severity: ProblemSeverity::Error,
			anchor,
		}
	}

	/// A problem that leaves the manifest usable but doubtful.
	pub fn warning(anchor: ProblemAnchor, message: impl Into<String>) -> Self {
		Self {
			message: message.into(),
			severity: ProblemSeverity::Warning,
			anchor,
		}
	}

	/// The first problem that keeps the manifest from being used.
	pub fn first_error(problems: Vec<Self>) -> Option<Self> {
		problems
			.into_iter()
			.find(|problem| problem.severity == ProblemSeverity::Error)
	}
}
