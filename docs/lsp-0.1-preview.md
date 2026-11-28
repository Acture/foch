# LSP 0.1 Preview

Last updated: 2026-11-25

This page defines the independently versioned VS Code/LSP preview. The editor
can be useful before Foch's automatic merge quality is proven across arbitrary
modlists, but it must not imply broader game or merge support.

## Positioning

Foch LSP is a focused EU4 editing surface over the same parser, concrete game
semantics, and cross-mod index used by check and merge analysis. Its value is a
calm editing loop: bounded diagnostics, schema-aware assistance, navigation,
and contributor context.

Foch consumes CWT data, including `cwtools-eu4-config`, but does not embed the
CWTools extension or validator engine. `src/packages/foch/src/game/schema` parses and compiles the
reusable schema language; `src/packages/foch/src/game/eu4/editor` interprets it for EU4. CWT
coverage alone does not establish runtime or merge semantics.

| Axis | Foch 0.1 LSP |
| --- | --- |
| Game | EU4 only |
| Input | Configured game root plus one or more mod roots |
| Schema | Vendored CWT compiled by Foch's Rust schema layer |
| Semantic context | Cross-mod definitions/references aligned with `foch check` |
| Primary limitation | Narrower validator breadth and no claim of automatic-merge reliability |

## Acceptance surface

Rename never writes files itself. It returns a workspace edit the client
applies, and only after every occurrence is checked. It refuses, with no
edits, when any definition or reference is in the base game or outside a mod
root, when an open file that would change does not match the scanned
`source_hashes` (save open files before renaming across the workspace), when
the new name is empty or not an EU4 identifier (`[A-Za-z_][A-Za-z0-9_.-]*`),
when that name already exists for the same kind, or when any indexed span is
not exactly the old name. Variables, modifiers, and other symbols whose
occurrences are not indexed that way are not renameable. A base-game symbol
prepares as "not renameable"; `rename` reports that base-game symbols cannot
be renamed.

The `0.1.0` preview is acceptable when the repository proves:

- extension version `0.1.0` with preview metadata;
- a platform-specific bundled `foch` binary launched as `foch lsp`;
- a real `initialize` / `shutdown` smoke handshake;
- text sync, completion, hover, definition, references, document symbols,
  LSP workspace symbols, quick-fix code actions, and bounded diagnostics;
- EU4 Script language mode and TextMate highlighting;
- configured game/mod roots and descriptor-based mod-root detection;
- idle behavior when an editor workspace has no EU4 input;
- reload on `fochLsp.*` setting changes;
- bundled, explicitly configured, and development server launch modes;
- current-file parse diagnostics and cross-mod semantic findings;
- CWT unknown-key/cardinality diagnostics only where schema context binds;
- each schema problem labelled with what decided it: `cwtools` for a rule from
  the vendored CWTools rules, `foch-cwtools` for foch's supplementary rules or
  its refinement of how a rule applies (such as the notice for a block repeated
  word for word), and `foch-detect` for foch's own finding of how the game
  reads a file (decimals past the third at fields checked in game to drop
  them, a capitalised `Yes`, tags the game assigns at runtime); parse errors
  and cross-mod findings stay labelled `foch`;
- problems the game's own files already have shown by default, with
  `fochLsp.showGameDiagnostics` set to `false` to hide them, both in files
  under the game root and when a mod file replaces a game file;
- schema-aware completion/hover for supported contexts;
- navigation for scripted effects/triggers, event IDs, flag values, and
  localisation keys;
- a missing-localisation quick fix limited to the current mod root;
- safe mod-only workspace rename (`textDocument/prepareRename` and
  `textDocument/rename`) for mod-authored scripted effects, scripted triggers,
  decisions, diplomatic actions, triggered modifiers, events whose every
  indexed occurrence spells the full id, country/global/province/ruler/heir/consort
  flags, and localisation keys whose every indexed occurrence is an exact
  identifier span; and
- syntax repair code actions, with preferred fixes only for unambiguous repairs
  and explicit review for uncertain repairs;
- the project manifest (`foch.toml`) read as a manifest rather than as a mod's
  script: unknown fields, duplicate overrides and invalid conditions are
  reported at the place they sit at, the same findings `foch manifest` prints;
  and a `[[gui.visibility]]` override that names no button can be named with
  the button the GUI migration keeps in the GUI, prefilled with the mod that
  owns it.

Current gates:

```fish
cargo test -p foch-cli lsp
cargo test -p foch-cli manifest_cli
cargo test -p foch-cli lsp_manifest
cargo test --workspace
bun run --cwd src/apps/vscode-foch test
bun run --cwd src/apps/vscode-foch package:vsix
```

## Non-goals for 0.1

- formatting
- semantic tokens
- broad write actions beyond localisation stubs, proposed syntax repairs and
  naming a visibility override
- non-EU4 game support
- automatic-merge reliability for arbitrary modlists
- feature-count parity with another Paradox editor extension
- desktop merge review or commit/export behavior

## Merge-aware evolution

Hover can show recorded contributors for unchanged generated definitions;
editing the generated text invalidates that provenance. Broader merge-review
actions should consume stable root-library analysis/review data rather than
scrape CLI text or invent an editor-only precedence model.

The old phrase “show the merge plan for this file” now means “show the analyzed
review outcome for this file.” There is no separate merge-plan command in the
current product flow.

## Future games

Reusable CWT machinery already lives in `src/packages/foch/src/game/schema`. A second game must
still add a concrete `src/packages/foch/src/game/<game>` implementation with fixtures for:

- root discovery and loader order;
- content families and definition-module boundaries;
- builtins, localisation, and semantic indexing;
- base-data identity and coverage; and
- any merge behavior it claims.

Until those gates exist, the extension and CLI remain EU4-only. A schema pack
or parse-only demo must not be presented as supported game behavior.

## Contributor workflow

1. Read this page, `src/apps/vscode-foch/README.md`, and
   `docs/project-status.md`.
2. Check `git status --short --branch`; do not stage generated VSIX, binary, or
   `dist/` artifacts.
3. For server changes, start with `cargo test -p foch-cli lsp`.
4. For extension changes, run the package test before the package smoke.
5. Keep outward claims EU4-only.

Useful source references:

- `src/packages/foch-lsp/src/lib.rs` — server capabilities and tests
- `src/packages/foch-lsp/src/manifest.rs` — the project manifest in the editor
- `src/packages/foch/src/project/diagnostics.rs` — the manifest's problems,
  with the place each one sits at
- `src/packages/foch/src/game/schema` — reusable CWT syntax/query machinery
- `src/packages/foch/src/game/eu4/editor` — concrete EU4 schema interpretation
- `src/apps/vscode-foch/extension.js` — client wiring and commands
- `src/apps/vscode-foch/scripts/smoke-test.js` — release-surface smoke
- `src/apps/vscode-foch/package.json` — Marketplace metadata and settings

## Read-only automation boundary

Any future agent/MCP adapter should use stable library/LSP data, constrain
paths to one configured editor root, and return bounded structured results. A
minimal read-only surface could expose capabilities, input targets, document
diagnostics, symbol search, definition, references, and proposed localisation
stubs.

Arbitrary shell execution is out of scope. Write operations must be separately
opt-in, narrow, declare whether they are destructive/idempotent, and return the
exact files changed.

## Release claim checklist

- package metadata and changelog match the shipped surface;
- README files state EU4-only preview scope;
- `docs/project-status.md` matches the source checkpoint;
- all four release gates pass on the release host; and
- generated `bin/`, `dist/`, and `.vsix` artifacts remain ignored unless
  intentionally packaged outside Git.
