//! What Portage's depend phases print on stderr while emerge resolves.
//!
//! A depend phase that dies prints bash's own messages and the `die` report
//! (`bin/isolated-functions.sh`), and Portage runs one for an ebuild whose
//! metadata cache is not valid each time it asks for that ebuild's metadata:
//!
//! - every depgraph run starts with `depgraph._load_vdb`, whose
//!   `_dynamic_deps_preload` runs `EbuildMetadataPhase` directly for each
//!   installed package's ebuild (`portdb.findname2(pkg.cpv,
//!   myrepo=pkg.repo)`) without a valid cache, unless `--nodeps` or
//!   `--dynamic-deps=n`;
//! - `portdbapi.async_aux_get` runs it on the first `aux_get` of an ebuild;
//!   a failure adds the ebuild to `_broken_ebuilds`, so later calls raise
//!   at once without printing ([`crate::dbapi::DependPhaseLog`]).

use crate::atom::{Atom, AtomParseOptions};
use crate::cli::EmergeRequest;
use crate::depgraph::{ResolveFailure, ResolveOutcome};
use crate::session::Session;

impl Session {
    /// The depend-phase output of a resolution that made `runs` depgraph
    /// runs: the first run's `_dynamic_deps_preload`, the `aux_get`s
    /// recorded in the porttree's log (taken from it), then the preload of
    /// every later run.
    pub(crate) fn depend_phase_output(&self, request: &EmergeRequest, runs: usize) -> String {
        let preload = self.dynamic_deps_preload_output(request);
        let mut output = preload.clone();
        output.push_str(&self.available.depend_phase_log().take_output());
        for _ in 1..runs {
            output.push_str(&preload);
        }
        output
    }

    /// `depgraph._dynamic_deps_preload`: for each installed package, in the
    /// order FakeVartree._sync injects them (`frozenset(real_vardb.cpv_all())`),
    /// the failed depend phase of its ebuild in its own repository. Every
    /// depgraph runs it, the remove-mode one `_calc_depclean` builds included.
    pub(crate) fn dynamic_deps_preload_output(&self, request: &EmergeRequest) -> String {
        // _load_vdb: `dynamic_deps` in myparams and `--nodeps` not given;
        // ResolveParams::dynamic_deps holds both.
        if !self.resolve_params(request).dynamic_deps {
            return String::new();
        }
        let cpvs = crate::pyset::str_set_order(&self.installed.cpv_all());
        self.available.preload(cpvs.iter().map(String::as_str));
        cpvs.iter()
            .filter_map(|cpv| {
                let repo = self.installed.metadata(cpv)?.repo.as_deref();
                self.available.corrupt_ebuild(cpv, repo)
            })
            .map(|(_, corrupt)| corrupt.depend_phase_output.as_str())
            .collect()
    }

    /// `Display.check_system_world` for one merge-list package: when an
    /// argument atom selects it (`favorites.findAtomForPackage`), it is not
    /// in @selected and neither --oneshot nor --onlydeps is given,
    /// `create_world_atom` calls `portdb.match(Atom(cp))`, whose
    /// "match-visible" xmatch runs `aux_get` on every ebuild of the package.
    pub(crate) fn record_display_aux_gets(&self, request: &EmergeRequest, cpv: &str) {
        let options = &request.options;
        if options.oneshot || options.onlydeps {
            return;
        }
        let selects = |atom: &Atom| self.available.cpv_matches_atom(cpv, atom);
        if !request.targets.iter().any(selects) {
            return;
        }
        let parse = |atom: &String| {
            Atom::parse_with_options(
                atom,
                AtomParseOptions {
                    allow_wildcard: false,
                    allow_repo: true,
                },
            )
            .ok()
        };
        if self
            .world_atoms()
            .iter()
            .filter_map(parse)
            .any(|atom| selects(&atom))
        {
            return;
        }
        let Ok(package) = Atom::parse(&crate::version::split_cpv(cpv).0) else {
            return;
        };
        for (identity, corrupt) in self.available.corrupt_matches(&package) {
            self.available.depend_phase_log().aux_get(identity, corrupt);
        }
    }
}

/// How many depgraphs `_backtrack_depgraph` builds (each one runs
/// `select_files`, so `_load_vdb`): one per try, `backtracked` retries, and
/// the rerun of `backtracker.get_best_run()` when backtracking failed and the
/// last depgraph has no problems to display (`need_display_problems`: a
/// needed config change or circular dependencies).
pub(crate) fn depgraph_runs(backtracked: usize, outcome: &ResolveOutcome) -> usize {
    let displays_problems = outcome.needs_autounmask()
        || matches!(
            outcome.error,
            Some(
                ResolveFailure::CircularDependency(_)
                    | ResolveFailure::AutounmaskRequired
                    | ResolveFailure::AutounmaskUseRequired
                    | ResolveFailure::RequiredUseUnsatisfied { .. }
            )
        );
    let best_run_rerun = backtracked > 0 && outcome.error.is_some() && !displays_problems;
    1 + backtracked + usize::from(best_run_rerun)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(error: Option<ResolveFailure>) -> ResolveOutcome {
        ResolveOutcome {
            mergelist: Vec::new(),
            error,
            unstable_keywords: Vec::new(),
            p_mask_changes: Vec::new(),
        }
    }

    // _backtrack_depgraph: a depgraph per try, plus the get_best_run rerun
    // only after a failed backtracking whose last depgraph has nothing to
    // display (need_display_problems).
    #[test]
    fn depgraph_runs_count_the_best_run_rerun() {
        let unsatisfied = || Some(ResolveFailure::Unsatisfied("cat/pkg".to_string()));
        assert_eq!(depgraph_runs(0, &outcome(None)), 1);
        assert_eq!(depgraph_runs(0, &outcome(unsatisfied())), 1);
        assert_eq!(depgraph_runs(2, &outcome(None)), 3);
        assert_eq!(depgraph_runs(2, &outcome(unsatisfied())), 4);
        assert_eq!(
            depgraph_runs(
                2,
                &outcome(Some(ResolveFailure::CircularDependency(Vec::new())))
            ),
            3
        );
        assert_eq!(
            depgraph_runs(2, &outcome(Some(ResolveFailure::AutounmaskRequired))),
            3
        );
    }
}
