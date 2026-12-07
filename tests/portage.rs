#[path = "portage/fs_fixture.rs"]
mod fs_fixture;
#[path = "portage/resolver_fixture.rs"]
mod resolver_fixture;

#[path = "portage/adapters_parity.rs"]
mod adapters_parity;
#[path = "portage/atom_parity.rs"]
mod atom_parity;
#[path = "portage/autounmask_parity.rs"]
mod autounmask_parity;
#[path = "portage/backtracking_parity.rs"]
mod backtracking_parity;
#[path = "portage/bash_syntax_full.rs"]
mod bash_syntax_full;
#[path = "portage/blocker_uninstall_parity.rs"]
mod blocker_uninstall_parity;
#[path = "portage/binpkg_sets_parity.rs"]
mod binpkg_sets_parity;
#[path = "portage/cli_request_parity.rs"]
mod cli_request_parity;
#[path = "portage/config_parity.rs"]
mod config_parity;
#[path = "portage/dbapi_parity.rs"]
mod dbapi_parity;
#[path = "portage/dbapi_remaining_parity.rs"]
mod dbapi_remaining_parity;
#[path = "portage/dep_accessors_parity.rs"]
mod dep_accessors_parity;
#[path = "portage/dep_reduce_parity.rs"]
mod dep_reduce_parity;
#[path = "portage/dep_remaining_full.rs"]
mod dep_remaining_full;
#[path = "portage/depclean_parity.rs"]
mod depclean_parity;
#[path = "portage/depgraph_parity.rs"]
mod depgraph_parity;
#[path = "portage/digraph_full.rs"]
mod digraph_full;
#[path = "portage/dynlibs_full.rs"]
mod dynlibs_full;
#[path = "portage/ebuild_bin_helpers_full.rs"]
mod ebuild_bin_helpers_full;
#[path = "portage/ebuild_build_parity.rs"]
mod ebuild_build_parity;
#[path = "portage/ebuild_ipc_full.rs"]
mod ebuild_ipc_full;
#[path = "portage/emaint_full.rs"]
mod emaint_full;
#[path = "portage/emerge_actions_full.rs"]
mod emerge_actions_full;
#[path = "portage/end_to_end.rs"]
mod end_to_end;
#[path = "portage/eventloop_futures_parity.rs"]
mod eventloop_futures_parity;
#[path = "portage/executor_parity.rs"]
mod executor_parity;
#[path = "portage/fetch_spawn_parity.rs"]
mod fetch_spawn_parity;
#[path = "portage/full_pipeline.rs"]
mod full_pipeline;
#[path = "portage/glsa_security_set_full.rs"]
mod glsa_security_set_full;
#[path = "portage/gpkg_full_parity.rs"]
mod gpkg_full_parity;
#[path = "portage/install_parity.rs"]
mod install_parity;
#[path = "portage/lafile_full.rs"]
mod lafile_full;
// Exact upstream source: research/portage/lib/portage/tests/util/test_manifest.py
#[path = "manifest_add_file_parity.rs"]
mod manifest_add_file_parity;
#[path = "portage/manifest_parity.rs"]
mod manifest_parity;
#[path = "portage/matching_parity.rs"]
mod matching_parity;
#[path = "portage/modules_file_full.rs"]
mod modules_file_full;
#[path = "portage/phase_parity.rs"]
mod phase_parity;
#[path = "portage/process_spawn_full_parity.rs"]
mod process_spawn_full_parity;
#[path = "portage/profile_parity.rs"]
mod profile_parity;
#[path = "portage/profile_remaining_full.rs"]
mod profile_remaining_full;
#[path = "portage/repository_parity.rs"]
mod repository_parity;
#[path = "portage/resolver_autounmask_backtrack_full.rs"]
mod resolver_autounmask_backtrack_full;
#[path = "portage/resolver_backtracking_full.rs"]
mod resolver_backtracking_full;
#[path = "portage/resolver_binary_rebuild_full.rs"]
mod resolver_binary_rebuild_full;
#[path = "portage/resolver_existing_behavior_full.rs"]
mod resolver_existing_behavior_full;
#[path = "portage/resolver_order_cycles_full.rs"]
mod resolver_order_cycles_full;
#[path = "portage/resolver_merge_order_serialization.rs"]
mod resolver_merge_order_serialization;
#[path = "portage/resolver_session_remaining_full.rs"]
mod resolver_session_remaining_full;
#[path = "portage/resolver_simple_parity.rs"]
mod resolver_simple_parity;
#[path = "portage/resolver_slot_conflicts_full.rs"]
mod resolver_slot_conflicts_full;
#[path = "portage/resolver_slot_remaining_full.rs"]
mod resolver_slot_remaining_full;
#[path = "portage/resolver_soname_full.rs"]
mod resolver_soname_full;
#[path = "portage/resolver_soname_provided_full.rs"]
mod resolver_soname_provided_full;
#[path = "portage/resolver_update_depth_full.rs"]
mod resolver_update_depth_full;
#[path = "portage/runtime_baseline_full.rs"]
mod runtime_baseline_full;
#[path = "portage/runtime_process_lock_parity.rs"]
mod runtime_process_lock_parity;
#[path = "portage/scheduler_parity.rs"]
mod scheduler_parity;
#[path = "portage/session_parity.rs"]
mod session_parity;
#[path = "portage/sets_full_parity.rs"]
mod sets_full_parity;
#[path = "portage/slot_operator_parity.rs"]
mod slot_operator_parity;
#[path = "portage/socks5_full.rs"]
mod socks5_full;
#[path = "portage/sync_zip_full.rs"]
mod sync_zip_full;
#[path = "portage/update_move_full_parity.rs"]
mod update_move_full_parity;
#[path = "portage/usage_color_parity.rs"]
mod usage_color_parity;
#[path = "portage/use_dep_defaults_full.rs"]
mod use_dep_defaults_full;
#[path = "portage/util_parity.rs"]
mod util_parity;
#[path = "portage/util_remaining_full.rs"]
mod util_remaining_full;
#[path = "portage/version_parity.rs"]
mod version_parity;
#[path = "portage/version_sort_parity.rs"]
mod version_sort_parity;
#[path = "portage/virtual_parity.rs"]
mod virtual_parity;
#[path = "portage/xattr_file_copy_full.rs"]
mod xattr_file_copy_full;
