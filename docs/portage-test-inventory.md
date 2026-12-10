# Portage Test Inventory and Rust Porting Plan

Source: `research/portage/lib/portage/tests` (read-only Portage checkout).

This inventory tracks each upstream `test*.py` file against executable Rust
assertions. A Rust port rewrites observable behavior and cites the upstream
source; it does not copy the GPL test body.

## Audit Summary

Final inventory audit performed 2026-07-11 against the current checkout:

- Upstream `test*.py` files: 239.
- Inventory rows: 239, with no duplicates, missing paths, or extra paths.
- `ported-representative`: 193.
- `ported-complete`: 46.
- `todo`: 0.

`ported-representative` means at least one material behavior from that
specific upstream file has a passing Rust assertion. It does not mean the
whole Python file or all of Portage's surrounding machinery is covered.
`ported-complete` is reserved for exhaustive file-level parity.

No `cargo llvm-cov` percentage was run, invented, or updated by this audit.
Coverage remains part of the final parent gate and must only be recorded from a
successful full run on the same checkout.

## Verification

The registered Portage target passes:

```text
cargo test --test portage
493 passed; 0 failed
```

The consistency audit checks all 239 rows for an exact one-to-one upstream path
and verifies that every non-todo target exists, is registered, contains an
executable Rust assertion, and cites the exact upstream path. No `todo` rows
remain after the final file-level audit.

## Audit Decisions

| Decision | Upstream rows | Evidence |
| --- | --- | --- |
| Promote to complete | `test_PortageModulesFile.py`, `test_lafilefixer.py`, the three remaining profile tests, `test_use_dep_defaults.py`, `test_sync_zipfile.py`, and `test_manifest.py` | registered focused tests cover every material upstream case with exact full-path citations |
| Promote to representative | `test_soname_atom_pickle.py` and `test_lazy_import_portage_baseline.py` | passing assertions cover the Rust-equivalent serialization and deferred-loading boundaries, not Python fork-pickling or exact Python module identity |
| Promote to representative | the nine remaining SONAME resolver files and `test_complete_if_new_subslot_without_revbump.py` | passing direct-resolver assertions cover material outcomes, while upstream binary-package formats, `@world` context, permutations, or additional cases are not exhaustive |

## Category Status

| Area | Total | Representative | Complete | Todo |
| --- | ---: | ---: | ---: | ---: |
| `bin` | 5 | 3 | 2 | 0 |
| `dbapi` | 5 | 5 | 0 | 0 |
| `dep` | 21 | 15 | 6 | 0 |
| `ebuild` | 8 | 8 | 0 | 0 |
| `emaint` | 2 | 0 | 2 | 0 |
| `emerge` | 8 | 8 | 0 | 0 |
| `env` | 4 | 3 | 1 | 0 |
| `glsa` | 1 | 0 | 1 | 0 |
| `gpkg` | 8 | 8 | 0 | 0 |
| `lafilefixer` | 1 | 0 | 1 | 0 |
| `lazyimport` | 1 | 1 | 0 | 0 |
| `lint` | 3 | 3 | 0 | 0 |
| `locks` | 2 | 2 | 0 | 0 |
| `news` | 1 | 1 | 0 | 0 |
| `process` | 11 | 11 | 0 | 0 |
| `resolver` | 111 | 96 | 15 | 0 |
| `sets` | 6 | 2 | 4 | 0 |
| `sync` | 2 | 1 | 1 | 0 |
| `unicode` | 1 | 1 | 0 | 0 |
| `update` | 3 | 1 | 2 | 0 |
| `util` | 32 | 21 | 11 | 0 |
| `versions` | 2 | 2 | 0 | 0 |
| `xpak` | 1 | 1 | 0 | 0 |
| **Total** | **239** | **193** | **46** | **0** |

## Remaining Gaps

- No `todo` rows remain; all 239 upstream files now have at least one passing,
  exactly cited material Rust assertion.
- The 193 representative rows still require file-level case audits and any
  missing assertions before they can become `ported-complete`.
- Zero `todo` means only that every upstream file has at least representative
  Rust coverage. It does not mean every row is
  `ported-complete` or that `diverge` has full drop-in Portage parity.
- Coverage remains unreported until the final parent gate completes a full
  successful `cargo llvm-cov --workspace --all-targets --summary-only` run.

## Full Upstream Inventory

| Status | Reference file | Rust target |
| --- | --- | --- |
| ported-representative | `research/portage/lib/portage/tests/bin/test_dobin.py` | `tests/portage/ebuild_build_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/bin/test_dodir.py` | `tests/portage/ebuild_build_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/bin/test_doins.py` | `tests/portage/ebuild_build_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/bin/test_filter_bash_env.py` | `tests/portage/ebuild_bin_helpers_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/bin/test_ver_funcs.py` | `tests/portage/ebuild_bin_helpers_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/dbapi/test_auxdb.py` | `tests/repository_eclass_metadata.rs` |
| ported-representative | `research/portage/lib/portage/tests/dbapi/test_bintree.py` | `tests/portage/dbapi_remaining_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/dbapi/test_bintree_build_id.py` | `tests/portage/adapters_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/dbapi/test_fakedbapi.py` | `tests/portage/dbapi_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/dbapi/test_portdb_cache.py` | `tests/portage/dbapi_remaining_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_atom.py` | `tests/portage/atom_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_best_match_to_list.py` | `tests/portage/matching_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_check_required_use.py` | `tests/portage/dep_reduce_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_dep_getcpv.py` | `tests/portage/dep_accessors_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_dep_getrepo.py` | `tests/portage/dep_accessors_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_dep_getslot.py` | `tests/portage/dep_accessors_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_dep_getusedeps.py` | `tests/portage/dep_accessors_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/dep/test_dnf_convert.py` | `tests/portage/dep_remaining_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/dep/test_extended_atom_dict.py` | `tests/portage/dep_remaining_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/dep/test_extract_affecting_use.py` | `tests/portage/dep_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_get_operator.py` | `tests/portage/dep_accessors_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_get_required_use_flags.py` | `tests/portage/matching_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_isjustname.py` | `tests/portage/dep_accessors_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_isvalidatom.py` | `tests/portage/atom_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/dep/test_libc.py` | `tests/portage/dep_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_match_from_list.py` | `tests/portage/matching_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/dep/test_overlap_dnf.py` | `tests/portage/dep_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_paren_reduce.py` | `tests/portage/dep_reduce_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_soname_atom_pickle.py` | `tests/portage/dep_remaining_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/dep/test_standalone.py` | `tests/portage/dep_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/dep/test_use_reduce.py` | `tests/portage/dep_reduce_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/ebuild/test_array_fromfile_eof.py` | `tests/portage/ebuild_ipc_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/ebuild/test_config.py` | `tests/portage/ebuild_ipc_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/ebuild/test_doebuild_fd_pipes.py` | `tests/portage/ebuild_ipc_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/ebuild/test_doebuild_spawn.py` | `tests/portage/ebuild_build_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/ebuild/test_fetch.py` | `tests/portage/fetch_spawn_parity.rs`, `tests/session_fetch_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/ebuild/test_ipc_daemon.py` | `tests/portage/ebuild_ipc_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/ebuild/test_spawn.py` | `tests/portage/ebuild_build_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/ebuild/test_use_expand_incremental.py` | `tests/portage/profile_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/emaint/test_emaint_binhost.py` | `tests/portage/emaint_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/emaint/test_emaint_world.py` | `tests/portage/emaint_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/emerge/test_actions.py` | `tests/portage/emerge_actions_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/emerge/test_baseline.py` | `tests/portage/session_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/emerge/test_binpkg_fetch.py` | `tests/portage/adapters_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/emerge/test_config_protect.py` | `tests/portage/executor_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/emerge/test_emerge_blocker_file_collision.py` | `tests/portage/emerge_actions_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/emerge/test_emerge_slot_abi.py` | `tests/portage/emerge_actions_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/emerge/test_global_updates.py` | `tests/portage/emerge_actions_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/emerge/test_libc_dep_inject.py` | `tests/portage/emerge_actions_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/env/config/test_PackageKeywordsFile.py` | `tests/portage/profile_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/env/config/test_PackageMaskFile.py` | `tests/portage/profile_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/env/config/test_PackageUseFile.py` | `tests/portage/profile_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/env/config/test_PortageModulesFile.py` | `tests/portage/modules_file_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/glsa/test_security_set.py` | `tests/portage/glsa_security_set_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/gpkg/test_gpkg_checksum.py` | `tests/portage/adapters_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/gpkg/test_gpkg_gpg.py` | `tests/portage/gpkg_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/gpkg/test_gpkg_gpg_emerge.py` | `tests/portage/gpkg_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/gpkg/test_gpkg_metadata_update.py` | `tests/portage/gpkg_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/gpkg/test_gpkg_metadata_url.py` | `tests/portage/gpkg_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/gpkg/test_gpkg_path.py` | `tests/portage/gpkg_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/gpkg/test_gpkg_size.py` | `tests/portage/gpkg_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/gpkg/test_gpkg_stream.py` | `tests/portage/gpkg_full_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/lafilefixer/test_lafilefixer.py` | `tests/portage/lafile_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/lazyimport/test_lazy_import_portage_baseline.py` | `tests/portage/runtime_baseline_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/lint/test_bash_syntax.py` | `tests/portage/bash_syntax_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/lint/test_compile_modules.py` | `tests/portage/runtime_baseline_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/lint/test_import_modules.py` | `tests/portage/runtime_baseline_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/locks/test_asynchronous_lock.py` | `tests/portage/runtime_process_lock_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/locks/test_lock_nonblock.py` | `tests/portage/runtime_process_lock_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/news/test_NewsItem.py` | `tests/portage/adapters_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/process/test_AsyncFunction.py` | `tests/portage/runtime_process_lock_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/process/test_ForkProcess.py` | `tests/portage/process_spawn_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/process/test_PipeLogger.py` | `tests/portage/process_spawn_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/process/test_PopenProcess.py` | `tests/portage/process_spawn_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/process/test_PopenProcessBlockingIO.py` | `tests/portage/process_spawn_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/process/test_pickle.py` | `tests/portage/runtime_process_lock_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/process/test_poll.py` | `tests/portage/process_spawn_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/process/test_spawn_fail_e2big.py` | `tests/portage/process_spawn_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/process/test_spawn_returnproc.py` | `tests/portage/process_spawn_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/process/test_spawn_warn_large_env.py` | `tests/portage/process_spawn_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/process/test_unshare_net.py` | `tests/portage/process_spawn_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/binpkg_multi_instance/test_build_id_profile_format.py` | `tests/portage/resolver_binary_rebuild_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/binpkg_multi_instance/test_rebuilt_binaries.py` | `tests/portage/resolver_binary_rebuild_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/soname/test_autounmask.py` | `tests/portage/resolver_soname_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/soname/test_depclean.py` | `tests/portage/resolver_soname_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/soname/test_downgrade.py` | `tests/portage/resolver_soname_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/soname/test_or_choices.py` | `tests/portage/resolver_soname_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/soname/test_reinstall.py` | `tests/portage/resolver_soname_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/soname/test_skip_update.py` | `tests/portage/resolver_soname_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/soname/test_slot_conflict_reinstall.py` | `tests/portage/resolver_soname_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/soname/test_slot_conflict_update.py` | `tests/portage/resolver_soname_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/soname/test_soname_provided.py` | `tests/portage/resolver_soname_provided_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/soname/test_unsatisfiable.py` | `tests/resolver_graph_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/soname/test_unsatisfied.py` | `tests/portage/resolver_soname_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_aggressive_backtrack_downgrade.py` | `tests/portage/resolver_autounmask_backtrack_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_alternatives_gzip.py` | `tests/portage/resolver_order_cycles_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_autounmask.py` | `tests/portage/autounmask_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_autounmask_binpkg_use.py` | `tests/portage/resolver_autounmask_backtrack_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_autounmask_keep_keywords.py` | `tests/resolver_batch3.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_autounmask_multilib_use.py` | `tests/portage/resolver_autounmask_backtrack_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_autounmask_parent.py` | `tests/portage/resolver_autounmask_backtrack_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_autounmask_use_backtrack.py` | `tests/portage/resolver_autounmask_backtrack_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_autounmask_use_breakage.py` | `tests/portage/resolver_autounmask_backtrack_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_autounmask_use_slot_conflict.py` | `tests/portage/resolver_autounmask_backtrack_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_backtracking.py` | `tests/portage/backtracking_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_bdeps.py` | `tests/portage/session_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_binary_pkg_ebuild_visibility.py` | `tests/portage/resolver_binary_rebuild_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_binpackage_downgrades_slot_dep.py` | `tests/portage/resolver_binary_rebuild_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_binpackage_selection.py` | `tests/portage/resolver_binary_rebuild_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_blocker.py` | `tests/portage/depgraph_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_bootstrap_deps.py` | `tests/portage/resolver_order_cycles_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_broken_deps.py` | `tests/portage/resolver_session_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_buildpkg.py` | `tests/portage/resolver_binary_rebuild_full.rs`, `tests/emerge_buildpkg_proactive.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_changed_deps.py` | `tests/portage/resolver_binary_rebuild_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_circular_choices.py` | `tests/portage/resolver_backtracking_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_circular_choices_rust.py` | `tests/portage/resolver_update_depth_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_circular_dependencies.py` | `tests/portage/depgraph_parity.rs`, `tests/emerge_circular_deps.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_circular_dependency_display.py` | `tests/emerge_circular_deps.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_complete_graph.py` | `tests/resolver_graph_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_complete_if_new_subslot_without_revbump.py` | `tests/portage/resolver_soname_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_cross_dep_priority.py` | `tests/portage/resolver_order_cycles_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_depclean.py` | `tests/portage/depclean_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_depclean_order.py` | `tests/portage/resolver_session_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_depclean_slot_unavailable.py` | `tests/portage/resolver_session_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_depth.py` | `tests/portage/resolver_update_depth_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_disjunctive_depend_order.py` | `tests/portage/resolver_order_cycles_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_eapi.py` | `tests/resolver_batch1.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_emptytree_reinstall_unsatisfiability.py` | `tests/portage/resolver_binary_rebuild_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_features_test_use.py` | `tests/portage/resolver_session_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_imagemagick_graphicsmagick.py` | `tests/portage/resolver_order_cycles_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_installkernel.py` | `tests/portage/resolver_order_cycles_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_keywords.py` | `tests/portage/depgraph_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_merge_order.py` | `tests/portage/depgraph_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_missed_update.py` | `tests/portage/resolver_slot_remaining_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_missing_iuse_and_evaluated_atoms.py` | `tests/portage/resolver_slot_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_multirepo.py` | `tests/portage/resolver_existing_behavior_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_multislot.py` | `tests/portage/resolver_slot_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_old_dep_chain_display.py` | `tests/portage/resolver_existing_behavior_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_onlydeps.py` | `tests/portage/resolver_session_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_onlydeps_circular.py` | `tests/portage/resolver_existing_behavior_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_onlydeps_ideps.py` | `tests/portage/resolver_session_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_onlydeps_minimal.py` | `tests/portage/resolver_session_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_or_choices.py` | `tests/portage/depgraph_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_or_downgrade_installed.py` | `tests/portage/resolver_backtracking_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_or_upgrade_installed.py` | `tests/portage/resolver_backtracking_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_output.py` | `tests/portage/resolver_existing_behavior_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_package_tracker.py` | `tests/portage/resolver_existing_behavior_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_perl_rebuild_bug.py` | `tests/portage/resolver_binary_rebuild_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_profile_default_eapi.py` | `tests/portage/profile_remaining_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_profile_package_set.py` | `tests/portage/profile_remaining_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_profile_use_stable.py` | `tests/portage/profile_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_rebuild.py` | `tests/portage/resolver_binary_rebuild_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_rebuild_ghostscript.py` | `tests/portage/resolver_binary_rebuild_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_regular_slot_change_without_revbump.py` | `tests/portage/resolver_slot_conflicts_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_required_use.py` | `tests/portage/depgraph_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_runtime_cycle_merge_order.py` | `tests/portage/resolver_order_cycles_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_simple.py` | `tests/portage/resolver_simple_parity.rs`, `tests/portage/depgraph_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_abi.py` | `tests/portage/slot_operator_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_abi_downgrade.py` | `tests/portage/resolver_slot_conflicts_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_change_without_revbump.py` | `tests/portage/resolver_slot_conflicts_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_collisions.py` | `tests/portage/resolver_slot_conflicts_full.rs`, `tests/emerge_slot_conflict_streams.rs` (slot_conflict_handler report and solutions; merge lists of the dev-libs A..D and --complete-graph sci-libs P/Q cases) |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_conflict_blocked_prune.py` | `tests/portage/resolver_slot_conflicts_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_conflict_force_rebuild.py` | `tests/portage/resolver_slot_conflicts_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_conflict_mask_update.py` | `tests/portage/resolver_slot_conflicts_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_conflict_rebuild.py` | `tests/portage/resolver_slot_conflicts_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_conflict_unsatisfied_deep_deps.py` | `tests/portage/resolver_slot_conflicts_full.rs`, `tests/autounmask_success_without_autounmask.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_conflict_update.py` | `tests/portage/resolver_backtracking_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_conflict_update_virt.py` | `tests/portage/resolver_slot_conflicts_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_operator_autounmask.py` | `tests/portage/resolver_slot_conflicts_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_operator_bdeps.py` | `tests/portage/resolver_existing_behavior_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_operator_complete_graph.py` | `tests/portage/resolver_existing_behavior_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_operator_exclusive_slots.py` | `tests/portage/resolver_slot_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_operator_missed_update.py` | `tests/portage/resolver_slot_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_operator_rebuild.py` | `tests/portage/slot_operator_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_slot_operator_required_use.py` | `tests/portage/resolver_slot_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_operator_reverse_deps.py` | `tests/portage/resolver_existing_behavior_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_operator_runtime_pkg_mask.py` | `tests/portage/resolver_existing_behavior_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_operator_unsatisfied.py` | `tests/portage/resolver_slot_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_operator_unsolved.py` | `tests/portage/resolver_slot_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_slot_operator_update_probe_parent_downgrade.py` | `tests/portage/resolver_slot_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_solve_non_slot_operator_slot_conflicts.py` | `tests/portage/resolver_backtracking_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_tar_merge_order.py` | `tests/portage/resolver_order_cycles_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_targetroot.py` | `tests/portage/resolver_session_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_unmerge_order.py` | `tests/portage/resolver_session_remaining_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_unnecessary_slot_upgrade.py` | `tests/portage/resolver_update_depth_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_update.py` | `tests/portage/resolver_update_depth_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_use_dep_defaults.py` | `tests/portage/use_dep_defaults_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_useflags.py` | `tests/resolver_batch1.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_virtual_cycle.py` | `tests/portage/resolver_order_cycles_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_virtual_minimize_children.py` | `tests/portage/virtual_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_virtual_slot.py` | `tests/portage/resolver_existing_behavior_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/resolver/test_with_test_deps.py` | `tests/portage/depgraph_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/resolver/test_world_warning.py` | `tests/portage/emerge_actions_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/sets/base/test_internal_package_set.py` | `tests/sets_update_extra.rs` |
| ported-complete | `research/portage/lib/portage/tests/sets/base/test_variable_set.py` | `tests/portage/sets_full_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/sets/base/test_wildcard_package_set.py` | `tests/portage/sets_full_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/sets/files/test_config_file_set.py` | `tests/portage/sets_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/sets/files/test_static_file_set.py` | `tests/sets_update_extra.rs` |
| ported-complete | `research/portage/lib/portage/tests/sets/shell/test_shell.py` | `tests/portage/sets_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/sync/test_sync_local.py` | `tests/portage/adapters_parity.rs`, `tests/sync_backends_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/sync/test_sync_zipfile.py` | `tests/portage/sync_zip_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/unicode/test_string_format.py` | `tests/portage/runtime_baseline_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/update/test_move_ent.py` | `tests/portage/update_move_full_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/update/test_move_slot_ent.py` | `tests/portage/update_move_full_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/update/test_update_dbentry.py` | `tests/portage/binpkg_sets_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/util/dyn_libs/test_installed_dynlibs.py` | `tests/portage/dynlibs_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/util/dyn_libs/test_soname_deps.py` | `tests/portage/dynlibs_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/eventloop/test_call_soon_fifo.py` | `tests/portage/eventloop_futures_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/util/file_copy/test_copyfile.py` | `tests/portage/xattr_file_copy_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/futures/asyncio/test_event_loop_in_fork.py` | `tests/portage/eventloop_futures_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/futures/asyncio/test_pipe_closed.py` | `tests/portage/eventloop_futures_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/futures/asyncio/test_run_until_complete.py` | `tests/portage/eventloop_futures_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/futures/asyncio/test_subprocess_exec.py` | `tests/portage/eventloop_futures_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/futures/asyncio/test_wakeup_fd_sigchld.py` | `tests/portage/eventloop_futures_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/futures/test_done_callback.py` | `tests/portage/eventloop_futures_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/futures/test_done_callback_after_exit.py` | `tests/portage/eventloop_futures_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/futures/test_iter_completed.py` | `tests/portage/eventloop_futures_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/futures/test_retry.py` | `tests/portage/eventloop_futures_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/util/test_atomic_ofstream.py` | `tests/portage/util_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/test_checksum.py` | `tests/portage/manifest_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/util/test_digraph.py` | `tests/portage/digraph_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/util/test_file_copier.py` | `tests/portage/xattr_file_copy_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/test_getconfig.py` | `tests/portage/config_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/test_grabdict.py` | `tests/portage/util_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/util/test_install_mask.py` | `tests/portage/util_remaining_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/util/test_manifest.py` | `tests/manifest_add_file_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/test_mtimedb.py` | `tests/portage/adapters_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/test_normalizedPath.py` | `tests/portage/util_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/test_shelve.py` | `tests/portage/util_remaining_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/util/test_socks5.py` | `tests/portage/socks5_full.rs` |
| ported-complete | `research/portage/lib/portage/tests/util/test_stackDictList.py` | `tests/portage/util_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/test_stackDicts.py` | `tests/portage/util_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/test_stackLists.py` | `tests/portage/util_parity.rs` |
| ported-complete | `research/portage/lib/portage/tests/util/test_uniqueArray.py` | `tests/portage/util_remaining_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/test_varExpand.py` | `tests/portage/config_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/test_whirlpool.py` | `tests/portage/manifest_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/util/test_xattr.py` | `tests/portage/xattr_file_copy_full.rs` |
| ported-representative | `research/portage/lib/portage/tests/versions/test_cpv_sort_key.py` | `tests/portage/version_sort_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/versions/test_vercmp.py` | `tests/portage/version_parity.rs` |
| ported-representative | `research/portage/lib/portage/tests/xpak/test_decodeint.py` | `tests/portage/binpkg_sets_parity.rs` |
