# Tidy dep_closure_diff doc comment and widen bidi escape tests

Follow-up nits from PR #1265 (issue #1204) review:
1. `crates/luchta-cli/src/dep_closure_diff.rs` ~85-87 doc comment references `LockfileWatchState::affected_packages` (`#[cfg(test)]`-only) and omits dependency-name→workspace bindings in the comparison. Fix.
2. Bidi escape tests in `crates/luchta-cli/src/base_workspace.rs` (`escape_control_chars_escapes_control_and_bidi_characters`) cover only U+202E. Cover all escaped bidi chars (marks LRM/RLM/ALM, embeddings/overrides U+202A–202E, isolates U+2066–2069) incl. range bounds.
Branch off `origin/main`.

## Tasks

- [x] `context-assembly` (done)
- [x] `synthesis` (done)
- [x] `specialist-reviews (euterpe, thalia, terpsichore, calliope; urania/conditional skipped: doc-only + test-only change)` (done)
- [x] `discourse` (done) — Skipped: complete validation, no findings.
- [x] `deliver` (done)

## Decisions and learnings

- **Issue tracking**: No issue to close; follow-up nits from PR #1265 / closed issue #1204 (reference only).
- **Doc comment accuracy (`crates/luchta-cli/src/dep_closure_diff.rs`)**: Rewrote the doc comment on `packages_with_changed_dep_closures` to drop the stale reference to `#[cfg(test)]`-only `LockfileWatchState::affected_packages`, clarify `LockfileState::Failed` (selects all supplied packages) vs per-package resolution errors (selects only that package), and state that an `Absent` lockfile contributes no external pairs while still comparing workspace edges and dependency-name bindings (`"no external dependencies at that ref"`, not `"everything changed"`). Aligns with `crates/luchta-cli/AGENTS.md` and `ClosureSide::closure`.
- **Bidi escape test coverage (`crates/luchta-cli/src/base_workspace.rs`)**: Added `escape_control_chars_escapes_every_bidi_control` and `escape_control_chars_keeps_neighbours_of_bidi_ranges` inside `#[cfg(test)] mod tests`. They exercise all 12 code points matched by `is_bidi_control` (`U+061C`, `U+200E..=U+200F`, `U+202A..=U+202E`, `U+2066..=U+2069`) and all 8 immediate adjacent non-control neighbours (`U+061B`, `U+061D`, `U+200D`, `U+2010`, `U+2029`, `U+202F`, `U+2065`, `U+206A`).
- **Conventions**: Uses plain `#[cfg(test)]` per `AGENTS.md` rustqual rules; pure in-memory unit tests need no `require_nextest()`. No `.changeset/` entry required for doc-comment and test-only changes.
- **Review status**: Approved with no findings across conventions, testing, completeness/docs-accuracy, and code quality reviews.
