//! What Portage's depend phases print on stderr while emerge resolves.
//!
//! A depend phase that dies prints bash's own messages and the `die` report
//! (`bin/isolated-functions.sh`), and Portage runs one for an ebuild whose
//! metadata cache is not valid each time it asks for that ebuild's metadata:
//!
//! - the first `depgraph._load_vdb` of a frozen config calls
//!   `FakeVartree.apply_dynamic_deps`, which runs `EbuildMetadataPhase`
//!   directly for each installed package's ebuild (`portdb.findname2(pkg.cpv,
//!   myrepo=pkg.repo)`) without a valid cache, unless `--nodeps` or
//!   `--dynamic-deps=n`; the FakeVartree lives in the frozen config, so the
//!   backtracking depgraphs that share it skip every package already applied
//!   (`dynamic_deps_applied`);
//! - `portdbapi.async_aux_get` runs it on the first `aux_get` of an ebuild;
//!   a failure adds the ebuild to `_broken_ebuilds`, so later calls raise
//!   at once without printing ([`crate::dbapi::DependPhaseLog`]).
//!
//! Both print into the porttree's [`crate::dbapi::DependPhaseLog`], in the
//! order they run.

use crate::atom::{Atom, AtomParseOptions};
use crate::cli::EmergeRequest;
use crate::depgraph::ResolveParams;
use crate::session::Session;

impl Session {
    /// `FakeVartree.apply_dynamic_deps`, as the first `depgraph._load_vdb`
    /// of a frozen config calls it: for each installed package, in the order
    /// FakeVartree._sync injects them (`frozenset(real_vardb.cpv_all())`),
    /// the failed depend phase of its ebuild in its own repository.
    pub(crate) fn dynamic_deps_preload(&self, params: &ResolveParams) {
        // _load_vdb: `dynamic_deps` in myparams and `--nodeps` not given;
        // ResolveParams::dynamic_deps holds both.
        if !params.dynamic_deps {
            return;
        }
        let cpvs = crate::pyset::str_set_order(&self.installed.cpv_all());
        self.available.preload(cpvs.iter().map(String::as_str));
        let log = self.available.depend_phase_log();
        for cpv in &cpvs {
            let repo = self
                .installed
                .metadata(cpv)
                .and_then(|metadata| metadata.repo.as_deref());
            if let Some((_, corrupt)) = self.available.corrupt_ebuild(cpv, repo) {
                log.metadata_phase(corrupt);
            }
        }
    }

    /// What depgraph `_show_unsatisfied_dep(atom)` prints first when
    /// `display_problems` runs it: the depend phases its `get_mask_info` walk
    /// runs ([`crate::dbapi::PackageDb::record_show_unsatisfied_dep`]), after
    /// whatever else the porttree printed and was not written yet.
    pub(crate) fn show_unsatisfied_dep_output(&self, atom: &str) -> String {
        if let Ok(atom) = Atom::parse_with_options(atom, crate::atom::DEPENDENCY_ATOM_OPTIONS) {
            self.available.record_show_unsatisfied_dep(&atom);
        }
        self.available.depend_phase_log().take_output()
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
        self.available.record_match_visible_aux_gets(&package);
    }
}
