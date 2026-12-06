# PROJECT KNOWLEDGE BASE

**Generated:** 2026-07-01T01:17:06Z
**Commit:** 637f335
**Branch:** main

## OVERVIEW

`diverge` is a single-crate Rust rewrite of Gentoo Portage `emerge`. Preserve emerge-observable behavior in idiomatic Rust; do not port Portage's Python object graph or shell control flow mechanically.

## STRUCTURE

```text
diverge/
├── src/                    # Rust implementation: CLI, resolver, repositories, session, executor adapters
├── src/executor/           # Runtime filesystem/process/fetch/build/merge/unmerge boundary
├── tests/                  # Integration, coverage, session, resolver, binary-package suites
├── tests/portage/          # Upstream Portage behavior ports with shared fixtures
├── tests/interop/          # Python oracle used by Rust differential tests
├── docs/                   # Test inventory and testing workflow
├── research/portage/       # Read-only upstream Portage checkout
└── .claude/                # Claude-specific commands/rules/agents
```

## WHERE TO LOOK

| Task | Location | Notes |
| --- | --- | --- |
| CLI parsing/action flags | `src/cli.rs` | Produces typed `EmergeRequest`; parser behavior is test-heavy. |
| Top-level runtime dispatch | `src/lib.rs`, `src/main.rs`, `src/session.rs` | `main` is thin; `Session::dispatch` is the action router. |
| Dependency resolution | `src/depgraph.rs`, `src/dep.rs`, `src/atom.rs`, `src/version.rs` | Keep one coherent model feeding CLI, pretend, merge, depclean. |
| Repo/config/profile reads | `src/config.rs`, `src/profile.rs`, `src/repository.rs`, `src/dbapi.rs`, `src/vardb.rs` | Treat all on-disk inputs as untrusted. |
| Build/fetch/merge/unmerge | `src/executor/`, `src/session_fetch.rs`, `src/session_binpkg*.rs` | Mutating paths must stay root-scoped and testable. |
| Portage reference behavior | `research/portage/bin/emerge`, `research/portage/lib/_emerge/`, `research/portage/lib/portage/` | Reference only. Do not edit. |
| Test-port status | `docs/portage-test-inventory.md` | Update when porting upstream cases. |
| Test rules | `docs/testing-spec.md` | Source of truth for fixture, inventory, and coverage workflow. |

## CODE MAP

| Symbol | Type | Location | Role |
| --- | --- | --- | --- |
| `run` | function | `src/lib.rs` | Parses args, handles help/no-args, loads `Session`, dispatches. |
| `EmergeRequest::parse` | method | `src/cli.rs` | emerge-compatible parser and target/set collection. |
| `Session::load` | method | `src/session.rs` | Loads make.conf, repos.conf, profile, available DB, vardb. |
| `Session::dispatch` | method | `src/session.rs` | Routes merge/search/sync/regen/config/unmerge/clean/prune/news. |
| `Session::merge_action` | method | `src/session.rs` | Real merge pipeline: resolve, fetch/build/binpkg, image merge, VDB, world. |
| `Resolver::resolve` | method | `src/depgraph.rs` | Deterministic depgraph with USE, blockers, virtuals, slot-ops, autounmask. |
| `Scheduler::run` | method | `src/executor/scheduler.rs` | Runs build phases in merge-list order with resumable records. |
| `MergeTransaction::run` | method | `src/executor/merge.rs` | Installs image into root with CONFIG_PROTECT/collision handling. |
| `EbuildSpawner` | struct | `src/executor/ebuild_sh.rs` | Unsandboxed shell adapter, gated by env opt-in. |
| `Gpkg` | struct | `src/gpkg.rs` | Binary package container model used by session binpkg helpers. |

## CONVENTIONS

- `CLAUDE.md` is the long-form architecture guide; this file is the operational map for agents.
- This is intentionally one Cargo crate for now; do not split into a workspace until tests prove boundaries.
- Prefer typed values and shared domain APIs over feature-local string parsing.
- Every user-visible emerge behavior needs tests in the right layer, not only parser examples.
- When porting upstream behavior, cite the upstream Portage file in the Rust test or inventory row.
- Keep `docs/portage-test-inventory.md` current for upstream test status.
- Use temp roots and fixture repos. Never mutate host `/`, `/etc/portage`, `/var/db/pkg`, a real distdir, or the user's world file in tests.

## ANTI-PATTERNS

- Do not edit `research/portage/` unless explicitly refreshing the reference checkout.
- Do not silently ignore parsed merge flags; either implement behavior or report it as unwired.
- Do not run ebuild shell code unless `DIVERGE_ALLOW_UNSANDBOXED_EBUILD=1` is explicitly set.
- Do not allow mutating actions against `ROOT=/` unless `DIVERGE_ALLOW_ROOT` is explicitly set.
- Do not shell-concatenate untrusted inputs; process spawning uses fixed argv/env boundaries.
- Do not mechanically transliterate Portage classes or shell scripts when Rust modeling is clearer.
- Do not let `Session`, `Resolver`, `Scheduler`, or transaction types absorb unrelated responsibilities.

## COMMANDS

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo llvm-cov --workspace --all-targets --summary-only
```

Useful surface checks:

```bash
cargo run -- --help
PORTAGE_CONFIGROOT=/tmp/fixture ROOT=/tmp/fixture cargo run -- -p app-misc/hello
```

## NOTES

- `.cargo/config.toml` intentionally pins a coverage-safe linker setup; do not remove it casually.
- `tests/interop_differential.rs` calls `tests/interop/portage_oracle.py` against the local Portage checkout when available.
- `src/session.rs` is a known large coordinator; prefer adding focused private modules (`session_*`) over expanding it.
- Current remaining large gaps live in real binhost/GPG, `--with-bdeps`/`--with-test-deps`, resume/keep-going/jobs, eclass metadata generation, and full sandbox/toolchain ebuild execution.
