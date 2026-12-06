# EXECUTOR KNOWLEDGE BASE

## OVERVIEW

`src/executor/` owns runtime operations: phase environments, spawning, fetches, image merge, unmerge, scheduler records, and CONFIG_PROTECT behavior.

## STRUCTURE

```text
executor/
├── config_protect.rs  # CONFIG_PROTECT matching and ._cfg naming
├── ebuild_sh.rs       # gated shell adapter with bundled helper subset
├── fetch.rs           # distfile fetch + Manifest verification
├── merge.rs           # install image -> root transaction
├── phase.rs           # phase order and explicit environment
├── scheduler.rs       # sequential merge-list runner
├── spawn.rs           # fixed-argv process boundary
└── unmerge.rs         # CONTENTS-driven removal
```

## WHERE TO LOOK

| Task | Location | Notes |
| --- | --- | --- |
| Build phase list/env | `phase.rs` | EAPI-gated phase order and env map. |
| Real command spawn | `spawn.rs` | Fixed argv, explicit env, captured output. |
| Ebuild shell helper subset | `ebuild_sh.rs` | Requires `DIVERGE_ALLOW_UNSANDBOXED_EBUILD=1`. |
| Merge transaction | `merge.rs` | Symlink handling, collisions, CONFIG_PROTECT redirects. |
| Unmerge | `unmerge.rs` | Removes recorded files and empty dirs. |
| Fetch | `fetch.rs` | Local fetcher plus Manifest verification. |
| Scheduling | `scheduler.rs` | Stops on first failure and records remaining cpvs. |

## CONVENTIONS

- Keep filesystem ownership explicit: image path, root path, distdir, build dirs.
- Tests use temp roots and fake spawners/fetchers; do not rely on host Portage state.
- `PhaseSpawner` is the seam for shell/process behavior. Keep phase ordering testable without bash.
- Merge/unmerge must produce deterministic CONTENTS-like records.
- Treat image paths, symlinks, manifests, distfiles, and ebuilds as untrusted.

## ANTI-PATTERNS

- No shell string concatenation.
- No writing outside the configured root.
- No assuming Unix symlink behavior on non-Unix paths.
- No silent collision overwrite; `MergeTransaction` must surface other-owner conflicts.
- No unsandboxed ebuild execution without the exact `DIVERGE_ALLOW_UNSANDBOXED_EBUILD=1` opt-in.

## TESTS

Run focused executor checks with:

```bash
cargo test --test executor_cover
cargo test --test fetch_spawn_cover
cargo test --test portage -- phase_parity
cargo test --test portage -- executor_parity
```
