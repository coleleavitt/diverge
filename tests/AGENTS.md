# TESTS KNOWLEDGE BASE

## OVERVIEW

`tests/` is the behavior contract for `diverge`; it mixes Portage parity ports, integration scenarios, coverage files, and an upstream differential oracle.

## STRUCTURE

```text
tests/
├── portage.rs              # includes parity modules via #[path]
├── portage/                # upstream Portage behavior ports
├── interop/portage_oracle.py
├── interop_differential.rs # Rust/Python oracle diff
├── resolver_batch*.rs      # resolver parity batches
├── *_session.rs            # end-to-end session option surfaces
├── *_cover.rs              # branch/coverage-focused suites
└── *_extra.rs              # additional hand-ported behavior
```

## WHERE TO LOOK

| Task | Location | Notes |
| --- | --- | --- |
| Top-level CLI/run | `lib_run_cover.rs`, `bin_cover.rs` | Uses env guards for `PORTAGE_CONFIGROOT`/`ROOT`. |
| CLI parser matrix | `emerge_extra.rs`, `portage/cli_request_parity.rs` | Short flags, action conflicts, valued options. |
| Session option flows | `buildpkg_session.rs`, `fetchonly_session.rs`, `onlydeps_session.rs`, `changed_use_session.rs` | Real temp-root flows. |
| Executor behavior | `executor_cover.rs`, `fetch_spawn_cover.rs` | Fake spawners/fetchers and temp images. |
| Resolver behavior | `depgraph*_cover.rs`, `resolver_batch*.rs`, `portage/depgraph_parity.rs` | Keep deterministic mergelist assertions. |
| Differential oracle | `interop_differential.rs`, `interop/portage_oracle.py` | Imports local `research/portage/lib`. |

## CONVENTIONS

- Tests must use temp roots, fixture repos, fake mirrors, or fake spawners.
- Serialize tests that mutate process env with a local mutex.
- Name tests by observable behavior, not implementation helper names.
- Assert user-visible outputs, filesystem effects, VDB/world changes, and resolver lists.
- For user-visible behavior, add a focused test before implementation and keep it after broader refactors.
- If a behavior is ported from upstream, update `docs/portage-test-inventory.md`.

## ANTI-PATTERNS

- No host `/`, `/etc/portage`, `/var/db/pkg`, real distdir, or real world-file mutation.
- No network-dependent tests unless explicitly opt-in.
- No weakening/removing failing tests to make gates pass.
- No exact prompt/string snapshots unless the output is itself the compatibility contract, such as usage help.

## COMMANDS

```bash
cargo test --workspace --all-targets
cargo test --test interop_differential
cargo test --test portage
cargo llvm-cov --workspace --all-targets --summary-only
```
