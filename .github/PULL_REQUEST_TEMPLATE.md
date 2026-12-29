## What / Why

<!-- What does this change, and why is it needed? -->

<!-- Only if this PR fixes all of the issue. Otherwise, write "Part of #". -->

Closes #

## Concept owner / sites

<!--
For changes to shared concepts, describe the owner in core and the callers
that consume it.
-->

- Concept:
- Owner:
- Sites routed through it (former copies removed):

## Checklist

[DEVELOPMENT.md](https://github.com/geoparquet-io/tylertoo/blob/main/DEVELOPMENT.md#ci-checks) lists every check and its command.

- [ ] **Docs:** nothing this PR changes makes a doc wrong, or this PR edits or
      deletes the wrong text (never appends)
- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --all-targets --all-features -- -D warnings`
- [ ] A bug fix has a regression test that fails without it, and changed
      behavior has property tests where a rule must hold for every input
- [ ] Targeted tests for the change pass (`cargo nt`, never `cargo test`)
- [ ] Generated docs regenerated if CLI help/output changed:
      `cargo run -p tylertoo --features gen-docs -- gen-reference-docs > docs/reference/cli.md`
      and `cargo run -p tylertoo --features gen-docs -- gen-reference-docs tippecanoe > crates/cli/docs/tippecanoe-tables.md`
- [ ] Version files untouched (or bumped only via `uv run cz bump` from the
      repo root), if applicable
- [ ] Rust/Python duplication checks pass (`npx --yes jscpd@4.0.5` and
      similarity-rs)
