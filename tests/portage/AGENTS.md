# PORTAGE PARITY TEST KNOWLEDGE BASE

## OVERVIEW

`tests/portage/` holds Rust rewrites of upstream Portage behavior tests; it is not a place for invented semantics.

## WHERE TO LOOK

| Task | Location | Notes |
| --- | --- | --- |
| Shared filesystem fixtures | `fs_fixture.rs` | Minimal writes into temp roots. |
| Resolver fixtures | `resolver_fixture.rs` | Package DB helpers for parity cases. |
| CLI/action parity | `cli_request_parity.rs`, `usage_color_parity.rs`, `session_parity.rs` | CLI, dispatch, output, session state. |
| Domain parity | `atom_parity.rs`, `version_parity.rs`, `dep_reduce_parity.rs`, `matching_parity.rs` | Portage atom/version/dep behavior. |
| Resolver parity | `depgraph_parity.rs`, `resolver_simple_parity.rs`, `virtual_parity.rs`, `slot_operator_parity.rs`, `autounmask_parity.rs` | Mergelist and failure semantics. |
| Runtime parity | `executor_parity.rs`, `phase_parity.rs`, `fetch_spawn_parity.rs`, `ebuild_build_parity.rs`, `install_parity.rs` | Filesystem/process/build behavior. |
| Full flows | `end_to_end.rs`, `full_pipeline.rs` | Cross-layer fixture scenarios. |

## CONVENTIONS

- Cite the upstream file in module docs or test comments when porting behavior.
- Rewrite expected behavior in Rust; do not copy GPL test bodies verbatim.
- Use literals from upstream expected values when available.
- Prefer `ported-representative` unless the Rust test exhaustively covers the upstream file.
- Update `docs/portage-test-inventory.md` in the same change as a new parity port.
- Keep fixtures small: category/package trees, md5-cache entries, profile files, VDB records.

## ANTI-PATTERNS

- No new behavior without checking `research/portage/lib/portage/tests/` and the production Portage path.
- No assertions based only on current `diverge` output.
- No real Portage install, network, host repo, or host VDB dependency.
- No editing `research/portage/` from tests or fixtures.

## FOCUSED COMMANDS

```bash
cargo test --test portage -- depgraph_parity
cargo test --test portage -- session_parity
cargo test --test portage -- executor_parity
cargo test --test portage -- ebuild_build_parity
```
