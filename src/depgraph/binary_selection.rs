//! The binary package the depgraph sees for each cpv under `--usepkg`,
//! decided per package on first use.
//!
//! Portage's depgraph does not look at the bintree up front: the bintree is
//! populated once into a `bindbapi`, and `_iter_match_pkgs`
//! (depgraph.py:7375-7457) asks it for the instances of the one atom being
//! selected, which `_wrapped_select_pkg_highest_available_imp` checks one
//! by one for visibility, USE and changed deps (depgraph.py:8263-8349). A
//! binhost index holds tens of thousands of instances, of which a
//! resolution only reads those of the packages it visits. [`BinarySelector`]
//! makes its choice per package the same way: the first query that reaches
//! a category/package selects among that package's instances, and the other
//! packages' instances are never read.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::{Arc, OnceLock};

use super::{
    BINARY_EBUILD_MARKER,
    BINARY_REMOTE_MARKER,
    BinaryPackageCandidate,
    BinaryPackages,
    BinarySelectionMode,
    IgnoredBinary,
    IgnoredBinaryReason,
    ResolveParams,
    Resolver,
    binary_filter_allows,
    ebuild_metadata,
};
use crate::dbapi::{DbKind, LazyCandidate, PackageCandidate, PackageDb, PackageIdentity, RootRole};

/// What the selection found for one of a package's cpvs.
struct CpvSelection {
    cpv: String,
    /// The binary package the depgraph sees for the cpv, if one passed.
    selected: Option<Arc<PackageCandidate>>,
    /// The instances passed over on the way, in walk order.
    ignored: Vec<IgnoredBinary>,
}

/// Selects, per category/package and on first use, the binary package
/// instance a resolution sees for each cpv, out of the instances
/// `--usepkg` offers. It owns what the selection reads (copies of the
/// resolver's dbs and params), so the lazy entries it stores in a db can
/// run it whenever that db is queried.
pub(super) struct BinarySelector {
    binaries: BinaryPackages,
    /// Per category/package of `binaries.cps_with_cpvs()`, what its
    /// selection found, once made.
    selections: Box<[OnceLock<Vec<CpvSelection>>]>,
    /// cpv -> the BUILD_ID an argument `=cpv-build_id` pins (the first
    /// pinning argument, in argument text order).
    pins: BTreeMap<String, u64>,
    available: PackageDb,
    installed: PackageDb,
    vardb: PackageDb,
    portdb: PackageDb,
    params: ResolveParams,
}

impl BinarySelector {
    /// A selector over `params.binary.candidates` for `resolver`'s dbs, with
    /// the BUILD_IDs `pins` names.
    pub(super) fn new(
        resolver: &Resolver<'_>,
        params: &ResolveParams,
        pins: Vec<(String, u64)>,
    ) -> Self {
        let binaries = params.binary.candidates.clone();
        let mut pinned = BTreeMap::new();
        for (cpv, build_id) in pins {
            pinned.entry(cpv).or_insert(build_id);
        }
        Self {
            selections: (0..binaries.cps_with_cpvs().len())
                .map(|_| OnceLock::new())
                .collect(),
            binaries,
            pins: pinned,
            available: resolver.available.clone(),
            installed: resolver.installed.clone(),
            vardb: resolver.vardb.clone(),
            portdb: resolver.portdb.clone(),
            params: params.clone(),
        }
    }

    /// The instances of `cpv` (`positions`, by BUILD_TIME) the selection
    /// walks: without the ones `slot_operator_mask_built` masks, and none
    /// when `--usepkg-exclude`/`--usepkg-include` reject the package.
    fn instances<'p>(&self, cpv: &str, positions: &'p [usize]) -> Cow<'p, [usize]> {
        let masks = &self.params.slot_operator_mask_built;
        let positions: Cow<'p, [usize]> = if masks.is_empty() {
            Cow::Borrowed(positions)
        } else {
            Cow::Owned(
                positions
                    .iter()
                    .copied()
                    .filter(|position| {
                        let candidate = self.binaries.get(*position);
                        !masks.iter().any(|(masked, source)| {
                            *masked == candidate.cpv && *source == candidate.source()
                        })
                    })
                    .collect(),
            )
        };
        match positions.first() {
            Some(first)
                if binary_filter_allows(
                    &self.params.binary,
                    cpv,
                    &self.binaries.get(*first).metadata,
                ) =>
            {
                positions
            }
            _ => Cow::Borrowed(&[]),
        }
    }

    /// Stores in `available`, for each cpv, one lazy entry per distinct
    /// identity of its instances, which exists only if it is the selected
    /// one, preferred over the cpv's ebuild. Under --usepkgonly the
    /// porttree is not in `dbs` (depgraph.py:813-821): the cpv's ebuilds
    /// are stored too but exist only when a binary package is selected,
    /// beside which the depgraph keeps reading them (_equiv_ebuild_visible,
    /// _changed_deps, dynamic deps).
    pub(super) fn insert_into(self: &Arc<Self>, available: &mut PackageDb) {
        let only = self.params.binary.mode == BinarySelectionMode::Only;
        for (cpv, positions) in self.binaries.cpvs() {
            let positions = self.instances(cpv, positions);
            if positions.is_empty() {
                continue;
            }
            if only {
                for (identity, priority) in self.available.identities_for_cpv(cpv) {
                    let selector = Arc::clone(self);
                    let ebuild = identity.clone();
                    available.insert_lazy(LazyCandidate::optional(identity, priority, move || {
                        selector.selected(&ebuild.cpv)?;
                        selector
                            .available
                            .shared_candidates_for_cpv(&ebuild.cpv)
                            .into_iter()
                            .find(|candidate| candidate.identity == ebuild)
                    }));
                }
            }
            let mut identities: Vec<PackageIdentity> = Vec::new();
            for position in positions.iter().rev() {
                let identity = instance_identity(self.binaries.get(*position));
                if !identities.contains(&identity) {
                    identities.push(identity);
                }
            }
            for identity in &identities {
                let selector = Arc::clone(self);
                let instance = identity.clone();
                available.insert_lazy(LazyCandidate::optional(identity.clone(), 0, move || {
                    selector
                        .selected(&instance.cpv)
                        .filter(|selected| selected.identity == instance)
                        .cloned()
                }));
            }
            available.prefer_first_present(identities);
        }
    }

    /// The binary package the depgraph sees for `cpv`, selecting its
    /// package's on first use.
    fn selected(&self, cpv: &str) -> Option<&Arc<PackageCandidate>> {
        let cp = crate::version::split_cpv(cpv).0;
        let package = self.binaries.cp_ordinal(&cp)?;
        self.selections[package]
            .get_or_init(|| self.select_package(package))
            .iter()
            .find(|selection| selection.cpv == cpv)?
            .selected
            .as_ref()
    }

    /// The instances passed over so far, in the order a selection of every
    /// package walks them: by cpv, then from the newest instance down.
    pub(super) fn ignored_binaries(&self) -> Vec<IgnoredBinary> {
        let mut ignored: BTreeMap<&String, &Vec<IgnoredBinary>> = BTreeMap::new();
        for selections in &self.selections {
            for selection in selections.get().into_iter().flatten() {
                ignored.insert(&selection.cpv, &selection.ignored);
            }
        }
        ignored.into_values().flatten().cloned().collect()
    }

    /// Selects the binary package of each cpv of the `package`th
    /// category/package.
    fn select_package(&self, package: usize) -> Vec<CpvSelection> {
        let resolver = Resolver::new(&self.available, &self.installed, self.params.clone())
            .with_vardb(&self.vardb)
            .with_portdb(&self.portdb);
        self.binaries.cps_with_cpvs()[package]
            .1
            .iter()
            .filter_map(|index| {
                let (cpv, positions) = &self.binaries.cpvs()[*index];
                let positions = self.instances(cpv, positions);
                if positions.is_empty() {
                    return None;
                }
                let instances = positions
                    .iter()
                    .map(|position| self.binaries.get(*position));
                Some(self.select_cpv(&resolver, cpv, instances))
            })
            .collect()
    }

    fn select_cpv<'b>(
        &self,
        resolver: &Resolver<'_>,
        cpv: &str,
        instances: impl DoubleEndedIterator<Item = &'b BinaryPackageCandidate>,
    ) -> CpvSelection {
        let binary = &self.params.binary;
        let pinned_build = self.pins.get(cpv).copied();
        let source = ebuild_metadata(&self.available, cpv);
        // `myeb`, the ebuild the porttree pass selected for the atom
        // (it comes first in `dbs`, depgraph.py:813-821): the same
        // cpv's ebuild when it is visible; under --usepkgonly the
        // porttree is not in `dbs`, so there is none.
        let myeb = source.filter(|ebuild| {
            binary.mode != BinarySelectionMode::Only && resolver.ebuild_copy_visible(cpv, ebuild)
        });
        // `_iter_match_pkgs` walks the bintree's `cp_list` in
        // descending order: dbapi._cmp_cpv sorts instances of one
        // version by BUILD_TIME (dbapi/__init__.py:58-80), a stable
        // sort that keeps population order for equal times.
        // Each instance this walk passes over for its USE or its
        // changed deps goes to `ignored_binaries` (depgraph.py:
        // 8320-8349).
        let mut ignored = Vec::new();
        let mut selected = None;
        for candidate in instances.rev() {
            if !(pinned_build.is_none_or(|build_id| candidate.build_id() == Some(build_id))
                && resolver.binary_visible(cpv, &candidate.metadata))
            {
                continue;
            }
            let reason =
                if let Some(flags) = resolver.binary_use_mismatch(cpv, &candidate.metadata, myeb) {
                    IgnoredBinaryReason::RespectUse(flags)
                } else if binary.changed_deps_rejects()
                    && resolver.changed_deps(cpv, &candidate.metadata)
                {
                    IgnoredBinaryReason::ChangedDeps
                } else {
                    selected = Some(candidate);
                    break;
                };
            ignored.push(IgnoredBinary {
                cpv: cpv.to_string(),
                source: candidate.source(),
                repo: candidate.metadata.repo.clone(),
                use_enabled: candidate.metadata.use_enabled.iter().cloned().collect(),
                reason,
            });
        }
        let selected = selected.map(|selected| {
            let mut metadata = selected.metadata.clone();
            metadata.mark_binary();
            if source.is_some_and(|source| resolver.ebuild_copy_visible(cpv, source)) {
                metadata
                    .deps
                    .insert(BINARY_EBUILD_MARKER.to_string(), "1".to_string());
            }
            if selected.remote {
                metadata
                    .deps
                    .insert(BINARY_REMOTE_MARKER.to_string(), "1".to_string());
            }
            Arc::new(PackageCandidate::new(
                instance_identity(selected),
                metadata,
                0,
            ))
        });
        CpvSelection {
            cpv: cpv.to_string(),
            selected,
            ignored,
        }
    }
}

/// The identity a binary package instance is stored under.
fn instance_identity(candidate: &BinaryPackageCandidate) -> PackageIdentity {
    let mut identity = PackageIdentity::new(
        candidate.cpv.clone(),
        candidate.metadata.repo.clone().unwrap_or_default(),
        RootRole::Running,
        DbKind::Binary,
    );
    identity.build_id = candidate.build_id().and_then(NonZeroU64::new);
    identity
}
