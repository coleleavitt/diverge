# SRC KNOWLEDGE BASE

## OVERVIEW

`src/` contains the whole Rust implementation for a single crate that still mirrors the future `core/repository/resolver/executor/cli` split.

## WHERE TO LOOK

| Task | Location | Notes |
| --- | --- | --- |
| Public module surface | `lib.rs` | Public modules plus private `session_*` helpers. |
| Process entrypoint | `main.rs` | Thin wrapper around `diverge::run`. |
| CLI request model | `cli.rs` | Parse only; execution stays in `session.rs`. |
| Session/action model | `session.rs` | Loads config roots and dispatches actions. Keep new helpers out when possible. |
| Resolver | `depgraph.rs` | Current real resolver; `resolver.rs` is legacy fixture support. |
| Atom/version/deps | `atom.rs`, `version.rs`, `dep.rs`, `matching.rs` | Shared domain behavior used across repo/resolver/tests. |
| Config/repository | `config.rs`, `profile.rs`, `repository.rs`, `dbapi.rs`, `vardb.rs` | Filesystem and metadata boundaries. |
| Binary packages | `gpkg.rs`, `xpak.rs`, `session_binpkg*.rs` | Container model plus session artifact flow. |
| Runtime execution | `executor/` | See nested AGENTS.md. |

## CONVENTIONS

- Keep behavior connected to the shared domain model. Do not add a second parser for atoms, versions, USE deps, or package keys.
- Add new `session_*` helper modules for focused session behavior instead of expanding `session.rs`.
- Repository and installed DB data are untrusted: parse once into typed values, then pass typed structures inward.
- Preserve deterministic order in resolver, plan, file-list, and report output.
- Public APIs should stay small until integration tests prove a reusable boundary.
- Use explicit roots and paths; avoid hidden global state except for the documented environment variables read at the top-level run boundary.

## ANTI-PATTERNS

- No host-root writes without the `Session::mutation_allowed` gate.
- No string-built shell commands. Use `CommandSpawner`/`PhaseSpawner`.
- No implicit eclass execution when reading raw ebuild metadata; prefer md5-cache unless adding a tested eclass slice.
- No new god object around `Session`, `Resolver`, or `Package`.
- No behavior-only comments when a test should encode the behavior.

## TEST PAIRS

| Source area | Primary tests |
| --- | --- |
| `cli.rs` | `tests/emerge_extra.rs`, `tests/portage/cli_request_parity.rs`, `tests/portage/usage_color_parity.rs` |
| `session.rs` / `session_*` | `tests/lib_run_cover.rs`, `tests/session_*_cover.rs`, `tests/*_session.rs`, `tests/portage/session_parity.rs` |
| `depgraph.rs` | `tests/depgraph*_cover.rs`, `tests/resolver_batch*.rs`, `tests/portage/depgraph_parity.rs` |
| `repository.rs` / `profile.rs` / `config.rs` | `tests/config*_cover.rs`, `tests/portage/{config,profile,repository}_parity.rs` |
| `gpkg.rs` / `xpak.rs` | `tests/adapters_extra.rs`, `tests/session_gpkg_cover.rs`, `tests/portage/binpkg_sets_parity.rs` |
