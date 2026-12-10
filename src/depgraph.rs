//! Real dependency-graph resolution over a [`crate::dbapi::PackageDb`].
//!
//! This replaces the hard-coded fixture resolver with a genuine depgraph: it
//! selects packages by atom from the available store, recursively expands their
//! `DEPEND`/`RDEPEND`/`PDEPEND`/`BDEPEND` via [`crate::dep::use_reduce`]
//! (evaluating USE conditionals and `|| ( ... )` choices), honors blockers and
//! keyword visibility, treats already-installed packages as satisfied, and
//! emits a deterministic, dependency-ordered merge list.
//!
//! It keeps one typed graph for package atoms, built-package SONAME atoms,
//! bounded backtracking across parent versions, OR branches, and slot conflicts,
//! plus optional installed reverse-dependency validation. It is still
//! intentionally smaller than Portage's global solver.
//!
//! Reference:
//! - `research/portage/lib/_emerge/depgraph.py`
//! - `research/portage/lib/_emerge/create_depgraph_params.py`
//! - `research/portage/lib/portage/tests/resolver/test_simple.py`,
//!   `test_or_choices.py`, `test_blocker.py`, `test_merge_order.py`

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use crate::atom::{Atom, AtomParseOptions, Blocker, SlotDependency, UseDep};
use crate::dbapi::{PackageDb, PackageMetadata};
use crate::dep::{
    Dep,
    InvalidAtomError,
    SonameAtom,
    UseReduceOptions,
    parse_soname_deps,
    parse_soname_provided_entry,
    use_reduce,
    use_reduce_checked,
};
use crate::profile::{PackageRule, ProfilePolicy, RepositoryPolicySet, UsePolicyLayer};

mod binary_selection;
use binary_selection::BinarySelector;

const DEPENDENCY_ATOM_OPTIONS: AtomParseOptions = AtomParseOptions {
    allow_wildcard: false,
    allow_repo: true,
};
const POLICY_ATOM_OPTIONS: AtomParseOptions = AtomParseOptions {
    allow_wildcard: true,
    allow_repo: true,
};

const SUPPORTED_EAPIS: &[&str] = &[
    "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "9-pre1", "3_pre1", "3_pre2", "4_pre1",
    "5_pre1", "5_pre2", "6_pre1", "7_pre1",
];
/// Portage `portage.const.EAPI`, the newest EAPI this Portage supports.
pub(crate) const PORTAGE_EAPI: &str = "9";
const DEPRECATED_EAPIS: &[&str] = &[
    "3_pre1", "3_pre2", "4_pre1", "5_pre1", "5_pre2", "6_pre1", "7_pre1",
];

/// Portage's `Package._dep_keys`, the keys dynamic deps take from the ebuild.
const DYNAMIC_DEP_KEYS: [&str; 5] = ["BDEPEND", "DEPEND", "IDEPEND", "PDEPEND", "RDEPEND"];

/// `portage.const.PORTAGE_PACKAGE_ATOM`.
pub(crate) const PORTAGE_PACKAGE_ATOM: &str = "sys-apps/portage";
const BINARY_EBUILD_MARKER: &str = "__DIVERGE_BINARY_EBUILD";
const BINARY_REMOTE_MARKER: &str = "__DIVERGE_BINARY_REMOTE";
const MAX_AUTOUNMASK_USE_VARIABLES: usize = 12;

/// Where package payload and built metadata come from for one resolver choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedPackageSource {
    Source,
    Binary {
        build_id: Option<u64>,
        build_time: Option<u64>,
        remote: bool,
    },
}

impl ResolvedPackageSource {
    pub fn is_binary(&self) -> bool {
        matches!(self, Self::Binary { .. })
    }

    pub fn build_id(&self) -> Option<u64> {
        match self {
            Self::Source => None,
            Self::Binary { build_id, .. } => *build_id,
        }
    }
}

/// A selected package with its source/binary identity retained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPackage {
    pub cpv: String,
    pub source: ResolvedPackageSource,
}

/// Binary package metadata supplied to the resolver without collapsing builds
/// that share a CPV.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryPackageCandidate {
    pub cpv: String,
    pub metadata: PackageMetadata,
    pub remote: bool,
}

impl BinaryPackageCandidate {
    pub fn new(cpv: impl Into<String>, metadata: PackageMetadata) -> Self {
        Self {
            cpv: cpv.into(),
            metadata,
            remote: false,
        }
    }

    pub fn with_remote(mut self, remote: bool) -> Self {
        self.remote = remote;
        self
    }

    fn build_id(&self) -> Option<u64> {
        metadata_number(&self.metadata, "BUILD_ID")
    }

    /// This instance as the source of a resolved package.
    pub(crate) fn source(&self) -> ResolvedPackageSource {
        ResolvedPackageSource::Binary {
            build_id: self.build_id(),
            build_time: self.build_time(),
            remote: self.remote,
        }
    }

    fn build_time(&self) -> Option<u64> {
        metadata_number(&self.metadata, "BUILD_TIME")
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BinarySelectionMode {
    #[default]
    Disabled,
    Prefer,
    Only,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EbuildVisibility {
    #[default]
    Automatic,
    Enforce,
    Ignore,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BinaryChangedDeps {
    #[default]
    Automatic,
    Enforce,
    Ignore,
}

/// The binary package instances `--usepkg` offers, in population order:
/// the bintree's dbapi, which `binarytree.populate` fills once and the
/// depgraph then queries per package (`cp_list`, `match`). Shared between
/// clones of the params, and indexed once by category/package and cpv.
#[derive(Debug, Clone, Default)]
pub struct BinaryPackages {
    packages: Arc<[BinaryPackageCandidate]>,
    /// cp -> the positions of its instances in `packages`, ascending.
    by_cp: Arc<BTreeMap<String, Vec<usize>>>,
    /// Each cpv, sorted, with the positions of its instances ordered by
    /// BUILD_TIME (stable, so equal times keep population order:
    /// dbapi._cmp_cpv, dbapi/__init__.py:58-80).
    cpvs: Arc<[(String, Vec<usize>)]>,
    /// Each cp, sorted, with the indexes of its cpvs in `cpvs`.
    cp_cpvs: Arc<[(String, Vec<usize>)]>,
}

impl BinaryPackages {
    pub fn iter(&self) -> std::slice::Iter<'_, BinaryPackageCandidate> {
        self.packages.iter()
    }

    pub fn len(&self) -> usize {
        self.packages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
    }

    pub(crate) fn get(&self, position: usize) -> &BinaryPackageCandidate {
        &self.packages[position]
    }

    pub(crate) fn cpvs(&self) -> &[(String, Vec<usize>)] {
        &self.cpvs
    }

    pub(crate) fn cps_with_cpvs(&self) -> &[(String, Vec<usize>)] {
        &self.cp_cpvs
    }

    /// The index of `cp` in [`Self::cps_with_cpvs`].
    pub(crate) fn cp_ordinal(&self, cp: &str) -> Option<usize> {
        self.cp_cpvs
            .binary_search_by(|(other, _)| other.as_str().cmp(cp))
            .ok()
    }

    /// The instances of one category/package, in population order.
    pub fn for_cp<'a>(&'a self, cp: &str) -> impl Iterator<Item = &'a BinaryPackageCandidate> {
        self.by_cp
            .get(cp)
            .into_iter()
            .flatten()
            .map(|position| &self.packages[*position])
    }

    /// The instances whose metadata matches `atom`, in population order.
    pub fn matching(&self, atom: &Atom) -> Vec<&BinaryPackageCandidate> {
        let matches = |candidate: &&BinaryPackageCandidate| {
            candidate.metadata.matches_atom(&candidate.cpv, atom)
        };
        if atom.category.contains('*') || atom.package.contains('*') {
            self.iter().filter(matches).collect()
        } else {
            self.for_cp(&atom.cp()).filter(matches).collect()
        }
    }

    /// These instances without the ones `keep` rejects.
    pub fn retain(&mut self, mut keep: impl FnMut(&BinaryPackageCandidate) -> bool) {
        let kept: Vec<usize> = (0..self.len())
            .filter(|position| keep(&self.packages[*position]))
            .collect();
        if kept.len() < self.len() {
            *self = kept
                .into_iter()
                .map(|position| self.packages[position].clone())
                .collect::<Vec<_>>()
                .into();
        }
    }
}

impl From<Vec<BinaryPackageCandidate>> for BinaryPackages {
    fn from(packages: Vec<BinaryPackageCandidate>) -> Self {
        let mut by_cp: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut by_cpv: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (position, candidate) in packages.iter().enumerate() {
            by_cp
                .entry(crate::version::split_cpv(&candidate.cpv).0)
                .or_default()
                .push(position);
            by_cpv.entry(&candidate.cpv).or_default().push(position);
        }
        let mut cp_cpvs: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let cpvs: Vec<(String, Vec<usize>)> = by_cpv
            .into_iter()
            .enumerate()
            .map(|(index, (cpv, mut positions))| {
                positions.sort_by_key(|position| packages[*position].build_time());
                cp_cpvs
                    .entry(crate::version::split_cpv(cpv).0)
                    .or_default()
                    .push(index);
                (cpv.to_string(), positions)
            })
            .collect();
        Self {
            by_cp: Arc::new(by_cp),
            cpvs: cpvs.into(),
            cp_cpvs: cp_cpvs.into_iter().collect::<Vec<_>>().into(),
            packages: packages.into(),
        }
    }
}

/// Binary selection controls kept together so Session can wire them without
/// changing the resolver's package database abstraction.
#[derive(Debug, Clone, Default)]
pub struct BinarySelectionPolicy {
    pub mode: BinarySelectionMode,
    pub candidates: BinaryPackages,
    pub ebuild_visibility: EbuildVisibility,
    pub changed_deps: BinaryChangedDeps,
    pub respect_use: bool,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub buildpkg_proactive: bool,
}

impl BinarySelectionPolicy {
    pub fn new(mode: BinarySelectionMode, candidates: impl Into<BinaryPackages>) -> Self {
        Self {
            mode,
            candidates: candidates.into(),
            respect_use: true,
            ..Self::default()
        }
    }

    pub fn with_ebuild_visibility(mut self, visibility: EbuildVisibility) -> Self {
        self.ebuild_visibility = visibility;
        self
    }

    pub fn with_changed_deps(mut self, changed_deps: BinaryChangedDeps) -> Self {
        self.changed_deps = changed_deps;
        self
    }

    pub fn with_respect_use(mut self, enabled: bool) -> Self {
        self.respect_use = enabled;
        self
    }

    pub fn with_include<I, S>(mut self, atoms: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.include = atoms.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_exclude<I, S>(mut self, atoms: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.exclude = atoms.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_buildpkg_proactive(mut self, enabled: bool) -> Self {
        self.buildpkg_proactive = enabled;
        self
    }

    /// `binpkg_changed_deps = myparams.get("binpkg_changed_deps", "n") !=
    /// "n"` (depgraph.py:7856-7858); create_depgraph_params sets "auto"
    /// unless --usepkgonly (create_depgraph_params.py:196-203).
    pub(crate) fn changed_deps_rejects(&self) -> bool {
        match self.changed_deps {
            BinaryChangedDeps::Enforce => true,
            BinaryChangedDeps::Ignore => false,
            BinaryChangedDeps::Automatic => self.mode != BinarySelectionMode::Only,
        }
    }
}

/// Controls reverse rebuilds caused by selected build-time dependencies.
#[derive(Debug, Clone, Default)]
pub struct RebuildPolicy {
    pub if_unbuilt: bool,
    pub if_new_revision: bool,
    pub if_new_version: bool,
    pub if_new_slot: bool,
    pub exclude: Vec<String>,
    pub ignore: Vec<String>,
}

impl RebuildPolicy {
    pub fn with_if_unbuilt(mut self, enabled: bool) -> Self {
        self.if_unbuilt = enabled;
        self
    }

    pub fn with_if_new_revision(mut self, enabled: bool) -> Self {
        self.if_new_revision = enabled;
        self
    }

    pub fn with_if_new_version(mut self, enabled: bool) -> Self {
        self.if_new_version = enabled;
        self
    }

    pub fn with_if_new_slot(mut self, enabled: bool) -> Self {
        self.if_new_slot = enabled;
        self
    }

    pub fn with_exclude<I, S>(mut self, atoms: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.exclude = atoms.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_ignore<I, S>(mut self, atoms: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.ignore = atoms.into_iter().map(Into::into).collect();
        self
    }

    fn enabled(&self) -> bool {
        self.if_unbuilt || self.if_new_revision || self.if_new_version || self.if_new_slot
    }
}

/// One `Package._invalid_metadata(msg_type, msg)` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InvalidMetadata {
    /// The msg_type `Package.invalid` groups by (`IUSE.missing`,
    /// `EAPI.incompatible`, `dependency.syntax`, `IUSE.invalid`).
    pub category: &'static str,
    /// The message, `KEY: error` for a dependency key.
    pub message: String,
}

/// Why a package's metadata makes it unusable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PolicyRejection {
    /// `Package._validate_deps` found invalid metadata: the package is only
    /// masked (`get_masking_status` lists each entry as `invalid: ...`).
    InvalidMetadata(Vec<InvalidMetadata>),
    /// Any other policy rejection (EAPI support, CHOST, PROPERTIES, RESTRICT,
    /// license).
    Other(String),
}

/// `_complete_graph`'s "Enable complete mode if an installed package will
/// change somehow" triggers (depgraph.py:8624-8633).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompleteIfNew {
    /// `complete_if_new_use`: a merge changes an installed package's IUSE
    /// or enabled USE.
    pub use_change: bool,
    /// `complete_if_new_ver`: a merge changes an installed package's
    /// version or slot/sub-slot.
    pub version: bool,
    /// `complete_if_new_slot` (`rebuild_if_new_slot`): a merge adds a new
    /// slot of an installed cp.
    pub slot: bool,
}

/// `_complete_graph`'s loop over the merge nodes ("Enable complete mode if
/// an installed package will change somehow", depgraph.py:8635-8691), true
/// at the first merge that:
/// - with `use_change` or `version`, has an installed package in its slot
///   (`inst_pkg = vardb.match_pkgs(node.slot_atom)`, the first one) and,
///   with `version`, differs from it in version (`inst_pkg < node or node <
///   inst_pkg`) or in slot/sub-slot ("slot/sub-slot change without revbump
///   gets similar treatment to a version change"), or, with `use_change`,
///   in IUSE or in enabled USE intersected with IUSE;
/// - with `slot` (`complete_if_new_slot`), has installed packages of its cp
///   none of which has its slot and sub-slot (`cp_list =
///   vardb.match_pkgs(Atom(node.cp))`, `not any(node.slot == pkg.slot and
///   node.sub_slot == pkg.sub_slot for pkg in cp_list)`).
pub(crate) fn installed_change_for_merges(
    available: &PackageDb,
    installed: &PackageDb,
    params: &ResolveParams,
    merges: &[String],
    triggers: CompleteIfNew,
) -> bool {
    let CompleteIfNew {
        use_change: check_use,
        version: check_version,
        slot: check_slot,
    } = triggers;
    if !check_use && !check_version && !check_slot {
        return false;
    }
    merges.iter().any(|selected_cpv| {
        let cp = crate::version::split_cpv(selected_cpv).0;
        let Some(selected) = available.metadata(selected_cpv) else {
            return false;
        };
        let slot_of =
            |metadata: &PackageMetadata| metadata.slot.clone().unwrap_or_else(|| "0".to_string());
        let node_slot = slot_of(selected);
        let mut cp_list: Vec<(&str, &PackageMetadata)> = installed
            .iter()
            .filter(|(installed_cpv, _)| crate::version::split_cpv(installed_cpv).0 == cp)
            .collect();
        // vardb.match_pkgs returns its matches in ascending order.
        cp_list.sort_by(|left, right| crate::version::cpv_cmp(left.0, right.0));
        if (check_use || check_version)
            && let Some((installed_cpv, current)) = cp_list
                .iter()
                .find(|(_, current)| slot_of(current) == node_slot)
        {
            if check_version
                && (crate::version::cpv_cmp(selected_cpv, installed_cpv).is_ne()
                    || selected.sub_slot != current.sub_slot)
            {
                return true;
            }
            if check_use {
                let selected_iuse: BTreeSet<&str> =
                    selected.iuse.iter().map(String::as_str).collect();
                let current_iuse: BTreeSet<&str> =
                    current.iuse.iter().map(String::as_str).collect();
                let use_changed = selected_iuse != current_iuse
                    || params
                        .effective_use_for(selected_cpv, selected)
                        .iter()
                        .map(String::as_str)
                        .filter(|flag| selected_iuse.contains(flag))
                        .collect::<BTreeSet<_>>()
                        != current
                            .use_enabled
                            .iter()
                            .map(String::as_str)
                            .filter(|flag| current_iuse.contains(flag))
                            .collect::<BTreeSet<_>>();
                if use_changed {
                    return true;
                }
            }
        }
        check_slot
            && !cp_list.is_empty()
            && !cp_list.iter().any(|(_, current)| {
                slot_of(current) == node_slot && current.sub_slot == selected.sub_slot
            })
    })
}

/// Parameters controlling a resolution, derived from CLI options.
#[derive(Debug, Clone)]
pub struct ResolveParams {
    /// The system architecture keyword (e.g. `x86`, `amd64`).
    pub arch: String,
    /// Additionally accepted keywords (e.g. `~x86` for testing).
    pub accept_keywords: Vec<String>,
    /// Enabled USE flags used to evaluate USE-conditional dependencies.
    pub use_flags: BTreeSet<String>,
    /// Globally disabled USE flags, applied after IUSE defaults.
    use_disabled: BTreeSet<String>,
    /// Whether a `-*` operation clears all IUSE defaults.
    use_defaults_cleared: bool,
    /// Prefixes a `-prefix_*` operation removed (config.regenerate's
    /// `x[-2:] == "_*"` branch), so the IUSE defaults below the global
    /// layers lose their flags with that prefix too.
    use_disabled_prefixes: BTreeSet<String>,
    /// USE flags generated from configured `USE_EXPAND` variables.
    pub use_expand_flags: BTreeSet<String>,
    /// The "conf" layer's operations (make.conf USE, its `*/*` package.use
    /// tokens and USE_EXPAND variables), applied again above a package's
    /// profile package.use: USE_ORDER stacks "conf" over "defaults", where
    /// setcpv puts the profiles' package.use (config.py:1963-1990).
    use_conf_tokens: Vec<String>,
    /// Profile-forced USE flags.
    pub use_force: BTreeSet<String>,
    /// Profile-masked USE flags.
    pub use_mask: BTreeSet<String>,
    /// When true, an already-installed package satisfying an atom is not
    /// reinstalled (mirrors emerge's default "don't reinstall" behavior).
    pub noreplace: bool,
    /// `--selective`: only merge requested targets when another resolver
    /// control, such as update or newuse, makes replacement necessary.
    pub selective: bool,
    /// Portage's create_depgraph_params pops 'selective' for --emptytree and
    /// --selective=n after every option that implies it (--update, --newuse,
    /// --noreplace, ...), so arguments are reinstalled even with --update.
    pub selective_dropped: bool,
    /// When true, propose keyword changes (accept `~arch`) for packages that
    /// are only available unstable, instead of failing (`--autounmask`).
    pub autounmask: bool,
    /// `--autounmask-keep-keywords`: autounmask may not propose keyword
    /// changes (Portage's depgraph only adds `allow_unstable_keywords`
    /// autounmask levels when this option is off).
    pub autounmask_keep_keywords: bool,
    /// `--autounmask-keep-masks`: autounmask may not propose package.mask
    /// changes (depgraph._autounmask_levels only yields its
    /// `allow_package_masks` levels when this option is off).
    pub autounmask_keep_masks: bool,
    /// Set only on the relaxed resolver `try_autounmask` runs when
    /// `allow_package_masks` levels exist: package.mask no longer hides an
    /// ebuild, and a selected ebuild it masks is a recorded
    /// `_needed_p_mask_changes` entry.
    pub autounmask_package_masks: bool,
    /// Set only on the relaxed resolver `try_autounmask` runs when
    /// `allow_missing_keywords` levels exist (depgraph.py:7517-7520,
    /// 7531-7538: neither --autounmask-keep-keywords nor
    /// --autounmask-keep-masks): an ebuild whose KEYWORDS mask carries the
    /// `**` unmask hint (getmaskingstatus.py:143-144) is visible, and
    /// selecting it records a `_needed_unstable_keywords` entry
    /// (depgraph.py:7622-7625, 7670-7671).
    pub autounmask_missing_keywords: bool,
    /// Set only on the keyword-relaxed resolver `try_autounmask` runs: the
    /// `ACCEPT_KEYWORDS` before `~arch` was added. Portage's autounmask only
    /// unmasks a package when no visible one matches the atom
    /// (`_select_pkg_highest_available_imp` tries the autounmask levels only
    /// when the default selection is empty), and `dep_zapdeps` counts an
    /// `|| ( ... )` choice available only when `_pkg_visibility_check`
    /// passes without autounmask (or the package is already in the graph).
    pub autounmask_strict_accept_keywords: Option<Vec<String>>,
    /// `--update`: reinstall an installed dependency when a higher visible
    /// version is available (otherwise installed deps are left as-is).
    pub update: bool,
    /// `--update-if-installed`: apply update semantics only to requested
    /// targets which already have an installed match.
    pub update_if_installed: bool,
    /// `--deep`: recurse into already-satisfied installed dependencies to
    /// consider them for updates (otherwise recursion stops at installed deps).
    pub deep: bool,
    /// Numeric `--deep=N` limit. Targets have depth zero; recursively traversed
    /// virtuals and their providers share the same dependency depth.
    pub depth: Option<usize>,
    /// `--newuse`: reinstall an installed package when its enabled USE flags
    /// differ from the configured USE set.
    pub newuse: bool,
    /// `--changed-use` without `--newuse`: IUSE changes alone do not
    /// trigger a reinstall (`depgraph._reinstall_for_flags`).
    pub changed_use_only: bool,
    /// Replace installed packages whose recorded dependency metadata differs
    /// from the current source metadata.
    pub changed_deps: bool,
    /// Use current source dependency metadata while traversing installed nodes.
    pub dynamic_deps: bool,
    /// Whether create_depgraph_params put "bdeps" ("y" or "auto") into the
    /// depgraph params. Without it, depgraph._add_pkg_deps sets
    /// `ignore_build_time_deps` for a built package, so the DEPEND/BDEPEND of
    /// an installed package go to `_ignored_deps` and are never traversed.
    pub built_build_deps: bool,
    /// `--buildpkgonly` without the "deep" param: `_add_pkg_deps` empties
    /// an ebuild's RDEPEND, PDEPEND and IDEPEND (depgraph.py:4191-4198).
    pub buildpkgonly_shallow: bool,
    /// `--buildpkgonly` without `--fetchonly`: `_resolve` fails when the
    /// packages to merge depend on each other (depgraph.py:5731-5746).
    pub buildpkgonly_check: bool,
    /// `--emptytree`: resolve as if no installed package satisfies dependencies.
    pub emptytree: bool,
    /// `--tree`: `_serialize_tasks` pops one ready package at a time instead
    /// of every ready package at once.
    pub tree_mode: bool,
    /// Atoms of the @selected, @system and @world members that no visible
    /// ebuild satisfies: depgraph._resolve keeps the installed package
    /// `_select_package` returns for them (and reports the atom) instead of
    /// failing (depgraph.py:5632-5652).
    pub installed_set_members: Vec<Atom>,
    /// The installed cpvs an `--exclude` atom matches
    /// (`excluded_pkgs.findAtomForPackage(pkg, ...)` for an installed pkg).
    pub excluded_installed: BTreeSet<String>,
    /// depgraph._cross(root): the resolved root is not the running root
    /// (ROOT is not "/"), so slot-operator runtime edges become ignorable.
    pub cross_root: bool,
    /// `settings["EROOT"]` with its trailing slash: `RootConfig.root`, the
    /// root every Package and Blocker `_hash_key` holds, so it decides the
    /// order of the Python sets `_serialize_tasks` lists.
    pub eroot: String,
    /// `--with-test-deps`: include `test?` dependencies for packages matched by
    /// command-line arguments, without globally enabling the `test` USE flag.
    pub with_test_deps: bool,
    /// Resolve built-package `REQUIRES` metadata against package `PROVIDES`.
    /// Portage exposes the inverse as `--ignore-soname-deps`.
    pub soname_deps: bool,
    /// SONAME capabilities supplied externally by the active profile.
    pub soname_provided: BTreeSet<SonameAtom>,
    /// Exact CPVs supplied externally by profile `package.provided` entries.
    pub package_provided: BTreeSet<String>,
    /// Validate retained installed packages against the final selected plan.
    pub complete_graph: bool,
    /// The "implicit_system_deps" depgraph param (on unless
    /// --implicit-system-deps=n): `_merge_order_bias` sorts the graph only
    /// with it (depgraph.py:9322-9323), and `_serialize_tasks` refuses the
    /// uninstall of an @system package only with it (:10111-10118).
    pub implicit_system_deps: bool,
    /// The conditions under which `_complete_graph` turns complete mode on
    /// by itself (see `with_complete_if_new`).
    pub complete_if_new: CompleteIfNew,
    /// Portage's "recurse" depgraph param: set by default, and
    /// `create_depgraph_params` pops it under --nodeps
    /// (`myparams.pop("recurse", None)`).
    pub recurse: bool,
    /// Maximum failed resolution passes that may be retried.
    pub backtrack_limit: usize,
    /// Resolver-local binary candidates and selection controls.
    pub binary: BinarySelectionPolicy,
    /// Replace installed packages with alternate binary builds.
    pub rebuilt_binaries: bool,
    /// Optional minimum BUILD_TIME for rebuilt-binary replacement.
    pub rebuilt_binaries_timestamp: Option<u64>,
    /// Reverse build-time dependency rebuild controls.
    pub rebuild: RebuildPolicy,
    /// `package.mask` atoms (from the profile / user config). A package matching
    /// any mask atom is invisible to selection.
    pub masks: Vec<String>,
    /// `package.unmask` atoms. Any match cancels a matching package mask.
    pub unmasks: Vec<String>,
    /// Build host accepted for package metadata that records `CHOST`.
    pub chost: Option<String>,
    /// Ordered `ACCEPT_LICENSE` tokens. `None` means policy is not configured.
    pub accept_license: Option<Vec<String>>,
    /// Ordered `ACCEPT_PROPERTIES` tokens. `None` means policy is not configured.
    pub accept_properties: Option<Vec<String>>,
    /// Ordered `ACCEPT_RESTRICT` tokens. `None` means policy is not configured.
    pub accept_restrict: Option<Vec<String>>,
    /// Parsed package-specific and profile-only policy.
    pub profile_policy: ProfilePolicy,
    /// Repository-scoped policy, already stacked through each master chain.
    pub repository_policy: RepositoryPolicySet,
    /// Dependency variables to follow, in priority order.
    pub dep_keys: Vec<String>,
    /// Atoms of the required sets (`@world`: `@selected`, `@system` and
    /// `@profile`). The package each one puts in the graph, and everything
    /// it needs, cannot be uninstalled to resolve a blocker. In the order
    /// `_complete_graph` adds them: @system, @selected, @profile, each
    /// sorted. Each atom comes with the name (without the `@`) of the
    /// nested set whose `SetArg` is its parent there.
    pub protected_atoms: Vec<(String, String)>,
    /// Atoms of `@system` (`root_config.sets["system"]`): an installed
    /// package any of them matches is never uninstalled to resolve a blocker.
    pub system_atoms: Vec<String>,
    /// Atoms of `@selected` (`root_config.sets["selected"]`), which
    /// `_serialize_tasks`' world check reads.
    pub selected_atoms: Vec<String>,
    /// `--onlydeps`: the argument packages are not merged, so their blockers
    /// do not apply.
    pub onlydeps: bool,
    /// The command-line argument atoms (Portage's AtomArg/PackageArg, not
    /// set members). Outside selective mode Portage reinstalls such an
    /// argument, so it never falls back to an installed package without a
    /// visible ebuild; `--with-test-deps` adds only their packages' test
    /// dependencies (`depgraph._is_argument`).
    pub argument_atoms: Vec<Atom>,
    /// The atoms of set arguments (Portage's SetArg, e.g. the members of
    /// `@world`). `depgraph._iter_atoms_for_pkg` yields SetArgs too, so
    /// `_want_installed_pkg` refuses their installed packages outside
    /// selective mode like those of command-line atoms; unlike
    /// `argument_atoms` they never make `_is_argument` true.
    /// Each with the name of its set (the SetArg `_add_pkg` records in
    /// `_parent_atoms`, without the `@`).
    pub set_argument_atoms: Vec<(Atom, String)>,
    /// `depgraph(..., allow_backtracking=...)`: false for the run
    /// `_backtrack_depgraph` reruns with `backtracker.get_best_run()`, which
    /// records no backtrack info and so ends on its first unsolved slot
    /// conflict (`_process_slot_conflict` backtracks only
    /// `if ... self._dynamic_config._allow_backtracking`).
    pub allow_backtracking: bool,
    /// The caller runs Portage's `Backtracker` over the "slot conflict"
    /// backtrack info of a run (`Session::portage_backtrack`), so a run
    /// whose slot conflict has backtrack data ends there (`_need_restart`,
    /// depgraph.py:2279) instead of this resolver's own conflict retries,
    /// which stand in for the backtracker where no caller runs one.
    pub slot_conflict_feedback: bool,
    /// The backtrack node's `slot_operator_replace_installed` atoms
    /// (`BacktrackParameter.slot_operator_replace_installed`), which
    /// `_gen_reinstall_sets` turns into the
    /// `@__auto_slot_operator_replace_installed__` argument
    /// (depgraph.py:5479-5480).
    pub slot_operator_replace_installed: BTreeSet<String>,
    /// The backtrack node's `slot_operator_mask_built` binary package
    /// instances (`BacktrackParameter.slot_operator_mask_built`, which
    /// `_feedback_config` also puts in runtime_pkg_mask, backtracking.py:
    /// 237-240): selection skips them.
    pub slot_operator_mask_built: Vec<(String, ResolvedPackageSource)>,
    /// Portage's `depgraph.need_config_change`: once a run has needed an
    /// autounmask change, backtracking stops unless --autounmask-backtrack=y.
    /// Set on the reruns that apply the needed USE changes.
    pub autounmask_halts_backtrack: bool,
    /// `--autounmask-backtrack=y`: `_backtrack_depgraph` keeps backtracking
    /// after a run recorded an autounmask change (need_config_change is
    /// ignored).
    pub autounmask_backtrack: bool,
    /// Whether Portage's autounmask levels may change USE
    /// (`_autounmask_levels` with allow_use_changes): off for
    /// --autounmask=n or --autounmask-use=n.
    pub autounmask_use_changes: bool,
    /// Set by the session, whose Backtracker (`Session::portage_backtrack`)
    /// masks the parent of a missing dependency (`_feedback_missing_dep`)
    /// and checks each node with `_check_runtime_pkg_mask`: the resolver
    /// then returns such a failure with its parent instead of masking that
    /// parent in a pass of its own.
    pub session_backtracks_missing_deps: bool,
    use_overrides: BTreeMap<String, BTreeMap<String, bool>>,
    /// The `use_overrides` entries recorded while their package was already
    /// in the graph (see [`LateUseChange`]), per cpv.
    late_use_changes: BTreeMap<String, LateUseChange>,
    /// The backtrack node's `BacktrackParameter.circular_dependency`, which
    /// `depgraph.__init__` makes `_dynamic_config._circular_dependency`
    /// (depgraph.py:705): what this resolution's first run starts from.
    circular_dependency: CircularDependency,
}

/// A `_serialize_tasks` graph node as a key of `circular_dependency`:
/// Portage keys it by Package, so the ebuild selected for merge and the
/// installed (nomerge) instance of one cpv are different nodes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CircularNode {
    pub cpv: String,
    pub installed: bool,
}

/// `circular_dependency` (backtracking.py:23, depgraph.py:10299-10317): for
/// each node of a cycle `_serialize_tasks` could not break, the cycle members
/// recorded as its `circular_child`.
pub type CircularDependency = BTreeMap<CircularNode, BTreeSet<CircularNode>>;

/// `Backtracker._feedback_config`'s `circular_dependency` change
/// (backtracking.py:218-222): `para.circular_dependency.setdefault(pkg,
/// set()).update(circular_children)`.
pub fn merge_circular_dependency(into: &mut CircularDependency, recorded: &CircularDependency) {
    for (node, children) in recorded {
        into.entry(node.clone())
            .or_default()
            .extend(children.iter().cloned());
    }
}

/// An autounmask USE change `_pkg_use_enabled` recorded for a package that
/// was already in the graph (`_emerge/depgraph.py:7709-7825`). Recording it
/// only stores `_needed_use_config_changes[pkg]` (:7816); the (parent, atom)
/// pairs already in `_parent_atoms[pkg]` are not matched again
/// (`want_restart_for_use_change`, :7747-7787, only sets `_need_restart`),
/// and dependencies `_add_pkg_deps` already added keep the USE they were
/// reduced with. The session reruns the graph with the change as an
/// override, so the rerun replays what happened before the change with the
/// USE the package had then.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LateUseChange {
    /// The package's `use_overrides` entry before the change.
    pub previous: BTreeMap<String, bool>,
    /// The (parent, atom) pairs that selected the package before the change,
    /// with the USE it had then.
    pub parent_atoms: HashSet<(ConflictParent, Atom)>,
    /// `_add_pkg_deps` had added the package's dependencies before the change.
    pub deps_added: bool,
}

/// A package the graph held when a run ended (`_package_tracker`), with
/// what a later USE change on it leaves as it was (see [`LateUseChange`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphPackage {
    pub cpv: String,
    /// `_parent_atoms[pkg]`: every (parent, atom) pair that selected it.
    pub parent_atoms: HashSet<(ConflictParent, Atom)>,
    /// Whether `_add_pkg_deps` had added its dependencies.
    pub deps_added: bool,
}

impl Default for ResolveParams {
    fn default() -> Self {
        Self {
            arch: "x86".to_string(),
            accept_keywords: Vec::new(),
            use_flags: BTreeSet::new(),
            use_disabled: BTreeSet::new(),
            use_defaults_cleared: false,
            use_disabled_prefixes: BTreeSet::new(),
            use_expand_flags: BTreeSet::new(),
            use_conf_tokens: Vec::new(),
            use_force: BTreeSet::new(),
            use_mask: BTreeSet::new(),
            noreplace: false,
            selective: false,
            selective_dropped: false,
            autounmask: false,
            autounmask_keep_keywords: false,
            autounmask_keep_masks: false,
            autounmask_package_masks: false,
            autounmask_missing_keywords: false,
            autounmask_strict_accept_keywords: None,
            update: false,
            update_if_installed: false,
            deep: false,
            depth: None,
            newuse: false,
            changed_use_only: false,
            changed_deps: false,
            dynamic_deps: false,
            built_build_deps: true,
            buildpkgonly_shallow: false,
            buildpkgonly_check: false,
            emptytree: false,
            tree_mode: false,
            installed_set_members: Vec::new(),
            excluded_installed: BTreeSet::new(),
            cross_root: false,
            eroot: "/".to_string(),
            with_test_deps: false,
            soname_deps: false,
            soname_provided: BTreeSet::new(),
            package_provided: BTreeSet::new(),
            complete_graph: false,
            implicit_system_deps: true,
            complete_if_new: CompleteIfNew {
                use_change: true,
                version: true,
                slot: true,
            },
            recurse: true,
            backtrack_limit: MAX_BACKTRACK,
            binary: BinarySelectionPolicy::default(),
            rebuilt_binaries: false,
            rebuilt_binaries_timestamp: None,
            rebuild: RebuildPolicy::default(),
            masks: Vec::new(),
            unmasks: Vec::new(),
            chost: None,
            accept_license: None,
            accept_properties: None,
            accept_restrict: None,
            profile_policy: ProfilePolicy::default(),
            repository_policy: RepositoryPolicySet::default(),
            dep_keys: vec![
                "BDEPEND".to_string(),
                "DEPEND".to_string(),
                "RDEPEND".to_string(),
                "PDEPEND".to_string(),
            ],
            protected_atoms: Vec::new(),
            system_atoms: Vec::new(),
            selected_atoms: Vec::new(),
            onlydeps: false,
            argument_atoms: Vec::new(),
            set_argument_atoms: Vec::new(),
            allow_backtracking: true,
            slot_conflict_feedback: false,
            slot_operator_replace_installed: BTreeSet::new(),
            slot_operator_mask_built: Vec::new(),
            autounmask_halts_backtrack: false,
            autounmask_backtrack: false,
            autounmask_use_changes: true,
            session_backtracks_missing_deps: false,
            use_overrides: BTreeMap::new(),
            late_use_changes: BTreeMap::new(),
            circular_dependency: CircularDependency::new(),
        }
    }
}

impl ResolveParams {
    /// Applies per-package USE changes on top of the configured USE (the
    /// autounmask `_needed_use_config_changes`).
    pub fn with_use_overrides(mut self, overrides: &UseChanges) -> Self {
        for (cpv, changes) in overrides {
            self.use_overrides.entry(cpv.clone()).or_default().extend(
                changes
                    .iter()
                    .map(|(flag, enabled)| (flag.clone(), *enabled)),
            );
        }
        self
    }

    /// Starts the resolution from a backtrack node's `circular_dependency`
    /// parameter (depgraph.py:705).
    pub fn with_circular_dependency(mut self, circular: &CircularDependency) -> Self {
        self.circular_dependency.clone_from(circular);
        self
    }

    /// Marks the `use_overrides` entries recorded while their package was
    /// already in the graph (see [`LateUseChange`]).
    pub fn with_late_use_changes(mut self, late: &BTreeMap<String, LateUseChange>) -> Self {
        self.late_use_changes.clone_from(late);
        self
    }

    pub fn with_arch(mut self, arch: impl Into<String>) -> Self {
        self.arch = arch.into();
        self
    }

    pub fn accept_keyword(mut self, keyword: impl Into<String>) -> Self {
        self.accept_keywords.push(keyword.into());
        self
    }

    /// Replaces the accepted-keywords list (from `ACCEPT_KEYWORDS`).
    pub fn with_accept_keywords<I, S>(mut self, keywords: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.accept_keywords = keywords.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_autounmask(mut self, enabled: bool) -> Self {
        self.autounmask = enabled;
        self
    }

    pub fn with_autounmask_keep_keywords(mut self, keep: bool) -> Self {
        self.autounmask_keep_keywords = keep;
        self
    }

    pub fn with_autounmask_keep_masks(mut self, keep: bool) -> Self {
        self.autounmask_keep_masks = keep;
        self
    }

    pub fn with_autounmask_backtrack(mut self, enabled: bool) -> Self {
        self.autounmask_backtrack = enabled;
        self
    }

    pub fn with_autounmask_use_changes(mut self, enabled: bool) -> Self {
        self.autounmask_use_changes = enabled;
        self
    }

    /// Sets [`Self::session_backtracks_missing_deps`].
    pub fn with_session_backtracks_missing_deps(mut self, enabled: bool) -> Self {
        self.session_backtracks_missing_deps = enabled;
        self
    }

    /// Sets the `package.mask` atoms; a package matching any is unselectable.
    pub fn with_masks<I, S>(mut self, masks: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.masks = masks.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_unmasks<I, S>(mut self, unmasks: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.unmasks = unmasks.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_chost(mut self, chost: impl Into<String>) -> Self {
        self.chost = Some(chost.into());
        self
    }

    pub fn with_accept_license<I, S>(mut self, tokens: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.accept_license = Some(tokens.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_accept_properties<I, S>(mut self, tokens: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.accept_properties = Some(tokens.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_accept_restrict<I, S>(mut self, tokens: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.accept_restrict = Some(tokens.into_iter().map(Into::into).collect());
        self
    }

    /// Applies a typed profile policy snapshot without reparsing package files.
    pub fn with_profile_policy(mut self, policy: ProfilePolicy) -> Self {
        self.masks.clone_from(&policy.package_mask);
        self.unmasks.clone_from(&policy.package_unmask);
        if policy.use_policy.is_empty() {
            self.use_force = policy.use_force.iter().cloned().collect();
            self.use_mask = policy.use_mask.iter().cloned().collect();
        } else {
            self.use_force.clear();
            self.use_mask.clear();
        }
        self.profile_policy = policy;
        self
    }

    /// Applies repository policy loaded independently from Session.
    pub fn with_repository_policy(mut self, policy: RepositoryPolicySet) -> Self {
        self.repository_policy = policy;
        self
    }

    pub fn with_update(mut self, enabled: bool) -> Self {
        self.update = enabled;
        if !enabled {
            self.update_if_installed = false;
        }
        self
    }

    pub fn with_update_if_installed(mut self, enabled: bool) -> Self {
        self.update_if_installed = enabled;
        self.update |= enabled;
        self
    }

    pub fn with_selective(mut self, enabled: bool) -> Self {
        // A popped "selective" stays popped whatever the builder order.
        self.selective = enabled && !self.selective_dropped;
        self
    }

    /// Drops selective mode whatever other option implies it (Portage's
    /// create_depgraph_params: `myparams.pop("selective")` for --emptytree
    /// and --selective=n).
    pub fn with_selective_dropped(mut self, dropped: bool) -> Self {
        self.selective_dropped = dropped;
        if dropped {
            self.selective = false;
        }
        self
    }

    pub fn with_deep(mut self, enabled: bool) -> Self {
        self.deep = enabled;
        self.depth = None;
        self
    }

    pub fn with_depth(mut self, depth: usize) -> Self {
        self.depth = Some(depth);
        self.deep = false;
        self
    }

    pub fn with_changed_use_only(mut self, enabled: bool) -> Self {
        self.changed_use_only = enabled;
        self
    }

    pub fn with_newuse(mut self, enabled: bool) -> Self {
        self.newuse = enabled;
        self
    }

    pub fn with_changed_deps(mut self, enabled: bool) -> Self {
        self.changed_deps = enabled;
        self
    }

    /// Sets whether the build-time deps of built (installed) packages are
    /// traversed (create_depgraph_params' "bdeps" param is "y" or "auto").
    pub fn with_built_build_deps(mut self, enabled: bool) -> Self {
        self.built_build_deps = enabled;
        self
    }

    pub fn with_dynamic_deps(mut self, enabled: bool) -> Self {
        self.dynamic_deps = enabled;
        self
    }

    /// Sets `eroot` from the target root path (Portage's EROOT always ends
    /// with a slash).
    pub fn with_eroot(mut self, eroot: &std::path::Path) -> Self {
        let path = eroot.to_string_lossy();
        self.eroot = format!("{}/", path.trim_end_matches('/'));
        self
    }

    /// Marks the resolved root as cross (see [`ResolveParams::cross_root`]).
    pub fn with_cross_root(mut self, cross: bool) -> Self {
        self.cross_root = cross;
        self
    }

    pub fn with_tree_mode(mut self, enabled: bool) -> Self {
        self.tree_mode = enabled;
        self
    }

    pub fn with_emptytree(mut self, enabled: bool) -> Self {
        self.emptytree = enabled;
        self
    }

    pub fn with_test_deps(mut self, enabled: bool) -> Self {
        self.with_test_deps = enabled;
        self
    }

    /// Enables or disables `REQUIRES`/`PROVIDES` SONAME resolution.
    pub fn with_soname_deps(mut self, enabled: bool) -> Self {
        self.soname_deps = enabled;
        self
    }

    /// Parses active `soname.provided` profile entries into typed capabilities.
    pub fn with_soname_provided<I, S>(mut self, entries: I) -> Result<Self, crate::dep::DepError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for entry in entries {
            self.soname_provided
                .extend(parse_soname_provided_entry(entry.as_ref())?);
        }
        Ok(self)
    }

    /// Adds validated profile `package.provided` CPVs.
    pub fn with_package_provided<I, S>(mut self, cpvs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.package_provided
            .extend(cpvs.into_iter().map(|cpv| cpv.as_ref().to_string()));
        self
    }

    /// Enables validation of installed reverse dependencies against the plan.
    /// Sets the required-set atoms (`@world` and `@system`) whose installed
    /// packages, and everything they need, must survive blocker resolution.
    /// Marks the argument packages as `--onlydeps` nodes: only their
    /// dependencies are merged and their blockers are ignored.
    pub fn with_onlydeps(mut self, enabled: bool) -> Self {
        self.onlydeps = enabled;
        self
    }

    /// Sets the backtrack node's `slot_operator_mask_built` instances.
    #[must_use]
    pub fn with_slot_operator_mask_built(
        mut self,
        masks: &[(String, ResolvedPackageSource)],
    ) -> Self {
        self.slot_operator_mask_built = masks.to_vec();
        self
    }

    /// Sets the backtrack node's `slot_operator_replace_installed` atoms.
    #[must_use]
    pub fn with_slot_operator_replace_installed(mut self, atoms: &BTreeSet<String>) -> Self {
        self.slot_operator_replace_installed.clone_from(atoms);
        self
    }

    /// Sets `allow_backtracking`.
    pub fn with_allow_backtracking(mut self, allow: bool) -> Self {
        self.allow_backtracking = allow;
        self
    }

    /// Records the command-line argument atoms (not set members).
    pub fn with_argument_atoms<I>(mut self, atoms: I) -> Self
    where
        I: IntoIterator<Item = Atom>,
    {
        self.argument_atoms = atoms.into_iter().collect();
        self
    }

    /// See [`ResolveParams::installed_set_members`].
    pub fn with_installed_set_members(mut self, atoms: Vec<Atom>) -> Self {
        self.installed_set_members = atoms;
        self
    }

    /// See [`ResolveParams::excluded_installed`].
    pub fn with_excluded_installed(mut self, cpvs: BTreeSet<String>) -> Self {
        self.excluded_installed = cpvs;
        self
    }

    /// Records the atoms of set arguments (SetArg members such as `@world`'s),
    /// each with the name of its set.
    pub fn with_set_argument_atoms<I>(mut self, atoms: I) -> Self
    where
        I: IntoIterator<Item = (Atom, String)>,
    {
        self.set_argument_atoms = atoms.into_iter().collect();
        self
    }

    /// Sets the required-set atoms, all of them members of `@selected`, and
    /// the `@selected` atoms themselves, as `Session` sets both from the
    /// world file.
    pub fn with_protected_atoms<I, S>(self, atoms: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let atoms: Vec<String> = atoms.into_iter().map(Into::into).collect();
        self.with_required_set_atoms(
            atoms
                .iter()
                .map(|atom| ("selected".to_string(), atom.clone())),
        )
        .with_selected_atoms(atoms)
    }

    /// Sets the required-set atoms as `(set name, atom)` pairs, in the
    /// order `_complete_graph` adds them (see `protected_atoms`).
    pub fn with_required_set_atoms<I>(mut self, atoms: I) -> Self
    where
        I: IntoIterator<Item = (String, String)>,
    {
        self.protected_atoms = atoms.into_iter().collect();
        self
    }

    /// Sets the `@system` atoms, whose installed matches are never
    /// uninstalled to resolve a blocker (`_serialize_tasks`).
    pub fn with_system_atoms<I, S>(mut self, atoms: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.system_atoms = atoms.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the `@selected` atoms, which `_serialize_tasks`' world check
    /// reads (`root_config.sets["selected"]`).
    pub fn with_selected_atoms<I, S>(mut self, atoms: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.selected_atoms = atoms.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_complete_graph(mut self, enabled: bool) -> Self {
        self.complete_graph = enabled;
        self
    }

    /// `myparams["implicit_system_deps"] = myopts.get("--implicit-system-deps",
    /// "y") != "n"` (create_depgraph_params.py:120).
    pub fn with_implicit_system_deps(mut self, enabled: bool) -> Self {
        self.implicit_system_deps = enabled;
        self
    }

    /// `_complete_graph`'s triggers (depgraph.py:8624-8633):
    /// `complete_if_new_use`, `complete_if_new_ver` and
    /// `complete_if_new_slot = rebuild_if_new_slot`, each on unless its
    /// option is an explicit `n`.
    pub fn with_complete_if_new(mut self, use_change: bool, version: bool, slot: bool) -> Self {
        self.complete_if_new = CompleteIfNew {
            use_change,
            version,
            slot,
        };
        self
    }

    pub fn with_backtrack_limit(mut self, limit: usize) -> Self {
        self.backtrack_limit = limit;
        self
    }

    pub fn with_binary_policy(mut self, policy: BinarySelectionPolicy) -> Self {
        self.binary = policy;
        self
    }

    /// Enables rebuilt-binary replacement. `Some(timestamp)` only accepts a
    /// binary newer than the installed build and at or above the given floor;
    /// `None` mirrors Portage's any-different-BUILD_TIME behavior.
    pub fn with_rebuilt_binaries(mut self, timestamp: Option<u64>) -> Self {
        self.rebuilt_binaries = true;
        self.rebuilt_binaries_timestamp = timestamp;
        self
    }

    pub fn with_rebuild_policy(mut self, policy: RebuildPolicy) -> Self {
        self.rebuild = policy;
        self
    }

    /// The unstable variant of the system arch (e.g. `~x86` for `x86`).
    fn unstable_arch(&self) -> String {
        format!("~{}", self.arch)
    }

    /// The KEYWORDS mask reason of Portage's `_getmaskingstatus` for a
    /// package whose keywords are not accepted: `~arch keyword` when it is
    /// keyworded unstable for the arch, else `missing keyword`.
    pub(crate) fn keyword_mask_reason(&self, metadata: &crate::dbapi::PackageMetadata) -> String {
        let unstable = self.unstable_arch();
        if metadata.keywords.contains(&unstable) {
            format!("{unstable} keyword")
        } else {
            "missing keyword".to_string()
        }
    }

    pub fn with_use<I, S>(mut self, flags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.use_flags = flags.into_iter().map(Into::into).collect();
        self.use_disabled.clear();
        self.use_defaults_cleared = false;
        self.use_disabled_prefixes.clear();
        self
    }

    /// Applies ordered global USE operations, retaining explicit disables so
    /// they can override `IUSE=+flag` defaults for each package.
    pub fn with_use_tokens<I, S>(mut self, tokens: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.use_flags.clear();
        self.use_disabled.clear();
        self.use_defaults_cleared = false;
        self.use_disabled_prefixes.clear();
        for token in tokens {
            let token = token.as_ref();
            if token.is_empty() {
                continue;
            }
            apply_use_tokens(&mut self.use_flags, [token]);
            // The bookkeeping config.regenerate's stacking leaves for later
            // layers: what `-*` cleared and which flags and prefixes a `-`
            // token disabled.
            if token == "-*" {
                self.use_disabled.clear();
                self.use_disabled_prefixes.clear();
                self.use_defaults_cleared = true;
            } else if let Some(flag) = token.strip_prefix('-') {
                if let Some(prefix) = use_wildcard_prefix(flag) {
                    self.use_disabled_prefixes.insert(prefix.to_string());
                }
                self.use_disabled.insert(flag.to_string());
            } else {
                self.use_disabled.remove(token);
            }
        }
        self
    }

    /// Sets the "conf" layer operations, which must also be the tail of the
    /// tokens given to [`Self::with_use_tokens`].
    pub fn with_conf_use_tokens<I, S>(mut self, tokens: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.use_conf_tokens = tokens.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_use_expand<I, S>(mut self, name: &str, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let prefix = format!("{}_", name.to_ascii_lowercase());
        for value in values.into_iter().map(Into::into) {
            if value == "-*" {
                self.use_expand_flags
                    .retain(|flag| !flag.starts_with(&prefix));
            } else if let Some(value) = value.strip_prefix('-') {
                self.use_expand_flags.remove(&format!("{prefix}{value}"));
            } else {
                self.use_expand_flags.insert(format!("{prefix}{value}"));
            }
        }
        self
    }

    pub fn with_use_force<I, S>(mut self, flags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.use_force = flags.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_use_mask<I, S>(mut self, flags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.use_mask = flags.into_iter().map(Into::into).collect();
        self
    }

    /// The flags Portage's `Package._iuse.is_valid_flag` accepts for an
    /// ebuild: its IUSE plus the implicit IUSE. From EAPI 5 on
    /// (iuse_effective) that is IUSE_IMPLICIT and the USE_EXPAND_IMPLICIT /
    /// USE_EXPAND_UNPREFIXED values; before it, config._get_implicit_iuse
    /// (portage/package/ebuild/config.py:2356-2387): ARCH, USE_EXPAND_HIDDEN
    /// flags, masked and forced flags, plus build and bootstrap. `test` is
    /// not implicit: FEATURES=test only adds it to USE (config.py:2080-2084),
    /// so a `test? ( )` conditional without `test` in IUSE is invalid.
    pub(crate) fn valid_iuse_flags<'a>(
        &'a self,
        metadata: &'a crate::dbapi::PackageMetadata,
    ) -> BTreeSet<&'a str> {
        let mut declared: BTreeSet<&str> = metadata.iuse.iter().map(String::as_str).collect();
        if eapi_supports_iuse_effective(metadata.eapi.as_deref().unwrap_or("0")) {
            declared.extend(
                self.profile_policy
                    .use_expand
                    .implicit
                    .iter()
                    .map(String::as_str),
            );
        } else {
            declared.insert(self.arch.as_str());
            declared.extend(["build", "bootstrap"]);
            declared.extend(
                self.profile_policy
                    .use_expand
                    .hidden
                    .iter()
                    .map(String::as_str),
            );
            declared.extend(self.use_mask.iter().map(String::as_str));
            declared.extend(self.use_force.iter().map(String::as_str));
            declared.extend(self.profile_policy.use_mask.iter().map(String::as_str));
            declared.extend(self.profile_policy.use_force.iter().map(String::as_str));
        }
        declared
    }

    /// `pkg.use.enabled` of a built (installed or binary) package, which
    /// `depgraph._pkg_use_enabled` returns as is for `pkg.built`
    /// (depgraph.py:7707-7708): Package._init_use (Package.py:732-744) keeps
    /// the recorded USE flags `iuse.is_valid_flag` accepts. From EAPI 5 on
    /// (iuse_effective), dbapi._iuse_implicit_cnstr counts every recorded
    /// flag as implicit IUSE for a built package (dbapi/__init__.py:261-278),
    /// so all of them stay, even flags outside IUSE; before it, only IUSE and
    /// the implicit IUSE ([`Self::valid_iuse_flags`]) do.
    pub(crate) fn built_use_enabled(
        &self,
        metadata: &crate::dbapi::PackageMetadata,
    ) -> BTreeSet<String> {
        if eapi_supports_iuse_effective(metadata.eapi.as_deref().unwrap_or("0")) {
            return metadata.use_enabled.iter().cloned().collect();
        }
        let valid = self.valid_iuse_flags(metadata);
        metadata
            .use_enabled
            .iter()
            .filter(|flag| valid.contains(flag.as_str()))
            .cloned()
            .collect()
    }

    /// Portage `Package._validate_deps`, as `get_masking_status` reports it
    /// (`for msg_type, msgs in pkg.invalid.items(): for msg in msgs:
    /// "invalid: %s" % msg`): every `Package._invalid_metadata` entry, grouped
    /// by category in first-insertion order.
    ///
    /// Each dependency key (`_dep_keys`: BDEPEND, DEPEND, IDEPEND, PDEPEND,
    /// RDEPEND) is reduced on its own with `use_reduce(v, eapi=..., matchall=True,
    /// is_valid_flag=self.iuse.is_valid_flag, token_class=Atom)`; the first
    /// error of a key goes through `_metadata_exception`, which files each
    /// categorized error of the InvalidDependString as
    /// `_invalid_metadata(error.category, "KEY: error")` and an uncategorized
    /// one as `_invalid_metadata("dependency.syntax", "KEY: e")`.
    pub(crate) fn invalid_metadata(
        &self,
        metadata: &crate::dbapi::PackageMetadata,
    ) -> Vec<InvalidMetadata> {
        self.invalid_metadata_for(metadata, metadata.is_binary())
    }

    /// [`Self::invalid_metadata`] for a package whose builtness is known:
    /// `_validate_deps` checks slot-operator "built" atoms and REQUIRED_USE
    /// only for packages that are not built.
    pub(crate) fn invalid_metadata_for(
        &self,
        metadata: &crate::dbapi::PackageMetadata,
        built: bool,
    ) -> Vec<InvalidMetadata> {
        self.validate_metadata(metadata, built, false)
    }

    /// [`Self::invalid_metadata`] for an installed package.
    /// `Package._validate_deps` (`_emerge/Package.py:336-342`): "Ignore
    /// EAPI.incompatible and conditionals missing from IUSE for installed
    /// packages", so the dependency keys are reduced with `dep_eapi = None`
    /// (every EAPI feature, `_get_eapi_attrs(None)`) and
    /// `dep_valid_flag = None`.
    pub(crate) fn installed_invalid_metadata(
        &self,
        metadata: &crate::dbapi::PackageMetadata,
    ) -> Vec<InvalidMetadata> {
        self.validate_metadata(metadata, true, true)
    }

    fn validate_metadata(
        &self,
        metadata: &crate::dbapi::PackageMetadata,
        built: bool,
        installed: bool,
    ) -> Vec<InvalidMetadata> {
        let declared = self.valid_iuse_flags(metadata);
        let eapi = metadata.eapi.as_deref().unwrap_or("0").trim();
        // Portage versions._pkg_str: a SLOT that fails _get_slot_re for the
        // EAPI (no sub-slot before EAPI 5, no leading '+', '.' or '-') sets
        // slot_invalid, and Package.__init__ marks the package SLOT.invalid
        // and validates nothing else.
        let mut init_invalid: Vec<InvalidMetadata> = Vec::new();
        if let Some(slot) = metadata.raw("SLOT")
            && !valid_slot_value(slot, eapi_supports_slot_operator(eapi))
        {
            init_invalid.push(InvalidMetadata {
                category: "SLOT.invalid",
                message: format!("SLOT: invalid value: '{slot}'"),
            });
        }
        // Package.__init__ (_emerge/Package.py:168-173): `if (self.iuse.enabled
        // or self.iuse.disabled) and not eapi_attrs.iuse_defaults: if not
        // self.installed: self._invalid_metadata("EAPI.incompatible", ...)`.
        // eapi.py:305 iuse_defaults is `eapi >= Eapi("1")`, so only EAPI 0
        // lacks it, and an installed package is never marked.
        if !installed
            && eapi == "0"
            && metadata.raw("IUSE").is_some_and(|iuse| {
                iuse.split_whitespace()
                    .any(|token| token.starts_with(['+', '-']))
            })
        {
            init_invalid.push(InvalidMetadata {
                category: "EAPI.incompatible",
                message: "IUSE contains defaults, but EAPI doesn't allow them".to_string(),
            });
        }
        // The `invalid` property (Package.py:227-232) runs _validate_deps
        // only while `self._invalid is None`, so an entry recorded by
        // __init__ leaves every other check unrun.
        if !init_invalid.is_empty() {
            return init_invalid;
        }
        let is_valid_flag = |flag: &str| declared.contains(flag);
        let dep_eapi = if installed { PORTAGE_EAPI } else { eapi };
        // Atom(..., is_valid_flag=None) checks no USE dep flag against IUSE.
        let any_flag = |_: &str| true;
        let token_class = |token: &str| {
            let atom_valid_flag: &dyn Fn(&str) -> bool =
                if installed { &any_flag } else { &is_valid_flag };
            portage_atom_check(dep_eapi, token, atom_valid_flag)
        };
        let options = UseReduceOptions {
            matchall: true,
            is_valid_flag: (!installed).then_some(&is_valid_flag as &dyn Fn(&str) -> bool),
            token_class: Some(&token_class),
            ..UseReduceOptions::default()
        };
        let mut recorded: Vec<InvalidMetadata> = Vec::new();
        for key in VALIDATED_DEP_KEYS {
            let Some(expression) = metadata.raw(key) else {
                continue;
            };
            let error = match use_reduce_checked(expression, &options) {
                Ok(_) => {
                    // Package._validate_deps: once use_reduce(..., matchall=True,
                    // token_class=Atom, flat=True) accepts the key, an unbuilt
                    // package loops `for atom in atoms: if not isinstance(atom,
                    // Atom): continue; if atom.slot_operator_built:
                    // self._metadata_exception(k, InvalidDependString("Improper
                    // context for slot-operator \"built\" atom syntax: %s" %
                    // (atom.unevaluated_atom,)))` with no break, so every such
                    // atom (inside conditionals too, matchall) adds its own
                    // uncategorized message. The flat list holds `||` and the
                    // parentheses as strings and drops `flag?`;
                    // slot_operator_built_token answers false for all of them.
                    if !built {
                        for raw in expression
                            .split_whitespace()
                            .filter(|raw| slot_operator_built_token(raw))
                        {
                            recorded.push(InvalidMetadata {
                                category: "dependency.syntax",
                                message: format!(
                                    "{key}: Improper context for slot-operator \"built\" atom syntax: {raw}"
                                ),
                            });
                        }
                    }
                    continue;
                }
                Err(error) => error,
            };
            record_metadata_exception(&mut recorded, installed, key, "dependency.syntax", error);
        }
        // Package._validate_deps (Package.py:377-386): `for k in
        // self._use_conditional_misc_keys` (LICENSE, PROPERTIES, RESTRICT),
        // `use_reduce(v, eapi=dep_eapi, matchall=True,
        // is_valid_flag=dep_valid_flag)` with no token_class, and an error
        // goes through `_metadata_exception(k, e)` (qacat k + ".syntax").
        let misc_options = UseReduceOptions {
            matchall: true,
            is_valid_flag: (!installed).then_some(&is_valid_flag as &dyn Fn(&str) -> bool),
            eapi: Some(dep_eapi),
            ..UseReduceOptions::default()
        };
        for (key, qacat) in USE_CONDITIONAL_MISC_KEYS {
            let Some(expression) = metadata.raw(key).filter(|value| !value.is_empty()) else {
                continue;
            };
            if let Err(error) = use_reduce_checked(expression, &misc_options) {
                record_metadata_exception(&mut recorded, installed, key, qacat, error);
            }
        }
        // Package._validate_deps: an unbuilt package's REQUIRED_USE needs an
        // EAPI with required_use, and must pass check_required_use with
        // is_valid_flag=self.iuse.is_valid_flag.
        if !built
            && let Some(required_use) = metadata.raw("REQUIRED_USE")
            && !required_use.trim().is_empty()
        {
            if !eapi_has_required_use(eapi) {
                recorded.push(InvalidMetadata {
                    category: "EAPI.incompatible",
                    message: format!("REQUIRED_USE set, but EAPI='{eapi}' doesn't allow it"),
                });
            } else if let Err(error) = crate::dep::check_required_use(
                required_use,
                &[],
                |flag| declared.contains(flag),
                Some(eapi),
            ) {
                recorded.push(InvalidMetadata {
                    category: "REQUIRED_USE.syntax",
                    message: format!("REQUIRED_USE: {}", error.0),
                });
            }
        }
        // Package._validate_deps' SRC_URI check (Package.py:402-415) starts
        // with `v = self._metadata.get(k); if v:`, and the depgraph builds
        // every Package from `Package.metadata_keys` (Package.py:83-111),
        // which has no SRC_URI, so that check never sees a value there.
        // Package.invalid is a dict of lists: one entry per category, in the
        // order each category was first recorded.
        let mut grouped: Vec<InvalidMetadata> = Vec::with_capacity(recorded.len());
        let mut categories: Vec<&'static str> = Vec::new();
        for entry in &recorded {
            if !categories.contains(&entry.category) {
                categories.push(entry.category);
            }
        }
        for category in categories {
            grouped.extend(
                recorded
                    .iter()
                    .filter(|entry| entry.category == category)
                    .cloned(),
            );
        }
        grouped
    }

    /// Returns effective USE when only metadata is available. Package-specific
    /// stable force/mask rules require [`Self::effective_use_for`].
    pub fn effective_use(&self, metadata: &crate::dbapi::PackageMetadata) -> BTreeSet<String> {
        self.effective_use_for("", metadata)
    }

    pub(crate) fn effective_use_for(
        &self,
        cpv: &str,
        metadata: &crate::dbapi::PackageMetadata,
    ) -> BTreeSet<String> {
        self.effective_use_with_policy(
            metadata,
            &self.package_use_policy(cpv, metadata),
            self.use_overrides.get(cpv),
        )
    }

    /// `effective_use_for` with the package's profile and repository USE
    /// policy already computed and `overrides` as its autounmask USE changes.
    fn effective_use_with_policy(
        &self,
        metadata: &crate::dbapi::PackageMetadata,
        policy: &PackageUsePolicy,
        overrides: Option<&BTreeMap<String, bool>>,
    ) -> BTreeSet<String> {
        let mut flags: BTreeSet<String> = if self.use_defaults_cleared {
            BTreeSet::new()
        } else {
            metadata.use_enabled.iter().cloned().collect()
        };
        flags.retain(|flag| {
            !self.use_disabled.contains(flag)
                && !self
                    .use_disabled_prefixes
                    .iter()
                    .any(|prefix| flag.starts_with(prefix.as_str()))
        });
        let mut declared: BTreeSet<String> = metadata.iuse.iter().cloned().collect();
        // config.setcpv: with EAPI 5's iuse_effective, USE is IUSE_EFFECTIVE
        // (IUSE plus the profile's implicit IUSE) intersected with the
        // configured flags, so a package with an empty IUSE_EFFECTIVE has no
        // USE flags at all.
        let iuse_effective = eapi_supports_iuse_effective(metadata.eapi.as_deref().unwrap_or("0"));
        if iuse_effective {
            declared.extend(self.profile_policy.use_expand.implicit.iter().cloned());
        } else {
            declared.extend(self.profile_policy.use_expand.hidden.iter().cloned());
        }
        let filtered = iuse_effective || !declared.is_empty();
        flags.extend(
            self.use_flags
                .iter()
                .chain(&self.use_expand_flags)
                .filter(|flag| !filtered || declared.contains(flag.as_str()))
                .cloned(),
        );
        // USE_ORDER (lowest first) "defaults" (the profiles' package.use),
        // "conf", then "pkg" (/etc/portage/package.use): config.regenerate
        // walks uvlist in that order (config.py:2875).
        apply_use_tokens(&mut flags, policy.flag_tokens.iter().map(String::as_str));
        apply_use_tokens(&mut flags, self.use_conf_tokens.iter().map(String::as_str));
        apply_use_tokens(
            &mut flags,
            policy.user_flag_tokens.iter().map(String::as_str),
        );
        // Autounmask USE changes go on top of the configured USE, package.use
        // included: Portage's depgraph._pkg_use_enabled starts from
        // pkg.use.enabled (make.conf, profile and /etc/portage/package.use
        // already applied) and adds _needed_use_config_changes' enabled
        // flags, removing its disabled ones. Only use.force/use.mask, which
        // the autounmask path refuses to change, still win over them.
        if let Some(changes) = overrides {
            for (flag, enabled) in changes {
                if *enabled {
                    flags.insert(flag.clone());
                } else {
                    flags.remove(flag);
                }
            }
        }
        flags.extend(policy.force.iter().cloned());
        flags.retain(|flag| !policy.masked.contains(flag));
        if filtered {
            flags.retain(|flag| declared.contains(flag));
        }
        flags
    }

    /// The flags Portage treats as forced for a package (`use.force` plus
    /// `use.mask` after every profile/repository layer), as used for
    /// `forced_flags` in `depgraph._reinstall_for_flags`.
    pub(crate) fn forced_flags_for(
        &self,
        cpv: &str,
        metadata: &crate::dbapi::PackageMetadata,
    ) -> BTreeSet<String> {
        self.package_use_policy(cpv, metadata).forced_flags()
    }

    /// The package.use tokens, forced flags and masked flags the repository
    /// and profile layers give one package (config.regenerate's USE stacking
    /// plus the usemask/useforce stacks of `_getUseMask`/`_getUseForce`).
    fn package_use_policy(
        &self,
        cpv: &str,
        metadata: &crate::dbapi::PackageMetadata,
    ) -> PackageUsePolicy {
        let mut flag_tokens = Vec::new();
        let mut force = self.use_force.clone();
        let mut masked = self.use_mask.clone();
        let stable = self.stable_for(metadata);
        if let Some(repository) = metadata.repo.as_deref()
            && let Some(policy) = self.repository_policy.get(repository)
        {
            for layer in &policy.use_policy {
                apply_use_policy_layer(
                    &mut flag_tokens,
                    &mut force,
                    &mut masked,
                    layer,
                    cpv,
                    metadata,
                    stable,
                );
            }
        }
        let mut user_flag_tokens = Vec::new();
        for layer in &self.profile_policy.use_policy {
            apply_use_policy_layer(
                if layer.user_config {
                    &mut user_flag_tokens
                } else {
                    &mut flag_tokens
                },
                &mut force,
                &mut masked,
                layer,
                cpv,
                metadata,
                stable,
            );
        }
        if self.profile_policy.use_policy.is_empty() && stable {
            apply_incremental_tokens(
                &mut force,
                self.profile_policy
                    .use_stable_force
                    .iter()
                    .map(String::as_str),
            );
            if !cpv.is_empty() {
                apply_matching_rules(
                    &mut force,
                    &self.profile_policy.package_use_stable_force,
                    cpv,
                    metadata,
                );
            }
            apply_incremental_tokens(
                &mut masked,
                self.profile_policy
                    .use_stable_mask
                    .iter()
                    .map(String::as_str),
            );
            if !cpv.is_empty() {
                apply_matching_rules(
                    &mut masked,
                    &self.profile_policy.package_use_stable_mask,
                    cpv,
                    metadata,
                );
            }
        }
        PackageUsePolicy {
            flag_tokens,
            user_flag_tokens,
            force: Rc::new(force),
            masked: Rc::new(masked),
        }
    }

    fn stable_for(&self, metadata: &crate::dbapi::PackageMetadata) -> bool {
        metadata
            .keywords
            .iter()
            .any(|keyword| keyword == &self.arch || keyword == "*")
    }

    fn keyword_visible(&self, cpv: &str, metadata: &crate::dbapi::PackageMetadata) -> bool {
        self.keyword_visible_with(cpv, metadata, &self.accept_keywords)
            || (self.autounmask_missing_keywords
                && self.keyword_mask_hint(cpv, metadata) == Some(KeywordMaskHint::Missing))
    }

    /// The unmask hint of the KEYWORDS mask reason `_getmaskingstatus`
    /// gives an ebuild the strict `ACCEPT_KEYWORDS` (before autounmask's
    /// `~arch`) does not accept (getmaskingstatus.py:112-144), None when it
    /// is accepted. Walking KEYWORDS in order, `-arch` gives a reason with
    /// no hint (`_pkg_visibility_check` treats it as masked by something
    /// else, depgraph.py:7620-7621) and `~arch` the `~arch` hint; when
    /// neither comes first the keyword is missing and the hint is `**`.
    fn keyword_mask_hint(
        &self,
        cpv: &str,
        metadata: &crate::dbapi::PackageMetadata,
    ) -> Option<KeywordMaskHint> {
        let strict = self
            .autounmask_strict_accept_keywords
            .as_deref()
            .unwrap_or(&self.accept_keywords);
        if self.keyword_visible_with(cpv, metadata, strict) {
            return None;
        }
        let stable = self.arch.clone();
        let unstable = self.unstable_arch();
        let negated = format!("-{stable}");
        for keyword in &metadata.keywords {
            if keyword == &negated {
                return Some(KeywordMaskHint::Unhinted);
            }
            if keyword == &unstable {
                return Some(KeywordMaskHint::Unstable);
            }
        }
        Some(KeywordMaskHint::Missing)
    }

    /// `keyword_visible` without the autounmask pass's added `~arch`: the
    /// visibility Portage checks before trying any autounmask level.
    fn keyword_visible_without_autounmask(
        &self,
        cpv: &str,
        metadata: &crate::dbapi::PackageMetadata,
    ) -> bool {
        match &self.autounmask_strict_accept_keywords {
            Some(strict) => self.keyword_visible_with(cpv, metadata, strict),
            None => self.keyword_visible(cpv, metadata),
        }
    }

    fn keyword_visible_with(
        &self,
        cpv: &str,
        metadata: &crate::dbapi::PackageMetadata,
        accept_keywords: &[String],
    ) -> bool {
        let keywords = &metadata.keywords;
        let mut accepted = BTreeSet::from([self.arch.clone()]);
        apply_incremental_tokens(&mut accepted, accept_keywords.iter().map(String::as_str));
        let rules = matching_rules(&self.profile_policy.package_accept_keywords, cpv, metadata);
        for rule in rules {
            if rule.values.is_empty() {
                accepted.insert(self.unstable_arch());
            } else {
                apply_incremental_tokens(&mut accepted, rule.values.iter().map(String::as_str));
            }
        }
        keyword_tokens_visible(keywords, &accepted)
    }

    /// The keyword column emerge's merge list shows for an ebuild (`~` for a
    /// testing keyword, `*` for a missing one) when the global
    /// `ACCEPT_KEYWORDS` alone would not accept it, so only a
    /// package.accept_keywords entry made it visible.
    pub(crate) fn keyword_mask_display(
        &self,
        metadata: &crate::dbapi::PackageMetadata,
    ) -> Option<char> {
        let mut accepted = BTreeSet::from([self.arch.clone()]);
        apply_incremental_tokens(
            &mut accepted,
            self.accept_keywords.iter().map(String::as_str),
        );
        if keyword_tokens_visible(&metadata.keywords, &accepted) {
            return None;
        }
        let unstable = self.unstable_arch();
        if metadata
            .keywords
            .iter()
            .any(|keyword| keyword == &unstable || keyword == "~*")
        {
            Some('~')
        } else {
            Some('*')
        }
    }

    /// True when `keywords` are visible if we also accept the unstable arch
    /// (used by autounmask to find packages reachable via a keyword change).
    fn keyword_visible_with_unstable(
        &self,
        cpv: &str,
        metadata: &crate::dbapi::PackageMetadata,
    ) -> bool {
        if self.keyword_visible(cpv, metadata) {
            return true;
        }
        let unstable = self.unstable_arch();
        metadata.keywords.contains(&unstable)
    }
}

/// A single planned operation in the merge list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeItem {
    pub cpv: String,
    /// True when the package is already installed and merely pulled in as a
    /// satisfied dependency (not re-merged).
    pub already_installed: bool,
    /// True for an --onlydeps argument node: `depgraph._resolve` adds the
    /// argument with `onlydeps=True`, a `nomerge` Package that no selected
    /// package depends on (`GraphBuilder::onlydeps_node`), so it is never
    /// merged.
    pub onlydeps_argument: bool,
    /// The package type the depgraph selected: a binary package from PKGDIR
    /// or a binhost, or the ebuild. `_mergelist_str` and the merge list
    /// display write a binary merge as `[binary]` (ResolverPlayground.py:
    /// 1351-1359).
    pub source: ResolvedPackageSource,
}

/// One typed resolver operation. String mergelists are retained as a
/// compatibility projection of this plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolverPlanItem {
    Merge(MergeItem),
    Uninstall {
        cpv: String,
        blocker: String,
        /// The package whose dependencies hold `blocker` (the blocker's
        /// parent in Portage's `_blocker_parents`).
        blocker_parent: String,
        replacement: String,
    },
    /// A blocker a scheduled uninstall solved when the merge replacing the
    /// uninstalled package made the uninstall unnecessary: `_serialize_tasks`
    /// lists it after that merge (`retlist.extend(solved_blockers)`,
    /// depgraph.py:10381-10388).
    SolvedBlocker {
        blocker: String,
        /// The package whose dependencies hold `blocker`.
        blocker_parent: String,
        /// The installed package of the uninstall task.
        uninstalled: String,
        /// The merge in its slot that replaced the task.
        replacement: String,
    },
}

/// The outcome of a resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveOutcome {
    pub mergelist: Vec<String>,
    pub error: Option<ResolveFailure>,
    /// Autounmask suggestions: cpvs that would need `~arch` accepted for the
    /// merge list to be installable (mirrors emerge's `unstable_keywords`).
    /// Non-empty only when autounmask is enabled and keyword changes are needed.
    pub unstable_keywords: Vec<String>,
    /// Autounmask suggestions: cpvs that would need a package.unmask entry
    /// (Portage's `_needed_p_mask_changes`). Non-empty only when the
    /// `allow_package_masks` autounmask levels are enabled and used.
    pub p_mask_changes: Vec<String>,
    /// The merges a `force_reinstall` argument matches (`Display` marks
    /// them "r", output.py:813-817).
    pub force_reinstall: BTreeSet<String>,
    /// `_forced_rebuilds` (`_compute_abi_rebuild_info`), which
    /// `_show_abi_rebuild_info` prints.
    pub forced_rebuilds: Vec<ForcedRebuild>,
}

/// A typed resolver plan plus its legacy [`ResolveOutcome`] projection.
/// The package whose dependency failed, as `_add_dep` names the Package
/// instance that `_feedback_missing_dep` masks: an ebuild, or the installed
/// (nomerge) package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedParent {
    pub cpv: String,
    pub installed: bool,
    /// The package type of a parent that is not installed: its ebuild or
    /// the binary package instance the run selected (Package._gen_hash_key
    /// tells binary instances apart, Package.py:299-318).
    pub source: ResolvedPackageSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvePlanOutcome {
    pub outcome: ResolveOutcome,
    pub plan: Vec<ResolverPlanItem>,
    /// The selected package whose dependency could not be satisfied, when the
    /// failure is a missing (or masked) dependency rather than a missing
    /// argument. Portage's backtracker masks this parent and retries
    /// (`_emerge/depgraph.py` "missing dependency" backtrack info).
    pub missing_parent: Option<FailedParent>,
    /// For an unsatisfied atom: the packages and argument that pulled it in.
    pub missing_chain: MissingChain,
    /// For a failure on a dependency reached from an argument: the packages
    /// whose dependencies led to it (innermost first) and that argument, the
    /// chain Portage's `_show_unsatisfied_dep` prints as "(dependency
    /// required by ...)" lines.
    pub unsatisfied_chain: Option<UnsatisfiedChain>,
    /// For a failure: the packages the final pass had selected before it
    /// failed, in selection order.
    pub selected_before_failure: Vec<String>,
    /// The packages every pass of the run this outcome reports selected,
    /// the passes backtracking went through to reach it included: a
    /// keyword or package.mask change `_pkg_visibility_check` records when
    /// autounmask selects a package is in `_backtrack_infos["config"]`, and
    /// `Backtracker._feedback_config` copies it into the node every later
    /// run starts from (backtracking.py `para.needed_unstable_keywords
    /// .update(data)`), so the run reports it even when that run never
    /// selects the package.
    pub selected_by_run: Vec<String>,
    /// The autounmask USE changes (`_needed_use_config_changes`), per cpv,
    /// of the run this outcome reports: the ones it recorded itself plus the
    /// ones of every run backtracking went through to reach it.
    /// `_pkg_use_enabled` adds each change to `_backtrack_infos["config"]`
    /// and `Backtracker._feedback_config` copies it into the parameters of
    /// the node the next run starts from, so a later run (even one that never
    /// selects the package) still holds it. get_best_run's root run is the
    /// root node rerun, so it holds only its own.
    pub use_changes_recorded: UseChanges,
    /// For a success: the ebuilds this resolver's passes rejected for a
    /// missing dependency before it succeeded, each with the dependency it
    /// failed on. Each is one "missing dependency" `runtime_pkg_mask` step
    /// of Portage's backtracker (a counted backtrack, and a missed update
    /// `_show_missed_update_unsatisfied_dep` may report).
    pub missing_dep_masks: Vec<(String, String)>,
    /// For a success: what `_solve_non_slot_operator_slot_conflicts`
    /// recorded in `_conflict_missed_update` for the conflict packages it
    /// removed (the pins of [`Resolver::resolve_core`] stand for that in-run
    /// removal), in the order it recorded them.
    pub conflict_missed_updates: Vec<crate::slot_conflict::ConflictMissedUpdate>,
    /// Whether the run this outcome comes from recorded an autounmask change
    /// (`depgraph.need_config_change` -> `_have_autounmask_changes`), so
    /// `_backtrack_depgraph` stops after it unless --autounmask-backtrack=y
    /// and returns this run as it is, without `Backtracker.get_best_run`.
    pub autounmask_change_recorded: bool,
    /// For a success: the installed packages of the final graph that are
    /// not visible, in the order they joined it. `depgraph._add_pkg` adds
    /// such a package to `_dynamic_config._masked_installed` ("Warn if an
    /// installed package is masked and it is pulled into the graph") and
    /// `display_problems` lists them under "The following installed
    /// packages are masked".
    pub masked_installed: Vec<MaskedCandidate>,
    /// The masked installed packages only `_complete_graph`'s complete mode
    /// pulls into the graph; they join `masked_installed` when that mode
    /// runs, which the caller decides from the plan.
    pub masked_installed_complete: Vec<MaskedCandidate>,
    /// For a success under --tree: the digraph `_tree_display` walks.
    pub display_graph: DisplayGraph,
    /// When the first pass ended on slot conflicts
    /// `_solve_non_slot_operator_slot_conflicts` leaves unsolved: the "slot
    /// conflict" backtrack info `_slot_confict_backtrack` records for the
    /// first of them that reaches it (the one
    /// `Backtracker._feedback_slot_conflicts` explores), one entry per
    /// choice, sorted as it sorts them. Empty otherwise. Portage's run fails
    /// there and backtracks (need_restart).
    pub slot_conflict: Vec<SlotConflictChoice>,
    /// The slot conflicts left in the graph of the run this outcome
    /// reports, which `display_problems` explains
    /// (`_show_slot_collision_notice`). None without a conflict.
    pub conflict_graph: Option<crate::slot_conflict::ConflictGraph>,
    /// The `_feedback_config` backtracks this resolution took, each counted
    /// in `_backtrack_depgraph`'s `backtracked` (`elif
    /// mydepgraph.need_restart(): backtracked += 1`, depgraph.py:12414-12416):
    /// the `_slot_operator_trigger_reinstalls` reruns and the
    /// circular_dependency restarts (depgraph.py:10319-10322).
    pub config_steps: usize,
    /// The `circular_dependency` this resolution ended with: the parameter
    /// it started from (ResolveParams) plus every cycle a run fed back
    /// (`Backtracker._feedback_config`, backtracking.py:218-222). The
    /// backtrack nodes created from this outcome's run copy it.
    pub circular_dependency: CircularDependency,
    /// The `slot_operator_replace_installed` parameter this resolution ended
    /// with: the one it started from (ResolveParams) plus the atoms its runs
    /// fed back (`Backtracker._feedback_config`, backtracking.py:241-242).
    /// The backtrack nodes created from this outcome's run copy it.
    pub slot_operator_replace_installed: BTreeSet<String>,
    /// The `slot_operator_mask_built` parameter this resolution ended with:
    /// the one it started from plus the binary package instances its runs
    /// masked (backtracking.py:237-240).
    pub slot_operator_mask_built: Vec<(String, ResolvedPackageSource)>,
    /// The binary package instances the selection passed over
    /// (`_dynamic_config.ignored_binaries`), in the order it met them.
    pub ignored_binaries: Vec<IgnoredBinary>,
    /// The run ended on new `slot_operator_mask_built` masks
    /// (`_resolve` returns False for them, depgraph.py:5715-5725): the
    /// restart needs the binary packages selected again.
    mask_built_restart: bool,
    /// The run this outcome reports failed in `_serialize_tasks` on a cycle
    /// it could not break, so it set `_circular_deps_for_display`
    /// (depgraph.py:10293-10294): `need_display_problems` holds and
    /// `_backtrack_depgraph` shows this run instead of get_best_run's
    /// (depgraph.py:12420, 11827-11836).
    pub circular_deps_for_display: bool,
    /// For a run shown as it is because of `circular_deps_for_display`: the
    /// mask steps (_feedback_missing_dep, _feedback_slot_conflict) this
    /// resolution took on the way to it that `missing_dep_masks` does not
    /// list, each counted in `backtracked`.
    /// Zero otherwise: a failure the session backtracks from is the best
    /// run's, and the session's Backtracker takes and counts the masks.
    pub mask_steps: usize,
    /// For a failure: the ebuilds the failed run's graph held, with their
    /// (parent, atom) pairs and whether their dependencies were added. A USE
    /// change the session records for one of them is a [`LateUseChange`].
    pub graph_packages: Vec<GraphPackage>,
    /// The `_get_dep_chain(pkg, unsatisfied_dependency=True)` chain of each
    /// package with an autounmask USE change in this run's graph, which
    /// `_display_autounmask` prints above its package.use line
    /// (see [`GraphBuilder::use_change_chain`]).
    pub use_change_chains: BTreeMap<String, MissingChain>,
    /// For a failure on unsolvable blockers: the tasks `_serialize_tasks`
    /// cached and the blockers `display_problems` shows.
    pub blocked: Option<BlockedSerialization>,
}

pub use crate::slot_conflict::{
    ArgumentParent,
    ConflictParent,
    PackageInstance,
    SlotConflictChoice,
    SlotConflictMask,
};

/// The path from an argument to an unsatisfied dependency, as Portage's
/// `depgraph._get_dep_chain` walks it for `_show_unsatisfied_dep` and the
/// autounmask comments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MissingChain {
    /// The parents the failure came through, innermost parent first.
    pub parents: Vec<ChainParent>,
    /// The argument atom whose expansion led to the failure.
    pub target: Option<String>,
}

/// One parent in a [`MissingChain`]: the package and the dependency atom
/// that led from it toward the failure.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChainParent {
    pub cpv: String,
    /// The atom with its USE conditionals bound to the parent's USE.
    pub atom: String,
    /// The atom as written in the parent's dependency string
    /// (Portage's `Atom.unevaluated_atom`).
    pub unevaluated: String,
}

/// The path from an unsatisfied dependency back to the argument that pulled
/// it in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsatisfiedChain {
    /// The selected packages whose dependency failed, innermost first.
    pub parents: Vec<String>,
    /// The argument atom at the root of the chain.
    pub argument: String,
    /// The failed dependency atom as written, before its USE conditionals
    /// were evaluated, when the failure is that dependency's.
    pub atom: Option<String>,
    /// The parents traversed as installed (nomerge) packages.
    pub installed: Vec<String>,
    /// Each package of `parents` with the atom that led from it toward the
    /// failure (the failed atom for the first); empty when the first is not
    /// known.
    pub use_atoms: Vec<ChainParent>,
    /// Whether the walk ended at the argument. `_get_dep_chain` stops
    /// without one when every parent of the last package was already
    /// traversed (:6437-6469).
    pub reached_argument: bool,
    /// The DependencyArg the walk ended at: `str(node)` names a
    /// `_greedy_slots` atom's AtomArg by the argument as typed
    /// (depgraph.py:6365-6370).
    pub argument_parent: Option<crate::slot_conflict::ArgumentParent>,
}

/// One candidate line of Portage's "there are no ebuilds built with USE flags"
/// report: `- <cpv>::<repo> (<reason>)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingUseCandidate {
    pub cpv: String,
    pub repo: String,
    pub reason: String,
}

/// One package of Portage's "All ebuilds that could satisfy ... have been
/// masked" report (`show_masked_packages`): `- <cpv>::<repo> (masked by:
/// <reasons>)`, plus the `package.mask` atom that masks it, for the comment
/// `portage.getmaskingreason` prints under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaskedCandidate {
    pub cpv: String,
    pub repo: String,
    pub reasons: Vec<String>,
    pub mask_atom: Option<String>,
    /// `show_masked_packages`' eapi_masked: the EAPI is unsupported.
    pub eapi_masked: bool,
}

impl std::ops::Deref for ResolvePlanOutcome {
    type Target = ResolveOutcome;

    fn deref(&self) -> &Self::Target {
        &self.outcome
    }
}

/// The atoms an installed package's reduced dependency tree contributes
/// when `_complete_graph` traverses it (remove mode for depclean, the
/// complete mode of an update): every plain atom, and for each `|| ( )`
/// group the choice `dep_zapdeps` picks: the first whose atoms are all
/// satisfied by packages in the graph, else the first whose atoms are all
/// installed, else the first of the unavailable choices in bin order
/// (`unavailable_choice`). `satisfied(token, in_graph)` tests one atom.
pub(crate) fn select_depclean_choice_atoms(
    nodes: &[Dep],
    out: &mut Vec<String>,
    satisfied: &dyn Fn(&str, bool) -> bool,
) {
    fn all_satisfied(choice: &Dep, in_graph: bool, satisfied: &dyn Fn(&str, bool) -> bool) -> bool {
        let mut tokens = Vec::new();
        select_depclean_choice_atoms(std::slice::from_ref(choice), &mut tokens, satisfied);
        tokens.iter().all(|token| satisfied(token, in_graph))
    }
    let mut index = 0;
    while index < nodes.len() {
        match (&nodes[index], nodes.get(index + 1)) {
            (Dep::Token(token), Some(Dep::Group(choices))) if token == "||" => {
                let chosen = choices
                    .iter()
                    .find(|choice| all_satisfied(choice, true, satisfied))
                    .or_else(|| {
                        choices
                            .iter()
                            .find(|choice| all_satisfied(choice, false, satisfied))
                    })
                    .or_else(|| unavailable_choice(choices, satisfied));
                if let Some(choice) = chosen {
                    select_depclean_choice_atoms(std::slice::from_ref(choice), out, satisfied);
                }
                index += 2;
            }
            (Dep::Token(token), _) => {
                out.push(token.clone());
                index += 1;
            }
            (Dep::Group(inner), _) => {
                select_depclean_choice_atoms(inner, out, satisfied);
                index += 1;
            }
        }
    }
}

/// dep_zapdeps' pick among choices none of which is available
/// (dep_check.py:713-736, 812-816): the first choice of the first non-empty
/// bin of other_installed_some, other_installed_any_slot and other, each atom
/// judged against the installed packages (`satisfied(token, false)`).
fn unavailable_choice<'a>(
    choices: &'a [Dep],
    satisfied: &dyn Fn(&str, bool) -> bool,
) -> Option<&'a Dep> {
    let bin = |choice: &Dep| {
        let mut tokens = Vec::new();
        select_depclean_choice_atoms(std::slice::from_ref(choice), &mut tokens, satisfied);
        let atoms: Vec<Atom> = tokens
            .iter()
            .filter(|token| !token.starts_with('!'))
            .filter_map(|token| Atom::parse_with_options(token, DEPENDENCY_ATOM_OPTIONS).ok())
            .collect();
        unavailable_choice_bin(|atom| satisfied(&atom.to_string(), false), atoms.iter())
    };
    let bins: Vec<ChoiceBin> = choices.iter().map(bin).collect();
    [
        ChoiceBin::OtherInstalled,
        ChoiceBin::OtherInstalledSome,
        ChoiceBin::OtherInstalledAnySlot,
        ChoiceBin::Other,
    ]
    .into_iter()
    .find_map(|wanted| {
        bins.iter()
            .position(|bin| *bin == wanted)
            .map(|index| &choices[index])
    })
    .or_else(|| choices.first())
}

/// The `_serialized_tasks_cache` of a pass that ended on a slot conflict
/// (`_serialize_tasks` fills it before it raises, depgraph.py:10425-10451),
/// with what `display_problems` reads of that graph besides the conflict.
#[derive(Debug, Clone)]
struct ConflictSerialization {
    /// The tasks: merges, uninstalls and the blockers they solve.
    plan: Vec<ResolverPlanItem>,
    /// The unsolvable blockers when `_serialize_tasks` raised on them first
    /// (:10434-10445, `_unsatisfied_blockers_for_display`).
    blocked: Option<BlockedSerialization>,
    /// The merges a `force_reinstall` argument matches (output.py:813-817).
    force_reinstall: BTreeSet<String>,
    /// `_forced_rebuilds` of the graph (`_compute_abi_rebuild_info`, which
    /// display_problems runs whatever the conflicts, :11288-11290).
    forced_rebuilds: Vec<ForcedRebuild>,
}

/// The failure of a run left with a slot conflict: the conflicts of its
/// graph (`trace.conflict_graph`), the merge list `_resolve` serialized
/// before failing on them (`altlist()` runs before the
/// `have_slot_conflict` check, `_emerge/depgraph.py:5695-5705`), and the
/// masked installed packages `_add_pkg` put in `_masked_installed` on the
/// way (`masked_installed`, which `display_problems` still prints after the
/// slot collision notice, :11414-11433).
fn slot_conflict_outcome(
    trace: &SearchTrace,
    masked_installed: Vec<MaskedCandidate>,
) -> ResolvePlanOutcome {
    let mut outcome =
        ResolvePlanOutcome::failure(ResolveFailure::SlotConflict).with_conflict_graph(trace);
    if let Some(serialization) = &trace.conflict_serialization {
        outcome.outcome.mergelist = match &serialization.blocked {
            Some(blocked) => blocked.mergelist(),
            None => plan_mergelist(&serialization.plan),
        };
        // Like a run that failed on blockers alone, a blocked run keeps its
        // tasks in `blocked`.
        if serialization.blocked.is_none() {
            outcome.plan.clone_from(&serialization.plan);
        }
        outcome.blocked.clone_from(&serialization.blocked);
        outcome
            .outcome
            .force_reinstall
            .clone_from(&serialization.force_reinstall);
        outcome
            .outcome
            .forced_rebuilds
            .clone_from(&serialization.forced_rebuilds);
    }
    outcome.use_changes_recorded = trace.all_use_changes();
    outcome.masked_installed = masked_installed;
    outcome
}

/// The string merge list of a typed plan.
fn plan_mergelist(plan: &[ResolverPlanItem]) -> Vec<String> {
    let mut mergelist = Vec::new();
    for item in plan {
        match item {
            ResolverPlanItem::Merge(item) => mergelist.push(item.cpv.clone()),
            ResolverPlanItem::Uninstall { cpv, blocker, .. } => {
                mergelist.push(format!("[uninstall]{cpv}"));
                mergelist.push(blocker.clone());
            }
            ResolverPlanItem::SolvedBlocker { blocker, .. } => mergelist.push(blocker.clone()),
        }
    }
    mergelist
}

impl ResolvePlanOutcome {
    fn success(plan: Vec<ResolverPlanItem>) -> Self {
        let mergelist = plan_mergelist(&plan);
        Self {
            outcome: ResolveOutcome {
                mergelist,
                error: None,
                unstable_keywords: Vec::new(),
                p_mask_changes: Vec::new(),
                force_reinstall: BTreeSet::new(),
                forced_rebuilds: Vec::new(),
            },
            plan,
            missing_parent: None,
            missing_chain: MissingChain::default(),
            unsatisfied_chain: None,
            selected_before_failure: Vec::new(),
            selected_by_run: Vec::new(),
            use_changes_recorded: UseChanges::new(),
            missing_dep_masks: Vec::new(),
            conflict_missed_updates: Vec::new(),
            autounmask_change_recorded: false,
            masked_installed: Vec::new(),
            masked_installed_complete: Vec::new(),
            display_graph: DisplayGraph::default(),
            slot_conflict: Vec::new(),
            conflict_graph: None,
            config_steps: 0,
            circular_dependency: CircularDependency::new(),
            circular_deps_for_display: false,
            slot_operator_replace_installed: BTreeSet::new(),
            slot_operator_mask_built: Vec::new(),
            ignored_binaries: Vec::new(),
            mask_built_restart: false,
            mask_steps: 0,
            graph_packages: Vec::new(),
            use_change_chains: BTreeMap::new(),
            blocked: None,
        }
    }

    fn failure(failure: ResolveFailure) -> Self {
        Self {
            outcome: ResolveOutcome {
                mergelist: Vec::new(),
                error: Some(failure),
                unstable_keywords: Vec::new(),
                p_mask_changes: Vec::new(),
                force_reinstall: BTreeSet::new(),
                forced_rebuilds: Vec::new(),
            },
            plan: Vec::new(),
            missing_parent: None,
            missing_chain: MissingChain::default(),
            unsatisfied_chain: None,
            selected_before_failure: Vec::new(),
            selected_by_run: Vec::new(),
            use_changes_recorded: UseChanges::new(),
            missing_dep_masks: Vec::new(),
            conflict_missed_updates: Vec::new(),
            autounmask_change_recorded: false,
            masked_installed: Vec::new(),
            masked_installed_complete: Vec::new(),
            display_graph: DisplayGraph::default(),
            slot_conflict: Vec::new(),
            conflict_graph: None,
            config_steps: 0,
            circular_dependency: CircularDependency::new(),
            circular_deps_for_display: false,
            slot_operator_replace_installed: BTreeSet::new(),
            slot_operator_mask_built: Vec::new(),
            ignored_binaries: Vec::new(),
            mask_built_restart: false,
            mask_steps: 0,
            graph_packages: Vec::new(),
            use_change_chains: BTreeMap::new(),
            blocked: None,
        }
    }

    /// Marks the outcome of a run that stopped on need_config_change: the
    /// mask steps it took first (`missing_dep_masks`, each one counted
    /// backtrack) stay with it, since `_backtrack_depgraph` returns this run.
    fn halted_on_config_change(mut self, missing_dep_masks: &[(String, String)]) -> Self {
        self.autounmask_change_recorded = true;
        self.missing_dep_masks = missing_dep_masks.to_vec();
        self
    }

    fn with_missing_parent(mut self, parent: Option<FailedParent>) -> Self {
        self.missing_parent = parent;
        self
    }

    fn with_missing_chain(mut self, chain: MissingChain) -> Self {
        self.missing_chain = chain;
        self
    }

    /// The slot conflicts `trace`'s pass left in its graph.
    fn with_conflict_graph(mut self, trace: &SearchTrace) -> Self {
        self.conflict_graph.clone_from(&trace.conflict_graph);
        self
    }

    /// The failure chain, USE changes and slot conflicts `trace`'s pass
    /// recorded.
    fn with_unsatisfied_chain(
        mut self,
        trace: &SearchTrace,
        chain: Option<UnsatisfiedChain>,
    ) -> Self {
        self.conflict_graph.clone_from(&trace.conflict_graph);
        self.selected_before_failure.clone_from(&trace.selected);
        self.use_changes_recorded = trace.all_use_changes();
        self.use_change_chains.clone_from(&trace.use_change_chains);
        self.graph_packages = trace
            .tracker
            .all_parent_atoms()
            .filter(|(package, _)| !package.installed)
            .map(|(package, entries)| GraphPackage {
                cpv: package.cpv.clone(),
                parent_atoms: entries
                    .iter()
                    .map(|entry| (entry.parent.clone(), entry.atom.clone()))
                    .collect(),
                deps_added: trace.deps_added.contains(&package.cpv),
            })
            .collect();
        self.unsatisfied_chain = chain;
        self
    }
}

pub type UseChanges = BTreeMap<String, BTreeMap<String, bool>>;

/// The visibility changes a candidate needs on the relaxed autounmask
/// resolver, ordered like depgraph._autounmask_levels (:7503-7538) yields
/// the first level allowing them: ~arch (:7513-7515), ~arch + missing
/// keywords (:7517-7520), package.mask alone (:7522-7529), ~arch + masks
/// and ~arch + missing keywords + masks (:7531-7538).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AutounmaskLevel {
    None,
    UnstableKeywords,
    MissingKeywords,
    PackageMasks,
    UnstableKeywordsAndPackageMasks,
    MissingKeywordsAndPackageMasks,
}

impl AutounmaskLevel {
    /// The level's `allow_unstable_keywords`/`allow_missing_keywords` as a
    /// rank (0 none, 1 unstable, 2 unstable + missing) and its
    /// `allow_unmasks`.
    fn parts(self) -> (u8, bool) {
        match self {
            Self::None => (0, false),
            Self::UnstableKeywords => (1, false),
            Self::MissingKeywords => (2, false),
            Self::PackageMasks => (0, true),
            Self::UnstableKeywordsAndPackageMasks => (1, true),
            Self::MissingKeywordsAndPackageMasks => (2, true),
        }
    }

    /// Whether `_pkg_visibility_check` at this level allows the changes a
    /// candidate needing `needed` makes (depgraph.py:7655-7668).
    fn allows(self, needed: Self) -> bool {
        let (level_keywords, level_masks) = self.parts();
        let (needed_keywords, needed_masks) = needed.parts();
        needed_keywords <= level_keywords && (level_masks || !needed_masks)
    }
}

/// The USE change a sibling atom ahead of a missing one was selected with
/// (GraphBuilder::unselectable_first).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbedUseChange {
    /// Its configured USE satisfies the atom.
    None,
    /// The atom holds only with an autounmask change this resolver already
    /// applies (`use_overrides`): a change of this run.
    Override(BTreeMap<String, bool>),
    /// Only a USE change not yet applied makes the package satisfy the atom
    /// (the autounmask USE level selects it with the change).
    Sibling(BTreeMap<String, bool>),
}

/// A package `_minimize_children`'s `_select_package` picked for a sibling
/// atom (GraphBuilder::minimize_children).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbedSelection {
    cpv: String,
    use_change: ProbedUseChange,
    /// Whether `_add_pkg_dep_string` adds it to the graph (`_add_dep`) before
    /// the run goes on: true for the atoms of a string with no missing atom,
    /// false for those the failing string selected ahead of its missing
    /// atom, which `_minimize_children` keeps in atom_pkg_map and never
    /// yields once the missing atom has ended the parent.
    in_graph: bool,
}

/// Adds `from`'s changes to `into`, a package's flags accumulating the way
/// `_needed_use_config_changes` entries do.
pub fn merge_use_changes(into: &mut UseChanges, from: &UseChanges) {
    for (cpv, flags) in from {
        add_use_change(into, cpv.clone(), flags.clone());
    }
}

/// An unbuilt (ebuild) package, the only kind `_needed_use_config_changes`
/// holds: `_pkg_use_enabled` returns early for built packages (`if
/// pkg.built: return pkg.use.enabled`, depgraph.py:7707-7708). Its
/// Package._gen_hash_key (Package.py:299-318) is type "ebuild", root, cpv,
/// operation and repo; root is the one target root, and a merge node's
/// operation is "merge", so the cpv and repo tell the ebuilds apart.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct EbuildIdentity {
    pub(crate) cpv: String,
    pub(crate) repo: Option<String>,
}

/// The identity of the ebuild of `cpv` the resolver reads from `available`
/// (the ebuild candidate beside a binary package standing in for it).
pub(crate) fn ebuild_identity(available: &PackageDb, cpv: &str) -> EbuildIdentity {
    EbuildIdentity {
        cpv: cpv.to_string(),
        repo: ebuild_metadata(available, cpv).and_then(|metadata| metadata.repo.clone()),
    }
}

/// The ebuild nodes of a resolved plan's digraph: its merges of unbuilt
/// packages. A binary merge or an installed package kept in the graph
/// (`already_installed`, a nomerge installed node) is a built Package with
/// another hash key.
pub(crate) fn digraph_ebuilds(
    available: &PackageDb,
    plan: &[ResolverPlanItem],
) -> BTreeSet<EbuildIdentity> {
    plan.iter()
        .filter_map(|item| match item {
            ResolverPlanItem::Merge(merge)
                if !merge.already_installed && !merge.source.is_binary() =>
            {
                Some(ebuild_identity(available, &merge.cpv))
            }
            _ => None,
        })
        .collect()
}

/// `_have_autounmask_changes`' USE term (depgraph.py:11897-11900): `any(x in
/// digraph_nodes for x in self._dynamic_config._needed_use_config_changes)`.
/// A change counts only when the changed ebuild itself is a node of the
/// graph; when the graph holds a binary or an installed instance of that
/// cpv, another version, or nothing of it (e.g. bug 619626,
/// tests/resolver/test_autounmask_binpkg_use.py), `_resolve` succeeds
/// (:5806-5819) and the change is still reported.
pub(crate) fn use_changes_in_digraph<'a>(
    changed: impl IntoIterator<Item = &'a EbuildIdentity>,
    digraph_ebuilds: &BTreeSet<EbuildIdentity>,
) -> bool {
    changed
        .into_iter()
        .any(|package| digraph_ebuilds.contains(package))
}

/// Adds one package's changed flags to `into`; a package's flags
/// accumulate like `_needed_use_config_changes` entries.
pub fn add_use_change(into: &mut UseChanges, cpv: String, changes: BTreeMap<String, bool>) {
    into.entry(cpv).or_default().extend(changes);
}

/// Where `GraphBuilder::record_use_change` files a change: a package
/// selected for an atom (`SearchTrace::use_changes_recorded`) or a sibling
/// ahead of a missing atom (`SearchTrace::sibling_use_changes`).
#[derive(Debug, Clone, Copy)]
enum UseChangeKind {
    Selected,
    Sibling,
}

/// A resolver result plus configuration changes discovered by autounmask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutounmaskResolveOutcome {
    pub outcome: ResolveOutcome,
    pub resolved_packages: Vec<ResolvedPackage>,
    pub use_changes: UseChanges,
    pub slot_collision_solutions: Vec<UseChanges>,
}

impl AutounmaskResolveOutcome {
    pub fn is_success(&self) -> bool {
        self.outcome.is_success()
    }
}

impl std::ops::Deref for AutounmaskResolveOutcome {
    type Target = ResolveOutcome;

    fn deref(&self) -> &Self::Target {
        &self.outcome
    }
}

/// Resolver result that retains source/binary identity and build metadata while
/// preserving the legacy outcome for callers that only need CPVs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateResolveOutcome {
    pub outcome: ResolveOutcome,
    pub mergelist: Vec<ResolvedPackage>,
}

impl CandidateResolveOutcome {
    pub fn is_success(&self) -> bool {
        self.outcome.is_success()
    }

    /// A plan's outcome with its merges as resolved packages.
    fn from_plan(resolved: ResolvePlanOutcome) -> Self {
        let mergelist = resolved
            .plan
            .iter()
            .filter_map(|item| match item {
                ResolverPlanItem::Merge(item) => Some(ResolvedPackage {
                    cpv: item.cpv.clone(),
                    source: item.source.clone(),
                }),
                ResolverPlanItem::Uninstall { .. } | ResolverPlanItem::SolvedBlocker { .. } => None,
            })
            .collect();
        CandidateResolveOutcome {
            outcome: resolved.outcome,
            mergelist,
        }
    }
}

impl std::ops::Deref for CandidateResolveOutcome {
    type Target = ResolveOutcome;

    fn deref(&self) -> &Self::Target {
        &self.outcome
    }
}

impl ResolveOutcome {
    pub fn is_success(&self) -> bool {
        self.error.is_none()
    }

    /// True when the resolution requires user-approved autounmask changes:
    /// a keyword change of a package in the graph (`_display_autounmask`
    /// shows and writes only `_needed_unstable_keywords` entries `if pkg in
    /// self._dynamic_config.digraph`, depgraph.py:10841-10843).
    pub fn needs_autounmask(&self) -> bool {
        self.graph_unstable_keywords().next().is_some()
            && matches!(self.error, None | Some(ResolveFailure::AutounmaskRequired))
    }

    /// The recorded keyword changes of packages in the merge list, the
    /// ones `_display_autounmask` shows (depgraph.py:10841-10843). A change
    /// recorded for a package that never joined the graph (e.g. a
    /// replacement parent `_slot_operator_update_probe_slot_conflict`
    /// tried at an autounmask level) stays in `unstable_keywords` only.
    pub fn graph_unstable_keywords(&self) -> impl Iterator<Item = &String> {
        self.unstable_keywords
            .iter()
            .filter(|cpv| self.mergelist.contains(cpv))
    }
}

/// A structured resolution failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveFailure {
    /// No visible package satisfied the named atom.
    Unsatisfied(String),
    /// A blocker atom conflicted with a package selected for merge.
    Blocked { blocker: String, blocked: String },
    /// A circular dependency was detected among build-time deps.
    CircularDependency(Vec<String>),
    /// A dependency string failed to parse.
    InvalidDependency(String),
    /// The request is only resolvable with autounmask keyword changes (see the
    /// outcome's `unstable_keywords`); the user must approve them.
    AutounmaskRequired,
    /// The request is solvable after the reported per-package USE changes.
    AutounmaskUseRequired,
    /// A selected package's `REQUIRED_USE` constraint is not satisfied by the
    /// active USE flags.
    RequiredUseUnsatisfied { cpv: String, required_use: String },
    /// A matching package was rejected by a configured visibility policy.
    PolicyRejected { cpv: String, reason: String },
    /// Resolver policy configuration uses syntax this slice cannot evaluate.
    InvalidPolicy(String),
    /// The selected plan would break a retained installed package.
    CompleteGraphBreakage {
        dependent: String,
        dependency: String,
    },
    /// The graph holds several packages in one slot that no backtracking
    /// settled (`_resolve` fails on `_package_tracker.slot_conflicts()`);
    /// the outcome's `conflict_graph` describes them.
    SlotConflict,
    /// A category-less argument that `_dep_expand` expands into more than
    /// one category (depgraph.py:5332-5341): `ambiguous_package_name`
    /// reports it, `_skip_restart` is set and `_select_files` fails.
    /// `cps` are the expanded atoms' keys, sorted.
    AmbiguousPackageName { arg: String, cps: Vec<String> },
    /// --buildpkgonly with packages to merge that depend on each other
    /// (`_buildpkgonly_deps_unsatisfied`); the outcome keeps the merge list.
    BuildpkgonlyDepsUnsatisfied,
}

impl std::fmt::Display for ResolveFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsatisfied(atom) => write!(f, "no visible package matches {atom}"),
            Self::Blocked { blocker, blocked } => {
                write!(f, "blocker {blocker} conflicts with {blocked}")
            }
            Self::CircularDependency(cycle) => {
                write!(f, "circular dependency: {}", cycle.join(" -> "))
            }
            Self::InvalidDependency(msg) => write!(f, "invalid dependency: {msg}"),
            Self::AutounmaskRequired => {
                write!(
                    f,
                    "autounmask keyword changes required (see unstable_keywords)"
                )
            }
            Self::AutounmaskUseRequired => {
                write!(f, "autounmask USE changes required")
            }
            Self::RequiredUseUnsatisfied { cpv, required_use } => {
                write!(f, "{cpv}: REQUIRED_USE not satisfied: {required_use}")
            }
            Self::PolicyRejected { cpv, reason } => write!(f, "{cpv}: {reason}"),
            Self::InvalidPolicy(reason) => write!(f, "invalid resolver policy: {reason}"),
            Self::CompleteGraphBreakage {
                dependent,
                dependency,
            } => write!(
                f,
                "complete graph: {dependent} has unsatisfied dependency {dependency}"
            ),
            Self::SlotConflict => write!(f, "slot conflict"),
            Self::AmbiguousPackageName { arg, cps } => {
                write!(f, "ambiguous package name {arg}: {}", cps.join(", "))
            }
            Self::BuildpkgonlyDepsUnsatisfied => {
                write!(f, "--buildpkgonly requires all dependencies to be merged")
            }
        }
    }
}

/// The dependency resolver: holds the available and installed package stores.
/// The profile and repository USE policy of one package: the package.use
/// tokens stacked on its flags, then its forced and masked flags.
#[derive(Debug)]
struct PackageUsePolicy {
    /// The repository and profile layers' package.use and use.stable tokens.
    flag_tokens: Vec<String>,
    /// /etc/portage/package.use, USE_ORDER's "pkg" layer above "conf".
    user_flag_tokens: Vec<String>,
    /// Most packages share their forced and masked flags (the profile's
    /// use.force and use.mask, hundreds of flags): the cached policies hold
    /// one copy of each distinct set (see [`UsePolicies`]).
    force: Rc<BTreeSet<String>>,
    masked: Rc<BTreeSet<String>>,
}

/// The cached [`PackageUsePolicy`] of each package, and the distinct
/// forced and masked flag sets they share.
#[derive(Debug, Default)]
struct UsePolicies {
    by_package: HashMap<UsePolicyKey, Rc<PackageUsePolicy>>,
    flag_sets: std::collections::HashSet<Rc<BTreeSet<String>>>,
}

impl UsePolicies {
    /// The shared copy of `flags`.
    fn intern(&mut self, flags: Rc<BTreeSet<String>>) -> Rc<BTreeSet<String>> {
        if let Some(shared) = self.flag_sets.get(&flags) {
            return Rc::clone(shared);
        }
        self.flag_sets.insert(Rc::clone(&flags));
        flags
    }
}

impl PackageUsePolicy {
    /// The flags Portage treats as forced (`use.force` plus `use.mask`), the
    /// `forced_flags` of `depgraph._reinstall_for_flags`.
    fn forced_flags(&self) -> BTreeSet<String> {
        self.force.union(&self.masked).cloned().collect()
    }
}

/// Everything `ResolveParams::package_use_policy` may read from a package:
/// the cpv, the fields `PackageMetadata::matches_atom` matches policy atoms
/// against, and the KEYWORDS that decide the stable layers. The policy is
/// computed from [`UsePolicyKey::view`], which holds only these fields, so a
/// cached policy can never depend on a field the key leaves out.
#[derive(Debug, PartialEq, Eq, Hash)]
struct UsePolicyKey {
    cpv: String,
    slot: Option<String>,
    sub_slot: Option<String>,
    repo: Option<String>,
    use_enabled: Vec<String>,
    iuse: Vec<String>,
    keywords: Vec<String>,
}

impl UsePolicyKey {
    fn new(cpv: &str, metadata: &PackageMetadata) -> Self {
        Self {
            cpv: cpv.to_string(),
            slot: metadata.slot.clone(),
            sub_slot: metadata.sub_slot.clone(),
            repo: metadata.repo.clone(),
            use_enabled: metadata.use_enabled.clone(),
            iuse: metadata.iuse.clone(),
            keywords: metadata.keywords.clone(),
        }
    }

    /// The package as the policy sees it: the key's fields, nothing else.
    fn view(&self) -> PackageMetadata {
        PackageMetadata {
            slot: self.slot.clone(),
            sub_slot: self.sub_slot.clone(),
            repo: self.repo.clone(),
            use_enabled: self.use_enabled.clone(),
            iuse: self.iuse.clone(),
            keywords: self.keywords.clone(),
            ..PackageMetadata::default()
        }
    }
}

/// A package.mask/package.unmask pair with its atoms parsed once and grouped
/// by `cat/pkg`; atoms with a wildcard in either part are checked for every
/// package. An entry that does not parse never matches, as before.
#[derive(Debug, Default)]
struct PreparedMasks {
    masks: PreparedAtoms,
    unmasks: PreparedAtoms,
}

#[derive(Debug, Default)]
struct PreparedAtoms {
    by_cp: HashMap<String, Vec<Atom>>,
    wildcard: Vec<Atom>,
}

impl PreparedMasks {
    fn new(masks: &[String], unmasks: &[String]) -> Self {
        Self {
            masks: PreparedAtoms::new(masks),
            unmasks: PreparedAtoms::new(unmasks),
        }
    }

    fn masked(&self, cpv: &str, metadata: &PackageMetadata) -> bool {
        let cp = crate::version::split_cpv(cpv).0;
        self.masks.any_matches(&cp, cpv, metadata) && !self.unmasks.any_matches(&cp, cpv, metadata)
    }
}

impl PreparedAtoms {
    fn new(entries: &[String]) -> Self {
        let mut prepared = Self::default();
        for atom in entries
            .iter()
            .filter_map(|entry| Atom::parse_with_options(entry, POLICY_ATOM_OPTIONS).ok())
        {
            if atom.category.contains('*') || atom.package.contains('*') {
                prepared.wildcard.push(atom);
            } else {
                prepared
                    .by_cp
                    .entry(format!("{}/{}", atom.category, atom.package))
                    .or_default()
                    .push(atom);
            }
        }
        prepared
    }

    fn any_matches(&self, cp: &str, cpv: &str, metadata: &PackageMetadata) -> bool {
        self.by_cp
            .get(cp)
            .into_iter()
            .flatten()
            .chain(&self.wildcard)
            .any(|atom| metadata.matches_atom(cpv, atom))
    }
}

/// Per-ebuild answers that depend only on the package and the resolution's
/// configuration (`ResolveParams` without its autounmask USE overrides),
/// keyed by cpv. Portage computes them once per `Package` in
/// `_frozen_depgraph_config._pkg_cache` and reuses them in every backtrack
/// run; the resolvers of one resolution share them the same way.
#[derive(Debug, Default)]
struct PackageCaches {
    /// `Resolver::effective_use_for` of an available ebuild.
    uses: RefCell<HashMap<String, Rc<BTreeSet<String>>>>,
    /// `Resolver::effective_use_for` of an installed package.
    installed_uses: RefCell<HashMap<String, Rc<BTreeSet<String>>>>,
    /// `Resolver::policy_rejection`.
    rejections: RefCell<HashMap<String, Option<PolicyRejection>>>,
}

/// Caches the resolvers of one resolution share: every resolver built
/// with a clone of one cache must use the same available packages (up to
/// runtime masks, which only remove packages) and the same params apart
/// from their autounmask USE overrides, argument cps, dependency keys,
/// complete-graph and backtrack settings. Answers for a package one of the
/// resolver's USE overrides changes stay in that resolver.
#[derive(Debug, Clone, Default)]
pub struct ResolverCache {
    /// `ResolveParams::package_use_policy` per package: the profile layers
    /// are scanned once per package instead of on every USE query.
    use_policies: Rc<RefCell<UsePolicies>>,
    /// Effective USE and policy rejections, which do not depend on the
    /// accepted keywords.
    packages: Rc<PackageCaches>,
    /// `Resolver::ebuild_visible`, which does.
    visibility: Rc<RefCell<HashMap<String, bool>>>,
}

impl ResolverCache {
    /// A cache sharing everything but visibility, for a resolver whose
    /// accepted keywords differ.
    fn with_own_visibility(&self) -> Self {
        Self {
            use_policies: Rc::clone(&self.use_policies),
            packages: Rc::clone(&self.packages),
            visibility: Rc::default(),
        }
    }
}

/// `arg.force_reinstall`: only the internal sets `_gen_reinstall_sets`
/// yields have it (`SetArg(..., force_reinstall=True, internal=True)`).
fn is_force_reinstall(argument: &ArgumentParent) -> bool {
    matches!(argument, ArgumentParent::Set(name) if name == AUTO_REPLACE_INSTALLED_SET)
}

/// The internal set `_gen_reinstall_sets` makes of
/// `slot_operator_replace_installed` (depgraph.py:5479-5480).
pub(crate) const AUTO_REPLACE_INSTALLED_SET: &str = "__auto_slot_operator_replace_installed__";

pub struct Resolver<'a> {
    available: &'a PackageDb,
    installed: &'a PackageDb,
    /// The whole installed db (`vartree.dbapi`), runtime-masked packages
    /// included. `installed` leaves out the packages `runtime_pkg_mask`
    /// masks, which `_select_pkg_highest_available_imp` skips
    /// (depgraph.py:7910); `_complete_graph` does not select through it:
    /// `vardb.match_pkgs(dep.atom)` (:8806) and `_select_pkg_from_graph`
    /// over the package tracker, which holds every installed package
    /// (:8538-8603), see masked ones too.
    vardb: &'a PackageDb,
    /// The whole repository db, runtime-masked ebuilds included: the
    /// FakeVartree's dynamic deps read `portdb.aux_get`
    /// (FakeVartree._apply_dynamic_deps), which runtime_pkg_mask never
    /// touches; it only skips a package at selection (depgraph.py:7910).
    portdb: &'a PackageDb,
    params: ResolveParams,
    /// The atoms of this pass's `@__auto_slot_operator_replace_installed__`
    /// SetArg (`_gen_reinstall_sets`, depgraph.py:5473-5498): the
    /// `slot_operator_replace_installed` backtrack parameter, sorted as
    /// `_resolve` takes them (`sorted(arg.pset.getAtoms(), key=str)`). The
    /// set is a `force_reinstall` argument.
    auto_replace_atoms: RefCell<Vec<Atom>>,
    /// Per-package answers shared with the other resolvers of the same
    /// resolution (see [`ResolverCache`]).
    cache: ResolverCache,
    /// The per-ebuild answers of the packages this resolver's autounmask
    /// USE overrides change, which the shared cache does not hold.
    overridden: PackageCaches,
    overridden_visibility: RefCell<HashMap<String, bool>>,
    /// `RepositoryPolicySet::effective_masks` per repository, atoms parsed.
    repository_masks: RefCell<HashMap<String, Option<Rc<PreparedMasks>>>>,
    /// The params' own package.mask/package.unmask, atoms parsed.
    params_masks: PreparedMasks,
    /// `matching_visible_for` per (atom, required IUSE): the available db
    /// and the params are fixed for a resolver, so the answer is too
    /// (Portage memoizes selection the same way in `_highest_pkg_cache`).
    visible_matches: RefCell<HashMap<AtomKey, Rc<[String]>>>,
    /// `matching_available_for` per (atom, required IUSE).
    available_matches_for: RefCell<HashMap<AtomKey, Rc<[String]>>>,
    /// `match_atom` of the available and installed dbs per atom.
    available_atom_matches: RefCell<HashMap<Atom, Rc<[String]>>>,
    installed_atom_matches: RefCell<HashMap<Atom, Rc<[String]>>>,
    /// `installed_dependency_metadata` per installed cpv.
    dynamic_metadata: RefCell<HashMap<String, Option<Rc<PackageMetadata>>>>,
    /// `installed_walk_deps` per installed cpv.
    walk_deps: RefCell<HashMap<String, Option<Rc<InstalledWalkDeps>>>>,
    /// `GraphBuilder::select_pkg_from_installed` per atom.
    installed_selections: RefCell<HashMap<Atom, Option<String>>>,
    /// `autounmask_level_needed` per available cpv.
    unmask_levels: RefCell<HashMap<String, AutounmaskLevel>>,
    /// `GraphBuilder::dependency_parts` per (cpv, whether it is the
    /// installed package, whether argument test deps are included, whether
    /// the USE before a LateUseChange reduces it).
    dependency_parts: RefCell<HashMap<(String, bool, bool, bool), Rc<DependencyPartsResult>>>,
    /// `equiv_ebuild_visible` per installed cpv.
    equiv_visible: RefCell<HashMap<String, bool>>,
    /// `installed_satisfies_for` per (atom, required IUSE).
    installed_satisfied: RefCell<HashMap<AtomKey, bool>>,
    /// `package_provided_by_cp`.
    provided_by_cp: std::cell::OnceCell<HashMap<(String, String), Vec<String>>>,
    /// The slot of every installed package (`installed_slot_keys`).
    installed_slot_keys: std::cell::OnceCell<BTreeSet<SlotKey>>,
    /// The autounmask pass's recorded keyword and package.mask candidates
    /// (`record_autounmask_candidates`), in the order they were recorded.
    autounmask_considered: RefCell<Vec<String>>,
}

struct PreparedCandidateResolution {
    available: PackageDb,
    params: ResolveParams,
    targets: Vec<String>,
    /// What decides, per package, the binary package `available` holds.
    selector: Option<Arc<BinarySelector>>,
}

impl PreparedCandidateResolution {
    /// The binary package instances the selection passed over so far.
    fn ignored_binaries(&self) -> Vec<IgnoredBinary> {
        self.selector
            .as_ref()
            .map(|selector| selector.ignored_binaries())
            .unwrap_or_default()
    }
}

/// A binary package instance the selection passed over
/// (`depgraph._dynamic_config.ignored_binaries`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IgnoredBinary {
    pub cpv: String,
    pub source: ResolvedPackageSource,
    pub repo: Option<String>,
    /// The instance's built USE (`pkg.use.enabled`).
    pub use_enabled: BTreeSet<String>,
    pub reason: IgnoredBinaryReason,
}

/// Why the selection passed over a binary package instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IgnoredBinaryReason {
    /// "respect_use": the `_reinstall_for_flags` flags.
    RespectUse(BTreeSet<String>),
    /// "changed_deps".
    ChangedDeps,
}

/// Default upper bound on backtracking retries.
const MAX_BACKTRACK: usize = 16;

pub(crate) type SlotKey = (String, String);

/// The `(cp, slot)` of a slot atom `cp:slot` (`pkg.slot_atom`).
fn slot_key_of_atom(slot_atom: &str) -> Option<SlotKey> {
    slot_atom
        .rsplit_once(':')
        .map(|(cp, slot)| (cp.to_string(), slot.to_string()))
}
/// An atom with the IUSE its USE deps require, as selections are keyed.
type AtomKey = (Atom, BTreeSet<String>);
/// The packages `resolve_or_choices` counts as already in the graph: the
/// selected packages other than the choices' owner, plus the argument
/// packages and the providers earlier choices of the owner committed to.
struct Committed<'s> {
    selected: &'s BTreeSet<String>,
    owner: &'s str,
    added: BTreeSet<String>,
    /// The --onlydeps argument nodes: dep_zapdeps reads the graph through
    /// the package tracker (`_graph_trees`' PackageTrackerDbapiWrapper),
    /// which `_add_pkg` keeps them out of (`if not pkg.onlydeps:`,
    /// depgraph.py:3675-3756).
    onlydeps_nodes: BTreeSet<String>,
}

impl Committed<'_> {
    fn contains(&self, cpv: &str) -> bool {
        !self.onlydeps_nodes.contains(cpv)
            && (self.added.contains(cpv) || (cpv != self.owner && self.selected.contains(cpv)))
    }
}

/// A package's plain dependency atoms, the branches of each of its
/// `|| ( ... )` groups and, for each group, the dependency string (kind) it
/// came from (`GraphBuilder::dependency_parts`).
/// A package's plain dependency atoms and, per dependency string, its
/// `|| ( )` groups.
type DependencyParts = (Vec<DependencyAtom>, Vec<StringDisjunctions>);

/// Which USE an ebuild is matched with: its own configured USE
/// (`atom.match(pkg)`, `pkg.use.enabled`), or that USE with the autounmask
/// USE changes recorded for it (`pkg.with_use(self._pkg_use_enabled(pkg))`,
/// depgraph.py:7697-7716). A built package always has its own USE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackageUse {
    Own,
    Enabled,
}

/// The `|| ( )` groups of one dependency string, as `dependency_parts`
/// collects them.
#[derive(Debug, Clone)]
struct StringDisjunctions {
    string: DepString,
    /// The index of the string's first group among all of the package's
    /// groups (the `ChoiceKey` index of `resolve_or_choices`).
    first_choice: usize,
    choices: Vec<Vec<Vec<DependencyAtom>>>,
}
type DependencyPartsResult = Result<DependencyParts, ResolveFailure>;
type ChoiceKey = (String, usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DependencyKind {
    Bdepend,
    Depend,
    Rdepend,
    Pdepend,
}

impl DependencyKind {
    fn from_key(key: &str) -> Option<Self> {
        match key {
            "BDEPEND" => Some(Self::Bdepend),
            "DEPEND" => Some(Self::Depend),
            "RDEPEND" => Some(Self::Rdepend),
            "PDEPEND" => Some(Self::Pdepend),
            _ => None,
        }
    }

    fn is_build(self) -> bool {
        matches!(self, Self::Bdepend | Self::Depend)
    }

    /// Position of the dependency string in `depgraph._add_pkg_deps`.
    fn portage_add_order(self) -> u8 {
        match self {
            Self::Rdepend => 0,
            Self::Pdepend => 1,
            Self::Depend => 2,
            Self::Bdepend => 3,
        }
    }
}

/// The dependency a package is selected for: `Dependency.parent` and the
/// atom as written (`atom.unevaluated_atom`), which `_add_pkg` records in
/// the selected package's `_parent_atoms`.
#[derive(Debug, Clone, Copy)]
struct DepParent<'p> {
    parent: &'p ConflictParent,
    unevaluated: &'p str,
    /// `Dependency.child`: the package `_minimize_children` chose.
    child: Option<&'p PackageInstance>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DependencyAtom {
    atom: Atom,
    /// The atom before its USE conditionals were bound to the parent's USE
    /// (Portage's `Atom.unevaluated_atom`).
    unevaluated: String,
    blocker: Option<bool>,
    kind: DependencyKind,
    required_iuse: BTreeSet<String>,
    /// The atom came from a `|| ( )` group or names a `virtual/` package:
    /// `depgraph._queue_disjunctive_deps` defers those to
    /// `_dep_disjunctive_stack`.
    disjunctive: bool,
    /// The package `_minimize_children` chose (`minimize_packages`).
    child: Option<PackageInstance>,
    /// The atom came from the `--with-test-deps` reduction of its string
    /// (the `use_reduce` call that adds the test flag to `uselist` and takes
    /// it as `subset`, depgraph.py:4334-4342), which `_add_pkg_deps` adds as a dependency
    /// string of its own, just before the plain string of the same key, with
    /// `self._priority(cross=..., runtime_post=True)` (depgraph.py:4344-4365).
    test: bool,
}

/// One dependency string `_add_pkg_deps` hands to `_add_pkg_dep_string`:
/// the key it was read from and whether it is that key's `--with-test-deps`
/// string (depgraph.py:4310-4418).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DepString {
    kind: DependencyKind,
    test: bool,
}

impl DepString {
    /// Position in `_add_pkg_deps`: the keys in RDEPEND, PDEPEND, DEPEND,
    /// BDEPEND order, and within a key the test string first (it is added
    /// before `dep_string` is reduced, depgraph.py:4328-4374).
    fn add_order(self) -> (u8, bool) {
        (self.kind.portage_add_order(), !self.test)
    }
}

impl DependencyAtom {
    fn string(&self) -> DepString {
        DepString {
            kind: self.kind,
            test: self.test,
        }
    }

    /// The kind whose `DepPriority` the atom's edge gets. A test string's
    /// priority is `runtime_post` only (depgraph.py:4349-4351, 4359-4361),
    /// neither buildtime nor optional, the priority a PDEPEND atom gets
    /// (depgraph.py:4281-4285).
    fn priority_kind(&self) -> DependencyKind {
        if self.test {
            DependencyKind::Pdepend
        } else {
            self.kind
        }
    }
}

/// The dep_zapdeps (portage/dep/dep_check.py) bins of an `|| ( )` choice
/// that has nothing selectable as it is, in the order its `for allow_masked
/// in (False, True)` loop returns them: the unsat_use bins, then an
/// all_available choice in `other` (pass one returns it before any
/// unavailable choice), then the unavailable bins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ChoiceBin {
    UnsatUseInGraph,
    UnsatUseInstalled,
    UnsatUseNonInstalled,
    OtherAvailable,
    OtherInstalled,
    OtherInstalledSome,
    OtherInstalledAnySlot,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct DependencyPriority {
    kind: DependencyKind,
    satisfied: bool,
    slot_operator: bool,
}

/// A node of the digraph `_serialize_tasks` orders. Portage's digraph keys
/// its nodes by Package, whose `_hash_key` is (type_name, root, cpv,
/// operation, repo) (Package.py:276-325), so the installed package and the
/// ebuild of one cpv are two nodes. A resolution here has one root, and its
/// available db holds one package per cpv (an ebuild of one repository, or a
/// binary package), so the cpv and whether the package is the installed one
/// fix the rest of the key: an installed package is a `nomerge` node, an
/// available one a `merge` node (an `--onlydeps` argument's `nomerge`
/// instance is `GraphBuilder::onlydeps_node`).
type GraphNode = PackageInstance;

/// owner node -> dependency node -> every relationship between the pair.
type DependencyEdges = BTreeMap<GraphNode, BTreeMap<GraphNode, BTreeSet<DependencyPriority>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProviderConstraint {
    Package {
        atom: Atom,
        required_iuse: BTreeSet<String>,
    },
    Soname(SonameAtom),
}

/// The `|| ( ... )` groups and `virtual/` atoms of one of a package's
/// dependency strings, queued by `_queue_disjunctive_deps`
/// (`_queue_disjunction` appends one `(pkg, dep_root, dep_priority,
/// dep_struct)` entry per string).
struct PendingDisjunction {
    owner: String,
    /// The owner is the installed (nomerge) package.
    installed: bool,
    choices: Vec<Vec<Vec<DependencyAtom>>>,
    /// The index of the first of `choices` among all of the owner's groups.
    first_choice: usize,
    /// The plain `virtual/` atoms: `_queue_disjunctive_deps` queues each
    /// (`if x.cp.startswith("virtual/"): self._queue_disjunction(...)`)
    /// instead of yielding it with the package's other atoms.
    virtual_atoms: Vec<DependencyAtom>,
    is_target: bool,
    depth: usize,
    path: Vec<(String, Atom, String)>,
    target: Option<Atom>,
}

#[derive(Debug, Clone)]
struct ChoicePoint {
    key: ChoiceKey,
    selected: usize,
    viable: BTreeSet<usize>,
}

#[derive(Debug, Clone)]
struct VersionChoice {
    atom: Atom,
    required_iuse: BTreeSet<String>,
    slot_key: SlotKey,
    selected: String,
    is_target: bool,
    /// Selected for a dependency with Portage's optional priority (a built
    /// package's build-time dependency, `optional=(pkg.built or ...)`,
    /// depgraph.py:4286-4305). Masking it leaves that dependency with
    /// nothing to select, and `_add_dep` drops it (:3410-3413).
    optional: bool,
}

/// One slot conflict after `_solve_non_slot_operator_slot_conflicts`: the
/// packages of the conflict it keeps (`forced`); it removes the others
/// (`self._remove_pkg(pkg)`, depgraph.py:2074-2080).
#[derive(Debug, Clone)]
struct SolvedSlotConflict {
    conflict: crate::slot_conflict::SlotConflict,
    kept: Vec<PackageInstance>,
}

/// A node of `_solve_non_slot_operator_slot_conflicts`' `conflict_graph`
/// below `non_conflict_node`: a conflict (or indirect conflict) package, or
/// the `or_tuple` of the conflict packages one parent atom matches.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConflictGraphNode {
    Package(PackageInstance),
    OrTuple(Vec<PackageInstance>),
}

#[derive(Debug, Clone, Default)]
struct SearchTrace {
    /// `GraphBuilder::record_use_change_chains`: the dep chains
    /// `_display_autounmask` prints for this pass's USE changes.
    use_change_chains: BTreeMap<String, MissingChain>,
    choices: Vec<ChoicePoint>,
    versions: Vec<VersionChoice>,
    forced_rebuild_missing: bool,
    /// The new child (slot key and cpv) whose sub-slot an installed parent's
    /// built slot-operator dependency cannot follow because the parent has
    /// no selectable rebuild: in Portage that parent keeps the installed
    /// child in the graph, a slot conflict with the new one.
    slot_operator_conflict: Option<(SlotKey, String)>,
    /// The `slot_operator_replace_installed` atoms `_complete_graph`'s
    /// `_slot_operator_update_probe` branch recorded in this pass
    /// (`_slot_operator_update_backtrack`, depgraph.py:2448-2464), and
    /// `_slot_conflict_backtrack_abi`'s.
    replace_atoms: Vec<String>,
    /// The binary package instances `_slot_operator_update_backtrack` masked
    /// ("slot_operator_mask_built", depgraph.py:2438-2446).
    mask_built: Vec<(String, ResolvedPackageSource)>,
    /// The part of `replace_atoms` `_slot_operator_unsatisfied_backtrack`
    /// recorded while the graph was built (`_add_dep`), which a pass that
    /// then fails still carries into the next run.
    unsatisfied_replace_atoms: Vec<String>,
    /// The conflict packages `_slot_conflict_backtrack_abi` found an update
    /// for (`config["slot_conflict_abi"]`).
    abi_handled: Vec<PackageInstance>,
    /// The pass ended on a slot conflict with an installed package
    /// `_complete_graph`'s `_unsatisfied_deps` pass added
    /// (`_add_pkg(pkg, dep)`, depgraph.py:8833-8835): "possibly solvable
    /// via backtracking", i.e. by `_feedback_slot_conflict`'s masks.
    complete_graph_conflict: bool,
    forced_soname_rebuild_missing: bool,
    forced_rebuild_required_use: bool,
    /// The selected package whose dependency failed first (innermost).
    missing_parent: Option<FailedParent>,
    /// The dependency path to the unsatisfied atom of `use_chain_failure`.
    use_chain: MissingChain,
    use_chain_failure: Option<ResolveFailure>,
    /// Every selected package the failure propagated through, innermost first.
    missing_chain: Vec<String>,
    /// The failure passed through a package this trace does not record (an
    /// installed package's dependencies), so `missing_chain` is incomplete.
    missing_chain_broken: bool,
    /// The packages of `missing_chain` traversed as installed (nomerge)
    /// packages, which `_show_unsatisfied_dep` names `[installed]`.
    missing_chain_installed: Vec<String>,
    /// The argument whose expansion failed.
    missing_argument: Option<String>,
    /// The unevaluated form of the dependency atom that failed.
    missing_atom: Option<String>,
    /// For a pass that failed on unsolvable blockers: the merge list Portage
    /// still serializes (the merges, then every unsolvable blocker).
    blocked_serialization: Option<BlockedSerialization>,
    /// Every package this pass selected, in selection order (the packages
    /// Portage's depgraph had already added when it gave up).
    selected: Vec<String>,
    /// The packages this pass added to Portage's graph: expanded ones
    /// (expand_cpv), the argument packages `_resolve` adds before any is
    /// popped, and the siblings `_add_dep` adds from a string with no missing
    /// atom before their own dependencies are walked
    /// (ProbedSelection::in_graph). `selected` also holds the siblings the
    /// failing string's `_select_package` picked ahead of its missing atom,
    /// which are never added; `_have_autounmask_changes` counts only changes
    /// of packages in `digraph.nodes`, so only these feed the keyword /
    /// package.mask term of the need_config_change gate.
    in_graph: BTreeSet<String>,
    /// The packages this pass selected for a dependency atom whose USE deps
    /// hold only with an autounmask USE change, each with the flags changed:
    /// the changes this run put in `_needed_use_config_changes`
    /// (`_have_autounmask_changes`).
    use_changes_recorded: UseChanges,
    /// The USE changes of the packages selected for the sibling atoms ahead
    /// of a missing atom in the same dependency string
    /// (unselectable_first). They are in `_needed_use_config_changes` and
    /// carried on like the others, but they do not end backtracking: legacy
    /// emerge backtracks past such a run (`backtrack: 1/20`, the older
    /// parent is resolved), so they stay out of the need_config_change gate.
    sibling_use_changes: UseChanges,
    /// The packages `_add_pkg` put in the package tracker and their
    /// `_parent_atoms` (see `GraphBuilder::track_package`).
    tracker: crate::slot_conflict::PackageTracker,
    /// The tracker's slot conflicts when the pass ended, with what the
    /// slot conflict report reads of them (`GraphBuilder::take_trace`).
    conflict_graph: Option<crate::slot_conflict::ConflictGraph>,
    /// What `_solve_non_slot_operator_slot_conflicts` keeps of each slot
    /// conflict the pass ended with
    /// ([`GraphBuilder::solve_non_slot_operator_slot_conflicts`]).
    conflict_solution: Vec<SolvedSlotConflict>,
    /// The pass failed in `_serialize_tasks`, after `_process_slot_conflicts`
    /// recorded its backtrack info (`altlist` runs `_resolve_conflicts`
    /// first, depgraph.py:9352-9361).
    conflicts_processed: bool,
    /// What a pass that ended on a slot conflict serialized: `_resolve`
    /// serializes the graph (`altlist`) before it fails on the conflict,
    /// and `_show_slot_collision_notice` shows that list.
    conflict_serialization: Option<ConflictSerialization>,
    /// The ebuilds whose dependencies `_add_pkg_deps` added in this pass
    /// (see [`LateUseChange::deps_added`]).
    deps_added: BTreeSet<String>,
    /// When `_serialize_tasks` found no node to select: the
    /// `backtrack_infos["config"]["circular_dependency"]` it records
    /// (depgraph.py:10296-10317, see [`circular_dependency_feedback`]).
    circular_dependency: Option<CircularDependency>,
}

impl SearchTrace {
    /// The packages `_solve_non_slot_operator_slot_conflicts` removed: those
    /// of each conflict it did not keep.
    fn removed_by_conflict_solution(&self) -> Vec<PackageInstance> {
        self.conflict_solution
            .iter()
            .flat_map(|solved| {
                solved
                    .conflict
                    .packages
                    .iter()
                    .filter(|package| !solved.kept.contains(package))
                    .cloned()
            })
            .collect()
    }

    /// Records that this pass selected `cpv`, and that it added it to the
    /// graph when `added_to_graph` (see `in_graph`).
    fn record_selection(&mut self, cpv: &str, added_to_graph: bool) {
        if !self.selected.iter().any(|selected| selected == cpv) {
            self.selected.push(cpv.to_string());
        }
        if added_to_graph {
            self.in_graph.insert(cpv.to_string());
        }
    }

    /// Every USE change this pass recorded (`_needed_use_config_changes`).
    fn all_use_changes(&self) -> UseChanges {
        let mut all = self.use_changes_recorded.clone();
        merge_use_changes(&mut all, &self.sibling_use_changes);
        all
    }

    /// The recorded dependency path when it belongs to `failure`.
    fn chain_for(&self, failure: &ResolveFailure) -> MissingChain {
        if self.use_chain_failure.as_ref() == Some(failure) {
            self.use_chain.clone()
        } else {
            MissingChain::default()
        }
    }

    fn chain_entry(&mut self, failure: &ResolveFailure) -> &mut MissingChain {
        if self.use_chain_failure.as_ref() != Some(failure) {
            self.use_chain = MissingChain::default();
            self.use_chain_failure = Some(failure.clone());
        }
        &mut self.use_chain
    }
}

struct InstalledConstraint {
    atom: Atom,
    stale_owner: Option<String>,
}

/// Internal node state during graph construction.
struct GraphBuilder<'a> {
    resolver: &'a Resolver<'a>,
    /// The last complete-mode walk (`_complete_graph`), when one ran.
    complete_walk: Option<CompleteWalk>,
    /// The installed packages `_complete_graph`'s pass over
    /// `_unsatisfied_deps` added to the graph (`_add_pkg`), in that order.
    complete_added: Vec<String>,
    /// The argument atoms of this resolution: Portage adds their matches to
    /// the graph as root nodes, so the installed packages they reach stay
    /// in the final graph like those of the required sets.
    argument_atoms: Vec<Atom>,
    /// The packages the argument atoms select under this pass's pins, which
    /// depgraph._resolve adds to the graph before _create_graph expands any
    /// dependency; computed once per pass, on the first || ( ) group.
    argument_packages: Option<Rc<[String]>>,
    /// owner -> dependency -> every relationship between the pair, each
    /// recorded against the node the dependency selected.
    edges: DependencyEdges,
    /// cpvs selected for merge (available packages chosen).
    selected: BTreeSet<String>,
    /// The packages the arguments selected, in argument order: Portage adds
    /// them to its digraph before it processes any dependency.
    roots: Vec<GraphNode>,
    /// owner -> every dependency edge recorded from it, in the order the
    /// dependencies were met (with the dependency kind), to the node the
    /// dependency selected.
    children: BTreeMap<GraphNode, Vec<(DependencyKind, GraphNode)>>,
    /// The (owner, kind, child) entries of `children` that came from a
    /// disjunctive atom (see `DependencyAtom::disjunctive`).
    disjunctive_children: BTreeSet<(GraphNode, DependencyKind, GraphNode)>,
    /// The (owner, kind, child) edges a plain atom recorded (see
    /// `record_child_kind`).
    plain_children: BTreeSet<(GraphNode, DependencyKind, GraphNode)>,
    /// Shallowest depth at which each selected package's deps were expanded.
    expanded_selected: BTreeMap<String, usize>,
    /// Blockers collected as (blocker atom, owning cpv, whether the owner is
    /// the installed package rather than the one selected for merge).
    blockers: Vec<(Atom, String, bool)>,
    /// The (blocker atom, owning cpv) pairs `_add_dep` dropped because the
    /// owner was a slot collision node (`dep.parent in conflict.pkgs[1:]`,
    /// depgraph.py:3367-3378); see [`Self::readd_slot_conflict_parent_blockers`].
    slot_conflict_parent_blockers: Vec<(Atom, String)>,
    /// Backtracking pins: cp+slot -> the single cpv allowed in that slot.
    pins: BTreeMap<SlotKey, String>,
    /// OR branches and package versions already rejected by earlier passes.
    rejected_choices: BTreeMap<ChoiceKey, BTreeSet<usize>>,
    rejected_versions: BTreeMap<SlotKey, BTreeSet<String>>,
    /// `select_available_search_for` under this pass's pins and rejected
    /// versions, which stay fixed for the pass (Portage's
    /// `_highest_pkg_cache`).
    selections: RefCell<HashMap<AtomKey, Option<String>>>,
    /// `final_graph_needs` per installed cpv, with the selection size.
    graph_needs: RefCell<HashMap<String, (usize, bool)>>,
    /// `final_package_db` with the selection size it was built for.
    final_db: RefCell<Option<(usize, Rc<PackageDb>)>>,
    /// `final_db_matches`: the final db they were matched in, and the
    /// matches per atom.
    final_matches: RefCell<Option<(Rc<PackageDb>, HashMap<Atom, Rc<[String]>>)>>,
    /// `wants_reinstall` under the same pins and rejected versions, per
    /// (atom, whether it is an argument, depth): `_want_update_pkg` depends
    /// on the last two.
    reinstalls: RefCell<HashMap<(AtomKey, bool, usize), bool>>,
    /// Package and SONAME constraints grouped by the selected provider slot.
    constraints_by_slot: BTreeMap<SlotKey, Vec<ProviderConstraint>>,
    /// Deferred SONAME requirements, resolved after package atoms so provider
    /// checks see the whole selected package plan.
    soname_requirements: Vec<(String, SonameAtom)>,
    /// Installed-satisfied atoms that must remain true after selected packages
    /// replace their installed cp+slot.
    installed_constraints: Vec<InstalledConstraint>,
    /// Shallowest depth at which each installed package has been traversed.
    expanded_installed: BTreeMap<String, usize>,
    /// Initial selected packages that can invalidate installed build-time
    /// consumers. Rebuilds added by this pass do not recursively become roots.
    rebuild_triggers: Option<BTreeSet<String>>,
    /// Portage `_queue_disjunctive_deps`: the `|| ( ... )` groups of each
    /// expanded package wait here until the plain dependencies are in the
    /// graph; `_create_graph` pops them (last in, first out) only once its
    /// `_dep_stack` is empty.
    disjunctions: Vec<PendingDisjunction>,
    /// The (parent, dependency atom, unevaluated atom) frames of the
    /// expansion in progress, so a deferred group's failure still names its
    /// whole dependency chain.
    expansion_path: Vec<(String, Atom, String)>,
    /// The argument atom being expanded, if any.
    current_target: Option<Atom>,
    /// The slot atoms `_greedy_slots` added for --update arguments: select_files
    /// wraps each in its own AtomArg, so `_is_argument` matches them too.
    greedy_argument_atoms: Vec<(Atom, ArgumentParent)>,
    /// Portage's `_dep_stack` while one package's dependencies (or the
    /// arguments) are being selected: the packages that selection newly adds
    /// to the graph wait here, and their own dependencies are added only
    /// after every sibling has been selected, last pushed first (see
    /// `expand_dependency_atoms`). None outside such a selection.
    deferred: Option<Vec<DeferredExpansion>>,
    /// Set when the pass ended on `installed_slot_conflict`: the merge list
    /// `_resolve` serializes then holds both packages of the slot, so the
    /// installed constraints are not checked.
    skip_installed_constraints: bool,
    /// `_dynamic_config._circular_dependency` (depgraph.py:705), which
    /// `_select_atoms_highest_available` hands to dep_check as
    /// `mytrees["circular_dependency"]` (:6085-6087).
    circular_dependency: CircularDependency,
    /// The trees dep_zapdeps reads: `self._select_atoms` is
    /// `_select_atoms_highest_available` (`_filtered_trees`) until
    /// `_complete_graph` switches it to `_select_atoms_from_graph`
    /// (`_graph_trees`, depgraph.py:8704-8705).
    choice_trees: ChoiceTrees,
    trace: SearchTrace,
}

/// The trees one dep_zapdeps call reads (`trees[myroot]`, dep_check.py:
/// 404-420).
#[derive(Clone, Default)]
enum ChoiceTrees {
    /// `_filtered_trees` (depgraph.py:773-802): porttree is the
    /// `_dep_check_composite_db`, vartree the FakeVartree.
    #[default]
    Filtered,
    /// `_graph_trees` (depgraph.py:751-771), which `_select_atoms_from_graph`
    /// passes (:6009-6016): porttree, vartree and graph_db are all the
    /// package tracker's `PackageTrackerDbapiWrapper`: the final db for an
    /// atom's matches, [`GraphBuilder::graph_db_slot_packages`] for a slot's.
    Graph { final_db: Rc<PackageDb> },
}

/// The installed (nomerge) packages of a resolved pass's graph: those of
/// the main graph, and those `_complete_graph` adds when complete mode runs.
struct GraphInstalled {
    main: Vec<String>,
    complete: Vec<String>,
}

/// An installed package's dependencies as `GraphBuilder::continue_complete_walk`
/// walks them (see `Resolver::installed_walk_deps`).
struct InstalledWalkDeps {
    /// The kind and reduced tree of each dependency key, in `_add_pkg_deps`
    /// order.
    deps: Vec<(DependencyKind, Vec<Dep>)>,
    /// The built USE the trees were reduced with.
    parent_use: BTreeSet<String>,
    /// Each token's atom; `None` when it is no atom.
    atoms: RefCell<HashMap<String, Option<Rc<WalkAtom>>>>,
}

/// One dependency token of an installed package, as the complete-mode walk
/// reads it.
struct WalkAtom {
    /// The atom with its conditional USE deps evaluated against the
    /// package's built USE.
    evaluated: Atom,
    /// The atom as written.
    written: Atom,
    /// `mypriority.satisfied`: the installed db has a match for it.
    satisfied: std::cell::OnceCell<bool>,
}

impl InstalledWalkDeps {
    /// dep_check's use_reduce(..., uselist=myuse, token_class=Atom)
    /// evaluates each atom's conditional USE deps with the parent's USE
    /// (`_pkg_use_enabled(pkg)`, depgraph.py:4508-4515).
    fn atom(&self, token: &str) -> Option<Rc<WalkAtom>> {
        if let Some(atom) = self.atoms.borrow().get(token) {
            return atom.clone();
        }
        let atom = Atom::parse_with_options(token, DEPENDENCY_ATOM_OPTIONS)
            .ok()
            .and_then(|written| {
                let evaluated = evaluate_use_conditionals(&written, &self.parent_use)?;
                Some(Rc::new(WalkAtom {
                    evaluated,
                    written,
                    satisfied: std::cell::OnceCell::new(),
                }))
            });
        self.atoms
            .borrow_mut()
            .insert(token.to_string(), atom.clone());
        atom
    }
}

/// What `GraphBuilder::complete_mode_walk` finds `_complete_graph` adding.
#[derive(Default)]
struct CompleteWalk {
    /// The installed packages it adds to the digraph, in insertion order.
    nodes: Vec<String>,
    /// Each (installed parent, child node, kind, satisfied) dependency edge
    /// it records from a traversed installed package.
    edges: Vec<(String, GraphNode, DependencyKind, bool)>,
    /// The installed packages the walk has reached.
    seen: BTreeSet<String>,
    /// The dependencies `_select_pkg_from_graph` found nothing for, in the
    /// order `_add_dep` appended them to `_unsatisfied_deps`
    /// (`allow_unsatisfied=True`): the installed parent, the atom with its
    /// USE conditionals bound, and the atom as written.
    unsatisfied: Vec<(String, Atom, String)>,
    /// The (parent, atom) pairs `_add_pkg` adds to `_parent_atoms` of each
    /// package a required-set atom or a traversed installed package's
    /// dependency selects (`_add_dep` -> `_add_pkg`, depgraph.py:3784-3793:
    /// `self._add_parent_atom(pkg, (dep.parent, dep.atom))`, also when an
    /// existing node is reused), merges included.
    parent_atoms: Vec<(PackageInstance, crate::slot_conflict::ParentAtom)>,
}

/// The graph `_serialize_tasks` orders (`GraphBuilder::ordering_graph`).
struct OrderingGraph {
    /// The installed (nomerge) package nodes.
    nomerge: BTreeSet<String>,
    edges: DependencyEdges,
    /// The nomerge nodes complete mode added, in the order they joined the
    /// digraph (after every node of the main graph).
    complete: Vec<String>,
    /// The `_parent_atoms` pairs complete mode adds (`CompleteWalk`).
    complete_parent_atoms: Vec<(PackageInstance, crate::slot_conflict::ParentAtom)>,
}

/// `_add_pkg_deps`' dependency order (depgraph.py:4268-4306): RDEPEND,
/// PDEPEND, DEPEND, BDEPEND.
fn dependency_kind_rank(kind: DependencyKind) -> u8 {
    match kind {
        DependencyKind::Rdepend => 0,
        DependencyKind::Pdepend => 1,
        DependencyKind::Depend => 2,
        DependencyKind::Bdepend => 3,
    }
}

/// `GraphBuilder::dep_stack_walk`'s replay of `_create_graph`.
struct DepStackWalk {
    /// The order the digraph first meets each node.
    order: BTreeMap<GraphNode, usize>,
    /// The order `_create_graph` pops each node off `_dep_stack`.
    popped: BTreeMap<GraphNode, usize>,
    /// Every (parent, child) dependency edge, in the order `_add_pkg` adds
    /// it to the digraph.
    edges: Vec<(GraphNode, GraphNode)>,
}

/// The package nodes of a resolved pass's digraph as `depgraph._tree_display`
/// reads them (`GraphBuilder::display_graph`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DisplayGraph {
    /// Each package node's package parents, in `parent_nodes` order.
    pub parents: BTreeMap<String, Vec<String>>,
    /// Each package node's package children, in `child_nodes` order (the
    /// order the edges joined the digraph).
    pub children: BTreeMap<String, Vec<String>>,
    /// The package nodes in the order they joined the digraph.
    pub nodes: Vec<String>,
    /// The nodes that are installed (nomerge) packages.
    pub installed: BTreeSet<String>,
    /// `_dynamic_config._set_nodes`: the packages the arguments selected.
    pub set_nodes: BTreeSet<String>,
    /// (blocker, uninstalled package, upgrade) for each uninstall task
    /// whose package a merge replaces: `_tree_display` adds
    /// `mygraph.add(uninstall, blocker)` (output_helpers.py:381-384) and
    /// `mygraph.add(upgrade_node, blocker)` (:389-398) for them.
    pub upgrade_blockers: Vec<(String, String, String)>,
}

/// A package whose dependencies wait on Portage's `_dep_stack`: `_add_pkg`
/// pushes a package it newly adds to the graph, and `_create_graph` pops it
/// (last in, first out) and calls `_add_pkg_deps` on it.
enum DeferredExpansion {
    /// A package selected for the graph (an ebuild or binary).
    Package {
        cpv: String,
        is_target: bool,
        depth: usize,
    },
    /// An installed package kept for a dependency, traversed under --deep.
    Installed { installed_cpv: String, depth: usize },
}

/// What a resolved pass recorded besides its plan.
#[derive(Debug, Default)]
struct ResolvedFacts {
    /// `SearchTrace::use_change_chains`.
    use_change_chains: BTreeMap<String, MissingChain>,
    /// The `slot_operator_replace_installed` atoms the run recorded
    /// (`SearchTrace::replace_atoms`): a restart.
    replace_atoms: Vec<String>,
    /// The binary package instances the run masked
    /// (`SearchTrace::mask_built`): a restart.
    mask_built: Vec<(String, ResolvedPackageSource)>,
    /// `_compute_abi_rebuild_info`'s `_forced_rebuilds`.
    forced_rebuilds: Vec<ForcedRebuild>,
    /// The merges a `force_reinstall` argument matches.
    force_reinstall: BTreeSet<String>,
    /// `_buildpkgonly_deps_unsatisfied` (depgraph.py:5731-5746).
    buildpkgonly_deps_unsatisfied: bool,
}

/// One child of `depgraph._forced_rebuilds` (depgraph.py:931-1144): a
/// package scheduled for merge and the merges it forces to be rebuilt, in
/// the order `_show_abi_rebuild_info` prints them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForcedRebuild {
    pub child: String,
    pub parents: Vec<String>,
}

/// The result of one resolution pass: either a finished merge list or a slot
/// conflict that backtracking may be able to resolve by pinning a version.
enum PassResult {
    /// The plan, the installed (nomerge) packages of the final graph
    /// (`GraphBuilder::graph_installed_packages`), the graph --tree
    /// displays (`GraphBuilder::display_graph`), and what else the run
    /// recorded ([`ResolvedFacts`]).
    Resolved(
        Vec<ResolverPlanItem>,
        GraphInstalled,
        DisplayGraph,
        ResolvedFacts,
    ),
    /// A cp+slot had conflicting selections and needs a narrower pin.
    Conflict {
        slot_key: SlotKey,
        constraints: Vec<ProviderConstraint>,
        /// The package instances in the slot (`first_conflicting_slot`);
        /// empty for a broken SONAME constraint.
        instances: Vec<PackageInstance>,
        /// The installed packages of the conflicting graph
        /// (`GraphBuilder::conflict_graph_installed`).
        graph_installed: Vec<String>,
        trace: SearchTrace,
    },
    Failed {
        failure: ResolveFailure,
        trace: SearchTrace,
    },
}

impl<'a> Resolver<'a> {
    pub fn new(available: &'a PackageDb, installed: &'a PackageDb, params: ResolveParams) -> Self {
        Self::with_cache(available, installed, params, ResolverCache::default())
    }

    /// [`Self::new`] sharing `cache` with the other resolvers of the same
    /// resolution (see [`ResolverCache`] for what they must have in common).
    pub fn with_cache(
        available: &'a PackageDb,
        installed: &'a PackageDb,
        params: ResolveParams,
        cache: ResolverCache,
    ) -> Self {
        Self {
            available,
            installed,
            vardb: installed,
            portdb: available,
            auto_replace_atoms: RefCell::default(),
            params_masks: PreparedMasks::new(&params.masks, &params.unmasks),
            params,
            cache,
            overridden: PackageCaches::default(),
            overridden_visibility: RefCell::default(),
            repository_masks: RefCell::new(HashMap::new()),
            visible_matches: RefCell::new(HashMap::new()),
            available_matches_for: RefCell::default(),
            available_atom_matches: RefCell::default(),
            installed_atom_matches: RefCell::default(),
            dynamic_metadata: RefCell::default(),
            walk_deps: RefCell::default(),
            installed_selections: RefCell::default(),
            unmask_levels: RefCell::default(),
            dependency_parts: RefCell::default(),
            equiv_visible: RefCell::default(),
            installed_satisfied: RefCell::default(),
            provided_by_cp: std::cell::OnceCell::new(),
            installed_slot_keys: std::cell::OnceCell::new(),
            autounmask_considered: RefCell::default(),
        }
    }

    /// This resolver with `vardb` as the whole installed db, of which
    /// `installed` is the part runtime_pkg_mask leaves selectable.
    #[must_use]
    pub fn with_vardb(mut self, vardb: &'a PackageDb) -> Self {
        self.vardb = vardb;
        self
    }

    /// This resolver with `portdb` as the whole repository db, of which
    /// `available` is the part runtime_pkg_mask leaves selectable.
    #[must_use]
    pub fn with_portdb(mut self, portdb: &'a PackageDb) -> Self {
        self.portdb = portdb;
        self
    }

    /// `self.available.match_atom(atom)`, once per atom.
    fn available_matches(&self, atom: &Atom) -> Rc<[String]> {
        cached_matches(&self.available_atom_matches, self.available, atom)
    }

    /// `self.installed.match_atom(atom)`, once per atom.
    fn installed_matches(&self, atom: &Atom) -> Rc<[String]> {
        cached_matches(&self.installed_atom_matches, self.installed, atom)
    }

    /// The (cp, SLOT) of every installed package.
    fn installed_slot_keys(&self) -> &BTreeSet<SlotKey> {
        self.installed_slot_keys.get_or_init(|| {
            self.installed
                .cpv_all()
                .iter()
                .map(|cpv| package_slot_key(self.installed, cpv))
                .collect()
        })
    }

    /// `ResolveParams::effective_use    /// `ResolveParams::effective_use_for`, with the package's USE policy
    /// computed once per resolver, and the whole answer once per package of
    /// the available or installed db (the resolution's params and the
    /// packages' metadata are fixed).
    fn effective_use_for(&self, cpv: &str, metadata: &PackageMetadata) -> Rc<BTreeSet<String>> {
        let stored_in = |db: &PackageDb| {
            db.metadata(cpv)
                .is_some_and(|stored| std::ptr::eq(stored, metadata))
        };
        let caches = self.package_caches(cpv);
        let uses = if stored_in(self.available) {
            &caches.uses
        } else if stored_in(self.installed) {
            &caches.installed_uses
        } else {
            return Rc::new(self.effective_use_with_overrides(
                cpv,
                metadata,
                self.params.use_overrides.get(cpv),
            ));
        };
        if let Some(cached) = uses.borrow().get(cpv) {
            return Rc::clone(cached);
        }
        let flags = Rc::new(self.effective_use_with_overrides(
            cpv,
            metadata,
            self.params.use_overrides.get(cpv),
        ));
        uses.borrow_mut().insert(cpv.to_string(), Rc::clone(&flags));
        flags
    }

    /// Where the per-ebuild answers for `cpv` are kept: the shared cache,
    /// unless one of this resolver's USE overrides changes the package.
    fn package_caches(&self, cpv: &str) -> &PackageCaches {
        if self.params.use_overrides.contains_key(cpv) {
            &self.overridden
        } else {
            &self.cache.packages
        }
    }

    /// `effective_use_for` with `overrides` in place of the params'
    /// autounmask USE changes for `cpv`.
    fn effective_use_with_overrides(
        &self,
        cpv: &str,
        metadata: &PackageMetadata,
        overrides: Option<&BTreeMap<String, bool>>,
    ) -> BTreeSet<String> {
        self.params.effective_use_with_policy(
            metadata,
            &self.package_use_policy(cpv, metadata),
            overrides,
        )
    }

    /// `ResolveParams::forced_flags_for`, from the cached USE policy.
    fn forced_flags_for(&self, cpv: &str, metadata: &PackageMetadata) -> BTreeSet<String> {
        self.package_use_policy(cpv, metadata).forced_flags()
    }

    fn package_use_policy(&self, cpv: &str, metadata: &PackageMetadata) -> Rc<PackageUsePolicy> {
        let key = UsePolicyKey::new(cpv, metadata);
        if let Some(policy) = self.cache.use_policies.borrow().by_package.get(&key) {
            return Rc::clone(policy);
        }
        let policy = self.params.package_use_policy(&key.cpv, &key.view());
        let mut policies = self.cache.use_policies.borrow_mut();
        let policy = Rc::new(PackageUsePolicy {
            force: policies.intern(policy.force),
            masked: policies.intern(policy.masked),
            flag_tokens: policy.flag_tokens,
            user_flag_tokens: policy.user_flag_tokens,
        });
        policies.by_package.insert(key, Rc::clone(&policy));
        policy
    }

    /// Resolves while retaining source/binary identity and BUILD_ID metadata.
    /// The ordinary [`Self::resolve`] method projects this result back to CPVs.
    pub fn resolve_candidates(&self, targets: &[&str]) -> CandidateResolveOutcome {
        CandidateResolveOutcome::from_plan(self.resolve_plan(targets))
    }

    /// The available packages with the binary packages selection takes in
    /// place of their ebuilds, as [`Self::resolve_plan`] resolves them: the
    /// package metadata the merge list display and reports read.
    pub fn binary_available(&self, targets: &[&str]) -> PackageDb {
        if self.needs_candidate_preparation() {
            self.prepare_candidate_resolution(targets).available
        } else {
            self.available.clone()
        }
    }

    fn needs_candidate_preparation(&self) -> bool {
        self.params.binary.mode != BinarySelectionMode::Disabled
            || self.params.binary.buildpkg_proactive
            || !self.params.binary.candidates.is_empty()
    }

    fn prepare_candidate_resolution(&self, targets: &[&str]) -> PreparedCandidateResolution {
        let params = self.params.clone();

        let profile_pins = binary_profile_pins(targets, &params.binary.candidates);
        let targets = targets
            .iter()
            .map(|target| {
                profile_pins
                    .iter()
                    .find_map(|(rendered, (cpv, _))| {
                        (*target == rendered).then(|| format!("={cpv}"))
                    })
                    .unwrap_or_else(|| (*target).to_string())
            })
            .collect();

        let mut available = if params.binary.mode == BinarySelectionMode::Only {
            PackageDb::new()
        } else {
            self.available.clone()
        };
        let selector = (params.binary.mode != BinarySelectionMode::Disabled).then(|| {
            let pins = profile_pins.into_values().collect();
            let selector = Arc::new(BinarySelector::new(self, &params, pins));
            selector.insert_into(&mut available);
            selector
        });

        PreparedCandidateResolution {
            available,
            params,
            targets,
            selector,
        }
    }

    /// Whether available `cpv` matches `atom` with `use_enabled`, its USE
    /// deps judged by Package._iuse.is_valid_flag: an ebuild's implicit IUSE
    /// (valid_iuse_flags) counts as IUSE. A built package keeps its own IUSE.
    fn matches_with_use(&self, cpv: &str, atom: &Atom, use_enabled: &BTreeSet<String>) -> bool {
        let implicit = self
            .available
            .metadata(cpv)
            .filter(|metadata| !metadata.is_binary())
            .map(|metadata| self.params.valid_iuse_flags(metadata))
            .unwrap_or_default();
        self.available
            .matches_atom_with_use_and_iuse(cpv, atom, use_enabled, implicit)
    }

    /// The visible available packages matching `atom`, lowest version first.
    pub fn visible_matches(&self, atom: &Atom) -> Vec<String> {
        self.matching_visible(atom)
    }

    /// The installed packages matching `atom` that `Package.visible` accepts
    /// (see `installed_visible`).
    pub fn installed_visible_matches(&self, atom: &Atom) -> Vec<String> {
        self.installed
            .match_atom(atom)
            .into_iter()
            .filter(|cpv| {
                self.installed
                    .metadata(cpv)
                    .is_some_and(|metadata| self.installed_visible(cpv, metadata))
            })
            .collect()
    }

    /// Portage's `_select_pkg_highest_available_imp` autounmask path with
    /// `allow_use_changes` (`_emerge/depgraph.py`): the best visible ebuild
    /// that matches `atom` once its USE flags change, with those changes
    /// (flag -> enabled). Built packages cannot change USE, flags outside IUSE
    /// cannot be changed, and masked/forced flags defeat the change.
    ///
    /// `_autounmask_levels` (depgraph.py:7503-7538) mutates one
    /// `_AutounmaskLevel`, so `allow_use_changes` stays on at every later
    /// level: when no ebuild visible without unmasking takes the change, the
    /// unstable-keyword, missing-keyword and package.mask levels are tried in
    /// that order (`_select_pkg_highest_available_imp`'s loop stops at the
    /// first level that selects a package, :7558-7560), and the package they
    /// select carries the USE change too. On the relaxed resolver itself
    /// (whose visible set spans those levels) the same level order holds.
    pub fn use_change_candidate(&self, atom: &Atom) -> Option<(String, BTreeMap<String, bool>)> {
        let mut structural = atom.clone();
        structural.use_deps = None;
        if self.params.autounmask_strict_accept_keywords.is_some() {
            return self.unmask_levels_use_change(atom, &structural);
        }
        let candidates = self.matching_visible(&structural);
        if let Some(found) = self.use_change_among(atom, candidates) {
            return Some(found);
        }
        self.autounmask_resolver()?
            .unmask_levels_use_change(atom, &structural)
    }

    /// [`Self::use_change_candidate`] on the relaxed autounmask resolver:
    /// the "USE" level first (candidates visible without unmasking), then
    /// each unmasking level in `_autounmask_levels` order.
    fn unmask_levels_use_change(
        &self,
        atom: &Atom,
        structural: &Atom,
    ) -> Option<(String, BTreeMap<String, bool>)> {
        let relaxed = self;
        let candidates = relaxed.matching_visible(structural);
        let stable: Vec<String> = candidates
            .iter()
            .filter(|cpv| relaxed.autounmask_level_needed(cpv) == AutounmaskLevel::None)
            .cloned()
            .collect();
        if let Some(found) = relaxed.use_change_among(atom, stable) {
            return Some(found);
        }
        let mut levels: Vec<AutounmaskLevel> = candidates
            .iter()
            .map(|cpv| relaxed.autounmask_level_needed(cpv))
            .filter(|level| *level != AutounmaskLevel::None)
            .collect();
        levels.sort();
        levels.dedup();
        for level in levels {
            // The level's walk takes the highest candidate it makes visible
            // that matches, with or without a USE change: one that already
            // matches needs no change (the relaxed run selects it as is).
            for cpv in candidates
                .iter()
                .rev()
                .filter(|cpv| relaxed.autounmask_level_needed(cpv) == level)
            {
                if relaxed
                    .selected_use(cpv)
                    .is_some_and(|use_enabled| relaxed.matches_with_use(cpv, atom, &use_enabled))
                {
                    return None;
                }
                if let Some(found) = relaxed.use_change_among(atom, vec![cpv.clone()]) {
                    return Some(found);
                }
            }
        }
        None
    }

    /// The best of `candidates` (ascending) that matches `atom` once its USE
    /// changes, with those changes: one `_wrapped_select_pkg_highest_available_imp`
    /// walk with `allow_use_changes`.
    fn use_change_among(
        &self,
        atom: &Atom,
        mut candidates: Vec<String>,
    ) -> Option<(String, BTreeMap<String, bool>)> {
        let tokens = atom.parsed_use_deps()?.tokens;
        while let Some(cpv) = candidates.pop() {
            let Some(metadata) = self.available.metadata(&cpv) else {
                continue;
            };
            if metadata.is_binary() {
                continue;
            }
            let current = self.effective_use_for(&cpv, metadata);
            let mut changes = BTreeMap::new();
            let mut possible = true;
            let valid_iuse = self.params.valid_iuse_flags(metadata);
            for token in &tokens {
                if !metadata.iuse.contains(&token.name) {
                    // Package._iuse.is_valid_flag accepts an implicit flag
                    // (it is not missing IUSE), but autounmask only changes
                    // flags in IUSE: the implicit one must already hold.
                    possible &= token.default.is_some()
                        || (valid_iuse.contains(token.name.as_str())
                            && current.contains(&token.name) != token.negated);
                    continue;
                }
                let wanted = !token.negated;
                if current.contains(&token.name) != wanted {
                    changes.insert(token.name.clone(), wanted);
                }
            }
            if !possible || changes.is_empty() {
                continue;
            }
            let mut overrides = self
                .params
                .use_overrides
                .get(&cpv)
                .cloned()
                .unwrap_or_default();
            // _pkg_use_enabled never reverts a change it already recorded:
            // `if new_changes.get(flag) == False: return old_use` and
            // `if new_changes.get(flag) == True: return old_use`
            // (depgraph.py:7734-7744), so the package keeps its changed USE,
            // fails the atom, and the walk goes on to the next candidate.
            if changes
                .iter()
                .any(|(flag, wanted)| overrides.get(flag) == Some(&!*wanted))
            {
                continue;
            }
            overrides.extend(changes.clone());
            let changed = self.effective_use_with_overrides(&cpv, metadata, Some(&overrides));
            if self.matches_with_use(&cpv, atom, &changed) {
                return Some((cpv, changes));
            }
        }
        None
    }

    /// `_show_unsatisfied_dep(..., check_autounmask_breakage=True)` for an
    /// unsatisfied `atom` (depgraph.py:6535-6640, 6725-6729): whether an
    /// ebuild matching `atom.without_use` (`match-all-cpv-only`, masked ones
    /// included, depgraph.py:6543) with valid metadata of a supported EAPI
    /// (:6573-6599) fails the atom's USE deps with its autounmask-changed
    /// USE (`violated_conditionals(self._pkg_use_enabled(pkg), ...)`,
    /// :6625-6633) while `atom.match(pkg)` holds with its own USE
    /// (:6635-6636). Only a package autounmask changed can differ between
    /// the two, and `_pkg_use_enabled` returns a built package's own USE
    /// (:7707-7708).
    pub fn autounmask_broke_use_dep(&self, atom: &Atom) -> bool {
        if atom.use_deps.is_none() {
            return false;
        }
        let mut structural = atom.clone();
        structural.use_deps = None;
        self.available
            .match_atom(&structural)
            .into_iter()
            .any(|cpv| {
                let Some(changes) = self.params.use_overrides.get(&cpv) else {
                    return false;
                };
                let Some(metadata) = self.available.metadata(&cpv) else {
                    return false;
                };
                if metadata.is_binary() || !self.params.invalid_metadata(metadata).is_empty() {
                    return false;
                }
                let own = self.effective_use_with_overrides(&cpv, metadata, None);
                let changed = self.effective_use_with_overrides(&cpv, metadata, Some(changes));
                self.matches_with_use(&cpv, atom, &own)
                    && !self.matches_with_use(&cpv, atom, &changed)
            })
    }

    /// The autounmask USE change Portage records for an argument it then
    /// refuses to select, or `None` when that does not happen.
    ///
    /// Outside --update, `_wrapped_select_pkg_highest_available_imp` returns
    /// an installed match first (`avoid_update`). An installed package is
    /// skipped for an argument outside selective mode only when an available
    /// package matches the argument (`found_available_arg`, set from
    /// `_iter_atoms_for_pkg`, which matches the ebuild's configured USE).
    /// When no ebuild matches the argument's USE deps, the installed match
    /// is returned at the default level and at every autounmask level, and
    /// `_wrapped_select_pkg_highest_available` drops it each time because
    /// `_want_installed_pkg` refuses an argument outside selective mode. The
    /// argument is unsatisfied, while the USE change the autounmask level
    /// computed for the best ebuild (`_pkg_use_enabled(pkg, target_use)`) stays
    /// in `_needed_use_config_changes`, where `_show_unsatisfied_dep` sees it.
    pub fn refused_installed_argument_change(
        &self,
        atom: &Atom,
    ) -> Option<(String, BTreeMap<String, bool>)> {
        if self.selective_target()
            || self.params.update
            || !self.params.autounmask_use_changes
            || !self.installed_satisfies_for(atom, &BTreeSet::new())
            || self
                .select_available_search(atom, &BTreeMap::new(), &BTreeMap::new())
                .is_some()
        {
            return None;
        }
        self.use_change_candidate(atom)
    }

    /// The autounmask USE changes this resolver applies to `cpv` (its
    /// `use_overrides` entry): the `changes` of the package's
    /// `_needed_use_config_changes` entry.
    fn use_override_changes(&self, cpv: &str) -> BTreeMap<String, bool> {
        self.params
            .use_overrides
            .get(cpv)
            .cloned()
            .unwrap_or_default()
    }

    /// Whether `atom`'s USE deps hold for `cpv` only because of an
    /// autounmask USE override: Portage's `_select_pkg_highest_available_imp`
    /// records such a change in `_needed_use_config_changes` when it selects
    /// the package for the atom. A plain atom (or one the configured USE
    /// already satisfies) records nothing, even for an overridden package.
    fn use_dep_met_only_by_override(&self, cpv: &str, atom: &Atom) -> bool {
        if atom.use_deps.is_none() || !self.params.use_overrides.contains_key(cpv) {
            return false;
        }
        let Some(metadata) = self.available.metadata(cpv) else {
            return false;
        };
        if metadata.is_binary() {
            return false;
        }
        let without = self.effective_use_with_overrides(cpv, metadata, None);
        let with = self.effective_use_for(cpv, metadata);
        !self.matches_with_use(cpv, atom, &without) && self.matches_with_use(cpv, atom, &with)
    }

    /// Returns the effective USE set for one available package.
    pub fn selected_use(&self, cpv: &str) -> Option<BTreeSet<String>> {
        self.selected_use_shared(cpv).map(|flags| (*flags).clone())
    }

    /// [`Self::selected_use`], an ebuild's computed once per cpv.
    fn selected_use_shared(&self, cpv: &str) -> Option<Rc<BTreeSet<String>>> {
        self.available.metadata(cpv).map(|metadata| {
            if metadata.is_binary() {
                Rc::new(metadata.use_enabled.iter().cloned().collect())
            } else {
                self.effective_use_for(cpv, metadata)
            }
        })
    }

    fn matching_available(&self, atom: &Atom) -> Vec<String> {
        self.matching_available_for(atom, &BTreeSet::new())
    }

    fn matching_available_for(&self, atom: &Atom, required_iuse: &BTreeSet<String>) -> Vec<String> {
        let key = (atom.clone(), required_iuse.clone());
        if let Some(cached) = self.available_matches_for.borrow().get(&key) {
            return cached.to_vec();
        }
        let matches = self.compute_matching_available_for(atom, required_iuse);
        self.available_matches_for
            .borrow_mut()
            .insert(key, Rc::from(matches.as_slice()));
        matches
    }

    fn compute_matching_available_for(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
    ) -> Vec<String> {
        let mut structural = atom.clone();
        structural.use_deps = None;
        let mut matches = self.available_matches(&structural).to_vec();
        if !required_iuse.is_empty() {
            matches.retain(|cpv| {
                self.available.metadata(cpv).is_some_and(|metadata| {
                    if metadata.is_binary() {
                        metadata_has_required_iuse(metadata, required_iuse, true)
                    } else {
                        let valid = self.params.valid_iuse_flags(metadata);
                        required_iuse
                            .iter()
                            .all(|flag| valid.contains(flag.as_str()))
                    }
                })
            });
        }
        if atom.use_deps.is_some() {
            matches.retain(|cpv| {
                self.selected_use_shared(cpv)
                    .is_some_and(|use_enabled| self.matches_with_use(cpv, atom, &use_enabled))
            });
        }
        matches
    }

    fn matching_visible(&self, atom: &Atom) -> Vec<String> {
        self.matching_visible_for(atom, &BTreeSet::new())
    }

    fn matching_visible_for(&self, atom: &Atom, required_iuse: &BTreeSet<String>) -> Vec<String> {
        let key = (atom.clone(), required_iuse.clone());
        if let Some(cached) = self.visible_matches.borrow().get(&key) {
            return cached.to_vec();
        }
        let matches = self.compute_matching_visible_for(atom, required_iuse);
        self.visible_matches
            .borrow_mut()
            .insert(key, Rc::from(matches.as_slice()));
        matches
    }

    fn compute_matching_visible_for(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
    ) -> Vec<String> {
        let mut matches = self.matching_available_for(atom, required_iuse);
        matches.retain(|cpv| self.ebuild_visible(cpv));
        match self.params.binary.ebuild_visibility {
            EbuildVisibility::Ignore => {}
            EbuildVisibility::Enforce => matches.retain(|cpv| {
                self.available.metadata(cpv).is_none_or(|metadata| {
                    !metadata.is_binary() || metadata.raw(BINARY_EBUILD_MARKER) == Some("1")
                })
            }),
            EbuildVisibility::Automatic
                if self.params.binary.mode == BinarySelectionMode::Prefer =>
            {
                let has_ebuild_match = matches.iter().any(|cpv| {
                    self.available.metadata(cpv).is_some_and(|metadata| {
                        !metadata.is_binary() || metadata.raw(BINARY_EBUILD_MARKER) == Some("1")
                    })
                });
                if has_ebuild_match {
                    matches.retain(|cpv| {
                        self.available.metadata(cpv).is_none_or(|metadata| {
                            !metadata.is_binary() || metadata.raw(BINARY_EBUILD_MARKER) == Some("1")
                        })
                    });
                }
            }
            EbuildVisibility::Automatic => {}
        }
        matches
    }

    fn select_available_search(
        &self,
        atom: &Atom,
        pins: &BTreeMap<SlotKey, String>,
        rejected: &BTreeMap<SlotKey, BTreeSet<String>>,
    ) -> Option<String> {
        self.select_available_search_for(atom, &BTreeSet::new(), pins, rejected)
    }

    fn select_available_search_for(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
        pins: &BTreeMap<SlotKey, String>,
        rejected: &BTreeMap<SlotKey, BTreeSet<String>>,
    ) -> Option<String> {
        let mut matches = self.matching_visible_for(atom, required_iuse);
        matches.retain(|cpv| {
            let key = package_slot_key(self.available, cpv);
            pins.get(&key).is_none_or(|pinned| cpv == pinned)
                && rejected
                    .get(&key)
                    .is_none_or(|versions| !versions.contains(cpv))
        });
        // In the autounmask pass a keyword change is only made when no
        // package visible without it matches: depgraph
        // _select_pkg_highest_available_imp first calls
        // _wrapped_select_pkg_highest_available_imp without an
        // autounmask_level and returns that package when it finds one; only
        // `if pkg is None and self._dynamic_config._autounmask is True` does
        // it loop over `self._autounmask_levels()`, re-selecting with each
        // level (allow_unstable_keywords among them) until a package is found.
        // The levels come in _autounmask_levels' order: ~arch before
        // package.mask ("4. USE + license + masks"), and both together last,
        // so the candidates needing the earliest level win.
        // A candidate whose changes this run already recorded passes
        // `_pkg_visibility_check` at the first level, USE ("Package has
        // already been unmasked", depgraph.py:7636-7653), after the
        // level-less call but before any level that allows a new change.
        let rank = |cpv: &String| match self.autounmask_level_needed(cpv) {
            AutounmaskLevel::None => 0,
            _ if self.autounmask_considered.borrow().contains(cpv) => 1,
            level => 2 + level as usize,
        };
        if self.params.autounmask_strict_accept_keywords.is_some()
            && let Some(level) = matches.iter().map(rank).min()
        {
            matches.retain(|cpv| rank(cpv) == level);
        }
        self.record_selection_aux_gets(atom, &matches);
        // match_atom already returns cpvs sorted ascending, so the best
        // (highest version) visible candidate is the last one.
        let best = matches.pop()?;
        if self.use_change_preferred(atom, required_iuse, pins, rejected) {
            return None;
        }
        Some(best)
    }

    /// The `aux_get`s `_select_pkg_highest_available_imp` makes for `atom`,
    /// given its usable `matches` (ascending). Its first
    /// `_wrapped_select_pkg_highest_available_imp`, without an
    /// autounmask_level, iterates `_iter_match_pkgs_atom(atom.without_use)`
    /// on the porttree and breaks at the first ebuild that passes
    /// `_pkg_visibility_check` and the USE deps; a later autounmask level
    /// iterates again but only reaches ebuilds that pass already ran.
    fn record_selection_aux_gets(&self, atom: &Atom, matches: &[String]) {
        let stop = matches.iter().rev().find(|cpv| {
            self.visible_without_autounmask(cpv)
                && self
                    .available
                    .metadata(cpv)
                    .is_some_and(|metadata| !metadata.is_binary())
        });
        let mut without_use = atom.clone();
        without_use.use_deps = None;
        self.available
            .record_reverse_cp_list_aux_gets(&without_use, stop.map(String::as_str));
    }

    /// The `aux_get`s of `_iter_match_pkgs_atom` on the installed packages
    /// for a slot `atom` none of them matches (`not matched_something and
    /// installed and atom.slot is not None and not
    /// atom.slot_operator_built`). This USE=multislot fallback walks the
    /// installed cpvs that match `atom` without its slot, highest first, and
    /// asks the dbs of `_filtered_trees["dbs"]`, the porttree first unless
    /// --usepkgonly, whether the cpv has the atom's slot
    /// (`other_db._pkg_str(cpv, None)`: an `aux_get` of the ebuild
    /// `findname2` names). It stops at the first cpv whose ebuild has it.
    fn record_multislot_aux_gets(&self, atom: &Atom) {
        let Some(slot) = atom.slot.as_ref() else {
            return;
        };
        let built = slot.operator.as_deref() == Some("=") && slot.sub_slot.is_some();
        if slot.slot.is_none()
            || built
            || self.params.binary.mode == BinarySelectionMode::Only
            || !self.installed.match_atom(atom).is_empty()
        {
            return;
        }
        let mut without_slot = atom.clone();
        without_slot.slot = None;
        without_slot.use_deps = None;
        let slot_only = Atom {
            blocker: None,
            operator: None,
            category: atom.category.clone(),
            package: atom.package.clone(),
            version: None,
            slot: atom.slot.clone(),
            use_deps: None,
            repo: None,
            build_id: None,
        };
        for cpv in self.installed.match_atom(&without_slot).iter().rev() {
            match self.available.corrupt_ebuild(cpv, None) {
                Some((identity, corrupt)) => {
                    self.available.depend_phase_log().aux_get(identity, corrupt);
                }
                None if self.available.cpv_matches_atom(cpv, &slot_only) => break,
                None => {}
            }
        }
    }

    /// `_apply_parent_use_changes` after `_create_graph` failed: it runs
    /// `_show_unsatisfied_dep` (whose start is
    /// [`PackageDb::record_show_unsatisfied_dep`]) on the dependency the run
    /// failed on, an unsatisfied atom or the atom that selected a package
    /// whose REQUIRED_USE does not hold. An argument that fails in
    /// `_resolve` returns before `_create_graph`, so only a dependency of a
    /// package (a non-empty `missing_chain`) gets here.
    fn record_unsatisfied_dep_aux_gets(&self, failure: &ResolveFailure, trace: &SearchTrace) {
        if trace.missing_chain.is_empty() {
            return;
        }
        let atom = match failure {
            ResolveFailure::Unsatisfied(atom) => atom,
            ResolveFailure::RequiredUseUnsatisfied { .. } => match &trace.missing_atom {
                Some(atom) => atom,
                None => return,
            },
            _ => return,
        };
        if let Ok(atom) = Atom::parse_with_options(atom, DEPENDENCY_ATOM_OPTIONS) {
            self.available.record_show_unsatisfied_dep(&atom);
        }
    }

    /// True when `cpv` is visible without the autounmask pass's changes: its
    /// keywords are accepted without the added `~arch` and package.mask does
    /// not mask it.
    fn visible_without_autounmask(&self, cpv: &str) -> bool {
        self.autounmask_level_needed(cpv) == AutounmaskLevel::None
    }

    /// The first `_autounmask_levels` level whose changes make `cpv`
    /// visible on the relaxed resolver.
    fn autounmask_level_needed(&self, cpv: &str) -> AutounmaskLevel {
        if let Some(level) = self.unmask_levels.borrow().get(cpv) {
            return *level;
        }
        let level = self.compute_autounmask_level_needed(cpv);
        self.unmask_levels
            .borrow_mut()
            .insert(cpv.to_string(), level);
        level
    }

    fn compute_autounmask_level_needed(&self, cpv: &str) -> AutounmaskLevel {
        let Some(metadata) = self.available.metadata(cpv) else {
            return AutounmaskLevel::None;
        };
        let keyword = !self
            .params
            .keyword_visible_without_autounmask(cpv, metadata)
            && self.params.keyword_visible(cpv, metadata);
        let missing = keyword
            && self.params.keyword_mask_hint(cpv, metadata) == Some(KeywordMaskHint::Missing);
        let p_mask =
            self.params.autounmask_package_masks && self.package_mask_matches(cpv, metadata);
        match (keyword, missing, p_mask) {
            (false, _, false) => AutounmaskLevel::None,
            (true, false, false) => AutounmaskLevel::UnstableKeywords,
            (true, true, false) => AutounmaskLevel::MissingKeywords,
            (false, _, true) => AutounmaskLevel::PackageMasks,
            (true, false, true) => AutounmaskLevel::UnstableKeywordsAndPackageMasks,
            (true, true, true) => AutounmaskLevel::MissingKeywordsAndPackageMasks,
        }
    }

    /// The first `_autounmask_levels` level at which one of `cpvs` is
    /// visible: the least level any of them needs.
    fn first_selecting_level<'c>(&self, cpvs: impl Iterator<Item = &'c String>) -> AutounmaskLevel {
        cpvs.map(|cpv| self.autounmask_level_needed(cpv))
            .min()
            .unwrap_or(AutounmaskLevel::None)
    }

    /// Whether `cpv` is visible at `level`. The levels share one mutated
    /// `_AutounmaskLevel` (depgraph.py:7503-7538): package.mask alone
    /// ("4. USE + license + masks") turns the unstable keywords off again,
    /// and the last levels allow both.
    fn visible_at_level(&self, cpv: &str, level: AutounmaskLevel) -> bool {
        let needed = self.autounmask_level_needed(cpv);
        needed == AutounmaskLevel::None
            || needed == level
            || level == AutounmaskLevel::UnstableKeywordsAndPackageMasks
    }

    /// Whether autounmask can change `cpv`'s USE to satisfy `use_deps`
    /// (`_wrapped_select_pkg_highest_available_imp`, depgraph.py:8139-8213):
    /// an unbuilt ebuild, and every flag in IUSE, or outside it with a
    /// default the dep accepts (a flag outside IUSE without a default is a
    /// missing IUSE, skipped; a contradicting default sets
    /// can_adjust_use=False).
    fn use_adjustable(&self, cpv: &str, use_deps: &crate::matching::ParsedUseDeps) -> bool {
        self.available.metadata(cpv).is_some_and(|metadata| {
            let valid_iuse = self.params.valid_iuse_flags(metadata);
            !metadata.is_binary()
                && use_deps.tokens.iter().all(|token| {
                    valid_iuse.contains(token.name.as_str())
                        || match token.default {
                            Some(crate::matching::UseDefault::Enabled) => !token.negated,
                            Some(crate::matching::UseDefault::Disabled) => token.negated,
                            None => false,
                        }
                })
        })
    }

    /// What `_pkg_visibility_check` records while the autounmask pass looks
    /// for a package for `atom` (depgraph.py:7590-7695, called at :8035):
    /// `_select_pkg_highest_available_imp` tries each `_autounmask_levels`
    /// level until one selects a package, and at each level walks the
    /// candidates matching the atom without its USE deps, highest first; a
    /// candidate that is visible only with that level's changes has them
    /// recorded before its USE deps are checked, so the change stays even
    /// when the candidate is then skipped for a missing IUSE flag or a USE
    /// mismatch it cannot adjust. The walk stops at the first candidate that
    /// is selected. Nothing is recorded when a candidate is selected without
    /// any change (the first, level-less call). Runs only on the relaxed
    /// resolver, for the atoms `_add_dep` selects (dep_zapdeps' probes of
    /// || choices go through `_dep_check_composite_db`, whose visibility
    /// check has no autounmask level and records nothing).
    fn record_autounmask_candidates(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
        pins: &BTreeMap<SlotKey, String>,
        rejected: &BTreeMap<SlotKey, BTreeSet<String>>,
    ) {
        if self.params.autounmask_strict_accept_keywords.is_none() || atom.blocker.is_some() {
            return;
        }
        let mut structural = atom.clone();
        structural.use_deps = None;
        let use_deps = atom.parsed_use_deps();
        let full: BTreeSet<String> = self
            .matching_visible_for(atom, required_iuse)
            .into_iter()
            .collect();
        let candidates: Vec<String> = self
            .matching_visible_for(&structural, &BTreeSet::new())
            .into_iter()
            .rev()
            .filter(|cpv| {
                let key = package_slot_key(self.available, cpv);
                pins.get(&key).is_none_or(|pinned| cpv == pinned)
                    && rejected
                        .get(&key)
                        .is_none_or(|versions| !versions.contains(cpv))
            })
            .collect();
        let selectable = |cpv: &String, level: Option<AutounmaskLevel>| {
            full.contains(cpv)
                || (level.is_some()
                    && use_deps
                        .as_ref()
                        .is_some_and(|use_deps| self.use_adjustable(cpv, use_deps)))
        };
        // The level-less call also finds an installed package matching the
        // atom; it is accepted while no visible ebuild matches
        // (depgraph.py:8024-8036). Under --emptytree only an --exclude'd
        // installed package is a candidate (:7919-7930).
        if (!self.params.emptytree && self.installed_satisfies_for(atom, required_iuse))
            || !self.installed_matches_for(atom, required_iuse).is_empty()
        {
            return;
        }
        // `_select_pkg_highest_available_imp` (depgraph.py:7540-7588) tries
        // the level-less call, then each `_autounmask_levels` level.
        for level in [None].into_iter().chain(self.autounmask_levels()) {
            for cpv in &candidates {
                if !self.autounmask_visibility_check(cpv, level) {
                    continue;
                }
                if selectable(cpv, level) {
                    return;
                }
            }
        }
    }

    /// The levels `depgraph._autounmask_levels` (depgraph.py:7503-7538)
    /// yields, as the relaxed resolver tells them apart: USE (unless
    /// --autounmask-use=n, `Some(AutounmaskLevel::None)`), then the
    /// unmasking levels in AutounmaskLevel's order. A level the relaxed
    /// resolver did not enable (--autounmask-keep-keywords/-masks) makes no
    /// package visible that an earlier level did not.
    fn autounmask_levels(&self) -> impl Iterator<Item = Option<AutounmaskLevel>> {
        let use_level = self
            .params
            .autounmask_use_changes
            .then_some(Some(AutounmaskLevel::None));
        use_level.into_iter().chain([
            Some(AutounmaskLevel::UnstableKeywords),
            Some(AutounmaskLevel::MissingKeywords),
            Some(AutounmaskLevel::PackageMasks),
            Some(AutounmaskLevel::UnstableKeywordsAndPackageMasks),
            Some(AutounmaskLevel::MissingKeywordsAndPackageMasks),
        ])
    }

    /// `depgraph._pkg_visibility_check(pkg, autounmask_level)` (depgraph.py:
    /// 7590-7695) for a package of the relaxed resolver's visible set,
    /// without the `trust_graph` branch (:7594-7600, the caller's): a
    /// visible package passes (:7591-7592); with no level (None) nothing
    /// else does (:7602-7603); at a level, a package whose changes this run
    /// already recorded passes ("Package has already been unmasked",
    /// :7636-7653), one whose changes the level does not allow fails
    /// (:7655-7668), and otherwise its change is recorded
    /// (`_needed_unstable_keywords` / `_needed_p_mask_changes`, :7670-7682)
    /// and it passes.
    fn autounmask_visibility_check(&self, cpv: &str, level: Option<AutounmaskLevel>) -> bool {
        let needed = self.autounmask_level_needed(cpv);
        if needed == AutounmaskLevel::None {
            return true;
        }
        let Some(level) = level else {
            return false;
        };
        if self
            .autounmask_considered
            .borrow()
            .iter()
            .any(|recorded| recorded == cpv)
        {
            return true;
        }
        if !level.allows(needed) {
            return false;
        }
        self.autounmask_considered
            .borrow_mut()
            .push(cpv.to_string());
        true
    }

    /// Portage `depgraph._wrapped_select_pkg_highest_available_imp` collects
    /// every visible package matching the atom with its USE deps ignored
    /// (`matched_pkgs_ignore_use`, skipping packages missing a required flag
    /// in IUSE). When the highest of them is an ebuild whose USE fails the
    /// atom's USE deps, it does not fall back to a lower version (or, with
    /// `--update`, to the installed one): the autounmask pass selects that
    /// ebuild with a USE change and the resolution fails. A built package
    /// cannot change USE, so only an unbuilt ebuild above every USE-matching
    /// candidate (available or installed) counts.
    fn use_change_preferred(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
        pins: &BTreeMap<SlotKey, String>,
        rejected: &BTreeMap<SlotKey, BTreeSet<String>>,
    ) -> bool {
        let Some(use_deps) = atom.parsed_use_deps() else {
            return false;
        };
        let mut structural = atom.clone();
        structural.use_deps = None;
        let candidate_allowed = |cpv: &String| {
            let key = package_slot_key(self.available, cpv);
            pins.get(&key).is_none_or(|pinned| cpv == pinned)
                && rejected
                    .get(&key)
                    .is_none_or(|versions| !versions.contains(cpv))
        };
        let use_matching: BTreeSet<String> = self
            .matching_visible_for(atom, required_iuse)
            .into_iter()
            .filter(candidate_allowed)
            .collect();
        let adjustable: Vec<String> = self
            .matching_visible_for(&structural, required_iuse)
            .into_iter()
            .filter(candidate_allowed)
            .filter(|cpv| !use_matching.contains(cpv))
            .filter(|cpv| self.use_adjustable(cpv, &use_deps))
            .collect();
        // On the relaxed resolver the candidates span several
        // `_autounmask_levels`; `_select_pkg_highest_available_imp` stops at
        // the first level that selects a package (depgraph.py:7558-7560), so
        // only the packages visible at that level compete.
        let at_level = self.first_selecting_level(use_matching.iter().chain(adjustable.iter()));
        let use_matching: BTreeSet<String> = use_matching
            .into_iter()
            .filter(|cpv| self.visible_at_level(cpv, at_level))
            .collect();
        let Some(adjustable) = adjustable
            .into_iter()
            .filter(|cpv| self.visible_at_level(cpv, at_level))
            .max_by(|left, right| crate::version::cpv_cmp(left, right))
        else {
            return false;
        };
        let installed_matching = self.installed_matches_for(atom, required_iuse);
        !use_matching
            .iter()
            .chain(installed_matching.iter())
            .any(|cpv| crate::version::cpv_cmp(cpv, &adjustable) != std::cmp::Ordering::Less)
    }

    /// Whether `_select_pkg_highest_available` passes over the installed
    /// matches of `atom` under --update: `_wrapped_select_pkg_highest_available_imp`
    /// skips every candidate below an ebuild rejected only for its USE
    /// (higher_version_rejected, with dont_miss_updates covering the
    /// installed packages; see `use_change_preferred`). When the autounmask
    /// levels can change USE, the installed match is passed over only where
    /// the selection is reconsidered (the autounmask level then selects the
    /// ebuild with the USE change); `caller` says whether the depth limit
    /// can keep the installed match (see [`SelectionCaller`]). Without
    /// autounmask USE changes no level selects anything: the installed match
    /// is passed over whatever the depth.
    fn update_passes_over_installed(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
        pins: &BTreeMap<SlotKey, String>,
        rejected: &BTreeMap<SlotKey, BTreeSet<String>>,
        caller: SelectionCaller,
    ) -> bool {
        let reconsidered = match caller {
            SelectionCaller::DepCheckDb => true,
            SelectionCaller::Dependency { reconsidered } => reconsidered,
        };
        self.params.update
            && (!self.params.autounmask_use_changes || reconsidered)
            && self.use_change_preferred(atom, required_iuse, pins, rejected)
    }

    /// Selects the best visible built package that provides a SONAME.
    fn select_soname_provider_pinned(
        &self,
        atom: &SonameAtom,
        pins: &BTreeMap<SlotKey, String>,
        rejected: &BTreeMap<SlotKey, BTreeSet<String>>,
    ) -> Result<Option<String>, ResolveFailure> {
        let mut matches = self
            .available
            .match_soname(atom)
            .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?;
        matches.retain(|cpv| {
            self.available
                .metadata(cpv)
                .is_some_and(|metadata| self.params.keyword_visible(cpv, metadata))
                && self.policy_rejection(cpv).is_none()
                && !self.is_masked(cpv)
        });
        matches.retain(|cpv| {
            let key = package_slot_key(self.available, cpv);
            pins.get(&key).is_none_or(|pinned| cpv == pinned)
                && rejected
                    .get(&key)
                    .is_none_or(|versions| !versions.contains(cpv))
        });
        Ok(matches.pop())
    }

    /// Whether `_wrapped_select_pkg_highest_available_imp` passes over the
    /// installed match of an argument `atom` without --update. An argument
    /// is selected with `parent=None` (depgraph._resolve), so the
    /// `parent is not None and not self._want_update_pkg(parent, inst_pkg)`
    /// return (depgraph.py:8496-8501) does not apply, and the installed
    /// package is not visibility-checked while matching (`elif not
    /// pkg.installed or (matched_packages and not avoid_update)`, :8024).
    /// When an ebuild also matched (`len(matched_packages) > 1`, :8416),
    /// the avoid_update branch (:8503-8508) returns the installed package
    /// only if `_pkg_visibility_check` passes; a package.mask'ed (or
    /// license-masked, invalid) installed package falls through to
    /// `portage.best(visible_matches)` (:8518-8536), the visible ebuild.
    /// The installed package considered is the first `_iter_match_pkgs`
    /// yields from the vartree (descending, :7162-7164) that matches the
    /// atom with its USE and IUSE (:8139-8213). With --update the installed
    /// package's visibility is checked at :8035 instead, which
    /// `wants_reinstall`'s _equiv_ebuild_visible check covers. When no
    /// ebuild matches, `expand_atom` falls back to the installed package
    /// (`matched_packages` holds only it and :8536 returns it).
    fn avoid_update_passes_over_installed(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
    ) -> bool {
        !self.params.update
            && self
                .installed_matches_for(atom, required_iuse)
                .last()
                .is_some_and(|cpv| {
                    self.installed
                        .metadata(cpv)
                        .is_some_and(|metadata| !self.installed_visible(cpv, metadata))
                })
    }

    fn installed_satisfies_for(&self, atom: &Atom, required_iuse: &BTreeSet<String>) -> bool {
        let key = (atom.clone(), required_iuse.clone());
        if let Some(satisfied) = self.installed_satisfied.borrow().get(&key) {
            return *satisfied;
        }
        let satisfied = self.compute_installed_satisfies_for(atom, required_iuse);
        self.installed_satisfied.borrow_mut().insert(key, satisfied);
        satisfied
    }

    fn compute_installed_satisfies_for(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
    ) -> bool {
        self.package_provided_satisfies(atom)
            || !self.installed_matches_for(atom, required_iuse).is_empty()
    }

    /// The installed packages matching `atom` whose IUSE allows every flag
    /// in `required_iuse` (a built package also accepts its recorded USE).
    /// Under --emptytree only the --exclude'd ones: see
    /// [`Self::emptytree_skips_installed`].
    fn installed_matches_for(&self, atom: &Atom, required_iuse: &BTreeSet<String>) -> Vec<String> {
        self.installed_matches(atom)
            .iter()
            .filter(|cpv| !self.emptytree_skips_installed(cpv))
            .filter(|cpv| {
                self.installed.metadata(cpv).is_some_and(|metadata| {
                    metadata_has_required_iuse(metadata, required_iuse, true)
                })
            })
            .cloned()
            .collect()
    }

    /// `_wrapped_select_pkg_highest_available_imp`'s --emptytree skip
    /// (depgraph.py:7919-7930):
    ///
    /// ```text
    /// if (
    ///     empty
    ///     and pkg.installed
    ///     and not self._frozen_config.excluded_pkgs.findAtomForPackage(pkg, ...)
    /// ):
    ///     continue
    /// ```
    ///
    /// An installed package an --exclude atom matches stays a candidate, so
    /// it can satisfy a dependency (and its own deps are walked).
    fn emptytree_skips_installed(&self, cpv: &str) -> bool {
        self.params.emptytree && !self.params.excluded_installed.contains(cpv)
    }

    pub(crate) fn package_provided_satisfies(&self, atom: &Atom) -> bool {
        if atom.blocker.is_some() || self.params.package_provided.is_empty() {
            return false;
        }
        let wildcard = atom.category.contains('*') || atom.package.contains('*');
        let candidates: Vec<&str> = if wildcard {
            self.params
                .package_provided
                .iter()
                .map(String::as_str)
                .collect()
        } else {
            self.package_provided_by_cp()
                .get(&(atom.category.clone(), atom.package.clone()))
                .map(|cpvs| cpvs.iter().map(String::as_str).collect())
                .unwrap_or_default()
        };
        if candidates.is_empty() {
            return false;
        }
        let mut atom = atom.clone();
        atom.slot = None;
        atom.use_deps = None;
        atom.repo = None;
        candidates
            .into_iter()
            .any(|cpv| PackageMetadata::default().matches_atom(cpv, &atom))
    }

    /// The params' package.provided cpvs by (category, package).
    fn package_provided_by_cp(&self) -> &HashMap<(String, String), Vec<String>> {
        self.provided_by_cp.get_or_init(|| {
            let mut by_cp: HashMap<(String, String), Vec<String>> = HashMap::new();
            for cpv in &self.params.package_provided {
                if let Some((category, package)) =
                    crate::version::split_cpv_str(cpv).0.split_once('/')
                {
                    by_cp
                        .entry((category.to_string(), package.to_string()))
                        .or_default()
                        .push(cpv.clone());
                }
            }
            by_cp
        })
    }

    /// The packages Portage's `_show_unsatisfied_dep` lists under "there are
    /// no ebuilds built with USE flags to satisfy", or `None` when it would
    /// not take that branch.
    ///
    /// Every available version matching the atom without its USE deps
    /// (newest first) whose IUSE lacks a flag the atom references, or whose
    /// USE violates it, is a `missing_use` package. Unmasked ones needing a
    /// USE change win: the newest one besides the parent, then the parent.
    /// Otherwise the unmasked ones missing IUSE are listed, unless a masked
    /// version has all the IUSE.
    ///
    /// `unevaluated` is `atom.unevaluated_atom`: the branch needs it to have
    /// a USE dependency (`if atom.package and atom.unevaluated_atom.use`),
    /// and a flag it requires that the package's IUSE lacks is "Missing
    /// IUSE" ("Use the unevaluated atom here, because some flags might have
    /// gone lost during evaluation", depgraph.py:6623-6649, 6738-6749).
    pub fn missing_use_report(
        &self,
        atom: &str,
        unevaluated: &str,
        parent: Option<&str>,
    ) -> Option<Vec<MissingUseCandidate>> {
        let atom = Atom::parse_with_options(atom, DEPENDENCY_ATOM_OPTIONS).ok()?;
        let unevaluated = Atom::parse_with_options(unevaluated, DEPENDENCY_ATOM_OPTIONS).ok()?;
        if atom.blocker.is_some() {
            return None;
        }
        let unevaluated_tokens = unevaluated.parsed_use_deps()?.tokens;
        if unevaluated_tokens.is_empty() {
            return None;
        }
        let tokens = atom
            .parsed_use_deps()
            .map(|deps| deps.tokens)
            .unwrap_or_default();
        let mut structural = atom.clone();
        structural.use_deps = None;
        let mut cpvs = self.available.match_atom(&structural);
        cpvs.sort_by(|left, right| {
            let left = crate::version::split_cpv(left).1.unwrap_or_default();
            let right = crate::version::split_cpv(right).1.unwrap_or_default();
            crate::version::vercmp(&right, &left)
        });
        cpvs.dedup();
        // `for db, ... in dbs` (depgraph.py:6535-6556): the porttree's
        // ebuilds unless --usepkgonly, then every bintree instance under
        // --usepkg, each newest first.
        let binary = &self.params.binary;
        let mut packages: Vec<(String, &PackageMetadata, bool)> = cpvs
            .into_iter()
            .filter(|_| binary.mode != BinarySelectionMode::Only)
            .filter_map(|cpv| {
                ebuild_metadata(self.available, &cpv).map(|metadata| (cpv, metadata, false))
            })
            .collect();
        if binary.mode != BinarySelectionMode::Disabled {
            let mut instances = binary.candidates.matching(&structural);
            instances.sort_by(|left, right| {
                crate::version::cpv_cmp(&left.cpv, &right.cpv)
                    .then_with(|| left.build_time().cmp(&right.build_time()))
            });
            packages.extend(
                instances
                    .into_iter()
                    .rev()
                    .map(|candidate| (candidate.cpv.clone(), &candidate.metadata, true)),
            );
        }

        let mut use_reasons: Vec<(String, MissingUseCandidate)> = Vec::new();
        let mut iuse_reasons: Vec<MissingUseCandidate> = Vec::new();
        let mut masked_with_iuse = false;
        for (cpv, metadata, built) in packages {
            let rejection = if built {
                self.binary_metadata_policy_rejection(&cpv, metadata)
            } else {
                self.metadata_policy_rejection(&cpv, metadata)
            };
            let masked = !self.params.keyword_visible(&cpv, metadata)
                || rejection.is_some()
                || self.metadata_is_masked(&cpv, metadata);
            // show_missing_use: `pkg.iuse.get_missing_iuse(...)`, judged by
            // Package._iuse.is_valid_flag (IUSE plus implicit IUSE).
            let valid_iuse = self.params.valid_iuse_flags(metadata);
            let missing_iuse: Vec<&str> = unevaluated_tokens
                .iter()
                .filter(|token| token.default.is_none())
                .map(|token| token.name.as_str())
                .filter(|flag| !valid_iuse.contains(flag))
                .collect();
            if masked {
                // An invalid package is appended to masked_packages and
                // skipped (`if pkg.invalid: ... continue`) before it can
                // join masked_pkg_instances, so it never sets
                // masked_with_iuse.
                let invalid = matches!(rejection, Some(PolicyRejection::InvalidMetadata(_)));
                masked_with_iuse |= !invalid && missing_iuse.is_empty();
                continue;
            }
            let candidate = |reason: String| MissingUseCandidate {
                cpv: cpv.clone(),
                repo: metadata.repo.clone().unwrap_or_default(),
                reason,
            };
            if !missing_iuse.is_empty() {
                iuse_reasons.push(candidate(format!(
                    "Missing IUSE: {}",
                    missing_iuse.join(" ")
                )));
                continue;
            }
            // `_pkg_use_enabled(pkg)`: a binary package's built USE.
            let enabled = if built {
                Rc::new(metadata.use_enabled.iter().cloned().collect())
            } else {
                self.effective_use_for(&cpv, metadata)
            };
            let mut need_enable: Vec<&str> = Vec::new();
            let mut need_disable: Vec<&str> = Vec::new();
            for token in &tokens {
                let on = enabled.contains(&token.name);
                if token.negated && on {
                    need_disable.push(&token.name);
                } else if !token.negated && !on {
                    need_enable.push(&token.name);
                }
            }
            if need_enable.is_empty() && need_disable.is_empty() {
                continue;
            }
            need_enable.sort_unstable();
            need_enable.dedup();
            need_disable.sort_unstable();
            need_disable.dedup();
            let changes: Vec<String> = need_enable
                .iter()
                .map(|flag| format!("+{flag}"))
                .chain(need_disable.iter().map(|flag| format!("-{flag}")))
                .collect();
            use_reasons.push((
                cpv.clone(),
                candidate(format!("Change USE: {}", changes.join(" "))),
            ));
        }
        if !use_reasons.is_empty() {
            let pkg_reason = use_reasons
                .iter()
                .find(|(cpv, _)| Some(cpv.as_str()) != parent)
                .map(|(_, reason)| reason.clone());
            let parent_reason = use_reasons
                .iter()
                .find(|(cpv, _)| Some(cpv.as_str()) == parent)
                .map(|(_, reason)| reason.clone());
            return Some(pkg_reason.into_iter().chain(parent_reason).collect());
        }
        (!iuse_reasons.is_empty() && !masked_with_iuse).then_some(iuse_reasons)
    }

    /// The packages Portage's `_show_unsatisfied_dep` lists under "All
    /// ebuilds that could satisfy ... have been masked", or `None` when it
    /// would not take that branch (no match, or a match that is visible).
    ///
    /// Every ebuild matching the atom without its USE deps, newest first,
    /// with its `get_masking_status` reasons in Portage's order:
    /// `package.mask`, the KEYWORDS reason, then `invalid: ...` metadata.
    /// `unevaluated` is `atom.unevaluated_atom`, whose required flags an
    /// unmasked match must have as IUSE (depgraph.py:6623-6638).
    pub fn masked_report(&self, atom: &str, unevaluated: &str) -> Option<Vec<MaskedCandidate>> {
        let atom = Atom::parse_with_options(atom, DEPENDENCY_ATOM_OPTIONS).ok()?;
        let unevaluated = Atom::parse_with_options(unevaluated, DEPENDENCY_ATOM_OPTIONS).ok()?;
        if atom.blocker.is_some() {
            return None;
        }
        let mut structural = atom.clone();
        structural.use_deps = None;
        // _show_unsatisfied_dep lists the porttree's candidates with
        // `db.xmatch("match-all-cpv-only", atom.without_use)`: match_from_list
        // over bare cpv strings, which have no slot to test, so the slot does
        // not filter them. The repo still does: xmatch takes `mytree` from
        // `mydep.repo`, so cp_list only reads that repo's tree, and
        // _show_unsatisfied_dep sets `repo_list = [atom.repo]` and skips a
        // cpv when `not db.cpv_exists(cpv, myrepo=repo)`, before get_mask_info.
        // A cpv whose EAPI is unsupported (no Package is built) or whose
        // Package is invalid goes to masked_packages before
        // `atom_set.findAtomForPackage(pkg)` checks the slot; every other one
        // must match the whole atom.
        let mut cpv_only = structural.clone();
        cpv_only.slot = None;
        let corrupt = self.available.corrupt_matches(&cpv_only);
        let mut cpvs = self.available.match_atom(&cpv_only);
        cpvs.extend(corrupt.iter().map(|(identity, _)| identity.cpv.clone()));
        cpvs.sort_by(|left, right| {
            let left = crate::version::split_cpv(left).1.unwrap_or_default();
            let right = crate::version::split_cpv(right).1.unwrap_or_default();
            crate::version::vercmp(&right, &left)
        });
        cpvs.dedup();
        let mut candidates = Vec::new();
        // `for db, pkg_type, built, installed, db_keys in dbs: if installed:
        // continue` (depgraph.py:6535-6537): the porttree unless
        // --usepkgonly, then the bintree under --usepkg.
        let usepkgonly = self.params.binary.mode == BinarySelectionMode::Only;
        for cpv in cpvs.into_iter().filter(|_| !usepkgonly) {
            // get_mask_info: `db.aux_get` raises KeyError for a corrupt
            // ebuild (_show_unsatisfied_dep's start ran its metadata phase:
            // PackageDb::record_show_unsatisfied_dep), so
            // `mreasons = ["corruption"]`. corrupt_matches lists a
            // cpv only when the atom's repository scope has no usable
            // candidate for it.
            for (identity, _) in corrupt.iter().filter(|(identity, _)| identity.cpv == cpv) {
                candidates.push(MaskedCandidate {
                    cpv: cpv.clone(),
                    repo: identity.repository.clone().unwrap_or_default(),
                    reasons: vec!["corruption".to_string()],
                    mask_atom: None,
                    eapi_masked: false,
                });
            }
            let Some(metadata) = ebuild_metadata(self.available, &cpv) else {
                continue;
            };
            // Portage get_mask_info: an unsupported EAPI builds no Package;
            // its only reason is `EAPI <eapi>` (no package.mask or keywords).
            let eapi = metadata.eapi.as_deref().unwrap_or("0");
            let unsupported_eapi = !SUPPORTED_EAPIS.contains(&eapi.trim());
            let invalid = !unsupported_eapi
                && matches!(
                    self.metadata_policy_rejection(&cpv, metadata),
                    Some(PolicyRejection::InvalidMetadata(_))
                );
            if !unsupported_eapi && !invalid && !metadata.matches_atom(&cpv, &structural) {
                continue;
            }
            if unsupported_eapi {
                candidates.push(MaskedCandidate {
                    cpv: cpv.clone(),
                    repo: metadata.repo.clone().unwrap_or_default(),
                    reasons: vec![format!("EAPI {eapi}")],
                    mask_atom: None,
                    eapi_masked: true,
                });
                continue;
            }
            let (reasons, mask_atom) = self.get_masking_status(&cpv, metadata, false)?;
            if reasons.is_empty() {
                // An unmasked match that fails the USE deps is a
                // `missing_use` package, not a masked one.
                // (`not pkg.iuse.is_valid_flag(atom.unevaluated_atom.use.required)
                // or atom.violated_conditionals(...)`): a flag without a
                // default that Package._iuse.is_valid_flag rejects (neither
                // IUSE nor implicit IUSE) counts too.
                let valid_iuse = self.params.valid_iuse_flags(metadata);
                let missing_required_iuse = unevaluated.parsed_use_deps().is_some_and(|deps| {
                    deps.tokens.iter().any(|token| {
                        token.default.is_none() && !valid_iuse.contains(token.name.as_str())
                    })
                });
                let fails_use = unevaluated.use_deps.is_some()
                    && (missing_required_iuse
                        || self.selected_use(&cpv).is_some_and(|use_enabled| {
                            !self.matches_with_use(&cpv, &atom, &use_enabled)
                        }));
                if fails_use {
                    continue;
                }
                // `_show_unsatisfied_dep` appends a matching package that
                // nothing masks to masked_packages with no reasons, so it is
                // listed as "(masked by: )".
            }
            candidates.push(MaskedCandidate {
                cpv: cpv.clone(),
                repo: metadata.repo.clone().unwrap_or_default(),
                reasons,
                mask_atom,
                eapi_masked: false,
            });
        }
        if self.params.binary.mode != BinarySelectionMode::Disabled {
            self.masked_binaries(&structural, &atom, &unevaluated, &mut candidates)?;
        }
        (!candidates.is_empty()).then_some(candidates)
    }

    /// `get_masking_status` of `metadata` (getmaskingstatus.py:146-185) as
    /// `masked_report` lists it: `package.mask`, the invalid LICENSE,
    /// PROPERTIES and RESTRICT strings, the KEYWORDS reason, then
    /// `invalid: ...` metadata, with the package.mask atom. `None` for a
    /// policy mask without a rendered reason.
    fn get_masking_status(
        &self,
        cpv: &str,
        metadata: &PackageMetadata,
        binary: bool,
    ) -> Option<(Vec<String>, Option<String>)> {
        let rejection = if binary {
            self.binary_metadata_policy_rejection(cpv, metadata)
        } else {
            self.metadata_policy_rejection(cpv, metadata)
        };
        let mut reasons = Vec::new();
        let mask_atom = self.mask_atom_for(cpv, metadata);
        if mask_atom.is_some() {
            reasons.push("package.mask".to_string());
        }
        // _getmaskingstatus (getmaskingstatus.py:146-185): _getMissingLicenses,
        // _getMissingProperties and _getMissingRestrict each start with
        // `use_reduce(v, matchall=1, flat=True)` (LicenseManager.py:188,
        // config.py:2557, :2610), and its InvalidDependString becomes
        // `_MaskReason("invalid", "KEY: " + str(e))`, after package.mask
        // and before the KEYWORDS reason.
        for (key, _) in USE_CONDITIONAL_MISC_KEYS {
            let value = metadata.raw(key).unwrap_or_default();
            let options = UseReduceOptions {
                matchall: true,
                ..UseReduceOptions::default()
            };
            if let Err(error) = use_reduce_checked(value, &options) {
                reasons.push(format!("{key}: {}", error.message));
            }
        }
        if !self.params.keyword_visible(cpv, metadata) {
            reasons.push(self.params.keyword_mask_reason(metadata));
        }
        match rejection {
            // get_masking_status: `for msg_type, msgs in pkg.invalid.items():
            // for msg in msgs: mreasons.append("invalid: %s" % msg)`.
            Some(PolicyRejection::InvalidMetadata(invalid)) => reasons.extend(
                invalid
                    .iter()
                    .map(|entry| format!("invalid: {}", entry.message)),
            ),
            // Only invalid metadata has a reason rendered here; any other
            // policy mask keeps the plain report.
            Some(PolicyRejection::Other(_)) => return None,
            None => {}
        }
        Some((reasons, mask_atom))
    }

    /// The bintree pass of `_show_unsatisfied_dep`'s masked_packages walk
    /// (depgraph.py:6535-6717): `bindb.match(atom.without_use)` (the slot
    /// and repo filter here), each instance newest first, after the
    /// porttree's; show_masked_packages lists one entry per `cpv::repo`
    /// (depgraph.py:12635-12645). A binary package nothing else masks gets
    /// the reason its selection was passed over (:6660-6693): "use flag
    /// configuration mismatch" or "changed deps"; under
    /// --use-ebuild-visibility=y, "ebuild not available" without an ebuild
    /// or the ebuild's own masking status (:6694-6713). The
    /// `self._rebuild.rebuild_list` branch (:6660-6669) is not reachable:
    /// the resolver's rebuild lists are not kept per (root, slot atom).
    fn masked_binaries(
        &self,
        structural: &Atom,
        atom: &Atom,
        unevaluated: &Atom,
        candidates: &mut Vec<MaskedCandidate>,
    ) -> Option<()> {
        let binary = &self.params.binary;
        let mut instances = binary.candidates.matching(structural);
        instances.sort_by(|left, right| {
            crate::version::cpv_cmp(&left.cpv, &right.cpv)
                .then_with(|| left.build_time().cmp(&right.build_time()))
        });
        let use_ebuild_visibility = binary.ebuild_visibility == EbuildVisibility::Enforce;
        for candidate in instances.into_iter().rev() {
            let cpv = &candidate.cpv;
            let metadata = &candidate.metadata;
            let repo = metadata.repo.clone().unwrap_or_default();
            if candidates
                .iter()
                .any(|shown| shown.cpv == *cpv && shown.repo == repo)
            {
                continue;
            }
            let eapi = metadata.eapi.as_deref().unwrap_or("0");
            if !SUPPORTED_EAPIS.contains(&eapi.trim()) {
                candidates.push(MaskedCandidate {
                    cpv: cpv.clone(),
                    repo,
                    reasons: vec![format!("EAPI {eapi}")],
                    mask_atom: None,
                    eapi_masked: true,
                });
                continue;
            }
            let (mut reasons, mut mask_atom) = self.get_masking_status(cpv, metadata, true)?;
            if reasons.is_empty() {
                let valid_iuse = self.params.valid_iuse_flags(metadata);
                let missing_required_iuse = unevaluated.parsed_use_deps().is_some_and(|deps| {
                    deps.tokens.iter().any(|token| {
                        token.default.is_none() && !valid_iuse.contains(token.name.as_str())
                    })
                });
                let built_use: BTreeSet<String> = metadata.use_enabled.iter().cloned().collect();
                if unevaluated.use_deps.is_some()
                    && (missing_required_iuse || !self.matches_with_use(cpv, atom, &built_use))
                {
                    continue;
                }
            }
            if reasons.is_empty() {
                let myeb = ebuild_metadata(self.available, cpv).filter(|ebuild| {
                    binary.mode != BinarySelectionMode::Only
                        && self.ebuild_copy_visible(cpv, ebuild)
                });
                if self.binary_use_mismatch(cpv, metadata, myeb).is_some() {
                    reasons.push("use flag configuration mismatch".to_string());
                } else if binary.changed_deps_rejects() && self.changed_deps(cpv, metadata) {
                    reasons.push("changed deps".to_string());
                }
            }
            if reasons.is_empty() && use_ebuild_visibility {
                match ebuild_metadata(self.available, cpv) {
                    None => reasons.push("ebuild not available".to_string()),
                    Some(ebuild) if !self.ebuild_copy_visible(cpv, ebuild) => {
                        let (ebuild_reasons, ebuild_mask_atom) =
                            self.get_masking_status(cpv, ebuild, false)?;
                        reasons = ebuild_reasons;
                        mask_atom = ebuild_mask_atom;
                    }
                    Some(_) => {}
                }
            }
            candidates.push(MaskedCandidate {
                cpv: cpv.clone(),
                repo,
                reasons,
                mask_atom,
                eapi_masked: false,
            });
        }
        Some(())
    }

    /// The first `package.mask` atom masking `cpv` (Portage's
    /// `config._getMaskAtom`), when it is masked.
    fn mask_atom_for(&self, cpv: &str, metadata: &PackageMetadata) -> Option<String> {
        if !self.package_mask_matches(cpv, metadata) {
            return None;
        }
        let cp = crate::version::split_cpv(cpv).0;
        let first = |masks: &[String]| {
            masks
                .iter()
                .filter(|mask| policy_text_may_match_cp(mask, &cp))
                .find(|mask| self.policy_atom_matches(mask, cpv, metadata))
                .cloned()
        };
        if let Some(repository) = metadata.repo.as_deref()
            && self.params.repository_policy.get(repository).is_some()
            && let Ok(policy) = self
                .params
                .repository_policy
                .effective_masks(repository, &self.params.profile_policy)
        {
            return first(&policy.package_mask);
        }
        first(&self.params.masks)
    }

    /// The packages of `graph_installed` (installed nodes of a final graph)
    /// that `depgraph._add_pkg` puts in `_masked_installed`: an installed
    /// package `Package.visible` rejects, which for an installed package
    /// means `package.mask` (its KEYWORDS are not checked). Each carries the
    /// `get_masking_status` reasons `display_problems` prints for it.
    fn masked_installed(&self, graph_installed: &[String]) -> Vec<MaskedCandidate> {
        graph_installed
            .iter()
            .filter_map(|cpv| {
                let metadata = self.installed.metadata(cpv)?;
                if !self.package_mask_matches(cpv, metadata) {
                    return None;
                }
                Some(MaskedCandidate {
                    cpv: cpv.clone(),
                    repo: metadata.repo.clone().unwrap_or_default(),
                    reasons: vec!["package.mask".to_string()],
                    mask_atom: self.mask_atom_for(cpv, metadata),
                    eapi_masked: false,
                })
            })
            .collect()
    }

    /// True when `cpv` matches any configured `package.mask` atom.
    fn is_masked(&self, cpv: &str) -> bool {
        self.available
            .metadata(cpv)
            .is_some_and(|metadata| self.metadata_is_masked(cpv, metadata))
    }

    /// Whether package.mask hides `cpv` for this resolver: on the relaxed
    /// resolver of the `allow_package_masks` autounmask levels it does not
    /// (`_pkg_visibility_check` accepts a p_mask'ed package and records it in
    /// `_needed_p_mask_changes`).
    fn metadata_is_masked(&self, cpv: &str, metadata: &PackageMetadata) -> bool {
        !self.params.autounmask_package_masks && self.package_mask_matches(cpv, metadata)
    }

    /// True when a package.mask atom (not undone by package.unmask) matches
    /// `cpv`: `config._getMaskAtom`, the "p_mask" unmask hint of
    /// `_get_masking_status`.
    fn package_mask_matches(&self, cpv: &str, metadata: &PackageMetadata) -> bool {
        match self.repository_masks(metadata) {
            Some(masks) => masks.masked(cpv, metadata),
            None => self.params_masks.masked(cpv, metadata),
        }
    }

    /// The package's repository masks composed with the profile and user
    /// masks (`RepositoryPolicySet::effective_masks`), built once per
    /// repository; `None` when the repository has no policy of its own.
    fn repository_masks(&self, metadata: &PackageMetadata) -> Option<Rc<PreparedMasks>> {
        let repository = metadata.repo.as_deref()?;
        if let Some(cached) = self.repository_masks.borrow().get(repository) {
            return cached.clone();
        }
        let prepared = self
            .params
            .repository_policy
            .effective_masks(repository, &self.params.profile_policy)
            .ok()
            .map(|policy| {
                Rc::new(PreparedMasks::new(
                    &policy.package_mask,
                    &policy.package_unmask,
                ))
            });
        self.repository_masks
            .borrow_mut()
            .insert(repository.to_string(), prepared.clone());
        prepared
    }

    fn policy_atom_matches(&self, atom: &str, cpv: &str, metadata: &PackageMetadata) -> bool {
        Atom::parse_with_options(atom, POLICY_ATOM_OPTIONS)
            .ok()
            .is_some_and(|atom| metadata.matches_atom(cpv, &atom))
    }

    fn policy_rejection(&self, cpv: &str) -> Option<PolicyRejection> {
        let metadata = self.available.metadata(cpv)?;
        let rejections = &self.package_caches(cpv).rejections;
        if let Some(cached) = rejections.borrow().get(cpv) {
            return cached.clone();
        }
        let rejection = self.metadata_policy_rejection(cpv, metadata);
        rejections
            .borrow_mut()
            .insert(cpv.to_string(), rejection.clone());
        rejection
    }

    fn metadata_policy_rejection(
        &self,
        cpv: &str,
        metadata: &PackageMetadata,
    ) -> Option<PolicyRejection> {
        let use_flags = if metadata.is_binary() {
            Rc::new(metadata.use_enabled.iter().cloned().collect())
        } else {
            self.effective_use_for(cpv, metadata)
        };
        let invalid = self
            .params
            .invalid_metadata_for(metadata, metadata.is_binary());
        self.metadata_policy_rejection_with_use(cpv, metadata, &use_flags, invalid)
    }

    fn binary_metadata_policy_rejection(
        &self,
        cpv: &str,
        metadata: &PackageMetadata,
    ) -> Option<PolicyRejection> {
        let use_flags = metadata.use_enabled.iter().cloned().collect();
        let invalid = self.params.invalid_metadata_for(metadata, true);
        self.metadata_policy_rejection_with_use(cpv, metadata, &use_flags, invalid)
    }

    /// dep_zapdeps' `all_use_unmasked` test for one atom (dep_check.py:
    /// 500-523): of the flags `atom.violated_conditionals(pkg_use_enabled(
    /// avail_pkg), avail_pkg.iuse.is_valid_flag)` keeps, one the atom needs
    /// enabled is in the package's use.mask, or one it needs disabled is in
    /// its use.force and not masked.
    pub(crate) fn use_change_masked_for(
        &self,
        cpv: &str,
        metadata: &PackageMetadata,
        current: &BTreeSet<String>,
        atom: &Atom,
    ) -> bool {
        let valid_iuse = self.params.valid_iuse_flags(metadata);
        let Some(use_dep) = atom.use_dep() else {
            return false;
        };
        let violated =
            use_dep.violated_conditionals(current, |flag| valid_iuse.contains(flag), None);
        let policy = self.package_use_policy(cpv, metadata);
        let (force, mask) = (&policy.force, &policy.masked);
        violated.enabled.iter().any(|flag| mask.contains(flag))
            || violated
                .disabled
                .iter()
                .any(|flag| force.contains(flag) && !mask.contains(flag))
    }

    /// True when an installed package's `Package.masks` is not False
    /// (`Package._eval_masks`, `_emerge/Package.py:443-496`): invalid
    /// metadata (validated as installed, `installed_invalid_metadata`),
    /// CHOST, an unsupported or deprecated EAPI, missing KEYWORDS,
    /// PROPERTIES, RESTRICT, package.mask or LICENSE. Unlike
    /// [`Self::installed_visible`] (`_eval_visibility`) this counts the masks
    /// an installed package's visibility ignores.
    pub(crate) fn installed_has_masks(&self, cpv: &str, metadata: &PackageMetadata) -> bool {
        let use_flags = metadata.use_enabled.iter().cloned().collect();
        let invalid = self.params.installed_invalid_metadata(metadata);
        !self.params.keyword_visible(cpv, metadata)
            || self.package_mask_matches(cpv, metadata)
            || self
                .metadata_policy_rejection_with_use(cpv, metadata, &use_flags, invalid)
                .is_some()
    }

    fn metadata_policy_rejection_with_use(
        &self,
        cpv: &str,
        metadata: &PackageMetadata,
        use_flags: &BTreeSet<String>,
        invalid: Vec<InvalidMetadata>,
    ) -> Option<PolicyRejection> {
        let other = |reason: String| Some(PolicyRejection::Other(reason));
        let accept_properties = package_acceptance(
            self.params.accept_properties.as_deref(),
            &self.params.profile_policy.package_properties,
            cpv,
            metadata,
        );
        let accept_restrict = package_acceptance(
            self.params.accept_restrict.as_deref(),
            &self.params.profile_policy.package_accept_restrict,
            cpv,
            metadata,
        );
        let accept_license = self.accepted_licenses(cpv, metadata);
        let eapi = metadata.eapi.as_deref().unwrap_or("0").trim();
        if !SUPPORTED_EAPIS.contains(&eapi) {
            other(format!("unsupported EAPI {eapi}"))
        } else if DEPRECATED_EAPIS.contains(&eapi) {
            other(format!("deprecated EAPI {eapi}"))
        } else if !invalid.is_empty() {
            Some(PolicyRejection::InvalidMetadata(invalid))
        } else if let (Some(expected), Some(actual)) =
            (self.params.chost.as_deref(), metadata.raw("CHOST"))
            && !actual.is_empty()
            && actual != expected
        {
            other(format!("CHOST {actual} is incompatible with {expected}"))
        } else if let Some(reason) = token_policy_rejection(
            metadata,
            "PROPERTIES",
            accept_properties.as_deref(),
            use_flags,
        ) {
            other(reason)
        } else if let Some(reason) =
            token_policy_rejection(metadata, "RESTRICT", accept_restrict.as_deref(), use_flags)
        {
            other(reason)
        } else {
            license_policy_rejection(metadata, accept_license.as_deref(), use_flags)
                .map(PolicyRejection::Other)
        }
    }

    /// The ACCEPT_LICENSE tokens (package.license applied, groups
    /// expanded) that apply to `cpv`.
    fn accepted_licenses(&self, cpv: &str, metadata: &PackageMetadata) -> Option<Vec<String>> {
        package_acceptance(
            self.params.accept_license.as_deref(),
            &self.params.profile_policy.package_license,
            cpv,
            metadata,
        )
        .map(|tokens| {
            self.params
                .profile_policy
                .expand_license_tokens(tokens.iter())
                .unwrap_or(tokens)
        })
    }

    /// `Package.visible` for an ebuild of the available db: accepted
    /// keywords, no policy rejection (EAPI, invalid metadata, CHOST,
    /// PROPERTIES, RESTRICT, LICENSE) and not package.mask'ed.
    pub(crate) fn ebuild_visible(&self, cpv: &str) -> bool {
        let Some(metadata) = self.available.metadata(cpv) else {
            return false;
        };
        let visibility = if self.params.use_overrides.contains_key(cpv) {
            &self.overridden_visibility
        } else {
            &*self.cache.visibility
        };
        if let Some(visible) = visibility.borrow().get(cpv) {
            return *visible;
        }
        let visible = self.params.keyword_visible(cpv, metadata)
            && self.policy_rejection(cpv).is_none()
            && !self.is_masked(cpv);
        visibility.borrow_mut().insert(cpv.to_string(), visible);
        visible
    }

    /// `_pkg_visibility_check` for one repository's copy of an ebuild
    /// (`Package.visible`: keywords, package.mask, license and the other
    /// metadata policies), which need not be the copy
    /// [`PackageDb::metadata`] shows for `cpv`.
    pub(crate) fn ebuild_copy_visible(&self, cpv: &str, metadata: &PackageMetadata) -> bool {
        self.params.keyword_visible(cpv, metadata)
            && self.metadata_policy_rejection(cpv, metadata).is_none()
            && !self.metadata_is_masked(cpv, metadata)
    }

    /// `Package.visible` for an installed package. `Package._eval_visiblity`
    /// ignores the CHOST, EAPI.deprecated, KEYWORDS, PROPERTIES and RESTRICT
    /// masks of an installed package, so only an unsupported EAPI, invalid
    /// metadata, package.mask and LICENSE hide it.
    pub(crate) fn installed_visible(&self, cpv: &str, metadata: &PackageMetadata) -> bool {
        let eapi = metadata.eapi.as_deref().unwrap_or("0").trim();
        let use_flags: BTreeSet<String> = metadata.use_enabled.iter().cloned().collect();
        SUPPORTED_EAPIS.contains(&eapi)
            && self.params.installed_invalid_metadata(metadata).is_empty()
            && !self.metadata_is_masked(cpv, metadata)
            && license_policy_rejection(
                metadata,
                self.accepted_licenses(cpv, metadata).as_deref(),
                &use_flags,
            )
            .is_none()
    }

    fn rejected_candidate(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
        pins: &BTreeMap<SlotKey, String>,
    ) -> Option<(String, String)> {
        let mut matches = self.matching_available_for(atom, required_iuse);
        matches.retain(|cpv| {
            self.available
                .metadata(cpv)
                .map(|metadata| self.params.keyword_visible(cpv, metadata))
                .unwrap_or(false)
                && !self.is_masked(cpv)
        });
        matches.retain(|cpv| {
            let key = package_slot_key(self.available, cpv);
            pins.get(&key).is_none_or(|pinned| cpv == pinned)
        });
        // An ebuild whose metadata Package._validate_deps finds invalid is
        // only masked (get_masking_status: `invalid: ...`): with nothing else
        // selectable the atom is unsatisfied and _show_unsatisfied_dep prints
        // the masked-packages report, so it is not a policy failure here.
        matches
            .into_iter()
            .rev()
            .find_map(|cpv| match self.policy_rejection(&cpv)? {
                PolicyRejection::InvalidMetadata(_) => None,
                PolicyRejection::Other(reason) => Some((cpv, reason)),
            })
    }

    fn validate_policy(&self) -> Result<(), String> {
        for (kind, atoms) in [
            ("package.mask", &self.params.masks),
            ("package.unmask", &self.params.unmasks),
        ] {
            for atom in atoms {
                Atom::parse_with_options(atom, POLICY_ATOM_OPTIONS)
                    .map_err(|error| format!("invalid {kind} atom {atom:?}: {error}"))?;
            }
        }
        for name in self.params.profile_policy.license_groups.keys() {
            self.params
                .profile_policy
                .expand_license_tokens([format!("@{name}")])
                .map_err(|error| error.to_string())?;
        }
        if let Some(tokens) = self.params.accept_license.as_deref() {
            self.params
                .profile_policy
                .expand_license_tokens(tokens.iter())
                .map_err(|error| error.to_string())?;
        }
        for rule in &self.params.profile_policy.package_license {
            self.params
                .profile_policy
                .expand_license_tokens(rule.values.iter())
                .map_err(|error| error.to_string())?;
        }
        for (kind, tokens, rules) in [
            (
                "ACCEPT_PROPERTIES",
                self.params.accept_properties.as_deref(),
                self.params.profile_policy.package_properties.as_slice(),
            ),
            (
                "ACCEPT_RESTRICT",
                self.params.accept_restrict.as_deref(),
                self.params
                    .profile_policy
                    .package_accept_restrict
                    .as_slice(),
            ),
        ] {
            if let Some(token) = tokens
                .unwrap_or_default()
                .iter()
                .chain(rules.iter().flat_map(|rule| &rule.values))
                .find(|token| token.starts_with('@') || token.starts_with("-@"))
            {
                return Err(format!("unsupported {kind} group {token}"));
            }
        }
        Ok(())
    }

    fn source_metadata(&self, cpv: &str) -> Option<&PackageMetadata> {
        ebuild_metadata(self.available, cpv)
    }

    /// The metadata whose dependencies an installed package contributes.
    ///
    /// Mirrors Portage's `FakeVartree._apply_dynamic_deps` (dynamic deps are
    /// on unless `--dynamic-deps=n`): when the repository still has an ebuild
    /// for the installed cpv, its dependency keys, EAPI and KEYWORDS replace
    /// the installed ones, while the installed USE and IUSE stay. Built
    /// `:slot/sub-slot=` atoms of the installed package are appended to the
    /// live dependency strings (`find_built_slot_operator_atoms`); when the
    /// live EAPI has no slot operators, or either EAPI is unsupported, the
    /// installed metadata is kept.
    pub(crate) fn installed_dependency_metadata(&self, cpv: &str) -> Option<PackageMetadata> {
        self.installed_dependency_metadata_shared(cpv)
            .map(|metadata| (*metadata).clone())
    }

    /// What `GraphBuilder::continue_complete_walk` reads of an installed
    /// package, computed once per cpv: `_add_pkg_deps`' `deps` tuple
    /// (depgraph.py:4268-4306), RDEPEND, IDEPEND, PDEPEND, DEPEND, BDEPEND,
    /// each reduced with the built USE (`_pkg_use_enabled`,
    /// depgraph.py:7707-7708). IDEPEND's priority is `installtime=True,
    /// runtime=True`; no ignore_priority filter of DepPriorityNormalRange or
    /// DepPrioritySatisfiedRange reads installtime, so it orders like a
    /// runtime dependency. `_add_pkg_deps` ignores a built package's
    /// build-time deps unless the "bdeps" param is "y" or "auto".
    fn installed_walk_deps(&self, cpv: &str) -> Option<Rc<InstalledWalkDeps>> {
        if let Some(deps) = self.walk_deps.borrow().get(cpv) {
            return deps.clone();
        }
        let deps = self.compute_installed_walk_deps(cpv).map(Rc::new);
        self.walk_deps
            .borrow_mut()
            .insert(cpv.to_string(), deps.clone());
        deps
    }

    fn compute_installed_walk_deps(&self, cpv: &str) -> Option<InstalledWalkDeps> {
        const ADD_PKG_DEPS_ORDER: [(&str, DependencyKind); 5] = [
            ("RDEPEND", DependencyKind::Rdepend),
            ("IDEPEND", DependencyKind::Rdepend),
            ("PDEPEND", DependencyKind::Pdepend),
            ("DEPEND", DependencyKind::Depend),
            ("BDEPEND", DependencyKind::Bdepend),
        ];
        let metadata = self.installed_dependency_metadata_shared(cpv)?;
        let parent_use = self
            .params
            .built_use_enabled(self.installed.metadata(cpv).unwrap_or(&metadata));
        let use_list: Vec<&str> = parent_use.iter().map(String::as_str).collect();
        let options = UseReduceOptions {
            uselist: &use_list,
            ..UseReduceOptions::default()
        };
        let deps = ADD_PKG_DEPS_ORDER
            .into_iter()
            .filter(|(key, kind)| {
                self.params.dep_keys.iter().any(|dep_key| dep_key == key)
                    && (self.params.built_build_deps
                        || !matches!(kind, DependencyKind::Depend | DependencyKind::Bdepend))
            })
            .filter_map(|(key, kind)| {
                let reduced = use_reduce(metadata.raw(key)?, &options).ok()?;
                Some((kind, reduced))
            })
            .collect();
        Some(InstalledWalkDeps {
            deps,
            parent_use,
            atoms: RefCell::default(),
        })
    }

    /// [`Self::installed_dependency_metadata`], computed once per cpv.
    fn installed_dependency_metadata_shared(&self, cpv: &str) -> Option<Rc<PackageMetadata>> {
        if let Some(metadata) = self.dynamic_metadata.borrow().get(cpv) {
            return metadata.clone();
        }
        let metadata = self.compute_installed_dependency_metadata(cpv).map(Rc::new);
        self.dynamic_metadata
            .borrow_mut()
            .insert(cpv.to_string(), metadata.clone());
        metadata
    }

    fn compute_installed_dependency_metadata(&self, cpv: &str) -> Option<PackageMetadata> {
        let installed = self.vardb.metadata(cpv)?;
        if !self.params.dynamic_deps {
            return Some(installed.clone());
        }
        let live =
            ebuild_metadata(self.portdb, cpv).filter(|live| match (&installed.repo, &live.repo) {
                (Some(installed_repo), Some(live_repo)) => installed_repo == live_repo,
                _ => true,
            });
        let Some(live) = live else {
            return Some(installed.clone());
        };
        let installed_eapi = installed.eapi.as_deref().unwrap_or("0");
        let live_eapi = live.eapi.as_deref().unwrap_or("0");
        if !SUPPORTED_EAPIS.contains(&installed_eapi) || !SUPPORTED_EAPIS.contains(&live_eapi) {
            return Some(installed.clone());
        }
        let use_list: Vec<&str> = installed.use_enabled.iter().map(String::as_str).collect();
        let options = UseReduceOptions {
            uselist: &use_list,
            ..UseReduceOptions::default()
        };
        let mut built_atoms: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        if eapi_supports_slot_operator(installed_eapi) {
            for key in DYNAMIC_DEP_KEYS {
                let Some(dep_str) = installed.raw(key) else {
                    continue;
                };
                let Ok(reduced) = use_reduce(dep_str, &options) else {
                    continue;
                };
                let mut atoms = Vec::new();
                collect_all_atoms(&reduced, &mut atoms);
                let built: Vec<String> = atoms
                    .iter()
                    .filter(|atom| atom.slot_operator() == Some("=") && atom.sub_slot().is_some())
                    .map(ToString::to_string)
                    .collect();
                if !built.is_empty() {
                    built_atoms.insert(key, built);
                }
            }
        }
        if !built_atoms.is_empty() && !eapi_supports_slot_operator(live_eapi) {
            return Some(installed.clone());
        }
        let mut merged = installed.clone();
        for key in DYNAMIC_DEP_KEYS {
            let mut value = live.raw(key).unwrap_or_default().to_string();
            if let Some(built) = built_atoms.get(key) {
                value.push(' ');
                value.push_str(&built.join(" "));
            }
            merged.deps.insert(key.to_string(), value);
        }
        merged.eapi = live.eapi.clone();
        merged.keywords = live.keywords.clone();
        Some(merged)
    }

    /// The "selective" depgraph param (create_depgraph_params.py:145-155):
    /// --update, --newuse, --noreplace, --changed-deps or --selective; not
    /// --rebuilt-binaries or FEATURES=buildpkg-proactive.
    fn selective_target(&self) -> bool {
        if self.params.selective_dropped {
            return false;
        }
        self.params.update
            || self.params.selective
            || self.params.noreplace
            || self.params.newuse
            || self.params.changed_deps
    }

    /// `atom.match(pkg)` for a `_parent_atoms` entry: the evaluated atom
    /// against the package's own USE, and every flag of
    /// `atom.unevaluated_atom.use.required` in its IUSE (`match_from_list`'s
    /// missing_iuse check).
    pub(crate) fn parent_atom_matches(
        &self,
        entry: &crate::slot_conflict::ParentAtom,
        cpv: &str,
        installed: bool,
    ) -> bool {
        self.parent_atom_matches_using(entry, cpv, installed, PackageUse::Own)
    }

    /// `atom.match(pkg.with_use(self._pkg_use_enabled(pkg)))` for a
    /// `_parent_atoms` entry: like [`Self::parent_atom_matches`], but an
    /// ebuild's USE includes the autounmask USE changes recorded for it
    /// (`_pkg_use_enabled`, depgraph.py:7697-7716; a built package keeps its
    /// own USE, :7707-7708). `_solve_non_slot_operator_slot_conflicts`
    /// matches the conflict packages this way (depgraph.py:1931).
    pub(crate) fn parent_atom_matches_enabled(
        &self,
        entry: &crate::slot_conflict::ParentAtom,
        cpv: &str,
        installed: bool,
    ) -> bool {
        self.parent_atom_matches_using(entry, cpv, installed, PackageUse::Enabled)
    }

    fn parent_atom_matches_using(
        &self,
        entry: &crate::slot_conflict::ParentAtom,
        cpv: &str,
        installed: bool,
        package_use: PackageUse,
    ) -> bool {
        // An installed graph package is a vardb (FakeVartree) package, which
        // runtime_pkg_mask does not remove (`vardb`).
        let db = if installed {
            self.vardb
        } else {
            self.available
        };
        let Some(metadata) = db.metadata(cpv) else {
            return false;
        };
        let required = entry
            .unevaluated
            .use_dep()
            .map(|use_dep| use_dep.required)
            .unwrap_or_default();
        let valid = if installed || metadata.is_binary() {
            metadata.valid_iuse(true)
        } else {
            self.params.valid_iuse_flags(metadata)
        };
        required.iter().all(|flag| valid.contains(flag.as_str()))
            && self.package_matches_using(&entry.atom, cpv, installed, package_use)
    }

    /// The `DependencyArg` `_resolve` selects argument `atom` for: its
    /// AtomArg when it is a command-line atom, else the SetArg of its set.
    fn argument_parent(&self, atom: &Atom) -> ArgumentParent {
        if !self.params.argument_atoms.contains(atom)
            && let Some((_, set)) = self
                .params
                .set_argument_atoms
                .iter()
                .find(|(set_atom, _)| set_atom == atom)
        {
            return ArgumentParent::Set(set.clone());
        }
        if !self.params.argument_atoms.contains(atom)
            && self.auto_replace_atoms.borrow().contains(atom)
        {
            return ArgumentParent::Set(AUTO_REPLACE_INSTALLED_SET.to_string());
        }
        ArgumentParent::Atom(atom_to_request(atom))
    }

    /// Whether something installed may stand in for the argument `atom`
    /// (a command-line or set atom being selected): a package.provided entry,
    /// or an installed package (with `required_iuse`) that
    /// `_want_installed_pkg` accepts. A package.provided entry is not a
    /// Package, so `_want_installed_pkg` never sees it; depgraph._resolve
    /// records such an argument in `_pprovided_args` and goes on.
    /// `greedy_atoms` and `visible` are as in `arguments_for_package`.
    /// Both the argument selection in `resolve_core` and
    /// `GraphBuilder::expand_atom` decide with this one rule.
    fn installed_wanted_for_argument(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
        greedy_atoms: &[(Atom, ArgumentParent)],
        visible: &dyn Fn(&Atom) -> Vec<(String, bool)>,
    ) -> bool {
        self.package_provided_satisfies(atom)
            || self
                .installed_matches_for(atom, required_iuse)
                .iter()
                .any(|cpv| self.want_installed_pkg(cpv, greedy_atoms, visible))
    }

    /// Portage `depgraph._want_installed_pkg(pkg)` (depgraph.py:7319-7330)
    /// for the installed package `cpv`:
    ///
    /// ```text
    /// if self._frozen_config.excluded_pkgs.findAtomForPackage(pkg, ...):
    ///     return True
    /// arg = False
    /// try:
    ///     for arg, atom in self._iter_atoms_for_pkg(pkg):
    ///         if arg.force_reinstall:
    ///             return False
    /// except InvalidDependString:
    ///     pass
    /// if "selective" in self._dynamic_config.myparams:
    ///     return True
    /// return not arg
    /// ```
    ///
    /// Every kind of argument counts (SetArg included): the AtomArg/PackageArg
    /// filter belongs to `_is_argument` only. `excluded_pkgs` (--exclude) is
    /// the installed cpvs Session found it matching
    /// ([`ResolveParams::excluded_installed`]). Session applies
    /// --reinstall-atoms itself; the `force_reinstall` argument here is
    /// `@__auto_slot_operator_replace_installed__`.
    fn want_installed_pkg(
        &self,
        cpv: &str,
        greedy_atoms: &[(Atom, ArgumentParent)],
        visible: &dyn Fn(&Atom) -> Vec<(String, bool)>,
    ) -> bool {
        // `if self._frozen_config.excluded_pkgs.findAtomForPackage(pkg, ...):
        // return True` (depgraph.py:7314-7317).
        if self.params.excluded_installed.contains(cpv) {
            return true;
        }
        // Only `@__auto_slot_operator_replace_installed__` is a
        // force_reinstall argument.
        if !self.auto_replace_atoms.borrow().is_empty()
            && self
                .arguments_for_package(cpv, true, greedy_atoms, visible)
                .iter()
                .any(|(_, argument)| is_force_reinstall(argument))
        {
            return false;
        }
        self.selective_target()
            || self
                .arguments_for_package(cpv, true, greedy_atoms, visible)
                .is_empty()
    }

    /// Portage `depgraph._iter_atoms_for_pkg(pkg)` (depgraph.py:4988-5012):
    /// every `(atom, arg)` it yields for the package `cpv` (from the installed
    /// db when `installed`). It walks `depgraph_sets.atoms`, the atoms of
    /// every argument: the command-line atoms (AtomArg), the `_greedy_slots`
    /// atoms select_files wraps in their own AtomArg (`greedy_atoms`, each
    /// with that AtomArg), and the set members (SetArg). `visible(atom)` is
    /// `_visible_pkgs[root].match_pkgs(atom)` as `(cpv, installed)` pairs.
    /// The port has no PackageArg targets (file arguments), so
    /// `if isinstance(arg, PackageArg) and arg.package != pkg: continue`
    /// (:5010) has nothing to drop. The new-style virtual skip
    /// `if atom.cp != pkg.cp and self._have_new_virt(pkg.root, atom.cp):
    /// continue` (:4992) cannot fire: `iterAtomsForPackage` only yields atoms
    /// from `self._atommap.get(cp)` with `cp = cpv_getkey(pkg.cpv)`
    /// (_sets/base.py:146-153), so `atom.cp == pkg.cp` always.
    fn arguments_for_package(
        &self,
        cpv: &str,
        installed: bool,
        greedy_atoms: &[(Atom, ArgumentParent)],
        visible: &dyn Fn(&Atom) -> Vec<(String, bool)>,
    ) -> Vec<(Atom, ArgumentParent)> {
        let cp = crate::version::split_cpv(cpv).0;
        let cp = cp.split_once('/');
        let yielded = |atom: &Atom| {
            cp == Some((atom.category.as_str(), atom.package.as_str()))
                && self.atom_yielded_for_package(atom, cpv, installed, visible)
        };
        let mut arguments: Vec<(Atom, ArgumentParent)> = Vec::new();
        for atom in &self.params.argument_atoms {
            if yielded(atom) {
                arguments.push((atom.clone(), ArgumentParent::Atom(atom_to_request(atom))));
            }
        }
        for (atom, argument) in greedy_atoms {
            if yielded(atom) {
                arguments.push((atom.clone(), argument.clone()));
            }
        }
        for (atom, set) in &self.params.set_argument_atoms {
            if yielded(atom) {
                arguments.push((atom.clone(), ArgumentParent::Set(set.clone())));
            }
        }
        for atom in self.auto_replace_atoms.borrow().iter() {
            if yielded(atom) {
                arguments.push((
                    atom.clone(),
                    ArgumentParent::Set(AUTO_REPLACE_INSTALLED_SET.to_string()),
                ));
            }
        }
        arguments
    }

    /// One argument atom of `depgraph._iter_atoms_for_pkg(pkg)`:
    /// - `depgraph_sets.atoms.iterAtomsForPackage(pkg)` (:4991) matches with
    ///   `match_from_list(atom, [pkg])`, which checks the atom's USE deps
    ///   against `pkg.use.enabled`: the configured USE of an ebuild (not an
    ///   autounmask change, which lives in `_needed_use_config_changes`), the
    ///   built USE of an installed or binary package.
    /// - the atom is skipped when `_visible_pkgs[root].match_pkgs(atom)`,
    ///   walked in descending order, holds a package of the atom's cp in
    ///   another slot above `pkg` (`higher_slot`, :4994-5008); the walk stops
    ///   at the first package `pkg >= visible_pkg`.
    fn atom_yielded_for_package(
        &self,
        atom: &Atom,
        cpv: &str,
        installed: bool,
        visible: &dyn Fn(&Atom) -> Vec<(String, bool)>,
    ) -> bool {
        if !self.package_matches_with_own_use(atom, cpv, installed) {
            return false;
        }
        let db = if installed {
            self.vardb
        } else {
            self.available
        };
        let slot = package_slot_key(db, cpv);
        let mut visible = visible(atom);
        visible.sort_by(|(left, _), (right, _)| crate::version::cpv_cmp(right, left));
        for (visible_cpv, visible_installed) in visible {
            if crate::version::split_cpv(&visible_cpv).0 != atom.cp() {
                continue;
            }
            if crate::version::cpv_cmp(cpv, &visible_cpv) != std::cmp::Ordering::Less {
                break;
            }
            let visible_db = if visible_installed {
                self.installed
            } else {
                self.available
            };
            if package_slot_key(visible_db, &visible_cpv) != slot {
                return false;
            }
        }
        true
    }

    /// `match_from_list(atom, [pkg])` with the package's own USE (see
    /// `atom_yielded_for_package`).
    pub(crate) fn package_matches_with_own_use(
        &self,
        atom: &Atom,
        cpv: &str,
        installed: bool,
    ) -> bool {
        self.package_matches_using(atom, cpv, installed, PackageUse::Own)
    }

    /// `match_from_list(atom, [pkg])` with the USE `package_use` names.
    fn package_matches_using(
        &self,
        atom: &Atom,
        cpv: &str,
        installed: bool,
        package_use: PackageUse,
    ) -> bool {
        if installed {
            return self.vardb.cpv_matches_atom(cpv, atom);
        }
        // USE deps only narrow a match, so a package the atom without them
        // does not match is no match, and its USE need not be computed.
        let without_use;
        let structural = if atom.use_deps.is_some() {
            let mut bare = atom.clone();
            bare.use_deps = None;
            without_use = bare;
            &without_use
        } else {
            atom
        };
        if !self.available.cpv_matches_atom(cpv, structural) {
            return false;
        }
        let Some(metadata) = self.available.metadata(cpv) else {
            return false;
        };
        let use_enabled = if metadata.is_binary() {
            metadata.use_enabled.iter().cloned().collect()
        } else {
            let overrides = match package_use {
                PackageUse::Own => None,
                PackageUse::Enabled => self.params.use_overrides.get(cpv),
            };
            self.effective_use_with_overrides(cpv, metadata, overrides)
        };
        self.matches_with_use(cpv, atom, &use_enabled)
    }

    /// `_visible_pkgs[root].match_pkgs(atom)` as the resolve_core pre-check
    /// sees it. Portage fills `_visible_pkgs` only after
    /// `_select_pkg_highest_available` returns a visible package
    /// (`self._dynamic_config._visible_pkgs[pkg.root].cpv_inject(pkg)`,
    /// depgraph.py:7286-7288), so for one atom it holds what the selections
    /// so far injected. The pre-check only runs when no visible ebuild
    /// matches the atom, so its own selection is empty, and no package an
    /// earlier atom injected can match it either; the atom's own selection
    /// (with its own USE) therefore stands for the whole match_pkgs result.
    fn argument_selection_visible(&self, atom: &Atom) -> Vec<(String, bool)> {
        self.select_available_search_for(atom, &BTreeSet::new(), &BTreeMap::new(), &BTreeMap::new())
            .filter(|cpv| self.package_matches_with_own_use(atom, cpv, false))
            .map(|cpv| (cpv, false))
            .into_iter()
            .collect()
    }

    fn within_depth(&self, depth: usize) -> bool {
        self.params.deep || self.params.depth.is_some_and(|limit| depth <= limit)
    }

    fn reconsider_at_depth(&self, atom: &Atom, is_target: bool, depth: usize) -> bool {
        is_target
            || self.within_depth(depth)
            || self.params.changed_deps
            || self.params.rebuilt_binaries
            || self.params.binary.buildpkg_proactive
            // A `:=` dependency below the depth limit is reconsidered only
            // when Portage's slot-operator probes look at it: an installed
            // parent's built `:slot/sub-slot=` atom
            // (_slot_operator_update_probe), or an installed child whose
            // ebuild changed SLOT/sub-slot without a revbump
            // (_slot_change_probe). Otherwise it is subject to _too_deep like
            // any other dependency (_want_update_pkg), so the installed
            // child is kept.
            || (atom.slot_operator() == Some("=")
                && (atom.sub_slot().is_some() || self.slot_change_probe(atom)))
    }

    /// Portage's `depgraph._slot_change_probe`: an installed package
    /// matching `atom` whose same-version ebuild now has a different SLOT
    /// or sub-slot (a slot change without revbump, bug 456208) must be
    /// rebuilt.
    fn slot_change_probe(&self, atom: &Atom) -> bool {
        self.installed.match_atom(atom).iter().any(|cpv| {
            self.available.metadata(cpv).is_some()
                && package_slot_identity(self.installed, cpv)
                    != package_slot_identity(self.available, cpv)
        })
    }

    fn installed_deps_changed(&self, atom: &Atom) -> bool {
        self.installed.match_atom(atom).into_iter().any(|cpv| {
            // `pkg._raw_metadata`, "in order to avoid interaction with
            // --dynamic-deps" (depgraph.py:3216-3217): the vdb's own deps.
            let Some(installed) = self
                .vardb
                .metadata(&cpv)
                .or_else(|| self.installed.metadata(&cpv))
            else {
                return false;
            };
            self.changed_deps(&cpv, installed)
        })
    }

    fn rebuilt_binary_wanted(&self, available_cpv: &str, atom: &Atom) -> bool {
        if !self.params.rebuilt_binaries {
            return false;
        }
        let Some(binary) = self.available.metadata(available_cpv) else {
            return false;
        };
        if !binary.is_binary() {
            return false;
        }
        let Some(binary_time) = metadata_number(binary, "BUILD_TIME") else {
            return false;
        };
        self.installed
            .match_atom(atom)
            .into_iter()
            .any(|installed_cpv| {
                let installed_time = self
                    .installed
                    .metadata(&installed_cpv)
                    .and_then(|metadata| metadata_number(metadata, "BUILD_TIME"))
                    .unwrap_or_default();
                match self.params.rebuilt_binaries_timestamp {
                    Some(floor) => binary_time > installed_time && binary_time >= floor,
                    None => binary_time != installed_time,
                }
            })
    }

    /// The buildpkg-proactive test of `_wrapped_select_pkg_highest_available_imp`
    /// (depgraph.py:8081-8116): some binary package of `=myeb.cpv` has no
    /// masks, no `_reinstall_for_flags` difference against myeb and, under
    /// binpkg_changed_deps, no changed deps.
    fn compatible_cached_binary_exists(&self, cpv: &str) -> bool {
        let Some(myeb) = self.source_metadata(cpv) else {
            return false;
        };
        self.params
            .binary
            .candidates
            .iter()
            .filter(|candidate| candidate.cpv == cpv)
            .any(|candidate| {
                self.binary_visible(cpv, &candidate.metadata)
                    && self
                        .reinstall_for_flags_of_binary(cpv, &candidate.metadata, Some(myeb))
                        .is_none()
                    && !(self.params.binary.changed_deps_rejects()
                        && self.changed_deps(cpv, &candidate.metadata))
            })
    }

    /// `_pkg_visibility_check` for a binary package (depgraph.py:8035): its
    /// own KEYWORDS, the metadata policies (EAPI, invalid metadata, LICENSE,
    /// PROPERTIES, RESTRICT, CHOST) and package.mask.
    fn binary_visible(&self, cpv: &str, metadata: &PackageMetadata) -> bool {
        self.params.keyword_visible(cpv, metadata)
            && self
                .binary_metadata_policy_rejection(cpv, metadata)
                .is_none()
            && !self.metadata_is_masked(cpv, metadata)
    }

    /// The flags that make `_wrapped_select_pkg_highest_available_imp`
    /// ignore a binary package and continue with the next one
    /// (depgraph.py:8263-8331, recorded as ignored_binaries "respect_use"):
    ///
    /// ```python
    /// reinstall_use = "--newuse" in myopts or "--reinstall" in myopts
    /// respect_use = myparams.get("binpkg_respect_use") in ("y", "auto")
    /// ...
    /// elif reinstall_use or (not installed and respect_use):
    ///     iuses = pkg.iuse.all
    ///     old_use = self._pkg_use_enabled(pkg)
    ///     if myeb:
    ///         now_use = self._pkg_use_enabled(myeb)
    ///         forced_flags = set(chain(myeb.use.force, myeb.use.mask))
    ///     else:
    ///         pkgsettings.setcpv(pkg)
    ///         now_use = pkgsettings["PORTAGE_USE"].split()
    ///         forced_flags = set(chain(pkgsettings.useforce, pkgsettings.usemask))
    ///     cur_iuse = iuses
    ///     if myeb and not usepkgonly and not useoldpkg:
    ///         cur_iuse = myeb.iuse.all
    ///     reinstall_for_flags = self._reinstall_for_flags(
    ///         pkg, forced_flags, old_use, iuses, now_use, cur_iuse)
    /// ```
    ///
    /// The `--newrepo` and `--changed-slot` branches before it are not
    /// reachable: the port's ResolveParams have neither option. `myeb` is
    /// the ebuild the porttree pass selected (None under --usepkgonly).
    fn binary_use_mismatch(
        &self,
        cpv: &str,
        binary: &PackageMetadata,
        myeb: Option<&PackageMetadata>,
    ) -> Option<BTreeSet<String>> {
        if !(self.params.newuse || self.params.binary.respect_use) {
            return None;
        }
        self.reinstall_for_flags_of_binary(cpv, binary, myeb)
    }

    /// `_reinstall_for_flags` (depgraph.py:3149-3176) for a binary package
    /// against `myeb`, or, without one, against `config.setcpv(pkg)`: the
    /// configured USE of the binary package's own IUSE (its `+` defaults
    /// included; setcpv does not take the built USE, config.py:1816-1826,
    /// 2187-2233). `binpkg_respect_use = pkg.built and
    /// myparams.get("binpkg_respect_use") in ("y", "auto")`.
    fn reinstall_for_flags_of_binary(
        &self,
        cpv: &str,
        binary: &PackageMetadata,
        myeb: Option<&PackageMetadata>,
    ) -> Option<BTreeSet<String>> {
        let respect = self.params.binary.respect_use;
        let newuse = self.params.newuse && !self.params.changed_use_only;
        let changed_use = self.params.changed_use_only;
        // `if newuse or (binpkg_respect_use and not changed_use)` compares
        // IUSE too; `elif changed_use or binpkg_respect_use` only the
        // enabled flags.
        let changed_use_only = if newuse || (respect && !changed_use) {
            false
        } else if changed_use || respect {
            true
        } else {
            return None;
        };
        let configured;
        let (now_use, forced, cur_iuse) = match myeb {
            Some(myeb) => (
                self.effective_use_for(cpv, myeb),
                self.forced_flags_for(cpv, myeb),
                &myeb.iuse,
            ),
            None => {
                configured = binary_config_view(binary);
                (
                    self.effective_use_for(cpv, &configured),
                    self.forced_flags_for(cpv, &configured),
                    &binary.iuse,
                )
            }
        };
        let flags = reinstall_flags(
            &binary.iuse,
            &binary.use_enabled,
            cur_iuse,
            &now_use,
            &forced,
            changed_use_only,
        );
        (!flags.is_empty()).then_some(flags)
    }

    /// Portage's `depgraph._changed_deps` (depgraph.py:3195-3260) for a
    /// built package (binary or installed): its raw dependencies against
    /// those of the ebuild of its cpv (from its own repository first, else
    /// the first one), both reduced with the built USE, `:slot=` operators
    /// stripped to `:=` (strip_slots, dep/_slot_operator.py:11-21) and the
    /// libc provider atoms dropped (strip_libc_deps, dep/libc.py:50-81).
    /// The dependency keys are `Package._dep_keys` when the bdeps param is
    /// "y" or "auto", else `Package._runtime_keys` (Package.py:113-115).
    /// Without an ebuild nothing has changed.
    fn changed_deps(&self, cpv: &str, built: &PackageMetadata) -> bool {
        let ebuilds: Vec<&PackageMetadata> = self
            .portdb
            .candidates_for_cpv(cpv)
            .into_iter()
            .map(|candidate| &candidate.metadata)
            .filter(|metadata| !metadata.is_binary())
            .collect();
        let ebuild = ebuilds
            .iter()
            .copied()
            .find(|ebuild| built.repo.is_some() && ebuild.repo == built.repo)
            .or_else(|| ebuilds.first().copied());
        let Some(ebuild) = ebuild else {
            return false;
        };
        let keys: &[&str] = if self.params.built_build_deps {
            &["BDEPEND", "DEPEND", "IDEPEND", "PDEPEND", "RDEPEND"]
        } else {
            &["IDEPEND", "PDEPEND", "RDEPEND"]
        };
        let libc = self.libc_dep_cps();
        let use_list: Vec<&str> = built.use_enabled.iter().map(String::as_str).collect();
        let use_set: BTreeSet<String> = built.use_enabled.iter().cloned().collect();
        let options = UseReduceOptions {
            uselist: &use_list,
            ..UseReduceOptions::default()
        };
        let reduce = |metadata: &PackageMetadata| -> Option<Vec<Vec<Dep>>> {
            keys.iter()
                .map(|key| {
                    let mut reduced =
                        use_reduce(metadata.raw(key).unwrap_or_default(), &options).ok()?;
                    evaluate_token_conditionals(&mut reduced, &use_set);
                    strip_slots(&mut reduced);
                    reduced.retain(|node| match node {
                        Dep::Token(token) => {
                            Atom::parse_with_options(token, DEPENDENCY_ATOM_OPTIONS)
                                .map_or(true, |atom| !libc.contains(&atom.cp()))
                        }
                        Dep::Group(_) => true,
                    });
                    Some(reduced)
                })
                .collect()
        };
        // An InvalidDependString of the built package means changed; the
        // ebuild's would propagate out of _changed_deps, which the port
        // counts as changed too.
        match (reduce(built), reduce(ebuild)) {
            (Some(built), Some(unbuilt)) => built != unbuilt,
            _ => true,
        }
    }

    /// `find_libc_deps(vardb, False)` (dep/libc.py:10-46): the atoms
    /// `expand_new_virt(vardb, LIBC_PACKAGE_ATOM)` yields, as cps.
    fn libc_dep_cps(&self) -> BTreeSet<String> {
        expand_new_virt(self.vardb, "virtual/libc")
            .into_iter()
            .map(|atom| atom.cp())
            .collect()
    }

    fn selected_triggers_rebuild(&self, cpv: &str) -> bool {
        let policy = &self.params.rebuild;
        let Some(metadata) = self.available.metadata(cpv) else {
            return false;
        };
        if filter_list_matches(&policy.ignore, cpv, metadata) {
            return false;
        }
        let selected_slot = package_slot_key(self.available, cpv);
        let installed_in_slot: Vec<String> = self
            .installed
            .cpv_all()
            .into_iter()
            .filter(|installed| package_slot_key(self.installed, installed) == selected_slot)
            .collect();
        // _rebuild_config._needs_rebuild (depgraph.py:445-447): "if
        // dep_pkg.built or dep_root_slot in self.orig_rebuild_list: return
        // False", so a binary package is no reason to rebuild its parents.
        if !metadata.is_binary() {
            if policy.if_unbuilt {
                return true;
            }
            if policy.if_new_revision && !installed_in_slot.iter().any(|installed| installed == cpv)
            {
                return true;
            }
            if policy.if_new_version {
                let (_, selected_version) = crate::version::split_cpv(cpv);
                if selected_version.is_some_and(|selected| {
                    let selected = version_without_revision(&selected);
                    !installed_in_slot.iter().any(|installed| {
                        crate::version::split_cpv(installed)
                            .1
                            .is_some_and(|version| version_without_revision(&version) == selected)
                    })
                }) {
                    return true;
                }
            }
        }
        if policy.if_new_slot {
            let (cp, _) = crate::version::split_cpv(cpv);
            return self.installed.cpv_all().into_iter().any(|installed| {
                crate::version::split_cpv(&installed).0 == cp
                    && package_slot_key(self.installed, &installed) != selected_slot
            });
        }
        false
    }

    /// Decides whether an installed-satisfied dependency should be reconsidered
    /// for (re)installation under `--update`/`--newuse`/`--deep`:
    /// - `--update`: a higher visible available version exists.
    /// - `--newuse`: the available version's USE differs from the installed one.
    /// - `--deep`: always recurse (to evaluate the above transitively).
    ///
    /// `want_update(inst)` is `parent is None or _want_update_pkg(parent,
    /// inst)` for the installed package `inst` (see `installed_walk_end`).
    fn wants_reinstall(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
        pins: &BTreeMap<SlotKey, String>,
        rejected_versions: &BTreeMap<SlotKey, BTreeSet<String>>,
        want_update: &dyn Fn(&str) -> bool,
    ) -> bool {
        let follows_slot = atom.slot_operator() == Some("=");
        if !(self.params.update
            || self.params.newuse
            || self.params.deep
            || self.params.changed_deps
            || self.params.rebuilt_binaries
            || self.params.binary.buildpkg_proactive
            || follows_slot)
        {
            return false;
        }
        let Some(available_cpv) =
            self.select_available_search_for(atom, required_iuse, pins, rejected_versions)
        else {
            return false;
        };
        let installed = self.installed_matches_with_iuse(atom, required_iuse);

        if self.params.changed_deps && self.installed_deps_changed(atom) {
            return true;
        }

        if self.rebuilt_binary_wanted(&available_cpv, atom) {
            return true;
        }

        if self.params.binary.buildpkg_proactive
            && installed.iter().any(|cpv| cpv == &available_cpv)
            && !self.compatible_cached_binary_exists(&available_cpv)
        {
            return true;
        }

        // Portage replaces an installed package when the repository changes
        // SLOT/sub-slot metadata for the same CPV without a revision bump.
        if follows_slot
            && installed.iter().any(|installed_cpv| {
                installed_cpv == &available_cpv
                    && package_slot_identity(self.installed, installed_cpv)
                        != package_slot_identity(self.available, &available_cpv)
            })
        {
            return true;
        }

        if !(self.params.update || self.params.newuse || self.params.deep) {
            return false;
        }

        // _select_pkg_highest_available_imp compares flags at two points, and
        // nowhere else (depgraph.py):
        // 1. The selected ebuild against the installed package of the same
        //    cpv, `if not installed and not useoldpkg and cpv in
        //    vardb.match(atom)` ... `reinstall = True` (:8354-8373); the
        //    installed db is then skipped (`want_reinstall and
        //    matched_packages`, :7891-7896).
        // 2. Otherwise the installed db is walked (installed_walk_end) and
        //    only the package that ends the walk is compared with myeb, the
        //    selected ebuild, whatever slot either is in (:8276-8331).
        // An installed package in the ebuild's slot that is not the one
        // ending the walk is never compared.
        let walk_end = self.installed_walk_end(&installed, &available_cpv, want_update);
        if self.newuse_rejects_installed(&installed, &available_cpv, &walk_end) {
            return true;
        }
        match walk_end {
            // Every installed match was passed over (under --update: masked,
            // or its ebuild removed, masked or keyworded away, see
            // installed_walk_end): matched_packages holds only myeb, which is
            // returned (:8536), even a lower version or one in another slot.
            InstalledWalkEnd::Exhausted if !installed.is_empty() => return true,
            InstalledWalkEnd::Exhausted => {}
            // Under --update `portage.best` of myeb and the package that
            // ended the walk decides (:8518-8536); on a tie
            // `matched_packages[-1]`, the installed package, is kept. The
            // walk passed over higher installed versions the checks
            // rejected, so the comparison is with that package, not the
            // highest installed one.
            InstalledWalkEnd::Compared(inst) | InstalledWalkEnd::Excluded(inst)
                if self.params.update
                    && crate::version::cpv_cmp(&available_cpv, &inst)
                        == std::cmp::Ordering::Greater =>
            {
                return true;
            }
            InstalledWalkEnd::Compared(_) | InstalledWalkEnd::Excluded(_) => {}
        }

        // --deep alone recurses but only reinstalls when update/newuse fire.
        false
    }

    /// The installed matches of `atom` that have the IUSE its USE deps need.
    fn installed_matches_with_iuse(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
    ) -> Vec<String> {
        self.installed_matches(atom)
            .iter()
            .filter(|cpv| {
                self.installed.metadata(cpv).is_some_and(|metadata| {
                    metadata_has_required_iuse(metadata, required_iuse, true)
                })
            })
            .cloned()
            .collect()
    }

    /// Whether --newuse (`reinstall_use`) keeps every installed match of
    /// the atom out of matched_packages, so `_select_pkg_highest_available_imp`
    /// returns myeb, `available_cpv`. Two places compare flags
    /// (depgraph.py): myeb against the installed package of its own cpv,
    /// which sets `reinstall` (:8354-8373) so the installed db is skipped
    /// (`want_reinstall and matched_packages`, :7891-7896); otherwise the
    /// installed package that ends the walk against myeb, whatever slot
    /// either is in (`if reinstall_for_flags: ... break`, :8302-8331).
    fn newuse_rejects_installed(
        &self,
        installed: &[String],
        available_cpv: &str,
        walk_end: &InstalledWalkEnd,
    ) -> bool {
        if !self.params.newuse {
            return false;
        }
        if installed.iter().any(|inst| inst == available_cpv)
            && self.reinstall_for_flags(available_cpv, available_cpv)
        {
            return true;
        }
        matches!(walk_end, InstalledWalkEnd::Compared(inst)
            if self.reinstall_for_flags(inst, available_cpv))
    }

    /// Whether a `:=` dependency beyond the update depth is left
    /// unsatisfied by the installed packages, so its selected ebuild is
    /// added. Beyond the depth `_want_update_pkg(parent, pkg)` is false, so
    /// the installed walk takes the highest installed match without
    /// visibility checks (depgraph.py:8016-8023) and returns it
    /// (:8496-8501), unless --newuse rejected it (see
    /// newuse_rejects_installed) and only myeb is left (:8536).
    /// `_wrapped_add_pkg_dep_string` then counts an installed package as
    /// satisfying a `:=` atom only in the child's slot and sub-slot:
    ///
    /// ```text
    /// # Do not allow slotted deps to be satisfied by wrong slots.
    /// if child and atom.slot_operator == "=":
    ///     inst_pkgs = [inst_pkg for inst_pkg in inst_pkgs
    ///         if inst_pkg.slot == child.slot
    ///         and inst_pkg.sub_slot == child.sub_slot]
    /// ```
    /// (:4566-4575). With no such package `mypriority.satisfied` stays
    /// unset, so `_ignore_dependency` (:4448-4449) keeps the dependency and
    /// `_add_dep` adds the ebuild. With one, the dependency is satisfied and
    /// ignored like any other installed-satisfied dependency beyond the
    /// depth (:4466-4478).
    fn too_deep_slot_operator_child_unsatisfied(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
        pins: &BTreeMap<SlotKey, String>,
        rejected_versions: &BTreeMap<SlotKey, BTreeSet<String>>,
    ) -> bool {
        if atom.slot_operator() != Some("=") || !self.params.newuse {
            return false;
        }
        let Some(available_cpv) =
            self.select_available_search_for(atom, required_iuse, pins, rejected_versions)
        else {
            return false;
        };
        let installed = self.installed_matches_with_iuse(atom, required_iuse);
        let walk_end = self.installed_walk_end(&installed, &available_cpv, &|_| false);
        if !self.newuse_rejects_installed(&installed, &available_cpv, &walk_end) {
            return false;
        }
        let child_slot = package_slot_identity(self.available, &available_cpv);
        !self
            .installed_matches(atom)
            .iter()
            .any(|inst| package_slot_identity(self.installed, inst) == child_slot)
    }

    /// The installed package that ends the installed-db walk of
    /// `_select_pkg_highest_available_imp` once myeb (`available_cpv`) is in
    /// matched_packages. The walk is in descending order
    /// (_iter_match_pkgs_atom, depgraph.py:7162-7164), and the first package
    /// that gets past these checks ends it (`break` at :8331 or :8385):
    ///
    /// ```text
    /// if (pkg.installed and parent is not None
    ///         and not self._want_update_pkg(parent, pkg)):
    ///     pass
    /// elif not pkg.installed or (matched_packages and not avoid_update):
    ///     if not self._pkg_visibility_check(pkg, autounmask_level):
    ///         continue
    ///     identical_binary = False
    ///     if pkg.type_name != "ebuild" and matched_packages:
    ///         if usepkg and pkg.installed:
    ///             for selected_pkg in matched_packages:
    ///                 if (selected_pkg.type_name == "binary"
    ///                         and selected_pkg.cpv == pkg.cpv
    ///                         and selected_pkg.build_time == pkg.build_time):
    ///                     identical_binary = True
    ///     if (not identical_binary and pkg.built
    ///             and (use_ebuild_visibility or matched_packages)):
    ///         if not use_ebuild_visibility and (usepkgonly or useoldpkg):
    ///             if pkg.installed and pkg.masks:
    ///                 continue
    ///         elif not self._equiv_ebuild_visible(pkg, ...):
    ///             continue
    ///         elif (myeb and "buildpkg-proactive" in features
    ///                 and myeb.binpkg_wanted(...)):
    ///             for binpkg in ...:  # a compatible binpkg of myeb
    ///                 ... break
    ///             else:
    ///                 continue
    /// ```
    /// (:8016-8116, avoid_update = "--update" not in myopts at :7854).
    /// `want_update(inst)` is `parent is None or _want_update_pkg(parent,
    /// inst)`. matched_packages is never empty here (myeb is in it), so
    /// `pkg.built and (use_ebuild_visibility or matched_packages)` holds for
    /// every installed package. The port's resolver gets no
    /// --useoldpkg-atoms, so useoldpkg is False. The package ending the walk
    /// is compared only when
    /// `not (installed and self._frozen_config.excluded_pkgs.findAtomForPackage(pkg, ...))`
    /// (:8280-8285); an --exclude'd one ends the walk uncompared.
    fn installed_walk_end(
        &self,
        installed: &[String],
        available_cpv: &str,
        want_update: &dyn Fn(&str) -> bool,
    ) -> InstalledWalkEnd {
        let mut descending: Vec<&String> = installed.iter().collect();
        descending.sort_by(|left, right| crate::version::cpv_cmp(right, left));
        let binary = &self.params.binary;
        let usepkgonly = binary.mode == BinarySelectionMode::Only;
        let use_ebuild_visibility = binary.ebuild_visibility == EbuildVisibility::Enforce;
        // `_equiv_ebuild_visible(pkg, autounmask_level=...)` checks at the
        // level being tried (depgraph.py:8059-8075): when myeb needs no
        // autounmask change it is the level-less selection (:7543-7545),
        // where an ebuild that needs a keyword or package.mask change is not
        // visible.
        let level_less = self.params.autounmask_strict_accept_keywords.is_some()
            && self.visible_without_autounmask(available_cpv);
        for inst in descending {
            let Some(metadata) = self.installed.metadata(inst) else {
                continue;
            };
            if self.params.update && want_update(inst) {
                if !self.installed_visible(inst, metadata) {
                    continue;
                }
                let identical_binary = binary.mode != BinarySelectionMode::Disabled
                    && available_cpv == inst
                    && self
                        .available
                        .metadata(available_cpv)
                        .is_some_and(|selected| {
                            selected.is_binary()
                                && selected.raw("BUILD_TIME") == metadata.raw("BUILD_TIME")
                        });
                let passed_over = !identical_binary
                    && if !use_ebuild_visibility && usepkgonly {
                        self.installed_masks(inst, metadata)
                    } else {
                        !self.equiv_ebuild_visible(inst)
                            || (level_less && !self.visible_without_autounmask(inst))
                            || (binary.buildpkg_proactive
                                && !self.compatible_cached_binary_exists(available_cpv))
                    };
                if passed_over {
                    continue;
                }
            }
            if self.params.excluded_installed.contains(inst) {
                return InstalledWalkEnd::Excluded(inst.clone());
            }
            return InstalledWalkEnd::Compared(inst.clone());
        }
        InstalledWalkEnd::Exhausted
    }

    /// `pkg.masks` of an installed package (Package._eval_masks,
    /// _emerge/Package.py:443-492) as far as the port models masks: the
    /// ones `installed_visible` checks plus KEYWORDS, which
    /// Package._eval_visibility ignores for an installed package
    /// (:506-513) but `pkg.masks` keeps.
    fn installed_masks(&self, cpv: &str, metadata: &PackageMetadata) -> bool {
        !self.installed_visible(cpv, metadata) || !self.params.keyword_visible(cpv, metadata)
    }

    /// Portage's `depgraph._equiv_ebuild_visible`: the ebuild with the
    /// installed package's cpv from the installed package's repository
    /// (`self._pkg(pkg.cpv, "ebuild", myrepo=pkg.repo)`) must pass
    /// _pkg_visibility_check; only when that repository has no such ebuild
    /// (PackageNotFound) does an ebuild of the cpv from any repository count.
    /// The visibility check is the keyword, package.mask and metadata check
    /// of this resolver's params, which include ~arch in the relaxed
    /// resolver try_autounmask runs (the unstable autounmask level).
    pub(crate) fn equiv_ebuild_visible(&self, installed_cpv: &str) -> bool {
        if let Some(visible) = self.equiv_visible.borrow().get(installed_cpv) {
            return *visible;
        }
        let visible = self.compute_equiv_ebuild_visible(installed_cpv);
        self.equiv_visible
            .borrow_mut()
            .insert(installed_cpv.to_string(), visible);
        visible
    }

    fn compute_equiv_ebuild_visible(&self, installed_cpv: &str) -> bool {
        let repo = self
            .installed
            .metadata(installed_cpv)
            .and_then(|metadata| metadata.repo.clone());
        let ebuilds: Vec<&PackageMetadata> = self
            .available
            .candidates_for_cpv(installed_cpv)
            .into_iter()
            .map(|candidate| &candidate.metadata)
            .filter(|metadata| !metadata.is_binary())
            .collect();
        let visible =
            |metadata: &PackageMetadata| self.ebuild_copy_visible(installed_cpv, metadata);
        let in_repo: Vec<&PackageMetadata> = ebuilds
            .iter()
            .copied()
            .filter(|metadata| repo.is_some() && metadata.repo == repo)
            .collect();
        if in_repo.is_empty() {
            ebuilds.into_iter().any(visible)
        } else {
            in_repo.into_iter().any(visible)
        }
    }

    /// Mirrors `depgraph._reinstall_for_flags`: only flags inside IUSE count.
    /// `--newuse` also reinstalls when IUSE itself changed (ignoring forced
    /// and masked flags); `--changed-use` compares enabled IUSE flags only.
    ///
    /// The installed package is compared with `myeb`, the ebuild selected
    /// for the atom (depgraph.py:8302-8331, 8378-8379): where a binary
    /// package of `available_cpv` was selected, its ebuild; under
    /// --usepkgonly there is none, and `pkgsettings.setcpv(pkg)`'s USE for
    /// the installed package itself is used, with its own IUSE.
    fn reinstall_for_flags(&self, installed_cpv: &str, available_cpv: &str) -> bool {
        let (Some(orig), Some(selected)) = (
            self.installed.metadata(installed_cpv),
            self.available.metadata(available_cpv),
        ) else {
            return false;
        };
        if selected.is_binary() {
            let myeb = ebuild_metadata(self.available, available_cpv)
                .filter(|_| self.params.binary.mode != BinarySelectionMode::Only);
            let (now_use, forced, cur_iuse) = match myeb {
                Some(myeb) => (
                    self.effective_use_for(available_cpv, myeb),
                    self.forced_flags_for(available_cpv, myeb),
                    &myeb.iuse,
                ),
                None => {
                    let configured = binary_config_view(orig);
                    (
                        self.effective_use_for(installed_cpv, &configured),
                        self.forced_flags_for(installed_cpv, &configured),
                        &orig.iuse,
                    )
                }
            };
            return !reinstall_flags(
                &orig.iuse,
                &orig.use_enabled,
                cur_iuse,
                &now_use,
                &forced,
                self.params.changed_use_only,
            )
            .is_empty();
        }
        let cur = selected;
        let cur_selected = self.selected_use(available_cpv).unwrap_or_default();
        let forced = self.forced_flags_for(available_cpv, cur);
        !reinstall_flags(
            &orig.iuse,
            &orig.use_enabled,
            &cur.iuse,
            &cur_selected,
            &forced,
            self.params.changed_use_only,
        )
        .is_empty()
    }

    fn required_use_failure(&self, cpv: &str) -> Option<ResolveFailure> {
        let metadata = self.available.metadata(cpv)?;
        self.required_use_failure_with(cpv, &self.effective_use_for(cpv, metadata))
    }

    /// [`Self::required_use_failure`] for `selected_use`, the USE
    /// `_pkg_use_enabled(pkg)` returns at the `_add_pkg` call that checks it.
    fn required_use_failure_with(
        &self,
        cpv: &str,
        selected_use: &BTreeSet<String>,
    ) -> Option<ResolveFailure> {
        let (tree, required_use) = self.required_use_tree_with(cpv, selected_use)?;
        (!tree.satisfied()).then(|| ResolveFailure::RequiredUseUnsatisfied {
            cpv: cpv.to_string(),
            required_use: required_use.to_string(),
        })
    }

    /// The USE `cpv` had before its [`LateUseChange`], if it has one.
    fn use_before_late_change(&self, cpv: &str) -> Option<BTreeSet<String>> {
        let late = self.params.late_use_changes.get(cpv)?;
        let metadata = self.available.metadata(cpv)?;
        Some(self.effective_use_with_overrides(cpv, metadata, Some(&late.previous)))
    }

    /// `check_required_use(...).tounicode()` for an ebuild whose REQUIRED_USE
    /// does not hold: the constraints `_show_unsatisfied_dep` lists as
    /// unsatisfied.
    pub(crate) fn unsatisfied_required_use(&self, cpv: &str) -> Option<String> {
        let (tree, _) = self.required_use_tree(cpv)?;
        (!tree.satisfied()).then(|| tree.unsatisfied())
    }

    fn required_use_tree(&self, cpv: &str) -> Option<(crate::dep::RequiredUseTree, &str)> {
        let metadata = self.available.metadata(cpv)?;
        self.required_use_tree_with(cpv, &self.effective_use_for(cpv, metadata))
    }

    fn required_use_tree_with(
        &self,
        cpv: &str,
        selected_use: &BTreeSet<String>,
    ) -> Option<(crate::dep::RequiredUseTree, &str)> {
        let metadata = self.available.metadata(cpv)?;
        let required_use = metadata.deps.get("REQUIRED_USE")?;
        if required_use.trim().is_empty() {
            return None;
        }
        let iuse: BTreeSet<&str> = metadata.iuse.iter().map(String::as_str).collect();
        let enabled: Vec<&str> = selected_use
            .iter()
            .map(String::as_str)
            .filter(|flag| iuse.contains(flag))
            .collect();
        let tree = crate::dep::required_use_tree(
            required_use,
            &enabled,
            |flag| iuse.contains(flag),
            metadata.eapi.as_deref(),
        )
        .ok()?;
        Some((tree, required_use))
    }

    /// Resolves target atoms into a merge plan with bounded OR-branch and
    /// parent-version retries plus cp+slot conflict pins.
    pub fn resolve(&self, targets: &[&str]) -> ResolveOutcome {
        self.resolve_plan(targets).outcome
    }

    /// Resolves target atoms while retaining typed uninstall and merge items.
    pub fn resolve_plan(&self, targets: &[&str]) -> ResolvePlanOutcome {
        if !self.needs_candidate_preparation() {
            return self.resolve_core(targets);
        }
        let mut params = self.params.clone();
        let mut restarts = 0;
        loop {
            let prepared = Resolver::new(self.available, self.installed, params.clone())
                .with_vardb(self.vardb)
                .with_portdb(self.portdb)
                .prepare_candidate_resolution(targets);
            let target_refs: Vec<&str> = prepared.targets.iter().map(String::as_str).collect();
            let mut outcome =
                Resolver::new(&prepared.available, self.installed, prepared.params.clone())
                    .with_vardb(self.vardb)
                    .with_portdb(self.portdb)
                    .resolve_core(&target_refs);
            // The instances the selection passed over for the packages this
            // run queried (`_dynamic_config.ignored_binaries`).
            outcome.ignored_binaries = prepared.ignored_binaries();
            if outcome.mask_built_restart {
                // The run masked binary package instances
                // ("slot_operator_mask_built"): the next run starts from the
                // node that carries them, with its own selection of binary
                // packages, and the restart counts (`backtracked += 1`).
                restarts += outcome.config_steps;
                params.slot_operator_mask_built = outcome.slot_operator_mask_built;
                params
                    .slot_operator_replace_installed
                    .clone_from(&outcome.slot_operator_replace_installed);
                params
                    .circular_dependency
                    .clone_from(&outcome.circular_dependency);
                continue;
            }
            outcome.config_steps += restarts;
            return outcome;
        }
    }

    /// Resolves once normally, then searches the target-reachable USE domain
    /// for the smallest set of package-local changes that makes it resolvable.
    pub fn resolve_with_autounmask(&self, targets: &[&str]) -> AutounmaskResolveOutcome {
        let initial = self.resolve_candidates(targets);
        let outcome = initial.outcome;
        let resolved_packages = initial.mergelist;
        let unchanged = || AutounmaskResolveOutcome {
            outcome: outcome.clone(),
            resolved_packages: resolved_packages.clone(),
            use_changes: BTreeMap::new(),
            slot_collision_solutions: Vec::new(),
        };
        if outcome.is_success() || outcome.needs_autounmask() || !self.params.autounmask {
            return unchanged();
        }

        let Ok(variables) = self.autounmask_use_variables(targets) else {
            return unchanged();
        };
        // ponytail: exact subset search is capped; replace with propagated USE
        // constraints if real target graphs exceed this relevant-flag ceiling.
        if variables.len() > MAX_AUTOUNMASK_USE_VARIABLES {
            return unchanged();
        }

        for change_count in 1..=variables.len() {
            for mask in 1_u64..(1_u64 << variables.len()) {
                if mask.count_ones() as usize != change_count {
                    continue;
                }
                let mut params = self.params.clone();
                params.autounmask = false;
                let mut changes = UseChanges::new();
                for (index, (cpv, flag, enabled)) in variables.iter().enumerate() {
                    if mask & (1 << index) == 0 {
                        continue;
                    }
                    let enabled = !enabled;
                    params
                        .use_overrides
                        .entry(cpv.clone())
                        .or_default()
                        .insert(flag.clone(), enabled);
                    changes
                        .entry(cpv.clone())
                        .or_default()
                        .insert(flag.clone(), enabled);
                }

                let trial = Resolver::new(self.available, self.installed, params)
                    .with_vardb(self.vardb)
                    .with_portdb(self.portdb);
                let planned = trial.resolve_plan(targets);
                let digraph = digraph_ebuilds(self.available, &planned.plan);
                let mut resolved = CandidateResolveOutcome::from_plan(planned);
                if !resolved.is_success() {
                    continue;
                }

                let changed: Vec<EbuildIdentity> = changes
                    .keys()
                    .map(|cpv| ebuild_identity(self.available, cpv))
                    .collect();
                if use_changes_in_digraph(&changed, &digraph) {
                    resolved.outcome.error = Some(ResolveFailure::AutounmaskUseRequired);
                }

                let slot_collision = match outcome.error.as_ref() {
                    Some(ResolveFailure::Unsatisfied(slot)) => self
                        .available
                        .cpv_all()
                        .into_iter()
                        .map(|cpv| package_slot_key(self.available, &cpv))
                        .any(|(cp, package_slot)| slot == &format!("{cp}:{package_slot}")),
                    _ => false,
                } || {
                    let mut packages_per_flag = BTreeMap::<&str, usize>::new();
                    for package_changes in changes.values() {
                        for flag in package_changes.keys() {
                            *packages_per_flag.entry(flag).or_default() += 1;
                        }
                    }
                    packages_per_flag.values().any(|packages| *packages > 1)
                };
                return if slot_collision {
                    AutounmaskResolveOutcome {
                        outcome: resolved.outcome,
                        resolved_packages: resolved.mergelist,
                        use_changes: BTreeMap::new(),
                        slot_collision_solutions: vec![changes],
                    }
                } else {
                    AutounmaskResolveOutcome {
                        outcome: resolved.outcome,
                        resolved_packages: resolved.mergelist,
                        use_changes: changes,
                        slot_collision_solutions: Vec::new(),
                    }
                };
            }
        }
        unchanged()
    }

    fn autounmask_use_variables(
        &self,
        targets: &[&str],
    ) -> Result<Vec<(String, String, bool)>, ResolveFailure> {
        let mut queue = Vec::new();
        for target in targets {
            let mut atom = Atom::parse_with_options(target, DEPENDENCY_ATOM_OPTIONS)
                .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?;
            atom.use_deps = None;
            queue.extend(self.matching_visible(&atom));
        }

        let mut seen = BTreeSet::new();
        let mut variables = BTreeSet::new();
        while let Some(cpv) = queue.pop() {
            if !seen.insert(cpv.clone()) {
                continue;
            }
            let Some(metadata) = self.available.metadata(&cpv) else {
                continue;
            };
            for key in &self.params.dep_keys {
                let Some(expression) = metadata.raw(key) else {
                    continue;
                };
                for raw in expression.split_whitespace() {
                    let token = raw.trim_matches(['(', ')']);
                    if !token.contains('/') {
                        continue;
                    }
                    let atom = Atom::parse_with_options(token, DEPENDENCY_ATOM_OPTIONS).map_err(
                        |error| ResolveFailure::InvalidDependency(format!("{token}: {error}")),
                    )?;
                    let flags: Vec<String> = atom
                        .parsed_use_deps()
                        .into_iter()
                        .flat_map(|deps| deps.tokens)
                        .map(|token| token.name)
                        .collect();
                    for flag in &flags {
                        if metadata.iuse.contains(flag) {
                            variables.insert((cpv.clone(), flag.clone()));
                        }
                    }

                    let mut structural = atom;
                    structural.use_deps = None;
                    for child in self.matching_visible(&structural) {
                        if let Some(child_metadata) = self.available.metadata(&child) {
                            for flag in &flags {
                                if child_metadata.iuse.contains(flag) {
                                    variables.insert((child.clone(), flag.clone()));
                                }
                            }
                        }
                        queue.push(child);
                    }
                }
            }
        }

        Ok(variables
            .into_iter()
            .filter_map(|(cpv, flag)| {
                self.selected_use(&cpv)
                    .map(|use_flags| (cpv, flag.clone(), use_flags.contains(&flag)))
            })
            .collect())
    }

    fn resolve_core(&self, targets: &[&str]) -> ResolvePlanOutcome {
        let mut first_conflict = Vec::new();
        let mut config = ConfigFeedback {
            steps: 0,
            circular_dependency: self.params.circular_dependency.clone(),
            replace_atoms: self.params.slot_operator_replace_installed.clone(),
            mask_built: self.params.slot_operator_mask_built.clone(),
        };
        let mut outcome = self.resolve_runs(targets, &mut first_conflict, &mut config);
        // An outcome of a nested resolve_core (the argument pre-check, the
        // relaxed autounmask resolver) already holds its own steps and its
        // own runs' slot conflict backtrack data; those returns come before
        // this one took any.
        if !first_conflict.is_empty() {
            outcome.slot_conflict = first_conflict;
        }
        outcome.config_steps += config.steps;
        merge_circular_dependency(
            &mut outcome.circular_dependency,
            &config.circular_dependency,
        );
        outcome
            .slot_operator_replace_installed
            .extend(config.replace_atoms);
        for mask in config.mask_built {
            if !outcome.slot_operator_mask_built.contains(&mask) {
                outcome.slot_operator_mask_built.push(mask);
            }
        }
        outcome
    }

    /// [`Self::resolve_core`]'s passes. `first_conflict` receives the first
    /// pass's slot-conflict backtrack info (`slot_conflict_masks`) when that
    /// pass ended on a slot conflict it could not settle; `config` the
    /// `_feedback_config` steps taken and the circular_dependency the passes
    /// ended with.
    fn resolve_runs(
        &self,
        targets: &[&str],
        first_conflict: &mut Vec<SlotConflictChoice>,
        config: &mut ConfigFeedback,
    ) -> ResolvePlanOutcome {
        if let Err(reason) = self.validate_policy() {
            return ResolvePlanOutcome::failure(ResolveFailure::InvalidPolicy(reason));
        }
        // Parse targets once; an invalid target fails immediately.
        let parsed: Vec<Atom> = match targets
            .iter()
            .map(|t| Atom::parse_with_options(t, DEPENDENCY_ATOM_OPTIONS))
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(atoms) => atoms,
            Err(err) => {
                return ResolvePlanOutcome::failure(ResolveFailure::InvalidDependency(
                    err.to_string(),
                ));
            }
        };

        // depgraph._resolve selects a package for every argument before
        // _create_graph adds any dependency, so an argument nothing satisfies
        // fails the run (`return 0`) before a dependency of an earlier
        // argument can fail or record backtrack info. An installed package
        // selects the argument only where expand_atom would accept it
        // (installed_wanted_for_argument: _want_installed_pkg).
        // With the allow_unstable_keywords / allow_package_masks autounmask
        // levels, _resolve's _select_package (_select_pkg_highest_available_imp)
        // also selects an argument only ~arch or an ignored package.mask makes
        // visible, recording the change (_needed_unstable_keywords /
        // _needed_p_mask_changes), so such an argument does not fail here.
        if parsed.len() > 1 {
            let no_iuse = BTreeSet::new();
            let unmask_levels = self.autounmask_resolver();
            for (index, (target, atom)) in targets.iter().zip(&parsed).enumerate() {
                if atom.blocker.is_none()
                    && self.matching_visible(atom).is_empty()
                    && unmask_levels
                        .as_ref()
                        .is_none_or(|relaxed| relaxed.matching_visible(atom).is_empty())
                    && !self.installed_wanted_for_argument(atom, &no_iuse, &[], &|atom| {
                        self.argument_selection_visible(atom)
                    })
                {
                    let mut alone = self.resolve_core(&[*target]);
                    if alone.outcome.error.is_some() {
                        if self.params.autounmask {
                            let (unstable, masked) = self.missing_argument_changes(&parsed, index);
                            alone.outcome.unstable_keywords = unstable;
                            alone.outcome.p_mask_changes = masked;
                        }
                        return alone;
                    }
                }
            }
        }
        let mut pins: BTreeMap<SlotKey, String> = BTreeMap::new();
        // For each slot pinned on a conflict: the pinned package and the
        // `_conflict_missed_update` entries of the conflict packages the pin
        // removes, in the order the pins were taken.
        let mut conflict_missed: Vec<(
            SlotKey,
            String,
            Vec<crate::slot_conflict::ConflictMissedUpdate>,
        )> = Vec::new();
        let mut rejected_choices: BTreeMap<ChoiceKey, BTreeSet<usize>> = BTreeMap::new();
        let mut rejected_versions: BTreeMap<SlotKey, BTreeSet<String>> = BTreeMap::new();
        // Portage runs a single depgraph per backtrack step, so the parent it
        // masks is the one whose dependency failed first, before this
        // resolver's own version retries.
        let mut missing_parent: Option<FailedParent> = None;
        // The failure of get_best_run's node's run when it was a missing
        // dependency of a selected package: Portage backtracks by masking
        // that parent, and when the later runs fail too it reruns with the
        // backtracker's best parameters, which display that run's problems.
        let mut best_run_failure: Option<ResolvePlanOutcome> = None;
        // Backtracker.get_best_run (backtracking.py:287-298) reruns the
        // deepest terminal node, or the root run when there is none ("as
        // many config changes as possible but no masks"). Both mask feedbacks
        // create non-terminal nodes: _feedback_missing_dep (runtime_pkg_mask
        // "missing dependency", :197-207) and _feedback_slot_conflict
        // (runtime_pkg_mask "slot conflict", :185-195), so every retry this
        // loop takes for an unsatisfied atom (PassResult::Failed: the
        // parent-version and || ( ) retries) or for a slot conflict
        // (PassResult::Conflict: the || ( ) and parent-version retries,
        // mask_slot_operator_conflict_child) is a mask step and never a node
        // get_best_run picks. The shared-version pins stand for Portage's
        // in-run conflict solving and are no step. _feedback_config
        // (:209-260) deep-copies the current node, `terminal` included, so a
        // config step (a circular_dependency or a
        // _slot_operator_trigger_reinstalls restart) taken before any mask
        // step adds a deeper terminal node: its run, at `best_run_attempt`,
        // is the one get_best_run picks. A config step after a mask step is
        // non-terminal and changes nothing here.
        let mut best_run_attempt = 0;
        // The parent versions retried for a missing dependency, with the atom.
        let mut missing_dep_masks: Vec<(String, String)> = Vec::new();
        // Portage's `_backtrack_depgraph` checks `need_config_change()` after
        // each run: unless --autounmask-backtrack=y, it stops backtracking
        // when `_have_autounmask_changes()` finds an autounmask change that
        // run recorded. The session reruns with the needed USE changes as
        // overrides, so a pass "recorded" a USE change when it selected a
        // package for an atom whose USE deps hold only with an override
        // (SearchTrace::use_changes_recorded). A pass that fails before that
        // (an earlier backtrack step in Portage), or that pulls an overridden
        // package only through atoms its configured USE satisfies, recorded
        // nothing and still backtracks. On the keyword-relaxed resolver
        // try_autounmask runs, a pass recorded a keyword change
        // (_needed_unstable_keywords) when it selected a package only the
        // added ~arch makes visible.
        // `_have_autounmask_changes` (depgraph.py:11887-11904) counts a
        // `_needed_use_config_changes` entry only `in digraph_nodes`: a
        // package selected with the change for its atom is added
        // (`_add_dep`); a sibling `_minimize_children` selected ahead of a
        // missing atom is never added, unless another atom added the same
        // package.
        let recorded_use_change = |trace: &SearchTrace| {
            self.params.autounmask_halts_backtrack
                && (!trace.use_changes_recorded.is_empty()
                    || trace
                        .sibling_use_changes
                        .keys()
                        .any(|cpv| trace.in_graph.contains(cpv)))
        };
        let recorded_autounmask_change = |trace: &SearchTrace| {
            recorded_use_change(trace)
                || (!self.params.autounmask_backtrack && self.recorded_unmask_change(trace))
        };
        let may_backtrack = |attempt: usize, trace: &SearchTrace| {
            self.params.allow_backtracking
                && !recorded_autounmask_change(trace)
                && attempt < self.params.backtrack_limit
        };
        // The USE changes of every run so far (ResolvePlanOutcome::
        // use_changes_recorded): each later run starts from them
        // (Backtracker._feedback_config copies them into the next node).
        let mut carried_use_changes = UseChanges::new();
        // The changes get_best_run's node holds: the root node's parameters
        // are empty, so its rerun holds only what attempt 0 records; a
        // terminal config node holds what the runs before it fed back.
        let mut best_run_use_changes = UseChanges::new();
        // The packages the passes so far selected (`selected_by_run`), and
        // those of get_best_run's node.
        let mut carried_selections: Vec<String> = Vec::new();
        let mut best_run_selections: Vec<String> = Vec::new();
        // The passes that only added a shared-version pin (see the Conflict
        // arm); every other retry is a mask step, except the config steps.
        let mut pin_steps = 0;
        // Whether the node the next pass runs is still terminal: no mask step
        // was taken on the way to it.
        let terminal = |attempt: usize, config: &ConfigFeedback, pin_steps: usize| {
            attempt == pin_steps + config.steps
        };
        for attempt in 0..=self.params.backtrack_limit {
            // `args.extend(self._gen_reinstall_sets())` (depgraph.py:5445):
            // the set follows the command-line arguments.
            let mut auto_atoms: Vec<Atom> = config
                .replace_atoms
                .iter()
                .filter_map(|text| Atom::parse_with_options(text, DEPENDENCY_ATOM_OPTIONS).ok())
                .collect();
            auto_atoms.sort_by_key(ToString::to_string);
            let pass_targets: Vec<Atom> =
                parsed.iter().cloned().chain(auto_atoms.clone()).collect();
            *self.auto_replace_atoms.borrow_mut() = auto_atoms;
            let result = self.resolve_pass(
                &pass_targets,
                &pins,
                &rejected_choices,
                &rejected_versions,
                &config.circular_dependency,
            );
            // Portage's first run already has the autounmask levels
            // (_select_pkg_highest_available_imp tries allow_unstable_keywords
            // whenever nothing visible matches an atom), records each keyword
            // change in _needed_unstable_keywords as soon as it selects the
            // package, and need_config_change stops _backtrack_depgraph after
            // that run. So once the plain first pass fails, the
            // keyword-relaxed resolution (whose passes halt on a recorded
            // keyword change) decides before any backtracking without ~arch.
            // When it records no keyword change it resolves exactly like this
            // resolver, so the backtracking below goes on as Portage's.
            if attempt == 0
                && !matches!(result, PassResult::Resolved(..))
                && self.params.autounmask
                && let Some(outcome) = self.try_autounmask(&parsed)
            {
                return outcome;
            }
            if let PassResult::Failed { trace, .. } | PassResult::Conflict { trace, .. } = &result {
                merge_use_changes(&mut carried_use_changes, &trace.all_use_changes());
                for cpv in &trace.selected {
                    if !carried_selections.contains(cpv) {
                        carried_selections.push(cpv.clone());
                    }
                }
                if attempt == best_run_attempt {
                    best_run_use_changes.clone_from(&carried_use_changes);
                    best_run_selections.clone_from(&carried_selections);
                }
            }
            match result {
                PassResult::Resolved(_, _, _, facts)
                    if facts
                        .mask_built
                        .iter()
                        .any(|mask| !config.mask_built.contains(mask))
                        && self.params.allow_backtracking
                        && attempt < self.params.backtrack_limit =>
                {
                    // _slot_operator_update_backtrack's
                    // "slot_operator_mask_built": `_resolve` returns False
                    // with need_restart (depgraph.py:5715-5725), a config
                    // feedback counted as one backtrack. The next run selects
                    // the binary packages again without the masked ones
                    // (resolve_plan), so this resolver stops here.
                    for mask in facts.mask_built {
                        if !config.mask_built.contains(&mask) {
                            config.mask_built.push(mask);
                        }
                    }
                    config.replace_atoms.extend(facts.replace_atoms);
                    config.steps += 1;
                    let mut outcome = ResolvePlanOutcome::success(Vec::new());
                    outcome.mask_built_restart = true;
                    return outcome;
                }
                PassResult::Resolved(_, _, _, facts)
                    if facts
                        .replace_atoms
                        .iter()
                        .any(|atom| !config.replace_atoms.contains(atom))
                        && self.params.allow_backtracking
                        && attempt < self.params.backtrack_limit =>
                {
                    // _slot_operator_update_backtrack: need_restart with the
                    // atoms in slot_operator_replace_installed (a config
                    // feedback, one counted backtrack).
                    config.replace_atoms.extend(facts.replace_atoms);
                    if terminal(attempt, config, pin_steps) {
                        best_run_attempt = attempt + 1;
                        best_run_failure = None;
                    }
                    config.steps += 1;
                    // The restart is a new run: the shared-version pins stand
                    // for this run's `_solve_non_slot_operator_slot_conflicts`.
                    pins.clear();
                }
                PassResult::Resolved(plan, graph_installed, display_graph, facts) => {
                    let mut outcome = ResolvePlanOutcome::success(plan);
                    // `_buildpkgonly_deps_unsatisfied` sets `_skip_restart`
                    // and `_resolve` returns False (depgraph.py:5741-5746):
                    // the run fails as it is, its merge list serialized.
                    if facts.buildpkgonly_deps_unsatisfied {
                        outcome.outcome.error = Some(ResolveFailure::BuildpkgonlyDepsUnsatisfied);
                    }
                    outcome.display_graph = display_graph;
                    outcome.use_change_chains = facts.use_change_chains;
                    outcome.masked_installed = self.masked_installed(&graph_installed.main);
                    outcome.masked_installed_complete =
                        self.masked_installed(&graph_installed.complete);
                    outcome.missing_dep_masks = missing_dep_masks;
                    outcome.conflict_missed_updates = conflict_missed
                        .into_iter()
                        .filter(|(slot_key, forced, _)| pins.get(slot_key) == Some(forced))
                        .flat_map(|(_, _, missed)| missed)
                        .collect();
                    outcome.use_changes_recorded = carried_use_changes;
                    outcome.selected_by_run = carried_selections;
                    outcome.outcome.forced_rebuilds = facts.forced_rebuilds;
                    outcome.outcome.force_reinstall = facts.force_reinstall;
                    return outcome;
                }
                PassResult::Failed { failure, trace } => {
                    // _resolve: when _create_graph fails, _apply_parent_use_changes
                    // (with autounmask) runs _show_unsatisfied_dep on the dep
                    // it left in _unsatisfied_deps_for_display.
                    if self.params.autounmask {
                        self.record_unsatisfied_dep_aux_gets(&failure, &trace);
                    }
                    // A run that fails while building the graph never reaches
                    // `_process_slot_conflicts` (`_slot_operator_trigger_reinstalls`,
                    // `_slot_conflict_backtrack_abi`); only `_add_dep`'s
                    // `_slot_operator_unsatisfied_backtrack` has recorded
                    // its atoms by then.
                    config
                        .replace_atoms
                        .extend(trace.unsatisfied_replace_atoms.iter().cloned());
                    // A run that fails in `_serialize_tasks` went through
                    // `_process_slot_conflicts` first (`altlist`,
                    // depgraph.py:9352-9361), and `_resolve` restarts for the
                    // slot_operator_replace_installed atoms it recorded
                    // (:5715-5725): a config step, with the cycles it
                    // recorded too.
                    let known_atoms = config.replace_atoms.len();
                    if trace.conflicts_processed {
                        config
                            .replace_atoms
                            .extend(trace.replace_atoms.iter().cloned());
                    }
                    let replace_restart = config.replace_atoms.len() > known_atoms;
                    // `_add_dep`'s `_slot_operator_unsatisfied_backtrack` masked
                    // a binary parent ("slot_operator_mask_built") and set
                    // need_restart: `_backtrack_depgraph` restarts from a node
                    // that carries the mask (depgraph.py:12407-12416), before
                    // `_serialize_tasks` ever runs (:5715-5725).
                    // `_resolve` runs `altlist()` (`_serialize_tasks`) before
                    // it checks for the restart (depgraph.py:5695-5725), so a
                    // cycle `_serialize_tasks` cannot solve (`_skip_restart`)
                    // keeps the run as it is.
                    let mask_built_restart = trace
                        .mask_built
                        .iter()
                        .any(|mask| !config.mask_built.contains(mask))
                        && may_backtrack(attempt, &trace);
                    let restart_for_mask_built = |config: &mut ConfigFeedback| {
                        for mask in &trace.mask_built {
                            if !config.mask_built.contains(mask) {
                                config.mask_built.push(mask.clone());
                            }
                        }
                        config.steps += 1;
                        let mut outcome = ResolvePlanOutcome::success(Vec::new());
                        outcome.mask_built_restart = true;
                        outcome
                    };
                    if missing_parent.is_none() {
                        missing_parent.clone_from(&trace.missing_parent);
                    }
                    // _serialize_tasks found no node to select
                    // (depgraph.py:10293-10324): it sets
                    // _circular_deps_for_display and, with
                    // _allow_backtracking, records for every node of every
                    // cycle `mygraph.get_cycles(ignore_priority=
                    // DepPrioritySatisfiedRange.ignore_medium_soft)` returns
                    // its circular_child in backtrack_infos["config"]
                    // (trace.circular_dependency). A cycle node this run's
                    // parameter already holds is an unsolved_cycle, which
                    // sets _skip_restart; otherwise _need_restart, and
                    // _backtrack_depgraph (:12407-12416) counts the restart
                    // and feeds it to Backtracker._feedback_config: a config
                    // step, not a mask, that masks no parent and retries no
                    // || ( ) choice. dep_zapdeps then bins the choices
                    // matching a recorded child in `other`
                    // (GraphBuilder::circular_choice). A run that does not
                    // restart is displayed as it is: need_display_problems
                    // holds (:11834), so get_best_run is not consulted.
                    if let Some(recorded) = &trace.circular_dependency {
                        let unsolved_cycle = recorded
                            .keys()
                            .any(|node| config.circular_dependency.contains_key(node));
                        if !unsolved_cycle && may_backtrack(attempt, &trace) {
                            if terminal(attempt, config, pin_steps) {
                                best_run_attempt = attempt + 1;
                                best_run_failure = None;
                            }
                            merge_circular_dependency(&mut config.circular_dependency, recorded);
                            if mask_built_restart {
                                return restart_for_mask_built(config);
                            }
                            config.steps += 1;
                            continue;
                        }
                        let mut outcome = ResolvePlanOutcome::failure(failure);
                        outcome.circular_deps_for_display = true;
                        // Every attempt before this one was a pin, a config
                        // step (counted in config.steps) or a mask step: a
                        // parent version (missing_dep_masks) or another one.
                        outcome.mask_steps =
                            attempt - pin_steps - config.steps - missing_dep_masks.len();
                        outcome.missing_dep_masks.clone_from(&missing_dep_masks);
                        outcome.use_changes_recorded = carried_use_changes;
                        if recorded_autounmask_change(&trace) {
                            return outcome.halted_on_config_change(&missing_dep_masks);
                        }
                        return outcome;
                    }
                    if mask_built_restart {
                        return restart_for_mask_built(config);
                    }
                    if replace_restart && may_backtrack(attempt, &trace) {
                        if terminal(attempt, config, pin_steps) {
                            best_run_attempt = attempt + 1;
                            best_run_failure = None;
                        }
                        config.steps += 1;
                        pins.clear();
                        continue;
                    }
                    if attempt == best_run_attempt
                        && trace.missing_parent.is_some()
                        && matches!(&failure, ResolveFailure::Unsatisfied(_))
                    {
                        let chain = trace.chain_for(&failure);
                        let shown_chain = self.unsatisfied_dep_chain(&trace, &failure);
                        best_run_failure = Some(
                            ResolvePlanOutcome::failure(failure.clone())
                                .with_missing_parent(trace.missing_parent.clone())
                                .with_missing_chain(chain)
                                .with_unsatisfied_chain(&trace, shown_chain),
                        );
                    }
                    if trace.forced_soname_rebuild_missing
                        && may_backtrack(attempt, &trace)
                        && self
                            .retry_parent_version(
                                &trace,
                                &mut pins,
                                &mut rejected_versions,
                                &mut rejected_choices,
                                false,
                            )
                            .is_some()
                    {
                        // _feedback_missing_dep for the forced rebuild's
                        // missing dependency: a non-terminal mask step.
                        continue;
                    }
                    if trace.forced_rebuild_required_use
                        && matches!(&failure, ResolveFailure::RequiredUseUnsatisfied { .. })
                    {
                        let mut outcome = ResolvePlanOutcome::failure(failure);
                        outcome.use_changes_recorded = carried_use_changes;
                        outcome.selected_by_run = carried_selections;
                        return outcome;
                    }
                    // _add_pkg: an unmet REQUIRED_USE sets _skip_restart and
                    // _required_use_unsatisfied, so need_config_change() holds
                    // and _backtrack_depgraph returns this run as it is.
                    if matches!(&failure, ResolveFailure::RequiredUseUnsatisfied { .. }) {
                        let shown_chain = self.unsatisfied_dep_chain(&trace, &failure);
                        let mut outcome = ResolvePlanOutcome::failure(failure)
                            .with_unsatisfied_chain(&trace, shown_chain);
                        outcome.use_changes_recorded = carried_use_changes;
                        outcome.selected_by_run = carried_selections;
                        return outcome.halted_on_config_change(&missing_dep_masks);
                    }
                    // Portage's _validate_blockers reports an unresolvable
                    // blocker as a conflict; it never backtracks to an older
                    // version (or the installed one) to avoid it.
                    if matches!(&failure, ResolveFailure::Blocked { .. }) {
                        // A blocker met only after backtracking on a missing
                        // dependency: get_best_run's run's problems are shown.
                        if let Some(first) = best_run_outcome(
                            recorded_autounmask_change(&trace),
                            &mut best_run_failure,
                        ) {
                            return first;
                        }
                        let shown_chain = self.unsatisfied_dep_chain(&trace, &failure);
                        let mut outcome = ResolvePlanOutcome::failure(failure)
                            .with_missing_parent(missing_parent)
                            .with_unsatisfied_chain(&trace, shown_chain);
                        if recorded_autounmask_change(&trace) {
                            outcome = outcome.halted_on_config_change(&missing_dep_masks);
                        }
                        outcome.outcome.mergelist = trace
                            .blocked_serialization
                            .as_ref()
                            .map(BlockedSerialization::mergelist)
                            .unwrap_or_default();
                        outcome.blocked.clone_from(&trace.blocked_serialization);
                        outcome.use_changes_recorded = carried_use_changes;
                        outcome.selected_by_run = carried_selections;
                        return outcome;
                    }
                    // _feedback_missing_dep (a non-terminal mask step): the
                    // parent whose dependency is missing is masked, and the
                    // rerun selects another version of it when one is
                    // visible.
                    // Under the session, its Backtracker masks the parent
                    // (`session_backtracks_missing_deps`).
                    if self.records_missing_dep_mask(&failure)
                        && may_backtrack(attempt, &trace)
                        && !self.params.session_backtracks_missing_deps
                        && let Some(masked) = self.mask_missing_parent(
                            &trace,
                            &mut pins,
                            &mut rejected_versions,
                            &mut rejected_choices,
                        )
                    {
                        if let ResolveFailure::Unsatisfied(atom) = &failure {
                            missing_dep_masks.push((masked, atom.clone()));
                        }
                        continue;
                    }
                    // _feedback_missing_dep with no other version of the
                    // parent: the masked parent leaves its || ( ) choice
                    // without a package, so dep_zapdeps takes another one (a
                    // non-terminal mask step).
                    // Under the session, the next run's dep_zapdeps picks
                    // again without the parent the session masked. A
                    // dependency that fails only on its USE deps records no
                    // backtrack info at all (_add_dep: "Do not backtrack if
                    // only USE have to be changed", depgraph.py:3495-3522).
                    if may_backtrack(attempt, &trace)
                        && (trace.missing_parent.is_none()
                            || !self.params.session_backtracks_missing_deps)
                        && !self.fails_only_on_use_deps(&failure)
                        && retry_or_choice(&trace, &mut rejected_choices)
                    {
                        pins.clear();
                        continue;
                    }
                    if may_backtrack(attempt, &trace)
                        && self.mask_slot_operator_conflict_child(
                            &trace,
                            &mut pins,
                            &mut rejected_versions,
                            &mut rejected_choices,
                        )
                    {
                        // _feedback_slot_conflict: a non-terminal mask step.
                        continue;
                    }
                    // Portage's _add_dep does not record "missing dependency"
                    // backtrack info (so no older parent is tried) when the
                    // unsatisfied atom fails only on its USE deps.
                    //
                    // Under the session, a dependency _add_dep recorded with
                    // its parent (`_backtrack_infos["missing dependency"] =
                    // dep`, depgraph.py:3517) is left to the session's
                    // Backtracker (`_feedback_missing_dep` masks exactly
                    // `dep.parent`); walking up the failure path would mask a
                    // package Portage never masks.
                    if self.records_missing_dep_mask(&failure)
                        && may_backtrack(attempt, &trace)
                        && (trace.missing_parent.is_none()
                            || !self.params.session_backtracks_missing_deps)
                        && let Some(masked) = self.retry_parent_version(
                            &trace,
                            &mut pins,
                            &mut rejected_versions,
                            &mut rejected_choices,
                            true,
                        )
                    {
                        // _feedback_missing_dep, the mask walking up the
                        // failure path: a non-terminal mask step.
                        if let ResolveFailure::Unsatisfied(atom) = &failure {
                            missing_dep_masks.push((masked, atom.clone()));
                        }
                        continue;
                    }
                    // Every attempt failed: get_best_run picks the deepest
                    // terminal node (the root run when only mask steps were
                    // taken), so its run's failure is the one displayed. A
                    // run that stopped because need_config_change() holds is
                    // returned by _backtrack_depgraph as it is, without
                    // get_best_run.
                    if let Some(first) =
                        best_run_outcome(recorded_autounmask_change(&trace), &mut best_run_failure)
                    {
                        return first;
                    }
                    let chain = trace.chain_for(&failure);
                    let shown_chain = self.unsatisfied_dep_chain(&trace, &failure);
                    let mut outcome = ResolvePlanOutcome::failure(failure)
                        .with_missing_parent(missing_parent)
                        .with_missing_chain(chain)
                        .with_unsatisfied_chain(&trace, shown_chain);
                    outcome.use_changes_recorded = carried_use_changes;
                    outcome.selected_by_run = carried_selections;
                    if recorded_autounmask_change(&trace) {
                        return outcome.halted_on_config_change(&missing_dep_masks);
                    }
                    return outcome;
                }
                PassResult::Conflict {
                    slot_key,
                    constraints,
                    instances,
                    graph_installed,
                    trace,
                } => {
                    // `_process_slot_conflicts` (depgraph.py:2123-2147) first
                    // runs `_solve_non_slot_operator_slot_conflicts`
                    // (:1789-2121) over every conflict of the package
                    // tracker: a conflict it keeps one package of is solved
                    // in this run (`self._remove_pkg(pkg)` of the others and
                    // `_create_graph()` over their broken parents,
                    // :2073-2100). The rerun with each such package pinned
                    // stands for that removal; it is no backtrack step.
                    // The broken installed SONAME constraint
                    // (`first_broken_installed_constraint`, no conflict
                    // instances) keeps the version every constraint accepts.
                    let solved: Option<Vec<(SlotKey, String, Vec<PackageInstance>)>> =
                        if instances.is_empty() {
                            self.shared_version(&slot_key, &constraints, &rejected_versions)
                                .filter(|cpv| pins.get(&slot_key) != Some(cpv))
                                .map(|cpv| vec![(slot_key.clone(), cpv, Vec::new())])
                        } else {
                            let mut solved: Vec<(SlotKey, String, Vec<PackageInstance>)> = trace
                                .conflict_solution
                                .iter()
                                .filter(|solved| solved.kept.len() == 1)
                                .filter_map(|solved| {
                                    let kept = &solved.kept[0];
                                    let key = slot_key_of_atom(&solved.conflict.slot_atom)?;
                                    let removed = solved
                                        .conflict
                                        .packages
                                        .iter()
                                        .filter(|package| *package != kept)
                                        .cloned()
                                        .collect();
                                    (pins.get(&key) != Some(&kept.cpv))
                                        .then(|| (key, kept.cpv.clone(), removed))
                                })
                                .collect();
                            // A slot the pass found two selections in while the
                            // package tracker holds one package there: Portage's
                            // `_add_pkg` reused that package for the later atom
                            // (`existing_node, existing_node_matches =
                            // self._check_slot_conflict(pkg, dep.atom)`, then `if
                            // existing_node_matches: ... pkg = existing_node`,
                            // depgraph.py:3676-3700), so no conflict ever formed;
                            // the rerun selects that package in the slot.
                            let slot_atom = format!("{}:{}", slot_key.0, slot_key.1);
                            if !trace
                                .tracker
                                .slot_conflicts()
                                .iter()
                                .any(|conflict| conflict.slot_atom == slot_atom)
                                && let Some(existing) =
                                    trace.tracker.lowest_in_slot(&slot_key.0, &slot_key.1)
                                && pins.get(&slot_key) != Some(&existing.cpv)
                            {
                                solved.push((slot_key.clone(), existing.cpv.clone(), Vec::new()));
                            }
                            // A conflict the solver leaves several packages of
                            // ends the run (`_process_slot_conflict`, then
                            // `need_restart` or the slot conflict failure), so
                            // the removals stand for the run's continuation only
                            // when it solves every conflict.
                            let all_solved = trace
                                .conflict_solution
                                .iter()
                                .all(|solved| solved.kept.len() == 1);
                            (all_solved && !solved.is_empty()).then_some(solved)
                        };
                    // A run whose backtrack info is only "config"
                    // (slot_operator_replace_installed, "slot_conflict_abi":
                    // no conflict reached `_slot_confict_backtrack`) gets a
                    // node `_feedback_config` explores next (one counted
                    // backtrack, backtracking.py:272-273).
                    // The backtrack data of the first conflict that reaches
                    // `_slot_confict_backtrack` (`_process_slot_conflicts`).
                    let conflict_data = if solved.is_none() {
                        self.process_slot_conflicts(&trace)
                    } else {
                        Vec::new()
                    };
                    // `altlist()` runs `_serialize_tasks` after
                    // `_resolve_conflicts` (depgraph.py:9352-9361), so a cycle
                    // it cannot break ends the run with the conflict:
                    // `_serialize_tasks` records the circular_dependency
                    // feedback, and a cycle node this run's parameter
                    // already holds (unsolved_cycle), or a run without
                    // backtracking, sets `_skip_restart` (:10293-10324).
                    // need_restart() is False then (:11831-11832), so
                    // `_backtrack_depgraph` does not feed the conflict back
                    // either (:12407-12416) and the run is shown as it is,
                    // its tasks never cached (no merge list).
                    if solved.is_none()
                        && let Some(recorded) = &trace.circular_dependency
                    {
                        let unsolved_cycle = recorded
                            .keys()
                            .any(|node| config.circular_dependency.contains_key(node));
                        if unsolved_cycle || !self.params.allow_backtracking {
                            let mut outcome = slot_conflict_outcome(
                                &trace,
                                self.masked_installed(&graph_installed),
                            );
                            outcome.circular_deps_for_display = true;
                            outcome.mask_steps =
                                attempt - pin_steps - config.steps - missing_dep_masks.len();
                            outcome.missing_dep_masks.clone_from(&missing_dep_masks);
                            outcome.use_changes_recorded = carried_use_changes;
                            if recorded_autounmask_change(&trace) {
                                return outcome.halted_on_config_change(&missing_dep_masks);
                            }
                            return outcome;
                        }
                        // _need_restart: `Backtracker.feedback` handles the
                        // "config" info first (`_feedback_config(...,
                        // explore=len(infos) == 1)`, backtracking.py:272-277),
                        // so the nodes the conflict feedback adds next are
                        // deep copies of the node that carries the
                        // circular_dependency.
                        merge_circular_dependency(&mut config.circular_dependency, recorded);
                    }
                    if solved.is_none() {
                        let known_atoms = config.replace_atoms.len();
                        config
                            .replace_atoms
                            .extend(trace.replace_atoms.iter().cloned());
                        if config.replace_atoms.len() > known_atoms
                            && conflict_data.is_empty()
                            && may_backtrack(attempt, &trace)
                        {
                            if terminal(attempt, config, pin_steps) {
                                best_run_attempt = attempt + 1;
                                best_run_failure = None;
                            }
                            config.steps += 1;
                            pins.clear();
                            continue;
                        }
                    }
                    // A conflict left unsolved ends Portage's run with
                    // "slot conflict" backtrack info: `_process_slot_conflict`
                    // appends one entry per conflict (`_slot_confict_backtrack`,
                    // :2216-2218, 2276-2279) in the package tracker's order,
                    // and `Backtracker._feedback_slot_conflicts` explores the
                    // first one's choices (backtracking.py:178-183). Passes
                    // reached only through pins are the first run. After
                    // "missing dependency" masks alone, the conflict is that
                    // of the backtracker's node holding those masks: the
                    // session's Backtracker replays them from the root run's
                    // failure and explores the conflict from there.
                    let mask_steps = attempt - pin_steps - config.steps;
                    if solved.is_none() {
                        if !self.params.allow_backtracking {
                            // get_best_run's rerun: the unsolved conflict
                            // stays and `_resolve` fails on it.
                            return slot_conflict_outcome(
                                &trace,
                                self.masked_installed(&graph_installed),
                            );
                        }
                        if mask_steps == 0 {
                            *first_conflict = conflict_data;
                        } else if mask_steps == missing_dep_masks.len()
                            && !recorded_autounmask_change(&trace)
                            && instances.len() > 1
                            && let Some(first) = best_run_failure
                        {
                            return first;
                        }
                    }
                    match solved {
                        // No need_config_change gate here: Portage solves
                        // these conflicts inside the run itself
                        // (`_process_slot_conflicts` ->
                        // `_solve_non_slot_operator_slot_conflicts`,
                        // depgraph.py:2123-2147, 1789-2121, called from
                        // `_resolve`/`altlist` before `_backtrack_depgraph`
                        // asks need_config_change, :12405-12413). So a
                        // recorded autounmask change (keyword, p_mask or
                        // USE, `_have_autounmask_changes` :11887-11904) does
                        // not leave a conflict unsolved that one version
                        // settles: legacy reports backtrack: 0/20 and that
                        // version for every parent.
                        Some(solved) if attempt < self.params.backtrack_limit => {
                            for (key, cpv, removed) in solved {
                                // "Record missed updates." (depgraph.py:2102-2121)
                                // for the packages the solution removes.
                                let missed: Vec<crate::slot_conflict::ConflictMissedUpdate> =
                                    match &trace.conflict_graph {
                                        Some(graph) => removed
                                            .iter()
                                            .filter_map(|package| {
                                                crate::slot_conflict::conflict_missed_update(
                                                    graph, package,
                                                )
                                            })
                                            .collect(),
                                        None => Vec::new(),
                                    };
                                conflict_missed.retain(|(other, _, _)| *other != key);
                                conflict_missed.push((key.clone(), cpv.clone(), missed));
                                pins.insert(key, cpv);
                            }
                            pin_steps += 1;
                        }
                        _ => {
                            // `_feedback_slot_conflict` explores the first
                            // conflict's choices (non-terminal mask steps in
                            // the session's Backtracker); Portage takes no
                            // other step for a slot conflict.
                            let feedback = self.params.slot_conflict_feedback
                                && mask_steps == 0
                                && !first_conflict.is_empty();
                            // A conflict with an installed package
                            // `_complete_graph` added is left to the
                            // backtracker's `_feedback_slot_conflict` masks
                            // (`first_conflict`); no || ( ) choice or parent
                            // version of this run pulled that package in.
                            let complete_graph_conflict = trace.complete_graph_conflict;
                            if !feedback
                                && !complete_graph_conflict
                                && may_backtrack(attempt, &trace)
                                && retry_or_choice(&trace, &mut rejected_choices)
                            {
                                // _feedback_slot_conflict: the conflict, not a
                                // missing atom, rejects this || ( ) choice.
                                pins.clear();
                                continue;
                            }
                            if !feedback
                                && !complete_graph_conflict
                                && may_backtrack(attempt, &trace)
                                && self
                                    .retry_parent_version(
                                        &trace,
                                        &mut pins,
                                        &mut rejected_versions,
                                        &mut rejected_choices,
                                        true,
                                    )
                                    .is_some()
                            {
                                // _feedback_slot_conflict: the conflict, not a
                                // missing atom, masks this parent version.
                                continue;
                            }
                            // Backtracking ran out on a slot conflict:
                            // get_best_run reruns its node's run, whose
                            // missing dependency is what gets displayed.
                            if let Some(first) = best_run_outcome(
                                recorded_autounmask_change(&trace),
                                &mut best_run_failure,
                            ) {
                                return first;
                            }
                            let mut outcome = slot_conflict_outcome(
                                &trace,
                                self.masked_installed(&graph_installed),
                            );
                            // A run that recorded an autounmask change ends
                            // _backtrack_depgraph through need_config_change
                            // and is returned as it is, holding the changes
                            // carried into it. Otherwise backtracking ran out
                            // and get_best_run reruns its node (slot conflict
                            // masks are non-terminal), which holds only the
                            // changes fed back before it.
                            if recorded_autounmask_change(&trace) {
                                outcome.use_changes_recorded = carried_use_changes;
                                outcome.selected_by_run = carried_selections;
                                return outcome.halted_on_config_change(&missing_dep_masks);
                            }
                            outcome.use_changes_recorded = best_run_use_changes;
                            outcome.selected_by_run = best_run_selections;
                            return outcome;
                        }
                    }
                }
            }
        }
        // Every attempt allowed was taken: get_best_run's run (its node holds
        // only the USE changes fed back before it).
        best_run_outcome(false, &mut best_run_failure).unwrap_or_else(|| {
            let mut outcome = ResolvePlanOutcome::failure(ResolveFailure::Unsatisfied(
                "backtrack limit exceeded".to_string(),
            ));
            outcome.use_changes_recorded = best_run_use_changes;
            outcome.selected_by_run = best_run_selections;
            outcome
        })
    }

    /// Whether a pass of the relaxed autounmask resolver recorded a keyword
    /// or package.mask change that need_config_change sees: it added to the
    /// graph a package that only the added `~arch` or the ignored
    /// package.mask makes visible (Portage's `_needed_unstable_keywords` /
    /// `_needed_p_mask_changes`, filled in `_pkg_visibility_check` as soon as
    /// autounmask selects the package). `_have_autounmask_changes` only
    /// counts entries `in digraph_nodes`, so a sibling `_minimize_children`
    /// selected ahead of a missing atom (never added) does not stop
    /// backtracking. Always false outside that resolver.
    fn recorded_unmask_change(&self, trace: &SearchTrace) -> bool {
        trace
            .in_graph
            .iter()
            .any(|cpv| self.selected_by_autounmask(cpv))
    }

    /// Whether selecting `cpv` records a keyword or package.mask change: on
    /// the relaxed autounmask resolver, only that resolver's changes make it
    /// visible. Always false outside that resolver.
    fn selected_by_autounmask(&self, cpv: &str) -> bool {
        self.params.autounmask_strict_accept_keywords.is_some()
            && !self.visible_without_autounmask(cpv)
    }

    /// The resolver of Portage's unmasking autounmask levels
    /// (`depgraph._autounmask_levels`): the `allow_unstable_keywords` levels
    /// unless --autounmask-keep-keywords, and the `allow_package_masks`
    /// levels ("4. USE + license + masks" and the ones after it) unless
    /// --autounmask-keep-masks. It gets the changes of the enabled levels,
    /// and `select_available_search_for` takes them in that level order.
    /// None without autounmask or when neither level is enabled.
    fn autounmask_resolver(&self) -> Option<Resolver<'a>> {
        let levels = self.unmask_levels();
        if !self.params.autounmask || (!levels.unstable_keywords && !levels.package_masks) {
            return None;
        }
        Some(
            Resolver::with_cache(
                self.available,
                self.installed,
                ResolveParams {
                    accept_keywords: {
                        let mut kw = self.params.accept_keywords.clone();
                        if levels.unstable_keywords {
                            kw.push(self.params.unstable_arch());
                        }
                        kw
                    },
                    autounmask: false,
                    autounmask_package_masks: levels.package_masks,
                    autounmask_missing_keywords: levels.missing_keywords,
                    autounmask_strict_accept_keywords: Some(self.params.accept_keywords.clone()),
                    ..self.params.clone()
                },
                self.cache.with_own_visibility(),
            )
            .with_vardb(self.vardb)
            .with_portdb(self.portdb),
        )
    }

    /// Which unmasking levels `depgraph._autounmask_levels` yields: the
    /// `allow_unstable_keywords` ones unless --autounmask-keep-keywords, the
    /// `allow_missing_keywords` ones unless either of
    /// --autounmask-keep-keywords and --autounmask-keep-masks
    /// (depgraph.py:7517, 7531), the `allow_package_masks` ones unless
    /// --autounmask-keep-masks.
    fn unmask_levels(&self) -> UnmaskLevels {
        UnmaskLevels {
            unstable_keywords: !self.params.autounmask_keep_keywords,
            missing_keywords: !(self.params.autounmask_keep_keywords
                || self.params.autounmask_keep_masks),
            package_masks: !self.params.autounmask_keep_masks,
        }
    }

    /// The keyword and package.mask changes selecting `cpvs` needs: the cpvs
    /// only the unstable arch makes visible (`_needed_unstable_keywords`)
    /// and those package.mask hides (`_needed_p_mask_changes`), each once,
    /// for the levels `_autounmask_levels` enables.
    fn autounmask_changes(&self, cpvs: &[String]) -> (Vec<String>, Vec<String>) {
        let levels = self.unmask_levels();
        let mut seen_unstable = BTreeSet::new();
        let mut seen_masked = BTreeSet::new();
        let mut unstable = Vec::new();
        let mut masked = Vec::new();
        for cpv in cpvs {
            let Some(metadata) = self.available.metadata(cpv) else {
                continue;
            };
            // A `**` (missing keyword) hint also sets
            // masked_by_unstable_keywords (depgraph.py:7622-7625), so its
            // package joins `_needed_unstable_keywords` (:7670-7671).
            if levels.unstable_keywords
                && !self.params.keyword_visible(cpv, metadata)
                && (self.params.keyword_visible_with_unstable(cpv, metadata)
                    || (levels.missing_keywords
                        && self.params.keyword_mask_hint(cpv, metadata)
                            == Some(KeywordMaskHint::Missing)))
                && seen_unstable.insert(cpv.clone())
            {
                unstable.push(cpv.clone());
            }
            if levels.package_masks
                && self.package_mask_matches(cpv, metadata)
                && seen_masked.insert(cpv.clone())
            {
                masked.push(cpv.clone());
            }
        }
        (unstable, masked)
    }

    /// The changes Portage recorded before `_resolve` stopped on the
    /// argument at `missing` that nothing satisfies: `_select_package`
    /// records a change as soon as an autounmask level selects a package
    /// (`_pkg_visibility_check`). Under --update, _select_files' greedy-slot
    /// passes call `_greedy_slots` -> `_select_package` for every AtomArg
    /// before `_resolve` (depgraph.py:5400-5442, 5911-5919); otherwise
    /// `_resolve` selects the arguments in order and returns at the missing
    /// one (depgraph.py:5541-5616).
    fn missing_argument_changes(
        &self,
        parsed: &[Atom],
        missing: usize,
    ) -> (Vec<String>, Vec<String>) {
        let Some(relaxed) = self.autounmask_resolver() else {
            return (Vec::new(), Vec::new());
        };
        let considered = if self.params.update {
            parsed
        } else {
            &parsed[..missing]
        };
        let no_iuse = BTreeSet::new();
        let selected: Vec<String> = considered
            .iter()
            .filter(|atom| {
                atom.blocker.is_none()
                    && !relaxed.package_provided_satisfies(atom)
                    && !relaxed.installed_satisfies_for(atom, &no_iuse)
            })
            .filter_map(|atom| {
                relaxed
                    .select_available_search_for(atom, &no_iuse, &BTreeMap::new(), &BTreeMap::new())
                    .filter(|cpv| relaxed.selected_by_autounmask(cpv))
            })
            .collect();
        self.autounmask_changes(&selected)
    }

    /// `--update-if-installed`: an argument with no installed match is
    /// skipped.
    fn argument_skipped_by_update(&self, atom: &Atom) -> bool {
        self.params.update_if_installed && self.installed.match_atom(atom).is_empty()
    }

    /// Attempts to resolve `targets` by also accepting the unstable arch. On
    /// success, returns an outcome whose `unstable_keywords` lists the cpvs that
    /// require a keyword change, with `error` still set (the caller must approve
    /// the change), mirroring emerge's `--autounmask` reporting.
    ///
    /// The relaxed run's own plan is kept as it is: Portage records the keyword
    /// change in `_needed_unstable_keywords` when the package is selected and
    /// keeps resolving, so the graph it serializes is the relaxed run's whole
    /// graph, including the `[uninstall]` tasks and unsolved blockers that
    /// `_validate_blockers` added (`_serialize_tasks`).
    ///
    /// The relaxed resolver is `autounmask_resolver`'s. A package selected
    /// only through package.mask being ignored is reported in
    /// `p_mask_changes` (`_needed_p_mask_changes`).
    fn try_autounmask(&self, targets: &[Atom]) -> Option<ResolvePlanOutcome> {
        let relaxed = self.autounmask_resolver()?;
        let target_strings: Vec<String> = targets.iter().map(atom_to_request).collect();
        let target_refs: Vec<&str> = target_strings.iter().map(String::as_str).collect();
        let mut relaxed_outcome = relaxed.resolve_core(&target_refs);
        // Portage records each change in _pkg_visibility_check as soon as
        // autounmask selects the package, so the changes are still reported
        // when the resolution then fails on something else (a missing
        // dependency or an unsolved blocker, say): keep that failure and
        // list the changes the final pass had made.
        let selected: Vec<String> = if relaxed_outcome.outcome.error.is_none() {
            relaxed_outcome
                .plan
                .iter()
                .filter_map(|item| match item {
                    ResolverPlanItem::Merge(item) => Some(item.cpv.clone()),
                    ResolverPlanItem::Uninstall { .. } | ResolverPlanItem::SolvedBlocker { .. } => {
                        None
                    }
                })
                .collect()
        } else {
            relaxed_outcome.selected_before_failure.clone()
        };
        let mut selected = selected;
        for cpv in relaxed_outcome
            .selected_by_run
            .iter()
            .chain(relaxed.autounmask_considered.borrow().iter())
        {
            if !selected.contains(cpv) {
                selected.push(cpv.clone());
            }
        }
        let (unstable_keywords, p_mask_changes) = self.autounmask_changes(&selected);
        if unstable_keywords.is_empty() && p_mask_changes.is_empty() {
            return None;
        }
        // `_have_autounmask_changes` (depgraph.py:11887-11904) counts only
        // changes of packages in `digraph.nodes`: a complete graph fails on
        // need_config_change when one of its merges needed a change, and
        // otherwise succeeds while still reporting the changes an earlier
        // run carried over. A failed relaxed run carries the flag its own
        // gate set (halted_on_config_change).
        let in_graph = |cpv: &String| {
            relaxed_outcome
                .plan
                .iter()
                .any(|item| matches!(item, ResolverPlanItem::Merge(merge) if merge.cpv == *cpv))
        };
        if relaxed_outcome.outcome.error.is_none()
            && unstable_keywords
                .iter()
                .chain(&p_mask_changes)
                .any(in_graph)
        {
            relaxed_outcome.outcome.error = Some(ResolveFailure::AutounmaskRequired);
            relaxed_outcome.autounmask_change_recorded = true;
        }
        relaxed_outcome.outcome.unstable_keywords = unstable_keywords;
        relaxed_outcome.outcome.p_mask_changes = p_mask_changes;
        Some(relaxed_outcome)
    }

    /// Runs a single resolution pass with the given pins.
    fn resolve_pass(
        &self,
        targets: &[Atom],
        pins: &BTreeMap<SlotKey, String>,
        rejected_choices: &BTreeMap<ChoiceKey, BTreeSet<usize>>,
        rejected_versions: &BTreeMap<SlotKey, BTreeSet<String>>,
        circular_dependency: &CircularDependency,
    ) -> PassResult {
        let mut builder = GraphBuilder {
            circular_dependency: circular_dependency.clone(),
            choice_trees: ChoiceTrees::Filtered,
            resolver: self,
            complete_walk: None,
            complete_added: Vec::new(),
            argument_atoms: targets.to_vec(),
            argument_packages: None,
            edges: BTreeMap::new(),
            selected: BTreeSet::new(),
            roots: Vec::new(),
            children: BTreeMap::new(),
            disjunctive_children: BTreeSet::new(),
            plain_children: BTreeSet::new(),
            expanded_selected: BTreeMap::new(),
            blockers: Vec::new(),
            slot_conflict_parent_blockers: Vec::new(),
            pins: pins.clone(),
            rejected_choices: rejected_choices.clone(),
            rejected_versions: rejected_versions.clone(),
            selections: RefCell::default(),
            reinstalls: RefCell::default(),
            final_db: RefCell::default(),
            final_matches: RefCell::default(),
            graph_needs: RefCell::default(),
            constraints_by_slot: BTreeMap::new(),
            soname_requirements: Vec::new(),
            installed_constraints: Vec::new(),
            expanded_installed: BTreeMap::new(),
            rebuild_triggers: None,
            disjunctions: Vec::new(),
            expansion_path: Vec::new(),
            current_target: None,
            greedy_argument_atoms: Vec::new(),
            deferred: None,
            skip_installed_constraints: false,
            trace: SearchTrace::default(),
        };

        // depgraph._resolve adds every argument's package to the graph (and
        // the _greedy_slots atoms') and pushes it on _dep_stack in argument
        // order before _create_graph adds any dependency; _create_graph then
        // pops the stack last in, first out, so the last argument's
        // dependencies are walked (and fail) first. A keyword or
        // package.mask change an argument needs is recorded even when an
        // argument selected before it fails (unmask_change_selection);
        // _resolve adds each of them to the graph (_add_pkg), so
        // _have_autounmask_changes counts its change.
        let no_iuse = BTreeSet::new();
        for atom in targets {
            if atom.blocker.is_some() || self.argument_skipped_by_update(atom) {
                continue;
            }
            if let Some(cpv) = builder.unmask_change_selection(atom, &no_iuse) {
                builder.trace.record_selection(&cpv, true);
            }
        }
        builder.deferred = Some(Vec::new());
        let mut argument_expansions: Vec<(Atom, bool, DeferredExpansion)> = Vec::new();
        for atom in targets {
            if self.argument_skipped_by_update(atom) {
                continue;
            }
            builder.current_target = Some(atom.clone());
            let argument = ConflictParent::Argument(self.argument_parent(atom));
            let unevaluated = atom_to_request(atom);
            let expanded = builder.expand_atom(
                atom,
                &BTreeSet::new(),
                true,
                None,
                0,
                DepParent {
                    parent: &argument,
                    unevaluated: &unevaluated,
                    child: None,
                },
            );
            argument_expansions.extend(
                builder
                    .take_deferred()
                    .into_iter()
                    .map(|item| (atom.clone(), false, item)),
            );
            if let Err(failure) = expanded {
                // _show_unsatisfied_dep names an argument package's unmet
                // REQUIRED_USE by the argument (its AtomArg parent).
                if matches!(failure, ResolveFailure::RequiredUseUnsatisfied { .. })
                    && builder.trace.missing_chain.is_empty()
                {
                    builder.trace.missing_atom = Some(atom_to_request(atom));
                }
                if matches!(failure, ResolveFailure::Unsatisfied(_)) {
                    builder.trace.chain_entry(&failure).target = Some(atom_to_request(atom));
                }
                builder.trace.missing_argument = Some(atom_to_request(atom));
                return PassResult::Failed {
                    failure,
                    trace: builder.take_trace(false),
                };
            }
            // select_files calls _greedy_slots only for AtomArg arguments
            // (`if not isinstance(arg, AtomArg): continue`,
            // depgraph.py:5419-5421 and :5434-5436): an atom that only a set
            // argument such as @world holds gets no greedy slot atoms.
            let command_line = self.params.argument_atoms.contains(atom);
            let set_member = self
                .params
                .set_argument_atoms
                .iter()
                .any(|(member, _)| member == atom);
            if self.params.update
                && (command_line || !set_member)
                && atom.operator.is_none()
                && atom.version.is_none()
                && atom.slot.is_none()
            {
                // Portage's depgraph._greedy_slots: a slot atom is added for
                // each other installed slot only when _select_package finds a
                // package for it that is lower than the highest package for
                // the plain atom (under --emptytree the installed package is
                // no candidate, so such a slot is dropped).
                let select_package = |atom: &Atom| -> Option<(String, String)> {
                    if let Some(cpv) = builder.select_available(atom) {
                        let slot = package_slot_key(self.available, &cpv).1;
                        return Some((cpv, slot));
                    }
                    if self.params.emptytree {
                        return None;
                    }
                    let cpv = self.installed.match_atom(atom).pop()?;
                    let slot = package_slot_key(self.installed, &cpv).1;
                    Some((cpv, slot))
                };
                let Some((highest, highest_slot)) = select_package(atom) else {
                    continue;
                };
                let slots: BTreeSet<String> = self
                    .installed
                    .match_atom(atom)
                    .into_iter()
                    .map(|cpv| package_slot_key(self.installed, &cpv).1)
                    .filter(|slot| *slot != highest_slot)
                    .collect();
                let greedy_atoms: Vec<Atom> = slots
                    .into_iter()
                    .map(|slot| {
                        let mut slot_atom = atom.clone();
                        slot_atom.slot = Some(SlotDependency {
                            slot: Some(slot),
                            sub_slot: None,
                            operator: None,
                        });
                        slot_atom
                    })
                    .filter(|slot_atom| {
                        select_package(slot_atom).is_some_and(|(cpv, _)| {
                            crate::version::cpv_cmp(&cpv, &highest) == std::cmp::Ordering::Less
                        })
                    })
                    .collect();
                // select_files wraps each greedy atom in its own AtomArg with
                // the argument's `arg`.
                let argument = self.argument_parent(atom);
                for slot_atom in greedy_atoms {
                    if command_line {
                        builder
                            .greedy_argument_atoms
                            .push((slot_atom.clone(), argument.clone()));
                    }
                    let parent = ConflictParent::Argument(argument.clone());
                    let unevaluated = atom_to_request(&slot_atom);
                    let expanded = builder.expand_atom(
                        &slot_atom,
                        &BTreeSet::new(),
                        true,
                        None,
                        0,
                        DepParent {
                            parent: &parent,
                            unevaluated: &unevaluated,
                            child: None,
                        },
                    );
                    argument_expansions.extend(
                        builder
                            .take_deferred()
                            .into_iter()
                            .map(|item| (atom.clone(), true, item)),
                    );
                    if let Err(failure) = expanded {
                        builder.trace.missing_argument = Some(atom_to_request(atom));
                        return PassResult::Failed {
                            failure,
                            trace: builder.take_trace(false),
                        };
                    }
                }
            }
        }
        builder.deferred = None;
        while let Some((atom, greedy, item)) = argument_expansions.pop() {
            builder.current_target = Some(atom.clone());
            if let Err(failure) = builder.run_deferred(item) {
                if !greedy && matches!(failure, ResolveFailure::Unsatisfied(_)) {
                    builder.trace.chain_entry(&failure).target = Some(atom_to_request(&atom));
                }
                builder.trace.missing_argument = Some(atom_to_request(&atom));
                return PassResult::Failed {
                    failure,
                    trace: builder.take_trace(false),
                };
            }
        }

        builder.current_target = None;
        // _resolve adds every argument before _create_graph walks any
        // dependency, and _create_graph pops a queued disjunction only once
        // the _dep_stack is empty.
        if let Err(failure) = builder.drain_disjunctions() {
            return PassResult::Failed {
                failure,
                trace: builder.take_trace(false),
            };
        }

        // SONAME providers and slot-operator rebuilds can pull in each other.
        // Close both queues together within the resolver's backtrack bound so
        // failures retain the same trace as ordinary dependency expansion.
        let mut closure_complete = false;
        for _ in 0..MAX_BACKTRACK {
            let selected_before = builder.selected.len();
            // Each step adds to _dep_stack, and _create_graph pops the
            // disjunctions it queued once the stack is drained.
            let steps = [
                GraphBuilder::resolve_soname_requirements
                    as fn(&mut _) -> Result<(), ResolveFailure>,
                GraphBuilder::apply_soname_reverse_rebuilds,
                GraphBuilder::apply_build_dependency_rebuilds,
            ];
            for step in steps {
                if let Err(failure) = step(&mut builder).and_then(|()| builder.drain_disjunctions())
                {
                    return PassResult::Failed {
                        failure,
                        trace: builder.take_trace(false),
                    };
                }
            }
            if builder.selected.len() == selected_before {
                closure_complete = true;
                break;
            }
        }
        if !closure_complete {
            return PassResult::Failed {
                failure: ResolveFailure::Unsatisfied(
                    "dependency closure limit exceeded".to_string(),
                ),
                trace: builder.take_trace(false),
            };
        }
        builder.complete_graph_unsatisfied();
        // `_process_slot_conflicts`: `if self._dynamic_config._allow_backtracking:
        // self._slot_operator_trigger_reinstalls()` (depgraph.py:2146-2147).
        builder.slot_operator_trigger_reinstalls();

        if self.params.soname_deps
            && let Some((slot_key, constraint)) = builder.first_broken_installed_constraint()
        {
            return PassResult::Conflict {
                slot_key,
                constraints: vec![constraint],
                instances: Vec::new(),
                graph_installed: builder.conflict_graph_installed(),
                trace: builder.take_trace(true),
            };
        }

        // Detect a slot conflict: a cp whose constraints cannot all be met by
        // the single version currently selected.
        if let Some((slot_key, instances)) = builder.first_conflicting_slot() {
            let constraints = builder
                .constraints_by_slot
                .get(&slot_key)
                .cloned()
                .unwrap_or_default();
            return builder.conflict_result(slot_key, constraints, instances, false);
        }

        if let Some((slot_key, instances, installed_atom)) = builder.installed_slot_conflict() {
            builder.trace.complete_graph_conflict = instances
                .iter()
                .any(|package| package.installed && builder.complete_added.contains(&package.cpv));
            // The installed package's atom constrains the slot too, so no
            // shared version settles a conflict it takes part in.
            let mut constraints = builder
                .constraints_by_slot
                .get(&slot_key)
                .cloned()
                .unwrap_or_default();
            constraints.push(ProviderConstraint::Package {
                atom: installed_atom,
                required_iuse: BTreeSet::new(),
            });
            return builder.conflict_result(slot_key, constraints, instances, true);
        }

        // `_process_slot_conflicts` runs `_slot_conflict_backtrack_abi` for
        // every conflict of the package tracker, including those the
        // checks above do not end the pass on.
        builder.slot_conflict_backtrack_abi(true);
        builder.record_use_change_chains();
        let mut trace = builder.trace.clone();
        let forced_rebuilds = builder.abi_rebuild_info();
        let force_reinstall = builder.force_reinstall_merges();
        let graph_installed = builder.graph_installed_packages();
        // Only display() under --tree reads it. It reads the installed
        // packages' blockers, which `finish` collects (again) first.
        let display_graph = if self.params.tree_mode {
            builder.collect_installed_blockers();
            builder.display_graph(&graph_installed.main.iter().cloned().collect())
        } else {
            DisplayGraph::default()
        };
        match builder.finish() {
            Ok((mergelist, buildpkgonly_deps_unsatisfied)) => PassResult::Resolved(
                mergelist,
                graph_installed,
                display_graph,
                ResolvedFacts {
                    use_change_chains: trace.use_change_chains,
                    replace_atoms: trace.replace_atoms,
                    mask_built: trace.mask_built,
                    forced_rebuilds,
                    force_reinstall,
                    buildpkgonly_deps_unsatisfied,
                },
            ),
            Err(SerializeFailure {
                failure,
                mut blocked,
                circular_dependency,
            }) => {
                if let Some(blocked) = &mut blocked {
                    blocked.display_graph = display_graph;
                }
                trace.blocked_serialization = blocked.map(|blocked| *blocked);
                trace.circular_dependency = circular_dependency;
                trace.conflicts_processed = true;
                PassResult::Failed { failure, trace }
            }
        }
    }

    /// Computes the depclean removal list: installed packages not reachable
    /// from the protected set (`world` atoms + the always-protected `@system`
    /// set, supplied via `world_atoms`) through RDEPEND/PDEPEND/DEPEND edges.
    ///
    /// Mirrors emerge `--depclean`: starting from the packages the world set
    /// selects, mark every transitively-required installed package as kept;
    /// everything else is in the clean list (deepest dependents are computed by
    /// reachability, so order is by cpv).
    pub fn depclean(&self, world_atoms: &[&str]) -> Vec<String> {
        let mut keep: BTreeSet<String> = BTreeSet::new();

        // Seed: installed packages matching a world atom.
        let mut frontier: Vec<String> = Vec::new();
        for atom_str in world_atoms {
            let Ok(atom) = Atom::parse_with_options(atom_str, DEPENDENCY_ATOM_OPTIONS) else {
                continue;
            };
            for cpv in self.installed.match_atom(&atom) {
                if keep.insert(cpv.clone()) {
                    frontier.push(cpv);
                }
            }
        }

        // Transitively keep everything reachable via dependency edges.
        while let Some(cpv) = frontier.pop() {
            for dep_atom in self.installed_runtime_deps(&cpv) {
                let mut matches = self.installed.match_atom(&dep_atom);
                if matches.is_empty() {
                    matches.extend(self.installed.cpv_all().into_iter().filter(|candidate| {
                        crate::version::split_cpv(candidate).0 == dep_atom.cp()
                    }));
                }
                for dep_cpv in matches {
                    if keep.insert(dep_cpv.clone()) {
                        frontier.push(dep_cpv);
                    }
                }
            }
            if self.params.soname_deps
                && let Some(requires) = self
                    .installed
                    .metadata(&cpv)
                    .and_then(|metadata| metadata.raw("REQUIRES"))
                && let Ok(requirements) = parse_soname_deps(requires)
            {
                for requirement in requirements {
                    if self.params.soname_provided.contains(&requirement) {
                        continue;
                    }
                    if let Ok(providers) = self.installed.match_soname(&requirement) {
                        for provider in providers {
                            if keep.insert(provider.clone()) {
                                frontier.push(provider);
                            }
                        }
                    }
                }
            }
        }

        // The clean list is every installed package not kept.
        let mut cleanlist: Vec<String> = self
            .installed
            .cpv_all()
            .into_iter()
            .filter(|cpv| !keep.contains(cpv))
            .collect();
        cleanlist.sort_by(|a, b| crate::version::cpv_cmp(a, b));
        cleanlist
    }

    /// The runtime/build dependency atoms of an installed cpv, used to compute
    /// depclean reachability. OR-choices keep all branches' installed matches
    /// (any installed provider of an `|| ( ... )` is protected).
    fn installed_runtime_deps(&self, cpv: &str) -> Vec<Atom> {
        let Some(meta) = self.installed.metadata(cpv) else {
            return Vec::new();
        };
        let use_list: Vec<&str> = self.params.use_flags.iter().map(String::as_str).collect();
        let options = UseReduceOptions {
            uselist: &use_list,
            ..UseReduceOptions::default()
        };
        let mut atoms = Vec::new();
        for key in &self.params.dep_keys {
            let Some(dep_str) = meta.deps.get(key) else {
                continue;
            };
            if dep_str.trim().is_empty() {
                continue;
            }
            if let Ok(reduced) = use_reduce(dep_str, &options) {
                collect_all_atoms(&reduced, &mut atoms);
            }
        }
        atoms
    }

    /// Whether a run that failed this way leaves Backtracker._feedback_missing_dep
    /// a parent to mask (runtime_pkg_mask "missing dependency"); every failure
    /// kind is decided here, so a new one has to choose. Two failures never
    /// do. An unbreakable cycle is found by _serialize_tasks, which records
    /// only the circular_dependency config feedback (resolve_runs takes it
    /// before this is asked). An unmet REQUIRED_USE of a selected
    /// ebuild is kept in _dynamic_config._unsatisfied_deps_for_display,
    /// reported by _show_unsatisfied_dep ("has unmet requirements") and
    /// records no backtrack_infos. And a dependency that fails only on its
    /// USE deps records none either (`fails_only_on_use_deps`). Portage
    /// reports such failures as they are instead of retrying an older or
    /// installed parent.
    fn records_missing_dep_mask(&self, failure: &ResolveFailure) -> bool {
        match failure {
            // _select_files sets _skip_restart for an ambiguous argument
            // (depgraph.py:5340) before any graph is built.
            ResolveFailure::CircularDependency(_)
            | ResolveFailure::RequiredUseUnsatisfied { .. }
            | ResolveFailure::AmbiguousPackageName { .. }
            | ResolveFailure::BuildpkgonlyDepsUnsatisfied => false,
            ResolveFailure::Unsatisfied(_) => !self.fails_only_on_use_deps(failure),
            ResolveFailure::Blocked { .. }
            | ResolveFailure::InvalidDependency(_)
            | ResolveFailure::AutounmaskRequired
            | ResolveFailure::AutounmaskUseRequired
            | ResolveFailure::PolicyRejected { .. }
            | ResolveFailure::InvalidPolicy(_)
            | ResolveFailure::CompleteGraphBreakage { .. }
            | ResolveFailure::SlotConflict => true,
        }
    }

    /// Whether an unsatisfied dependency atom fails only on its USE deps:
    /// `_add_dep` in Portage's depgraph.py selects `dep.atom.without_use`
    /// and skips the "missing dependency" backtrack when that finds a
    /// package ("Do not backtrack if only USE have to be changed").
    fn fails_only_on_use_deps(&self, failure: &ResolveFailure) -> bool {
        let ResolveFailure::Unsatisfied(atom) = failure else {
            return false;
        };
        let Ok(mut atom) = Atom::parse_with_options(atom, DEPENDENCY_ATOM_OPTIONS) else {
            return false;
        };
        if atom.blocker.is_some() || atom.use_deps.is_none() {
            return false;
        }
        // A package satisfying the whole atom means this pass failed on the
        // packages it pinned, not on the USE deps themselves.
        if !self.matching_visible(&atom).is_empty()
            || self.installed_satisfies_for(&atom, &BTreeSet::new())
        {
            return false;
        }
        atom.use_deps = None;
        !self.matching_visible(&atom).is_empty()
            || !self.installed.match_atom(&atom).is_empty()
            || self.autounmask_selects(&atom)
    }

    /// Whether an autounmask level selects a package for `atom` that only
    /// a keyword or package.mask change makes visible: while autounmask is
    /// on, `_select_package` runs the levels after the level-less call
    /// (`_select_pkg_highest_available_imp`, depgraph.py:7549-7575), so
    /// `_add_dep`'s `dep.atom.without_use` check (:3488-3499) counts such a
    /// package too.
    pub(crate) fn autounmask_selects(&self, atom: &Atom) -> bool {
        self.autounmask_resolver()
            .is_some_and(|relaxed| !relaxed.matching_visible(atom).is_empty())
    }

    /// Portage's _feedback_slot_conflict for the slot conflict that
    /// SearchTrace::slot_operator_conflict records: the installed parent that
    /// cannot be rebuilt keeps the installed child in the slot, and the
    /// backtracker masks the new child (runtime_pkg_mask). The rerun's
    /// _select_pkg_highest_available_imp then picks the next package for
    /// the slot: another visible ebuild, or the installed child itself, even
    /// one --update passed over because _equiv_ebuild_visible failed for it
    /// (under --emptytree only an --exclude'd one is a candidate,
    /// [`Resolver::emptytree_skips_installed`]).
    /// Returns false, masking nothing, when the slot has no such package.
    fn mask_slot_operator_conflict_child(
        &self,
        trace: &SearchTrace,
        pins: &mut BTreeMap<SlotKey, String>,
        rejected_versions: &mut BTreeMap<SlotKey, BTreeSet<String>>,
        rejected_choices: &mut BTreeMap<ChoiceKey, BTreeSet<usize>>,
    ) -> bool {
        let Some((slot_key, child)) = &trace.slot_operator_conflict else {
            return false;
        };
        let rejected = rejected_versions.get(slot_key).cloned().unwrap_or_default();
        let other = |cpv: &String| cpv != child && !rejected.contains(cpv);
        let installed_alternative = self.installed.cp_list(&slot_key.0).iter().any(|cpv| {
            !self.emptytree_skips_installed(cpv)
                && package_slot_key(self.installed, cpv) == *slot_key
                && other(cpv)
        });
        let available_alternative = self.available.cp_list(&slot_key.0).iter().any(|cpv| {
            package_slot_key(self.available, cpv) == *slot_key
                && other(cpv)
                && self
                    .available
                    .metadata(cpv)
                    .is_some_and(|metadata| self.params.keyword_visible(cpv, metadata))
                && self.policy_rejection(cpv).is_none()
                && !self.is_masked(cpv)
        });
        if !(installed_alternative || available_alternative) {
            return false;
        }
        rejected_versions
            .entry(slot_key.clone())
            .or_default()
            .insert(child.clone());
        pins.remove(slot_key);
        rejected_choices.clear();
        true
    }

    /// The `(dependency required by ...)` chain `_show_unsatisfied_dep`
    /// prints for a failed dependency: `depgraph._get_dep_chain(myparent,
    /// atom)` (depgraph.py:6272-6470) over this run's `_parent_atoms`
    /// (`trace.tracker`), from the package whose dependency failed:
    ///
    /// - The first step takes the parents of the `best_match_to_list` atom
    ///   among the start package's parent atoms, a set
    ///   ([`Self::parent_atoms_set_order`]), the last of them unless an
    ///   argument comes first (:6327-6356).
    /// - Each later step walks `digraph.parent_nodes(node)` (the parents in
    ///   the order their edges were added, which `_add_pkg` adds with each
    ///   parent atom) and prefers a parent in the merge list (bug #354747),
    ///   then an argument, then the last package parent (:6428-6469).
    /// - Each package is shown with the first atom, in that set's order, it
    ///   pulled its child in through (`patom.unevaluated_atom`, :6373-6383).
    ///
    /// The walk ends at an argument; the session prints it and the sets it is
    /// nested in. `None` when the failure has no argument or passed through a
    /// package whose dependencies the run does not record.
    fn unsatisfied_dep_chain(
        &self,
        trace: &SearchTrace,
        failure: &ResolveFailure,
    ) -> Option<UnsatisfiedChain> {
        let argument = trace.missing_argument.clone()?;
        if trace.missing_chain_broken {
            return None;
        }
        let atom = trace.missing_atom.clone();
        // `_show_unsatisfied_dep(myparent=dep.parent)`: the innermost package
        // of the failure (also for an unmet REQUIRED_USE, which records no
        // missing_parent).
        let failed = trace.missing_chain.first().map(|cpv| {
            let installed = trace.missing_chain_installed.contains(cpv);
            FailedParent {
                cpv: cpv.clone(),
                installed,
                source: if installed {
                    ResolvedPackageSource::Source
                } else {
                    resolved_package_source(self.available, cpv)
                },
            }
        });
        let Some(failed) = &failed else {
            return Some(UnsatisfiedChain {
                parents: Vec::new(),
                argument,
                atom,
                installed: Vec::new(),
                use_atoms: Vec::new(),
                reached_argument: true,
                argument_parent: None,
            });
        };
        let tracker = &trace.tracker;
        let start = PackageInstance {
            cpv: failed.cpv.clone(),
            installed: failed.installed,
        };
        let mut parents = vec![start.clone()];
        let mut use_atoms: Vec<ChainParent> = trace
            .chain_for(failure)
            .parents
            .into_iter()
            .take(1)
            .filter(|parent| parent.cpv == start.cpv)
            .collect();
        let mut chain_argument: Option<String> = None;
        let mut traversed: Vec<ConflictParent> = vec![ConflictParent::Package(start.clone())];
        // The parent atoms of `child` through which `parent` pulled it in.
        let pulled_through = |child: &PackageInstance, parent: &ConflictParent| {
            self.parent_atoms_set_order(tracker, child)
                .into_iter()
                .find(|entry| entry.parent == *parent)
                .cloned()
        };
        let mut child = start.clone();
        let start_atoms = self.parent_atoms_set_order(tracker, &start);
        let mut node: Option<ConflictParent> = Some(ConflictParent::Package(start.clone()));
        if !start_atoms.is_empty() {
            let mut atoms: Vec<Atom> = Vec::new();
            for entry in &start_atoms {
                if !atoms.contains(&entry.atom) {
                    atoms.push(entry.atom.clone());
                }
            }
            let best = self
                .chain_candidate(&start)
                .and_then(|candidate| crate::matching::best_match_to_list(&candidate, &atoms))
                .unwrap_or(&atoms[0])
                .clone();
            for entry in start_atoms.iter().filter(|entry| entry.atom == best) {
                node = Some(entry.parent.clone());
                if matches!(entry.parent, ConflictParent::Argument(_)) {
                    break;
                }
            }
        }
        let mut argument_parent = None;
        while let Some(current) = node.take() {
            traversed.push(current.clone());
            let package = match &current {
                ConflictParent::Argument(parent) => {
                    chain_argument = Some(
                        pulled_through(&child, &current)
                            .map_or_else(|| argument.clone(), |entry| atom_to_request(&entry.atom)),
                    );
                    argument_parent = Some(parent.clone());
                    break;
                }
                ConflictParent::Package(package) => package.clone(),
            };
            if package != start {
                if let Some(entry) = pulled_through(&child, &current) {
                    use_atoms.push(ChainParent {
                        cpv: package.cpv.clone(),
                        atom: atom_to_request(&entry.atom),
                        unevaluated: atom_to_request(&entry.unevaluated),
                    });
                }
                parents.push(package.clone());
            }
            let mut parent_nodes: Vec<&ConflictParent> = Vec::new();
            for entry in tracker.parent_atoms(&package) {
                if !parent_nodes.contains(&&entry.parent) {
                    parent_nodes.push(&entry.parent);
                }
            }
            let mut selected = None;
            let mut parent_arg = None;
            let mut parent_merge = None;
            for parent in parent_nodes {
                if traversed.contains(parent) {
                    continue;
                }
                match parent {
                    ConflictParent::Argument(_) => parent_arg = Some(parent.clone()),
                    ConflictParent::Package(candidate) => {
                        if !candidate.installed {
                            parent_merge = Some(parent.clone());
                        }
                        selected = Some(parent.clone());
                    }
                }
            }
            child = package;
            node = parent_merge.or(parent_arg).or(selected);
        }
        if use_atoms.len() != parents.len() {
            use_atoms.clear();
        }
        Some(UnsatisfiedChain {
            installed: parents
                .iter()
                .filter(|package| package.installed)
                .map(|package| package.cpv.clone())
                .collect(),
            parents: parents.into_iter().map(|package| package.cpv).collect(),
            reached_argument: chain_argument.is_some(),
            argument: chain_argument.unwrap_or(argument),
            atom,
            use_atoms,
            argument_parent,
        })
    }

    /// `Package.__hash__`: `hash(self._hash_key)`, the tuple (type_name,
    /// root, cpv, operation, repo) (Package.py:276-325).
    fn package_hash(&self, package: &PackageInstance) -> i64 {
        use crate::pyset::{str_hash, tuple_hash};
        let (type_name, operation, repo) = if package.installed {
            ("installed", "nomerge", "installed".to_string())
        } else {
            let metadata = self.available.metadata(&package.cpv);
            if metadata.is_some_and(PackageMetadata::is_binary) {
                ("binary", "merge", "binary".to_string())
            } else {
                let repo = metadata
                    .and_then(|metadata| metadata.repo.clone())
                    .unwrap_or_default();
                ("ebuild", "merge", repo)
            }
        };
        tuple_hash(&[
            str_hash(type_name),
            str_hash(&self.params.eroot),
            str_hash(&package.cpv),
            str_hash(operation),
            str_hash(&repo),
        ])
    }

    /// `_parent_atoms[pkg]` as Python iterates it: `_add_parent_atom` adds
    /// each (parent, atom) pair to a set, so its order follows the pair
    /// hashes, `hash((parent, atom))` with `Package.__hash__` =
    /// `hash(_hash_key)` (Package.py:276-325) and `DependencyArg.__hash__` =
    /// `hash((self.arg, self.root_config.root))`, and `Atom.__hash__` the
    /// hash of its string.
    fn parent_atoms_set_order<'t>(
        &self,
        tracker: &'t crate::slot_conflict::PackageTracker,
        package: &PackageInstance,
    ) -> Vec<&'t crate::slot_conflict::ParentAtom> {
        use crate::pyset::{str_hash, tuple_hash};
        let root = str_hash(&self.params.eroot);
        let package_hash = |package: &PackageInstance| self.package_hash(package);
        let entries = tracker.parent_atoms(package);
        let mut set = crate::pyset::PySet::new();
        for (index, entry) in entries.iter().enumerate() {
            let parent = match &entry.parent {
                ConflictParent::Package(parent) => package_hash(parent),
                ConflictParent::Argument(argument) => {
                    tuple_hash(&[str_hash(&argument.arg()), root])
                }
            };
            set.add(
                tuple_hash(&[parent, str_hash(&entry.atom.to_string())]),
                index,
            );
        }
        set.iter().map(|index| &entries[*index]).collect()
    }

    /// The matcher view of a graph package, for `best_match_to_list`.
    fn chain_candidate(&self, package: &PackageInstance) -> Option<crate::matching::Candidate> {
        let db = if package.installed {
            self.vardb
        } else {
            self.available
        };
        let metadata = db.metadata(&package.cpv)?;
        let use_enabled = if package.installed || metadata.is_binary() {
            metadata.use_enabled.iter().cloned().collect()
        } else {
            (*self.effective_use_for(&package.cpv, metadata)).clone()
        };
        Some(crate::matching::Candidate {
            cpv: package.cpv.clone(),
            slot: metadata.slot.clone(),
            sub_slot: metadata.sub_slot.clone(),
            repo: metadata.repo.clone(),
            use_enabled,
            iuse: metadata.iuse.iter().cloned().collect(),
        })
    }

    fn retry_parent_version(
        &self,
        trace: &SearchTrace,
        pins: &mut BTreeMap<SlotKey, String>,
        rejected_versions: &mut BTreeMap<SlotKey, BTreeSet<String>>,
        rejected_choices: &mut BTreeMap<ChoiceKey, BTreeSet<usize>>,
        include_targets: bool,
    ) -> Option<String> {
        // Portage's Backtracker._feedback_missing_dep masks the parent whose
        // dependency is missing (runtime_pkg_mask "missing dependency"); a
        // parent masked that way leaves its own parent's dependency
        // unsatisfied, so the masks walk up the dependency path. Packages
        // selected beside that path (a sibling dependency) are never
        // masked, so only the failure path's version choices are retried.
        let failure_path: Option<Vec<&String>> = (!trace.missing_chain.is_empty()
            && !trace.missing_chain_broken)
            .then(|| trace.missing_chain.iter().collect());
        for choice in trace.versions.iter().rev() {
            if !include_targets && choice.is_target {
                continue;
            }
            if let Some(path) = &failure_path
                && !path.contains(&&choice.selected)
            {
                continue;
            }
            if self.reject_version_choice(choice, pins, rejected_versions, rejected_choices) {
                return Some(choice.selected.clone());
            }
        }
        None
    }

    /// What `slot_conflict_handler` reads of `package`: its USE as
    /// `_pkg_use_enabled` gives it (an ebuild's configured USE with the
    /// autounmask changes, a built package's own), the flags
    /// `iuse.is_valid_flag` accepts, and its REQUIRED_USE.
    pub(crate) fn conflict_package(
        &self,
        package: &PackageInstance,
        recorded_use: &UseChanges,
    ) -> Option<crate::slot_conflict::ConflictPackage> {
        let db = if package.installed {
            self.vardb
        } else {
            self.available
        };
        let metadata = db.metadata(&package.cpv)?;
        let binary = !package.installed && metadata.is_binary();
        let built = package.installed || binary;
        let use_enabled: BTreeSet<String> = if built {
            metadata.use_enabled.iter().cloned().collect()
        } else {
            // _pkg_use_enabled (depgraph.py:7707-7716) returns the USE of the
            // package's _needed_use_config_changes entry when it has one,
            // including the change this pass recorded when it selected the
            // package (_select_pkg_highest_available_imp).
            let mut overrides = self
                .params
                .use_overrides
                .get(&package.cpv)
                .cloned()
                .unwrap_or_default();
            if let Some(changes) = recorded_use.get(&package.cpv) {
                overrides.extend(changes.clone());
            }
            self.effective_use_with_overrides(&package.cpv, metadata, Some(&overrides))
        };
        let iuse: BTreeSet<String> = if built {
            metadata
                .valid_iuse(true)
                .into_iter()
                .map(str::to_string)
                .collect()
        } else {
            self.params
                .valid_iuse_flags(metadata)
                .into_iter()
                .map(str::to_string)
                .collect()
        };
        let iuse_all: BTreeSet<String> = metadata
            .iuse
            .iter()
            .map(|flag| flag.trim_start_matches(['+', '-']).to_string())
            .collect();
        let candidate = crate::matching::Candidate {
            cpv: package.cpv.clone(),
            slot: metadata.slot.clone(),
            sub_slot: metadata.sub_slot.clone(),
            repo: metadata.repo.clone(),
            use_enabled,
            iuse,
        };
        let equiv_ebuild_visible = !package.installed || self.equiv_ebuild_visible(&package.cpv);
        Some(crate::slot_conflict::ConflictPackage {
            candidate,
            iuse_all,
            repo: metadata.repo.clone().unwrap_or_default(),
            binary,
            required_use: metadata.raw("REQUIRED_USE").map(str::to_string),
            eapi: metadata.eapi.clone(),
            equiv_ebuild_visible,
            // The session fills these from --exclude / --useoldpkg-atoms.
            excluded: false,
            useoldpkg: false,
        })
    }

    /// Backtracker._feedback_missing_dep masks `dep.parent` itself
    /// (`runtime_pkg_mask.setdefault(dep.parent, {})["missing dependency"]`,
    /// backtracking.py:197-207): when another visible version matches the
    /// atom that selected the parent ebuild, the rerun selects it. Returns
    /// the masked cpv; None when the parent is installed or no other version
    /// is left.
    fn mask_missing_parent(
        &self,
        trace: &SearchTrace,
        pins: &mut BTreeMap<SlotKey, String>,
        rejected_versions: &mut BTreeMap<SlotKey, BTreeSet<String>>,
        rejected_choices: &mut BTreeMap<ChoiceKey, BTreeSet<usize>>,
    ) -> Option<String> {
        let parent = trace
            .missing_parent
            .as_ref()
            .filter(|parent| !parent.installed)?;
        let choice = trace
            .versions
            .iter()
            .rev()
            .find(|choice| choice.selected == parent.cpv)?;
        self.reject_version_choice(choice, pins, rejected_versions, rejected_choices)
            .then(|| choice.selected.clone())
    }

    /// Rejects `choice`'s selected version when another visible version in
    /// its slot matches its atom, so the next pass selects that one.
    fn reject_version_choice(
        &self,
        choice: &VersionChoice,
        pins: &mut BTreeMap<SlotKey, String>,
        rejected_versions: &mut BTreeMap<SlotKey, BTreeSet<String>>,
        rejected_choices: &mut BTreeMap<ChoiceKey, BTreeSet<usize>>,
    ) -> bool {
        // Another visible match in any slot: the rerun's
        // `_select_pkg_highest_available` takes the best match of the atom
        // that is not masked, whatever its slot.
        let has_alternative = self
            .matching_visible_for(&choice.atom, &choice.required_iuse)
            .into_iter()
            .any(|cpv| {
                cpv != choice.selected
                    && !rejected_versions
                        .get(&package_slot_key(self.available, &cpv))
                        .is_some_and(|rejected| rejected.contains(&cpv))
            });
        // `_feedback_missing_dep` masks the parent whatever else matches;
        // masking a package an optional dependency pulled leaves that
        // dependency unselectable, and `_add_dep` drops it ("This is an
        // unnecessary build-time dep", depgraph.py:3410-3413).
        if !has_alternative && !choice.optional {
            return false;
        }
        rejected_versions
            .entry(choice.slot_key.clone())
            .or_default()
            .insert(choice.selected.clone());
        pins.remove(&choice.slot_key);
        rejected_choices.clear();
        true
    }

    /// The "slot conflict" backtrack info of a pass that ended on a conflict
    /// in `slot_key`, as `_process_slot_conflict` and
    /// `_slot_confict_backtrack` build it (`_emerge/depgraph.py:2149-2279`)
    /// from the package tracker's packages in the slot and their
    /// `_parent_atoms` (`all_parents`, the union of every package's pairs):
    /// - a package that some parent atom does not match is a conflict
    ///   package; the lowest version in the slot (`existing_node`) is one
    ///   too ("consider masking it in order to avoid a missed update as in
    ///   bug 692746");
    /// - they are sorted highest first (`conflict_pkgs.sort(reverse=True)`;
    ///   the sort is stable);
    /// - each gets `conflict_atoms`, the parent atoms that do not match it,
    ///   and, when it has some, every similar visible package of the slot
    ///   that is no conflict package and misses one of them
    ///   (`_iter_similar_available`), masked in the same backtrack choice;
    /// - the choices are sorted by the number of conflict atoms of their
    ///   package (`backtrack_data.sort(key=...)`, stable).
    fn slot_conflict_masks(
        &self,
        slot_key: &SlotKey,
        trace: &SearchTrace,
    ) -> Vec<SlotConflictChoice> {
        let slot_atom = format!("{}:{}", slot_key.0, slot_key.1);
        let Some(graph) = trace.conflict_graph.as_ref() else {
            return Vec::new();
        };
        let Some(conflict) = graph
            .conflicts
            .iter()
            .find(|conflict| conflict.slot_atom == slot_atom)
        else {
            return Vec::new();
        };
        // The packages `_solve_non_slot_operator_slot_conflicts` removed left
        // the `_parent_atoms` of their children (`_remove_pkg`,
        // depgraph.py:4094-4107).
        let removed = trace.removed_by_conflict_solution();
        let mut all_parents: Vec<&crate::slot_conflict::ParentAtom> = Vec::new();
        for package in &conflict.packages {
            for entry in graph.parent_atoms.get(package).into_iter().flatten() {
                let removed_parent = matches!(
                    &entry.parent,
                    ConflictParent::Package(parent) if removed.contains(parent)
                );
                if !removed_parent
                    && !all_parents
                        .iter()
                        .any(|other| other.parent == entry.parent && other.atom == entry.atom)
                {
                    all_parents.push(entry);
                }
            }
        }

        // `atom.match(pkg.with_use(self._pkg_use_enabled(pkg)))`
        // (depgraph.py:2193).
        let matches = |entry: &crate::slot_conflict::ParentAtom, package: &PackageInstance| {
            self.parent_atom_matches_enabled(entry, &package.cpv, package.installed)
        };
        let unmatched = |package: &PackageInstance| -> Vec<&crate::slot_conflict::ParentAtom> {
            all_parents
                .iter()
                .copied()
                .filter(|entry| !matches(entry, package))
                .collect()
        };
        let recorded_use = trace.all_use_changes();
        // The mask's "slot conflict" info, and what `_get_missed_updates`
        // shows of it.
        let mask =
            |package: &PackageInstance, entries: Vec<&crate::slot_conflict::ParentAtom>| {
                let mut packages = BTreeMap::new();
                for instance in std::iter::once(package).chain(entries.iter().filter_map(|entry| {
                    match &entry.parent {
                        ConflictParent::Package(parent) => Some(parent),
                        ConflictParent::Argument(_) => None,
                    }
                })) {
                    if let Some(info) = self.conflict_package(instance, &recorded_use) {
                        packages.insert(instance.clone(), info);
                    }
                }
                SlotConflictMask {
                    package: package.clone(),
                    conflict_atoms: entries
                        .iter()
                        .map(|entry| (entry.parent.clone(), atom_to_request(&entry.atom)))
                        .collect(),
                    missed_update: crate::slot_conflict::ConflictMissedUpdate {
                        package: package.clone(),
                        parent_atoms: entries.into_iter().cloned().collect(),
                        packages,
                    },
                }
            };
        // `remaining`: the conflict packages `_slot_conflict_backtrack_abi`
        // found no update for.
        let mut conflict_pkgs: Vec<PackageInstance> = conflict
            .packages
            .iter()
            .filter(|package| !unmatched(package).is_empty())
            .filter(|package| !trace.abi_handled.contains(package))
            .cloned()
            .collect();
        if conflict_pkgs.is_empty() {
            return Vec::new();
        }
        if let Some(existing) = trace.tracker.lowest_in_slot(&slot_key.0, &slot_key.1)
            && !conflict_pkgs.contains(existing)
        {
            conflict_pkgs.push(existing.clone());
        }
        conflict_pkgs.sort_by(|left, right| crate::version::cpv_cmp(&right.cpv, &left.cpv));
        let Ok(slot_atom) = Atom::parse_with_options(&slot_atom, DEPENDENCY_ATOM_OPTIONS) else {
            return Vec::new();
        };
        let mut backtrack_data: Vec<SlotConflictChoice> = conflict_pkgs
            .iter()
            .map(|package| {
                let conflict_atoms = unmatched(package);
                let mut masks = Vec::new();
                if !conflict_atoms.is_empty() {
                    for similar in self.matching_visible(&slot_atom).into_iter().rev() {
                        let similar = PackageInstance {
                            cpv: similar,
                            installed: false,
                        };
                        if conflict_pkgs.contains(&similar) {
                            continue;
                        }
                        let similar_conflict_atoms: Vec<&crate::slot_conflict::ParentAtom> =
                            conflict_atoms
                                .iter()
                                .copied()
                                .filter(|entry| !matches(entry, &similar))
                                .collect();
                        if !similar_conflict_atoms.is_empty() {
                            masks.push(mask(&similar, similar_conflict_atoms));
                        }
                    }
                }
                masks.push(mask(package, conflict_atoms));
                SlotConflictChoice { masks }
            })
            .collect();
        backtrack_data.sort_by_key(|choice| {
            choice
                .masks
                .last()
                .map_or(0, |mask| mask.conflict_atoms.len())
        });
        backtrack_data
    }

    /// `_process_slot_conflicts`' loop over the package tracker's slot
    /// conflicts (depgraph.py:2143-2144): each conflict `_process_slot_conflict`
    /// sends to `_slot_confict_backtrack` appends its backtrack data to
    /// `backtrack_infos["slot conflict"]`, and
    /// `Backtracker._feedback_slot_conflicts` creates nodes for the first
    /// one only (backtracking.py:178-183: "Only create BacktrackNode
    /// instances for the first conflict which occurred, since the
    /// conflicts that occurred later may have been caused by the first
    /// conflict."). Empty when no conflict reaches `_slot_confict_backtrack`.
    fn process_slot_conflicts(&self, trace: &SearchTrace) -> Vec<SlotConflictChoice> {
        let Some(graph) = trace.conflict_graph.as_ref() else {
            return Vec::new();
        };
        // The conflicts `_solve_non_slot_operator_slot_conflicts` left one
        // package of are gone from the package tracker (`_remove_pkg`) when
        // the loop runs.
        let solved = |slot_atom: &str| {
            trace
                .conflict_solution
                .iter()
                .any(|solved| solved.conflict.slot_atom == slot_atom && solved.kept.len() == 1)
        };
        graph
            .conflicts
            .iter()
            .filter(|conflict| !solved(&conflict.slot_atom))
            .filter_map(|conflict| slot_key_of_atom(&conflict.slot_atom))
            .map(|slot_key| self.slot_conflict_masks(&slot_key, trace))
            .find(|choices| !choices.is_empty())
            .unwrap_or_default()
    }

    /// Computes the highest visible version in `slot_key` that satisfies every
    /// typed package and SONAME constraint gathered by the failed pass.
    fn shared_version(
        &self,
        slot_key: &SlotKey,
        constraints: &[ProviderConstraint],
        rejected_versions: &BTreeMap<SlotKey, BTreeSet<String>>,
    ) -> Option<String> {
        let mut candidates = self.available.cp_list(&slot_key.0);
        candidates.retain(|cpv| package_slot_key(self.available, cpv) == *slot_key);
        candidates.retain(|cpv| {
            self.available
                .metadata(cpv)
                .map(|metadata| self.params.keyword_visible(cpv, metadata))
                .unwrap_or(false)
                && self.policy_rejection(cpv).is_none()
                && !self.is_masked(cpv)
                && rejected_versions
                    .get(slot_key)
                    .is_none_or(|versions| !versions.contains(cpv))
        });
        // Keep only versions satisfying every package and SONAME constraint.
        candidates.retain(|cpv| {
            constraints.iter().all(|constraint| match constraint {
                ProviderConstraint::Package {
                    atom,
                    required_iuse,
                } => self
                    .matching_available_for(atom, required_iuse)
                    .iter()
                    .any(|item| item == cpv),
                ProviderConstraint::Soname(atom) => self
                    .available
                    .metadata(cpv)
                    .is_some_and(|metadata| metadata.provides_soname(atom).unwrap_or(false)),
            })
        });
        // cpv_all is sorted ascending; the best shared version is the highest.
        candidates.pop()
    }
}

/// How `_select_pkg_highest_available_imp`'s installed-db walk ends
/// (`Resolver::installed_walk_end`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum InstalledWalkEnd {
    /// This installed package ends the walk and its flags are compared with
    /// myeb (depgraph.py:8276-8331).
    Compared(String),
    /// An --exclude'd installed package ends the walk without the flag
    /// comparisons (:8280-8285).
    Excluded(String),
    /// Every installed match was passed over (`continue`).
    Exhausted,
}

/// Who asks `_select_pkg_highest_available` for a package, which decides
/// whether the update depth limit applies.
#[derive(Debug, Clone, Copy)]
enum SelectionCaller {
    /// `_dep_check_composite_db.match_pkgs` (dep_check's || choices) calls
    /// `self._depgraph._select_package(self._root, atom)` with no parent
    /// (depgraph.py:11964-11975), so the `parent is not None and not
    /// self._want_update_pkg(parent, pkg)` depth guards (:8016-8020,
    /// :8496-8501) never keep the installed package: it is always
    /// reconsidered.
    DepCheckDb,
    /// A dependency of a package in the graph: `reconsidered` is whether
    /// `_want_update_pkg(parent, pkg)` holds at its depth
    /// (`Resolver::reconsider_at_depth`).
    Dependency { reconsidered: bool },
}

/// The unmasking autounmask levels a request enables (`Resolver::unmask_levels`).
#[derive(Debug, Clone, Copy)]
struct UnmaskLevels {
    unstable_keywords: bool,
    missing_keywords: bool,
    package_masks: bool,
}

/// The unmask hint of an ebuild's KEYWORDS mask reason
/// (`ResolveParams::keyword_mask_hint`, getmaskingstatus.py:123-144).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeywordMaskHint {
    /// `~arch keyword`, hint `~arch`: unmasked by the
    /// `allow_unstable_keywords` levels.
    Unstable,
    /// `missing keyword`, hint `**`: unmasked only by the
    /// `allow_missing_keywords` levels.
    Missing,
    /// `-arch keyword`, no hint: never unmasked.
    Unhinted,
}

fn retry_or_choice(
    trace: &SearchTrace,
    rejected: &mut BTreeMap<ChoiceKey, BTreeSet<usize>>,
) -> bool {
    for (index, choice) in trace.choices.iter().enumerate().rev() {
        let has_alternative = {
            let tried = rejected.entry(choice.key.clone()).or_default();
            tried.insert(choice.selected);
            choice.viable.iter().any(|branch| !tried.contains(branch))
        };
        if has_alternative {
            for later in trace.choices.iter().skip(index + 1) {
                rejected.remove(&later.key);
            }
            return true;
        }
    }
    false
}

fn eapi_supports_slot_operator(eapi: &str) -> bool {
    !matches!(
        eapi,
        "0" | "1" | "2" | "3" | "4" | "3_pre1" | "3_pre2" | "4_pre1"
    )
}

/// Portage eapi.py `eapi_has_required_use` (`_get_eapi_attrs` required_use):
/// every EAPI except 0, 1, 2, 3 and the 3 prereleases.
fn eapi_has_required_use(eapi: &str) -> bool {
    !matches!(eapi, "0" | "1" | "2" | "3" | "3_pre1" | "3_pre2")
}

pub(crate) fn eapi_supports_iuse_effective(eapi: &str) -> bool {
    matches!(
        eapi,
        "5" | "6" | "7" | "8" | "9" | "9-pre1" | "5_pre1" | "5_pre2" | "6_pre1" | "7_pre1"
    )
}

pub(crate) fn matching_rules<'a>(
    rules: &'a [PackageRule],
    cpv: &str,
    metadata: &crate::dbapi::PackageMetadata,
) -> Vec<&'a PackageRule> {
    let cp = crate::version::split_cpv(cpv).0;
    let (category, package) = cp
        .split_once('/')
        .expect("validated CPVs contain a category separator");
    let mut matches: Vec<(usize, &PackageRule)> = rules
        .iter()
        .enumerate()
        .filter(|(_, rule)| {
            policy_atom_may_match_cp(&rule.atom, category, package)
                && metadata.matches_atom(cpv, &rule.atom)
        })
        .collect();
    matches.sort_by(|(left_index, left), (right_index, right)| {
        left.specificity()
            .cmp(&right.specificity())
            .then_with(|| range_specificity(&left.atom, &right.atom))
            .then_with(|| left_index.cmp(right_index))
    });
    matches.into_iter().map(|(_, rule)| rule).collect()
}

fn policy_text_may_match_cp(value: &str, cp: &str) -> bool {
    value.contains(cp) || value.contains('*')
}

fn policy_atom_may_match_cp(atom: &Atom, category: &str, package: &str) -> bool {
    (atom.category.contains('*') || atom.category == category)
        && (atom.package.contains('*') || atom.package == package)
}

fn range_specificity(left: &Atom, right: &Atom) -> std::cmp::Ordering {
    use crate::atom::Operator::{Greater, GreaterEqual, Less, LessEqual};

    let left_direction = match left.operator {
        Some(Greater | GreaterEqual) => 1,
        Some(Less | LessEqual) => -1,
        _ => return std::cmp::Ordering::Equal,
    };
    let right_direction = match right.operator {
        Some(Greater | GreaterEqual) => 1,
        Some(Less | LessEqual) => -1,
        _ => return std::cmp::Ordering::Equal,
    };
    if left_direction != right_direction {
        return std::cmp::Ordering::Equal;
    }
    let (Some(left), Some(right)) = (left.version.as_deref(), right.version.as_deref()) else {
        return std::cmp::Ordering::Equal;
    };
    let ordering = crate::version::vercmp(left, right);
    if left_direction > 0 {
        ordering
    } else {
        ordering.reverse()
    }
}

fn apply_incremental_tokens<'a>(
    values: &mut BTreeSet<String>,
    tokens: impl IntoIterator<Item = &'a str>,
) {
    for token in tokens {
        if token == "-*" {
            values.clear();
        } else if let Some(removed) = token.strip_prefix('-') {
            values.remove(removed);
        } else {
            values.insert(token.to_string());
        }
    }
}

/// The prefix of a `prefix_*` USE token (the part before the `*`, ending in
/// `_`), as config.regenerate's `x[-2:] == "_*"` test reads it.
fn use_wildcard_prefix(flag: &str) -> Option<&str> {
    flag.strip_suffix('*')
        .filter(|prefix| prefix.ends_with('_'))
}

/// USE tokens stacked the way config.regenerate stacks each USE layer
/// (package.use included): `-*` clears, `-prefix_*` removes every flag
/// with that prefix as well as the literal token, `-flag` removes, and
/// anything else enables.
fn apply_use_tokens<'a>(flags: &mut BTreeSet<String>, tokens: impl IntoIterator<Item = &'a str>) {
    for token in tokens {
        if let Some(flag) = token.strip_prefix('-')
            && let Some(prefix) = use_wildcard_prefix(flag)
        {
            flags.retain(|enabled| !enabled.starts_with(prefix));
        }
        apply_incremental_tokens(flags, [token]);
    }
}

fn apply_matching_rules(
    values: &mut BTreeSet<String>,
    rules: &[PackageRule],
    cpv: &str,
    metadata: &crate::dbapi::PackageMetadata,
) {
    for rule in matching_rules(rules, cpv, metadata) {
        apply_incremental_tokens(values, rule.values.iter().map(String::as_str));
    }
}

fn apply_use_policy_layer(
    flag_tokens: &mut Vec<String>,
    force: &mut BTreeSet<String>,
    masked: &mut BTreeSet<String>,
    layer: &UsePolicyLayer,
    cpv: &str,
    metadata: &crate::dbapi::PackageMetadata,
    stable: bool,
) {
    if stable {
        flag_tokens.extend(layer.use_stable.iter().cloned());
    }
    if !cpv.is_empty() {
        for rules in [&layer.package_use]
            .into_iter()
            .chain(stable.then_some(&layer.package_use_stable))
        {
            for rule in matching_rules(rules, cpv, metadata) {
                flag_tokens.extend(rule.values.iter().cloned());
            }
        }
    }

    apply_incremental_tokens(force, layer.use_force.iter().map(String::as_str));
    if stable {
        apply_incremental_tokens(force, layer.use_stable_force.iter().map(String::as_str));
    }
    if !cpv.is_empty() {
        apply_matching_rules(force, &layer.package_use_force, cpv, metadata);
        if stable {
            apply_matching_rules(force, &layer.package_use_stable_force, cpv, metadata);
        }
    }

    apply_incremental_tokens(masked, layer.use_mask.iter().map(String::as_str));
    if stable {
        apply_incremental_tokens(masked, layer.use_stable_mask.iter().map(String::as_str));
    }
    if !cpv.is_empty() {
        apply_matching_rules(masked, &layer.package_use_mask, cpv, metadata);
        if stable {
            apply_matching_rules(masked, &layer.package_use_stable_mask, cpv, metadata);
        }
    }
}

fn package_acceptance(
    global: Option<&[String]>,
    rules: &[PackageRule],
    cpv: &str,
    metadata: &crate::dbapi::PackageMetadata,
) -> Option<Vec<String>> {
    let matching = matching_rules(rules, cpv, metadata);
    if global.is_none() && matching.is_empty() {
        return None;
    }
    let mut tokens = global.unwrap_or_default().to_vec();
    for rule in matching {
        tokens.extend(rule.values.iter().cloned());
    }
    Some(tokens)
}

fn keyword_tokens_visible(keywords: &[String], accepted: &BTreeSet<String>) -> bool {
    let has_stable = keywords
        .iter()
        .any(|keyword| !matches!(keyword.as_bytes().first(), Some(b'~' | b'-')) && keyword != "*");
    let has_testing = keywords.iter().any(|keyword| keyword.starts_with('~'));
    keywords.iter().any(|keyword| {
        keyword == "*"
            || keyword == "**"
            || accepted.contains(keyword)
            || (keyword == "~*" && accepted.iter().any(|item| item.starts_with('~')))
    }) || accepted.contains("**")
        || (has_stable && accepted.contains("*"))
        || (has_testing && accepted.contains("~*"))
}

fn token_policy_rejection(
    metadata: &crate::dbapi::PackageMetadata,
    key: &str,
    accepted: Option<&[String]>,
    use_flags: &BTreeSet<String>,
) -> Option<String> {
    let expression = metadata.raw(key)?.trim();
    if expression.is_empty() {
        return None;
    }
    let accepted = match accepted {
        Some(accepted) => accepted,
        None => return Some(format!("ACCEPT_{key} policy is not configured")),
    };
    let reduced = match reduce_policy(expression, use_flags) {
        Ok(reduced) => reduced,
        Err(error) => return Some(format!("invalid {key} expression: {error}")),
    };
    let mut tokens = BTreeSet::new();
    if let Err(operator) = collect_policy_tokens(&reduced, &mut tokens) {
        return Some(format!("unsupported {key} operator {operator}"));
    }
    let mut missing = Vec::new();
    for token in tokens {
        match token_accepted(token, accepted) {
            Ok(true) => {}
            Ok(false) => missing.push(token),
            Err(reason) => return Some(reason),
        }
    }
    (!missing.is_empty()).then(|| format!("{key} requires {}", missing.join(" ")))
}

fn license_policy_rejection(
    metadata: &crate::dbapi::PackageMetadata,
    accepted: Option<&[String]>,
    use_flags: &BTreeSet<String>,
) -> Option<String> {
    let expression = metadata.raw("LICENSE")?.trim();
    if expression.is_empty() {
        return None;
    }
    let accepted = match accepted {
        Some(accepted) => accepted,
        None => return Some("ACCEPT_LICENSE policy is not configured".to_string()),
    };
    let reduced = match reduce_policy(expression, use_flags) {
        Ok(reduced) => reduced,
        Err(error) => return Some(format!("invalid LICENSE expression: {error}")),
    };
    match license_nodes_accepted(&reduced, accepted) {
        Ok(true) => None,
        Ok(false) => {
            let mut tokens = BTreeSet::new();
            if let Err(operator) = collect_license_tokens(&reduced, &mut tokens) {
                return Some(format!("unsupported LICENSE operator {operator}"));
            }
            Some(format!(
                "LICENSE requires {}",
                tokens.into_iter().collect::<Vec<_>>().join(" ")
            ))
        }
        Err(reason) => Some(reason),
    }
}

fn reduce_policy(
    expression: &str,
    use_flags: &BTreeSet<String>,
) -> Result<Vec<Dep>, crate::dep::DepError> {
    let use_list: Vec<&str> = use_flags.iter().map(String::as_str).collect();
    use_reduce(
        expression,
        &UseReduceOptions {
            uselist: &use_list,
            ..UseReduceOptions::default()
        },
    )
}

fn collect_policy_tokens<'a>(
    nodes: &'a [Dep],
    tokens: &mut BTreeSet<&'a str>,
) -> Result<(), &'a str> {
    for node in nodes {
        match node {
            Dep::Token(token) if matches!(token.as_str(), "||" | "^^" | "??") => {
                return Err(token);
            }
            Dep::Token(token) => {
                tokens.insert(token);
            }
            Dep::Group(inner) => collect_policy_tokens(inner, tokens)?,
        }
    }
    Ok(())
}

fn collect_license_tokens<'a>(
    nodes: &'a [Dep],
    tokens: &mut BTreeSet<&'a str>,
) -> Result<(), &'a str> {
    for node in nodes {
        match node {
            Dep::Token(token) if token == "||" => {}
            Dep::Token(token) if matches!(token.as_str(), "^^" | "??") => return Err(token),
            Dep::Token(token) => {
                tokens.insert(token);
            }
            Dep::Group(inner) => collect_license_tokens(inner, tokens)?,
        }
    }
    Ok(())
}

fn license_nodes_accepted(nodes: &[Dep], accepted: &[String]) -> Result<bool, String> {
    let mut iter = nodes.iter();
    while let Some(node) = iter.next() {
        let satisfied = match node {
            Dep::Token(token) if token == "||" => {
                let Some(Dep::Group(choices)) = iter.next() else {
                    return Err("invalid LICENSE || group".to_string());
                };
                let mut any = false;
                for choice in choices {
                    let choice = match choice {
                        Dep::Token(token) => token_accepted(token, accepted)?,
                        Dep::Group(inner) => license_nodes_accepted(inner, accepted)?,
                    };
                    any |= choice;
                }
                any
            }
            Dep::Token(token) if matches!(token.as_str(), "^^" | "??") => {
                return Err(format!("unsupported LICENSE operator {token}"));
            }
            Dep::Token(token) => token_accepted(token, accepted)?,
            Dep::Group(inner) => license_nodes_accepted(inner, accepted)?,
        };
        if !satisfied {
            return Ok(false);
        }
    }
    Ok(true)
}

fn token_accepted(token: &str, policy: &[String]) -> Result<bool, String> {
    let mut accepted = false;
    for item in policy {
        match item.as_str() {
            "*" => accepted = true,
            "-*" => accepted = false,
            // A group left after expansion is undefined: Portage keeps it as
            // a literal token (LicenseManager.py:110-116) that names nothing.
            item if item == token => accepted = true,
            item if item.strip_prefix('-') == Some(token) => accepted = false,
            _ => {}
        }
    }
    Ok(accepted)
}

/// The dependency strings of `dep_atoms`, in `_add_pkg_deps` order.
fn dependency_strings(dep_atoms: &[DependencyAtom]) -> Vec<DepString> {
    let mut strings: Vec<DepString> = Vec::new();
    for dependency in dep_atoms {
        if !strings.contains(&dependency.string()) {
            strings.push(dependency.string());
        }
    }
    strings.sort_by_key(|string| string.add_order());
    strings
}

fn dependency_depth(cpv: &str, depth: usize) -> usize {
    if depth > 0 && cpv.starts_with("virtual/") {
        depth
    } else {
        depth.saturating_add(1)
    }
}

impl GraphBuilder<'_> {
    fn select_available(&self, atom: &Atom) -> Option<String> {
        self.select_with_iuse(atom, &BTreeSet::new())
    }

    /// The graph node find_existing_node returns (depgraph.py:8223-8260:
    /// the highest node in the slot of the highest visible match, when it
    /// matches the atom), when an installed match `keeps_installed` would
    /// keep exists: the first pass returns that merge before the installed
    /// packages are looked at, whichever slot the installed match is in.
    fn existing_node_in_other_slot(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
    ) -> Option<String> {
        self.resolver.installed_matches(atom).last()?;
        let best = self.select_with_iuse(atom, required_iuse)?;
        let slot = package_slot_key(self.resolver.available, &best);
        self.selected
            .iter()
            .filter(|cpv| package_slot_key(self.resolver.available, cpv) == slot)
            .max_by(|left, right| crate::version::cpv_cmp(left, right))
            .filter(|cpv| self.resolver.package_matches_with_own_use(atom, cpv, false))
            .cloned()
    }

    /// `Resolver::select_available_search_for` under this pass's pins and
    /// rejected versions, once per (atom, required IUSE).
    fn select_with_iuse(&self, atom: &Atom, required_iuse: &BTreeSet<String>) -> Option<String> {
        let key = (atom.clone(), required_iuse.clone());
        if let Some(selected) = self.selections.borrow().get(&key) {
            return selected.clone();
        }
        let selected = self.resolver.select_available_search_for(
            atom,
            required_iuse,
            &self.pins,
            &self.rejected_versions,
        );
        // _wrapped_select_pkg_highest_available_imp's first pass goes on to
        // the installed packages unless the porttree's pick already has a
        // node in the graph (existing_node).
        if !selected
            .as_ref()
            .is_some_and(|cpv| self.selected.contains(cpv))
        {
            self.resolver.record_multislot_aux_gets(atom);
        }
        self.selections.borrow_mut().insert(key, selected.clone());
        selected
    }

    /// Records that this pass selected `cpv` only with the USE `changes`;
    /// like `_needed_use_config_changes`, a package's changes accumulate.
    /// Only the autounmask levels with allow_use_changes record anything
    /// (`_autounmask_levels`), so --autounmask=n / --autounmask-use=n
    /// record nothing.
    fn record_use_change(
        &mut self,
        kind: UseChangeKind,
        cpv: String,
        changes: BTreeMap<String, bool>,
    ) {
        if !self.resolver.params.autounmask_use_changes {
            return;
        }
        let into = match kind {
            UseChangeKind::Selected => &mut self.trace.use_changes_recorded,
            UseChangeKind::Sibling => &mut self.trace.sibling_use_changes,
        };
        add_use_change(into, cpv, changes);
    }

    /// Whether `_select_package` returns the installed package for `atom`
    /// where this (keyword-relaxed autounmask) resolver selects an ebuild.
    /// _select_pkg_highest_available_imp (depgraph.py:7543-7586) tries the
    /// autounmask levels only when the plain selection returned nothing or
    /// an installed package `_want_installed_pkg` refuses. With no ebuild
    /// selectable without a keyword or package.mask change, the plain walk
    /// returns the installed package (no ebuild matched, so its visibility
    /// is not checked, :8024), and a wanted one is kept: no keyword or
    /// package.mask change is recorded for the atom.
    fn plain_selection_keeps_installed(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
    ) -> bool {
        self.resolver
            .select_available_search_for(atom, required_iuse, &self.pins, &self.rejected_versions)
            .is_some_and(|cpv| self.resolver.selected_by_autounmask(&cpv))
            && self.installed_wanted_for_argument(atom, required_iuse)
    }

    /// `Resolver::wants_reinstall` under this pass's pins and rejected
    /// versions, once per (atom, required IUSE, argument, depth). An
    /// argument is selected with no parent; a dependency at `depth` asks
    /// `_want_update_pkg(parent, inst)` (depgraph.py:8016-8023).
    fn wants_reinstall(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
        is_target: bool,
        depth: usize,
    ) -> bool {
        let key = ((atom.clone(), required_iuse.clone()), is_target, depth);
        if let Some(wanted) = self.reinstalls.borrow().get(&key) {
            return *wanted;
        }
        if self.plain_selection_keeps_installed(atom, required_iuse) {
            self.reinstalls.borrow_mut().insert(key, false);
            return false;
        }
        let want_update = |inst: &str| is_target || self.want_update_at(depth, inst, true);
        let wanted = self.resolver.wants_reinstall(
            atom,
            required_iuse,
            &self.pins,
            &self.rejected_versions,
            &want_update,
        );
        self.reinstalls.borrow_mut().insert(key, wanted);
        wanted
    }

    /// `_minimize_children`'s first loop (depgraph.py:4776-4786) calls
    /// `_select_package` for the atoms of the string, in order, before any
    /// is added: the keyword and package.mask changes each selection
    /// records (`record_autounmask_candidates`) are in place for the next
    /// atom's selection.
    ///
    /// `_minimize_children` is a generator: an atom `_select_package` finds
    /// nothing for is yielded at once (`yield (atom, None)`, :4783-4785),
    /// before the atoms after it are selected. When `_add_dep` returns 0 for
    /// it (`add_dep_fails`), `_add_pkg_dep_string` returns 0 (:4630-4631)
    /// and `_add_pkg_deps` returns before reading the later strings
    /// (:4415-4418), so `_select_package` never runs for those atoms and
    /// their changes are never recorded. A blocker is yielded without a
    /// selection (:4777-4779).
    ///
    /// `_add_pkg_dep_string` turns `_autounmask` off for an optional or
    /// ignored string (:4426-4436). The owners here are the unbuilt ebuilds
    /// `add_package_dependencies` walks in the main pass, whose DEPEND and
    /// BDEPEND priority is `optional=(pkg.built or ignore_depend_deps)`
    /// (:4286-4305); for an unbuilt ebuild outside a removal action,
    /// `ignore_depend_deps` is set only by `--root-deps=rdeps` on an EAPI
    /// without BDEPEND (:4238-4243), and then, outside rebuild mode, that
    /// DEPEND is emptied before any string is added (:4258-4262).
    /// `Session::resolver_available` drops that DEPEND only under a target
    /// root, so without one the port still resolves it as a required string
    /// (an open divergence in the resolve success step, not in what this
    /// function records).
    fn record_selection_changes(&self, dep_atoms: &[DependencyAtom]) {
        for dep_string in dependency_strings(dep_atoms) {
            for dependency in dep_atoms
                .iter()
                .filter(|dependency| dependency.string() == dep_string)
            {
                if dependency.blocker.is_some() {
                    continue;
                }
                self.resolver.record_autounmask_candidates(
                    &dependency.atom,
                    &dependency.required_iuse,
                    &self.pins,
                    &self.rejected_versions,
                );
                if self.add_dep_fails(dependency) {
                    return;
                }
            }
        }
    }

    /// Whether `_add_dep` returns 0 for a dependency of an ebuild that
    /// `add_package_dependencies` walks, given `_minimize_children`'s child
    /// for it (depgraph.py:3364-3535): a non-blocker atom (a blocker returns
    /// 1, :3367-3393) that `_select_package` finds no package for
    /// (`dependency_selectable`, :3395-3410). Every branch that returns 1
    /// for a child-less dep is unreachable for these dependencies:
    /// - `dep.collapsed_priority.optional or ...ignored` (:3411-3413), and
    ///   the ignored deps :4620-4628 never hands to `_add_dep`: the port
    ///   gives an unbuilt ebuild's strings no optional or ignored priority
    ///   (see record_selection_changes for Portage's one case,
    ///   `--root-deps=rdeps`).
    /// - `allow_unsatisfied` (:3419-3421) and the `_complete_mode` installed
    ///   parent (:3438-3453): `_create_graph(allow_unsatisfied=True)` runs
    ///   only in `_complete_graph` (:8797, :8836) and `_serialize_tasks`
    ///   (:11687), after `self._dynamic_config._complete_mode = True`
    ///   (:8704) and `self._select_package = self._select_pkg_from_graph`
    ///   (:8707-8709, :11649). The port walks those passes in
    ///   `continue_complete_walk`, not here. Their selectors never call
    ///   `_pkg_visibility_check` with an autounmask_level, so they record no
    ///   change.
    /// - The `_slot_operator_unsatisfied_probe` backtrack (:3462-3470) needs
    ///   `dep.atom.slot_operator_built`, an atom `Package._validate_deps`
    ///   masks an unbuilt ebuild for.
    /// - `dep.parent.installed and dep.parent in _runtime_pkg_mask`
    ///   (:3478-3486): the parent is an ebuild.
    fn add_dep_fails(&self, dependency: &DependencyAtom) -> bool {
        dependency.blocker.is_none() && !self.dependency_selectable(dependency)
    }

    fn select_dependency(&self, dependency: &DependencyAtom) -> Option<String> {
        self.select_with_iuse(&dependency.atom, &dependency.required_iuse)
    }

    /// The package `_select_package` picks for `atom` with a keyword or
    /// package.mask change (the allow_unstable_keywords /
    /// allow_package_masks levels; `_pkg_visibility_check` records it in
    /// `_needed_unstable_keywords` / `_needed_p_mask_changes` at once), when
    /// nothing provided or installed satisfies the atom, so expand_atom will
    /// select exactly this ebuild. Portage selects every argument
    /// (`_resolve`) and every atom of a package's strings (`_add_pkg_deps` ->
    /// `_add_dep`) before `_create_graph` pops any of them, so the change is
    /// already recorded when an earlier argument's or sibling's subtree
    /// fails.
    fn unmask_change_selection(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
    ) -> Option<String> {
        if self
            .resolver
            .params
            .autounmask_strict_accept_keywords
            .is_none()
            || self.resolver.package_provided_satisfies(atom)
            || self.resolver.installed_satisfies_for(atom, required_iuse)
        {
            return None;
        }
        self.resolver
            .select_available_search_for(atom, required_iuse, &self.pins, &self.rejected_versions)
            .filter(|cpv| self.resolver.selected_by_autounmask(cpv))
    }

    /// Appends `child` to `owner`'s ordering children, once per dependency
    /// kind: a package in both DEPEND and RDEPEND enters the digraph at its
    /// RDEPEND position (`_add_pkg_deps` adds RDEPEND first).
    fn push_ordering_child(&mut self, owner: &GraphNode, kind: DependencyKind, child: &GraphNode) {
        let children = self.children.entry(owner.clone()).or_default();
        if !children
            .iter()
            .any(|(existing_kind, existing)| *existing_kind == kind && existing == child)
        {
            children.push((kind, child.clone()));
        }
    }

    fn add_edge(&mut self, owner: GraphNode, dependency: GraphNode, priority: DependencyPriority) {
        self.push_ordering_child(&owner, priority.kind, &dependency);
        self.edges
            .entry(owner)
            .or_default()
            .entry(dependency)
            .or_default()
            .insert(priority);
    }

    /// Records whether `owner`'s edge to `child` joins the digraph with a
    /// queued `|| ( )` group (`disjunctive_children`). A package a plain atom
    /// of the same kind also selects joins it when `_add_pkg_dep_string`
    /// adds the plain atoms, before `_queue_disjunctive_deps`' groups are
    /// popped, so its edge is a plain one.
    fn record_child_kind(
        &mut self,
        owner: &GraphNode,
        dependency: &DependencyAtom,
        child: GraphNode,
    ) {
        let key = (owner.clone(), dependency.priority_kind(), child);
        if !dependency.disjunctive {
            self.disjunctive_children.remove(&key);
            self.plain_children.insert(key);
        } else if !self.plain_children.contains(&key) {
            self.disjunctive_children.insert(key);
        }
    }

    /// Records the digraph edge of `owner`'s `dependency` to `child`, the
    /// node `_add_pkg` added or re-used for it: `dep.child = pkg`
    /// (depgraph.py:3826) after `digraph.add(pkg, dep.parent,
    /// priority=priority)` (:3785), so the edge goes to that exact node, an
    /// installed one included. The priority is `satisfied` when the vardb
    /// has a match for the atom, in the child's slot for a `:=` atom
    /// (`mypriority.satisfied`, :4559-4584).
    fn record_dependency_edge(
        &mut self,
        owner: &GraphNode,
        dependency: &DependencyAtom,
        child: GraphNode,
    ) {
        let direct_runtime_self = child == *owner
            && !dependency.priority_kind().is_build()
            && dependency.atom.category != "virtual";
        if !direct_runtime_self {
            let satisfied = self.installed_satisfies(&dependency.atom, &child);
            self.add_edge(
                owner.clone(),
                child.clone(),
                DependencyPriority {
                    kind: dependency.priority_kind(),
                    satisfied,
                    // buildtime_slot_op / runtime_slot_op: `if
                    // atom.slot_operator == "="` (depgraph.py:4553-4557).
                    slot_operator: dependency.atom.slot_operator() == Some("="),
                },
            );
        }
        if child != *owner {
            self.push_ordering_child(owner, dependency.priority_kind(), &child);
            self.record_child_kind(owner, dependency, child);
        }
    }

    /// Expands a single atom: select a package, record it, and recurse into its
    /// dependencies. `is_target` distinguishes a top-level request (always
    /// considered for merge) from a transitive dependency (may be satisfied by
    /// an installed package).
    /// Selects (or keeps installed) a package for `atom`, whose (parent,
    /// atom) pair `_add_pkg` records in `_parent_atoms` (`dep`). Returns the
    /// node the graph holds for this selection (`dep.child`), or None when
    /// nothing joined the graph (package.provided, an unmet REQUIRED_USE,
    /// or "Replace Child").
    fn expand_atom(
        &mut self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
        is_target: bool,
        stale_owner: Option<&str>,
        depth: usize,
        dep: DepParent<'_>,
    ) -> Result<Option<GraphNode>, ResolveFailure> {
        if self.resolver.package_provided_satisfies(atom) {
            return Ok(None);
        }
        if is_target
            && self.resolver.params.selective
            && !self.resolver.params.newuse
            && !self.resolver.params.changed_deps
            && !self.resolver.params.rebuilt_binaries
            && let Some(cpv) = self.select_with_iuse(atom, required_iuse)
            && self
                .resolver
                .installed
                .cpv_all()
                .iter()
                .any(|installed| installed == &cpv)
            // `_want_installed_pkg` returns True under "selective" only after
            // refusing a package a `force_reinstall` argument yields
            // (`if arg.force_reinstall: return False`, depgraph.py:7319-7323):
            // the `@__auto_slot_operator_replace_installed__` set's atoms,
            // which a slot-operator rebuild backtrack adds as arguments.
            && self.want_installed_pkg(&cpv)
        {
            // `_select_package` returned the installed package for the
            // argument; _resolve adds it to the graph (and
            // `_select_pkg_highest_available` to `_visible_pkgs`) before any
            // dependency, like the kept installed arguments below.
            let root = PackageInstance::installed(cpv.clone());
            if !self.roots.contains(&root) {
                self.roots.push(root);
            }
            let node = self.track_package(PackageInstance::installed(cpv.clone()), atom, dep);
            // The installed package stays, but under --deep _add_pkg_deps
            // still traverses its (dynamic) dependencies.
            if self.resolver.within_depth(depth.saturating_add(1)) {
                self.expand_installed_dependencies(&cpv, depth)?;
            }
            return Ok(node);
        }
        // `Dependency.child` set by _minimize_children (`minimize_packages`):
        // `_add_dep` takes that package instead of selecting one.
        let forced_installed = dep.child.is_some_and(|child| child.installed);
        // A (parent, atom) pair that selected a package before a later
        // autounmask USE change on it stays in `_parent_atoms` as it was
        // matched (see LateUseChange): the rerun selects that package again,
        // with the USE it had then.
        let grandfathered = if dep.child.is_none() {
            self.grandfathered_selection(atom, dep)
        } else {
            None
        };
        // _wrapped_select_pkg_highest_available_imp's find_existing_node
        // pass (depgraph.py:7885-8260) returns the graph node in the slot of
        // the highest visible ebuild before the installed packages are
        // looked at. When the installed match the port would keep sits in
        // another slot, that node is the selection.
        let existing_node = if dep.child.is_none() && grandfathered.is_none() {
            self.existing_node_in_other_slot(atom, required_iuse)
        } else {
            None
        };
        if forced_installed
            || (dep.child.is_none()
                && grandfathered.is_none()
                && existing_node.is_none()
                && self.keeps_installed(atom, required_iuse, is_target, depth))
        {
            // Portage's _resolve adds an argument's installed (nomerge)
            // package to the digraph like any other argument package, so its
            // dependencies enter the digraph (and leaf_nodes order) in
            // _add_pkg_deps order, in argument order with the other roots.
            if is_target
                && let Some(installed_cpv) = self.resolver.installed_matches(atom).last().cloned()
            {
                let root = PackageInstance::installed(installed_cpv);
                if !self.roots.contains(&root) {
                    self.roots.push(root);
                }
            }
            return self.keep_installed_with_deps(atom, stale_owner, is_target, depth, dep);
        }

        self.resolver.record_autounmask_candidates(
            atom,
            required_iuse,
            &self.pins,
            &self.rejected_versions,
        );
        let forced = dep
            .child
            .map(|child| child.cpv.clone())
            .or_else(|| grandfathered.clone())
            .or(existing_node);
        // `_resolve` selects every argument before `_create_graph` adds any
        // dependency, so no slot is taken yet; an --onlydeps argument's
        // package then never joins the package tracker (`_add_pkg`'s `if
        // not pkg.onlydeps:` block, depgraph.py:3675-3756), so the slot
        // pins standing for tracker nodes never apply to it.
        let onlydeps_argument = is_target && depth == 0 && self.resolver.params.onlydeps;
        let select = |this: &Self| {
            if onlydeps_argument {
                this.resolver.select_available_search_for(
                    atom,
                    required_iuse,
                    &BTreeMap::new(),
                    &this.rejected_versions,
                )
            } else {
                this.select_with_iuse(atom, required_iuse)
            }
        };
        let Some(cpv) = forced.or_else(|| select(self)) else {
            // If an installed package satisfies it, accept that silently,
            // unless Portage's autounmask pass would select a higher ebuild
            // with a USE change instead. An argument outside selective mode
            // never falls back to an installed package: Portage reinstalls
            // arguments, so with no visible ebuild it reports the atom as
            // missing (or masked) instead.
            let installed_satisfies =
                if is_target && !self.resolver.params.installed_set_members.contains(atom) {
                    self.installed_wanted_for_argument(atom, required_iuse)
                } else {
                    self.resolver.installed_satisfies_for(atom, required_iuse)
                };
            if installed_satisfies
                && !self.resolver.use_change_preferred(
                    atom,
                    required_iuse,
                    &self.pins,
                    &self.rejected_versions,
                )
            {
                // `_select_package` returned the installed package: `_add_pkg`
                // adds it and `_add_pkg_deps` walks its dependencies within
                // the requested depth (depgraph.py:3735-3793), as for an
                // installed package kept above.
                if is_target
                    && let Some(installed_cpv) =
                        self.resolver.installed_matches(atom).last().cloned()
                {
                    let root = PackageInstance::installed(installed_cpv);
                    if !self.roots.contains(&root) {
                        self.roots.push(root);
                    }
                }
                return self.keep_installed_with_deps(atom, stale_owner, is_target, depth, dep);
            }
            // rejected_candidate skips invalid metadata (a mask, not a policy
            // failure), so only other policy rejections fail here.
            if let Some((cpv, reason)) =
                self.resolver
                    .rejected_candidate(atom, required_iuse, &self.pins)
            {
                return Err(ResolveFailure::PolicyRejected { cpv, reason });
            }
            // _select_pkg_highest_available_imp: when only a USE change makes
            // a visible ebuild satisfy the atom, autounmask selects it and puts
            // the change in _needed_use_config_changes at this point. This
            // pass stops here instead (the session reruns with the change as
            // an override), but the change counts as recorded by this run for
            // need_config_change.
            if let Some((cpv, changes)) = self.resolver.use_change_candidate(atom) {
                self.record_use_change(UseChangeKind::Selected, cpv, changes);
            }
            return Err(ResolveFailure::Unsatisfied(atom_to_request(atom)));
        };

        let before_change = grandfathered.is_some();
        if !before_change && self.resolver.use_dep_met_only_by_override(&cpv, atom) {
            let changes = self.resolver.use_override_changes(&cpv);
            self.record_use_change(UseChangeKind::Selected, cpv.clone(), changes);
        }
        let slot_key = package_slot_key(self.resolver.available, &cpv);
        let package = PackageInstance::available(cpv.clone());
        // An --onlydeps argument's package is an onlydeps node: `_add_pkg`
        // keeps it out of the package tracker (`if not pkg.onlydeps:`,
        // depgraph.py:3675-3756), so it is in no slot conflict, and only
        // records its parent atom (:3784-3793).
        let node = if self.resolver.params.onlydeps && is_target && depth == 0 {
            let entry = crate::slot_conflict::ParentAtom {
                parent: dep.parent.clone(),
                atom: atom.clone(),
                unevaluated: Atom::parse_with_options(dep.unevaluated, DEPENDENCY_ATOM_OPTIONS)
                    .unwrap_or_else(|_| atom.clone()),
            };
            self.trace.tracker.add_parent_atom(&package, entry);
            Some(package)
        } else {
            self.track_package_at(package, atom, dep, before_change)
        };
        self.trace.versions.push(VersionChoice {
            atom: atom.clone(),
            required_iuse: required_iuse.clone(),
            slot_key,
            selected: cpv.clone(),
            is_target,
            optional: false,
        });
        self.record_constraint(
            &cpv,
            ProviderConstraint::Package {
                atom: atom.clone(),
                required_iuse: required_iuse.clone(),
            },
        );
        self.expand_cpv_at(&cpv, is_target, depth, before_change)?;
        Ok(node)
    }

    /// The package a [`LateUseChange`] grandfathered for (`dep.parent`,
    /// `atom`): the pair was in `_parent_atoms[pkg]` before the change was
    /// recorded, matched with the USE the package had then.
    fn grandfathered_selection(&self, atom: &Atom, dep: DepParent<'_>) -> Option<String> {
        let key = (dep.parent.clone(), atom.clone());
        self.resolver
            .params
            .late_use_changes
            .iter()
            .find(|(_, late)| late.parent_atoms.contains(&key))
            .map(|(cpv, _)| cpv.clone())
    }

    /// The REQUIRED_USE failure of the `_add_pkg` call that adds ebuild
    /// `cpv`: `check_required_use(..., self._pkg_use_enabled(pkg), ...)`
    /// (depgraph.py:3641-3651) runs on every call, with the USE the package
    /// has at that moment. `before_change`: the call replays a selection made
    /// before the package's [`LateUseChange`], so the USE is the one it had
    /// then; every other call sees the change.
    fn required_use_failure_at_add(
        &self,
        cpv: &str,
        before_change: bool,
    ) -> Option<ResolveFailure> {
        let metadata = self.resolver.available.metadata(cpv)?;
        if metadata.is_binary() {
            return None;
        }
        match before_change
            .then(|| self.resolver.use_before_late_change(cpv))
            .flatten()
        {
            Some(selected_use) => self.resolver.required_use_failure_with(cpv, &selected_use),
            None => self.resolver.required_use_failure(cpv),
        }
    }

    /// Whether `_select_package` keeps the installed package for `atom`
    /// (instead of selecting an ebuild). `_wrapped_select_pkg_highest_available_imp`
    /// skips every candidate below an ebuild rejected only for its USE (the
    /// packages_with_invalid_use_config / higher_version_rejected check);
    /// with --update (dont_miss_updates) that includes the installed
    /// packages, whatever the dependency's depth. Without --update,
    /// `avoid_update` returns the installed match instead.
    /// - Within the update depth, the autounmask level then selects the
    ///   ebuild with a USE change (or, without one, nothing).
    /// - Beyond it (_too_deep), the autounmask level matches the ebuild with
    ///   the USE change, so nothing is rejected and the installed match is
    ///   kept as for any too-deep dependency. Only when the autounmask levels
    ///   cannot change USE does the run end on the rejected installed match:
    ///   the dependency is unsatisfied.
    ///
    /// A transitive dependency already satisfied by an installed package is
    /// normally not re-merged. With --deep/--update/--newuse the resolver
    /// looks deeper, to consider an upgrade or a USE-driven reinstall.
    fn keeps_installed(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
        is_target: bool,
        depth: usize,
    ) -> bool {
        // `_want_installed_pkg` (depgraph.py:7308-7330) for an argument's
        // installed package: wanted when --exclude names it (:7314-7317),
        // in selective mode, or for a set member nothing visible satisfies.
        let argument_keeps = !is_target
            || self.resolver.selective_target()
            || self.resolver.params.installed_set_members.contains(atom)
            || self
                .resolver
                .installed_matches(atom)
                .last()
                .is_some_and(|cpv| self.resolver.params.excluded_installed.contains(cpv));
        let installed_wanted =
            self.resolver.installed_satisfies_for(atom, required_iuse) && argument_keeps;
        // `_select_pkg_highest_available_imp` (depgraph.py:7540-7588) first
        // selects without an autounmask level, and keeps that package when
        // it is an installed one `_want_installed_pkg` accepts (:7550-7551,
        // :7559-7560). Without a level no ebuild that needs a keyword or
        // package.mask change is visible, so when none visible without one
        // matches, `_wrapped_select_pkg_highest_available_imp` reaches the
        // installed package and accepts it without a visibility check
        // (`elif not pkg.installed or (matched_packages and not
        // avoid_update)`, :8024): the autounmask levels never run.
        if installed_wanted
            && self
                .resolver
                .params
                .autounmask_strict_accept_keywords
                .is_some()
            && !self
                .resolver
                .matching_visible_for(atom, required_iuse)
                .iter()
                .any(|cpv| self.resolver.visible_without_autounmask(cpv))
        {
            return true;
        }
        let installed_rejected = self.resolver.update_passes_over_installed(
            atom,
            required_iuse,
            &self.pins,
            &self.rejected_versions,
            SelectionCaller::Dependency {
                reconsidered: self.resolver.reconsider_at_depth(atom, is_target, depth),
            },
        );
        installed_wanted
            && !installed_rejected
            && !self.force_reinstall_selected(atom, required_iuse)
            && !self.available_argument_reinstalls(atom, required_iuse)
            && !(is_target
                && self
                    .resolver
                    .avoid_update_passes_over_installed(atom, required_iuse))
            && if self.resolver.reconsider_at_depth(atom, is_target, depth) {
                !self.wants_reinstall(atom, required_iuse, is_target, depth)
            } else {
                !self.resolver.too_deep_slot_operator_child_unsatisfied(
                    atom,
                    required_iuse,
                    &self.pins,
                    &self.rejected_versions,
                )
            }
    }

    /// The find_existing_node pass of `_wrapped_select_pkg_highest_available_imp`
    /// (depgraph.py:8215-8260): the highest visible match picks the slot,
    /// and the highest graph node in that slot (`_package_tracker.match(root,
    /// pkg.slot_atom, installed=False)`, installed instances the graph holds
    /// included) is returned when the atom matches it with its own USE
    /// (`atom.match(e_pkg.with_use(...))`). It is in the pick's slot, so the
    /// "higher version available in a different slot" exception
    /// (:8247-8256) does not apply.
    fn find_existing_node(
        &self,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
    ) -> Option<PackageInstance> {
        let best = self.select_with_iuse(atom, required_iuse)?;
        let (cp, slot) = package_slot_key(self.resolver.available, &best);
        self.trace
            .tracker
            .highest_in_slot(&cp, &slot)
            .filter(|node| {
                self.resolver
                    .package_matches_with_own_use(atom, &node.cpv, node.installed)
            })
            .cloned()
    }

    /// `_wrapped_select_pkg_highest_available_imp`'s `want_reinstall = (
    /// reinstall or empty or (found_available_arg and not selective))`
    /// (depgraph.py:7891-7896) for a dependency: outside selective mode the
    /// installed db is skipped when an available package it accepted
    /// matches an argument (`if not installed and myarg:
    /// found_available_arg = True`, :8126-8137), so the ebuild is
    /// reinstalled. The available package the loop accepts first is the one
    /// it selects (`select_with_iuse`). The `_will_replace_child` exemption
    /// (:8121-8125) covers a parent depending on its own slot, which an
    /// argument match makes a reinstall anyway.
    fn available_argument_reinstalls(&self, atom: &Atom, required_iuse: &BTreeSet<String>) -> bool {
        if self.resolver.selective_target() {
            return false;
        }
        let Some(cpv) = self.select_with_iuse(atom, required_iuse) else {
            return false;
        };
        !self
            .resolver
            .arguments_for_package(&cpv, false, &self.greedy_argument_atoms, &|atom| {
                self.visible_packages(atom)
            })
            .is_empty()
    }

    /// `_wrapped_select_pkg_highest_available_imp`'s force_reinstall
    /// check (depgraph.py:8121-8131): the ebuild it selects for `atom` is
    /// matched by a `force_reinstall` argument (`for myarg, myarg_atom in
    /// self._iter_atoms_for_pkg(pkg): if myarg.force_reinstall: reinstall =
    /// True`), so the installed db is skipped (`want_reinstall and
    /// matched_packages`, :7891-7896) at any depth. The exemption `if not
    /// (effective_parent and self._will_replace_child(effective_parent,
    /// root, atom))` (:7364-7385) only covers a parent depending on its own
    /// slot; the auto set names whole slots, so such a parent is replaced by
    /// the same set.
    fn force_reinstall_selected(&self, atom: &Atom, required_iuse: &BTreeSet<String>) -> bool {
        let auto = self.resolver.auto_replace_atoms.borrow();
        if auto.is_empty() {
            return false;
        }
        let Some(cpv) = self.select_with_iuse(atom, required_iuse) else {
            return false;
        };
        auto.iter().any(|auto_atom| {
            self.resolver
                .package_matches_with_own_use(auto_atom, &cpv, false)
        })
    }

    /// The package `_select_package` returns for a (non-argument)
    /// dependency atom, as `expand_atom` selects it: the installed package
    /// it keeps, else the ebuild it selects, else an installed package that
    /// still satisfies the atom.
    fn predicted_child(
        &self,
        dependency: &DependencyAtom,
        depth: usize,
    ) -> Option<PackageInstance> {
        let atom = &dependency.atom;
        let installed = |this: &Self| {
            this.resolver
                .installed_matches(atom)
                .last()
                .map(|cpv| PackageInstance {
                    cpv: cpv.clone(),
                    installed: true,
                })
        };
        if self.resolver.package_provided_satisfies(atom) {
            return None;
        }
        if let Some(node) = self.find_existing_node(atom, &dependency.required_iuse) {
            return Some(node);
        }
        if self.keeps_installed(atom, &dependency.required_iuse, false, depth) {
            return installed(self);
        }
        if let Some(cpv) = self.select_with_iuse(atom, &dependency.required_iuse) {
            return Some(PackageInstance {
                cpv,
                installed: false,
            });
        }
        if self
            .resolver
            .installed_satisfies_for(atom, &dependency.required_iuse)
        {
            return installed(self);
        }
        None
    }

    /// `depgraph._minimize_children` (`_emerge/depgraph.py:4766-4870`) for
    /// the atoms of each dependency string of `dependencies`: when the atoms
    /// of one cp select several packages, a package every one of whose atoms
    /// another selected package also matches is eliminated (installed
    /// packages first, then ebuilds, each in ascending order), each atom
    /// gets the highest remaining package as its child (`Dependency.child`,
    /// so `_add_dep` does not select again), and the cp's atoms are yielded
    /// built slot-operator atoms first, then those whose child conflicts
    /// with the package already in its slot, then the rest, each group in
    /// the order Python iterates the `cp_atoms` set. Once a string has two
    /// atoms with a package, its selected atoms are yielded grouped by cp, in
    /// the order the cps are first reached, and a cp with one package yields
    /// its atoms in `pkg_atom_map` set order; those atoms select their
    /// package as usual.
    fn minimize_packages(
        &mut self,
        dependencies: Vec<DependencyAtom>,
        depth: usize,
    ) -> Vec<DependencyAtom> {
        let mut strings: Vec<DepString> = Vec::new();
        for dependency in &dependencies {
            if !strings.contains(&dependency.string()) {
                strings.push(dependency.string());
            }
        }
        let mut dependencies = dependencies;
        for string in strings {
            let indices: Vec<usize> = (0..dependencies.len())
                .filter(|index| {
                    let dependency = &dependencies[*index];
                    dependency.string() == string && dependency.blocker.is_none()
                })
                .collect();
            if indices.len() < 2 {
                continue;
            }
            let selected: Vec<(usize, PackageInstance)> = indices
                .iter()
                .filter_map(|index| {
                    self.predicted_child(&dependencies[*index], depth)
                        .map(|package| (*index, package))
                })
                .collect();
            // `if len(atom_pkg_map) < 2: yield from atom_pkg_map.items()`
            // (depgraph.py:4788-4790): atom_pkg_map is keyed by the atom.
            let distinct_atoms: BTreeSet<String> = selected
                .iter()
                .map(|(index, _)| dependencies[*index].atom.to_string())
                .collect();
            if distinct_atoms.len() < 2 {
                continue;
            }
            // `for pkgs in cp_pkg_map.values()` (:4792-4798): the atoms are
            // yielded grouped by the cp of their package, the cps in the
            // order atom_pkg_map first reaches them, so a later atom of a cp
            // comes before an atom of another cp listed between them.
            let mut cps: Vec<String> = Vec::new();
            for (_, package) in &selected {
                let cp = crate::version::split_cpv(&package.cpv).0;
                if !cps.contains(&cp) {
                    cps.push(cp);
                }
            }
            let mut yielded: Vec<DependencyAtom> = Vec::with_capacity(selected.len());
            for cp in cps {
                let cp_selected: Vec<&(usize, PackageInstance)> = selected
                    .iter()
                    .filter(|(_, package)| crate::version::split_cpv(&package.cpv).0 == cp)
                    .collect();
                let mut packages: Vec<PackageInstance> = Vec::new();
                for (_, package) in &cp_selected {
                    if !packages.contains(package) {
                        packages.push(package.clone());
                    }
                }
                if packages.len() < 2 {
                    // `if len(pkgs) < 2: for pkg in pkgs: for atom in
                    // pkg_atom_map[pkg]: yield (atom, pkg)` (:4799-4803):
                    // the atoms in the order Python iterates the
                    // pkg_atom_map set (Atom.__hash__ is hash(str),
                    // dep/__init__.py:1683-1684).
                    let atom_strings: Vec<String> = cp_selected
                        .iter()
                        .map(|(index, _)| dependencies[*index].atom.to_string())
                        .collect();
                    for atom_string in crate::pyset::str_set_order(&atom_strings) {
                        yielded.extend(
                            cp_selected
                                .iter()
                                .filter(|(index, _)| {
                                    dependencies[*index].atom.to_string() == atom_string
                                })
                                .map(|(index, _)| dependencies[*index].clone()),
                        );
                    }
                    continue;
                }
                let atom_indices: Vec<usize> =
                    cp_selected.iter().map(|(index, _)| *index).collect();
                // atom_pkg_graph: each atom's children, its own package and
                // every other one it matches.
                let mut children: Vec<(usize, Vec<PackageInstance>)> = atom_indices
                    .iter()
                    .map(|index| {
                        let atom = &dependencies[*index].atom;
                        let own = &selected
                            .iter()
                            .find(|(other, _)| other == index)
                            .expect("selected")
                            .1;
                        let matched = packages
                            .iter()
                            .filter(|package| {
                                *package == own
                                    || self.resolver.package_matches_with_own_use(
                                        atom,
                                        &package.cpv,
                                        package.installed,
                                    )
                            })
                            .cloned()
                            .collect();
                        (*index, matched)
                    })
                    .collect();
                let mut order: Vec<PackageInstance> = packages
                    .iter()
                    .filter(|package| package.installed)
                    .cloned()
                    .collect();
                order.sort_by(|left, right| crate::version::cpv_cmp(&left.cpv, &right.cpv));
                let mut ebuilds: Vec<PackageInstance> = packages
                    .iter()
                    .filter(|package| !package.installed)
                    .cloned()
                    .collect();
                ebuilds.sort_by(|left, right| crate::version::cpv_cmp(&left.cpv, &right.cpv));
                order.extend(ebuilds);
                for package in order {
                    let eliminate = children
                        .iter()
                        .filter(|(_, matched)| matched.contains(&package))
                        .all(|(_, matched)| matched.len() >= 2);
                    if eliminate {
                        for (_, matched) in &mut children {
                            matched.retain(|other| *other != package);
                        }
                    }
                }
                let mut abi = Vec::new();
                let mut conflict = Vec::new();
                let mut normal = Vec::new();
                let atom_strings: Vec<String> = atom_indices
                    .iter()
                    .map(|index| dependencies[*index].atom.to_string())
                    .collect();
                let set_order =
                    crate::pyset::str_set_order(&atom_strings.iter().collect::<Vec<_>>());
                for atom_string in set_order {
                    let Some(position) =
                        atom_strings.iter().position(|other| *other == atom_string)
                    else {
                        continue;
                    };
                    let index = atom_indices[position];
                    let atom = &dependencies[index].atom;
                    let matched = &children
                        .iter()
                        .find(|(other, _)| *other == index)
                        .expect("atom child list")
                        .1;
                    if atom.slot_operator() == Some("=") && atom.sub_slot().is_some() {
                        abi.push(index);
                    } else if matched
                        .iter()
                        .any(|child| self.slot_conflict_with_existing(child, atom))
                    {
                        conflict.push(index);
                    } else {
                        normal.push(index);
                    }
                }
                yielded.extend(abi.into_iter().chain(conflict).chain(normal).map(|index| {
                    let mut matched = children
                        .iter()
                        .find(|(other, _)| *other == index)
                        .expect("atom child list")
                        .1
                        .clone();
                    matched.sort_by(|left, right| crate::version::cpv_cmp(&left.cpv, &right.cpv));
                    let mut dependency = dependencies[index].clone();
                    dependency.child = matched.pop();
                    dependency
                }));
            }
            // The selected atoms come after the string's blockers and
            // missing atoms (yielded inside the first loop, :4776-4785,
            // already first here), so they fill their own places in the
            // order the generator yields them.
            let mut slots: Vec<usize> = selected.iter().map(|(index, _)| *index).collect();
            slots.sort_unstable();
            for (slot, dependency) in slots.into_iter().zip(yielded) {
                dependencies[slot] = dependency;
            }
        }
        dependencies
    }

    /// `_check_slot_conflict(pkg, atom)` reports a conflict: the lowest
    /// package already in the graph in `package`'s slot is another package
    /// that `atom` does not match.
    fn slot_conflict_with_existing(&self, package: &PackageInstance, atom: &Atom) -> bool {
        let db = if package.installed {
            self.resolver.vardb
        } else {
            self.resolver.available
        };
        let (cp, slot) = package_slot_key(db, &package.cpv);
        self.trace
            .tracker
            .lowest_in_slot(&cp, &slot)
            .is_some_and(|existing| {
                existing != package
                    && !self.resolver.package_matches_with_own_use(
                        atom,
                        &existing.cpv,
                        existing.installed,
                    )
            })
    }

    /// Keeps the installed package (see [`Self::keep_installed`]); like any
    /// package `_add_pkg` adds, `_add_pkg_deps` then walks its dependencies
    /// within --deep's depth. A virtual dependency stays at its parent's
    /// depth.
    fn keep_installed_with_deps(
        &mut self,
        atom: &Atom,
        stale_owner: Option<&str>,
        is_target: bool,
        depth: usize,
        dep: DepParent<'_>,
    ) -> Result<Option<GraphNode>, ResolveFailure> {
        let (node, added) = self.keep_installed(atom, stale_owner, dep);
        let transitive_virtual = !is_target && atom.category == "virtual";
        let child_depth = if transitive_virtual {
            depth
        } else {
            depth.saturating_add(1)
        };
        if added && (transitive_virtual || self.resolver.within_depth(child_depth)) {
            self.expand_satisfied_dependencies(atom, depth)?;
        }
        Ok(node)
    }

    /// Keeps the installed package for `atom`: `_select_pkg_highest_available`
    /// returned the installed instance, which `_add_pkg` adds to the graph
    /// (`track_package`).
    ///
    /// Returns the node the graph holds for the selection, and whether it is
    /// the installed package itself. When `_add_pkg` reuses another matching
    /// node already in the slot ("Re-used Child", depgraph.py:3680-3684,
    /// `previously_added`) or adds nothing because the parent replaces it
    /// ("Replace Child", :3707-3732), the installed package's deps are never
    /// queued (`if not previously_added: dep_stack.append(pkg)`,
    /// :3841-3842).
    fn keep_installed(
        &mut self,
        atom: &Atom,
        stale_owner: Option<&str>,
        dep: DepParent<'_>,
    ) -> (Option<GraphNode>, bool) {
        let kept = match dep.child {
            Some(child) => Some(child.cpv.clone()),
            None => self.resolver.installed_matches(atom).last().cloned(),
        };
        let mut added = false;
        let node = kept.and_then(|kept| {
            let installed = PackageInstance::installed(kept);
            let node = self.track_package(installed.clone(), atom, dep);
            added = node.as_ref() == Some(&installed);
            node
        });
        self.installed_constraints.push(InstalledConstraint {
            atom: atom.clone(),
            stale_owner: stale_owner.map(str::to_string),
        });
        (node, added)
    }

    /// `depgraph._add_pkg`'s package tracker and `_parent_atoms` bookkeeping
    /// for `package`, selected for `atom` of `dep`
    /// (`_emerge/depgraph.py:3621-3793`):
    /// - an unbuilt package whose REQUIRED_USE fails records its parent
    ///   atoms but is not added (`if not required_use_is_sat: ...
    ///   self._add_parent_atom(pkg, (dep.parent, dep.atom)) ... return 0`);
    /// - `_check_slot_conflict`: the lowest-version package already in the
    ///   slot is reused when it is the package itself or the atom matches it
    ///   (`matches = atom.match(existing_node.with_use(...))`);
    /// - an installed package whose parent package is in the same slot
    ///   replaces it ("Replace Child"): nothing is recorded;
    /// - otherwise a package not `previously_added` goes into the tracker
    ///   (`_package_tracker.add_pkg(pkg)`), a slot conflict when another
    ///   package holds the slot;
    /// - `(dep.parent, dep.atom)` goes into the package's `_parent_atoms`
    ///   unless the package is its own parent. The `(arg, atom)` pairs of
    ///   `_iter_atoms_for_pkg(pkg)` it adds too are only read for a
    ///   conflicting package, so `record_conflict_graph` adds them there.
    fn track_package(
        &mut self,
        package: PackageInstance,
        atom: &Atom,
        dep: DepParent<'_>,
    ) -> Option<PackageInstance> {
        self.track_package_at(package, atom, dep, false)
    }

    /// [`Self::track_package`], whose REQUIRED_USE check sees the USE of
    /// [`Self::required_use_failure_at_add`]. Returns the package the graph
    /// holds for this selection (the reused node), or None when nothing was
    /// added (REQUIRED_USE failed, or "Replace Child").
    fn track_package_at(
        &mut self,
        package: PackageInstance,
        atom: &Atom,
        dep: DepParent<'_>,
        before_change: bool,
    ) -> Option<PackageInstance> {
        // `_resolve` adds every argument with `onlydeps="--onlydeps" in
        // myopts` (depgraph.py:5505-5516), and `_add_pkg` keeps such a
        // `nomerge` instance out of the package tracker (`if not
        // pkg.onlydeps:`, :3675-3756); a dependency on the same package
        // adds the merge instance.
        // The node is in the digraph all the same, and `_add_pkg` queues its
        // dependencies (:3841-3842).
        if self.resolver.params.onlydeps && matches!(dep.parent, ConflictParent::Argument(_)) {
            return Some(package);
        }
        let db = if package.installed {
            self.resolver.vardb
        } else {
            self.resolver.available
        };
        let (cp, slot) = package_slot_key(db, &package.cpv);
        let required_use_failed = !package.installed
            && self
                .required_use_failure_at_add(&package.cpv, before_change)
                .is_some();
        let entry = crate::slot_conflict::ParentAtom {
            parent: dep.parent.clone(),
            atom: atom.clone(),
            unevaluated: Atom::parse_with_options(dep.unevaluated, DEPENDENCY_ATOM_OPTIONS)
                .unwrap_or_else(|_| atom.clone()),
        };
        let mut package = package;
        if !required_use_failed {
            let mut previously_added = self.trace.tracker.contains(&package);
            if let Some(existing) = self.trace.tracker.lowest_in_slot(&cp, &slot).cloned() {
                // `_check_slot_conflict`: `atom.match(existing_node.with_use(
                // self._pkg_use_enabled(existing_node)))` (depgraph.py:3559-
                // 3561). A pair replayed from before a LateUseChange was
                // matched before that change existed, so it keeps the
                // package's own USE.
                let matches = existing == package
                    || if before_change {
                        self.resolver
                            .parent_atom_matches(&entry, &existing.cpv, existing.installed)
                    } else {
                        self.resolver.parent_atom_matches_enabled(
                            &entry,
                            &existing.cpv,
                            existing.installed,
                        )
                    };
                if matches {
                    package = existing;
                    previously_added = true;
                } else if package.installed
                    && let ConflictParent::Package(parent) = dep.parent
                    && !parent.installed
                    && package_slot_key(self.resolver.available, &parent.cpv)
                        == (cp.clone(), slot.clone())
                {
                    return None;
                }
            }
            if !previously_added {
                self.trace.tracker.add(package.clone(), slot);
            }
        }
        if *dep.parent != ConflictParent::Package(package.clone()) {
            self.trace.tracker.add_parent_atom(&package, entry);
        }
        (!required_use_failed).then_some(package)
    }

    /// The pass's trace, with the slot conflicts its graph holds
    /// (`record_conflict_graph`).
    fn take_trace(&mut self, processed: bool) -> SearchTrace {
        self.record_conflict_graph(processed);
        self.record_use_change_chains();
        std::mem::take(&mut self.trace)
    }

    /// `_parent_atoms[pkg]`: the pairs the tracker recorded, plus the
    /// `_iter_atoms_for_pkg` argument pairs `_add_pkg` records on every call
    /// (`_emerge/depgraph.py:3789-3793`).
    fn parent_atoms_with_arguments(
        &self,
        package: &PackageInstance,
    ) -> Vec<crate::slot_conflict::ParentAtom> {
        let mut entries = self.trace.tracker.parent_atoms(package).to_vec();
        for (argument_atom, argument) in self.argument_parents_for(package) {
            let parent = ConflictParent::Argument(argument);
            if !entries
                .iter()
                .any(|entry| entry.parent == parent && entry.atom == argument_atom)
            {
                entries.push(crate::slot_conflict::ParentAtom {
                    parent,
                    atom: argument_atom.clone(),
                    unevaluated: argument_atom,
                });
            }
        }
        entries
    }

    /// `_parent_atoms[pkg]` in the order Python iterates the set: hashed as
    /// `(parent, atom)` tuples (`Package._hash_key`, `DependencyArg.__hash__`
    /// and the atom string), added in the order `_add_parent_atom` met them.
    fn parent_atom_set_order(
        &self,
        package: &PackageInstance,
    ) -> Vec<crate::slot_conflict::ParentAtom> {
        let eroot = self.resolver.params.eroot.as_str();
        let package_hash = |package: &PackageInstance| {
            let db = if package.installed {
                self.resolver.installed
            } else {
                self.resolver.available
            };
            let metadata = db.metadata(&package.cpv);
            crate::slot_conflict::package_hash(
                eroot,
                package,
                !package.installed && metadata.is_some_and(PackageMetadata::is_binary),
                metadata
                    .and_then(|metadata| metadata.repo.as_deref())
                    .unwrap_or_default(),
            )
        };
        let mut set = crate::pyset::PySet::new();
        for entry in self.parent_atoms_with_arguments(package) {
            let hash = crate::pyset::tuple_hash(&[
                crate::slot_conflict::parent_hash(eroot, &entry.parent, &package_hash),
                crate::pyset::str_hash(&entry.atom.to_string()),
            ]);
            set.add(hash, entry);
        }
        set.iter().cloned().collect()
    }

    /// Records, for every package this run's graph holds with an autounmask
    /// USE change, the chain `_display_autounmask` prints above its
    /// package.use line (`_get_dep_chain_as_comment(pkg,
    /// unsatisfied_dependency=True)`, `_emerge/depgraph.py:10950-10952`),
    /// read from this run's `_parent_atoms` and digraph like Portage's.
    fn record_use_change_chains(&mut self) {
        let mut chains = BTreeMap::new();
        for cpv in self.resolver.params.use_overrides.keys() {
            let start = PackageInstance {
                cpv: cpv.clone(),
                installed: false,
            };
            // `if pkg in self._dynamic_config.digraph` (:10931).
            if !self.trace.tracker.contains(&start) {
                continue;
            }
            if let Some(chain) = self.use_change_chain(&start) {
                chains.insert(cpv.clone(), chain);
            }
        }
        self.trace.use_change_chains = chains;
    }

    /// `depgraph._get_dep_chain(start_node, unsatisfied_dependency=True)`
    /// (`_emerge/depgraph.py:6272-6470`; target_atom is None, so the start
    /// node itself is not listed). `digraph.parent_nodes(node)` is the order
    /// `_add_pkg` first added each parent's edge, which it does together
    /// with `_add_parent_atom` (:3784-3793), so the parents are read from
    /// `_parent_atoms` in the order the pairs were recorded.
    ///
    /// None when the walk reaches a SetArg: `str(node)` and
    /// `graph.parent_nodes(node)` of a SetArg (:6365-6370, :6462-6467) depend
    /// on the nested set arguments `_expand_set_args` adds to the digraph
    /// (:3320-3362), which this graph does not hold; the caller keeps the
    /// chain of the run that recorded the change.
    fn use_change_chain(&self, start: &PackageInstance) -> Option<MissingChain> {
        #[derive(Clone, PartialEq)]
        enum Node {
            Package(PackageInstance),
            Argument(ArgumentParent),
        }
        let node_of = |parent: &ConflictParent| match parent {
            ConflictParent::Package(package) => Node::Package(package.clone()),
            ConflictParent::Argument(argument) => Node::Argument(argument.clone()),
        };
        // `patom.match(start_node)`: the start node's own USE, without the
        // autounmask change `_pkg_use_enabled` reports.
        let matches_start = |entry: &crate::slot_conflict::ParentAtom| {
            self.resolver
                .parent_atom_matches(entry, &start.cpv, start.installed)
        };
        let start_set = self.parent_atom_set_order(start);
        let mut chain = MissingChain::default();
        let mut traversed: Vec<Node> = vec![Node::Package(start.clone())];
        let mut node = Some(Node::Package(start.clone()));
        let mut child = Node::Package(start.clone());

        // start_node_parent_atoms (:6327-6333): a dict keyed by atom (equal
        // atom strings share a key), each with its parents in set order.
        let mut start_node_parent_atoms: Vec<(Atom, Vec<ConflictParent>)> = Vec::new();
        for entry in start_set.iter().filter(|entry| !matches_start(entry)) {
            match start_node_parent_atoms
                .iter_mut()
                .find(|(atom, _)| atom.to_string() == entry.atom.to_string())
            {
                Some((_, parents)) => parents.push(entry.parent.clone()),
                None => {
                    start_node_parent_atoms.push((entry.atom.clone(), vec![entry.parent.clone()]))
                }
            }
        }
        if !start_node_parent_atoms.is_empty() {
            // Every `_parent_atoms` atom here is a package atom
            // (`x.package`), so the SONAME filter (:6340-6345) keeps them
            // all, and best_match_to_list picks the key (:6346-6347).
            // `node.cpv` is a _pkg_str without `use`, so match_from_list
            // skips the atoms' USE deps (portage/dep/__init__.py:3207-3211).
            let metadata = self.resolver.available.metadata(&start.cpv);
            let candidate = crate::matching::Candidate {
                cpv: start.cpv.clone(),
                slot: metadata.and_then(|metadata| metadata.slot.clone()),
                sub_slot: metadata.and_then(|metadata| metadata.sub_slot.clone()),
                repo: metadata.and_then(|metadata| metadata.repo.clone()),
                use_enabled: BTreeSet::new(),
                iuse: BTreeSet::new(),
            };
            let keys: Vec<Atom> = start_node_parent_atoms
                .iter()
                .map(|(atom, _)| atom.without_use())
                .collect();
            let best = crate::matching::best_match_to_list(&candidate, &keys)
                .and_then(|best| keys.iter().position(|key| std::ptr::eq(key, best)))?;
            child = Node::Package(start.clone());
            // :6352-6356: the last parent, unless an initial argument comes
            // first. A command-line AtomArg (greedy slot atoms included) is
            // in `_initial_arg_list`.
            for parent in &start_node_parent_atoms[best].1 {
                node = Some(node_of(parent));
                if matches!(parent, ConflictParent::Argument(ArgumentParent::Atom(_))) {
                    break;
                }
            }
        }

        let mut atom: Option<crate::slot_conflict::ParentAtom> = None;
        while let Some(current) = node.take() {
            traversed.push(current.clone());
            match &current {
                Node::Package(package) => {
                    // :6361-6363.
                    if !self.trace.tracker.contains(package) {
                        break;
                    }
                    if package != start {
                        // :6373-6383: the first pair of `all_parents[child]`
                        // from this parent (the atom of the previous node
                        // stays when there is none).
                        if let Node::Package(child_package) = &child {
                            for entry in self.parent_atom_set_order(child_package) {
                                if entry.parent != ConflictParent::Package(package.clone()) {
                                    continue;
                                }
                                if child_package == start && matches_start(&entry) {
                                    continue;
                                }
                                atom = Some(entry);
                                break;
                            }
                        }
                        let entry = atom.as_ref()?;
                        chain.parents.push(ChainParent {
                            cpv: package.cpv.clone(),
                            atom: atom_to_request(&entry.atom),
                            unevaluated: atom_to_request(&entry.unevaluated),
                        });
                    }
                }
                Node::Argument(ArgumentParent::Atom(argument)) => {
                    // :6365-6370: an AtomArg has no parent nodes.
                    chain.target = Some(argument.clone());
                }
                Node::Argument(ArgumentParent::Set(_)) => return None,
            }
            child = current.clone();
            let Node::Package(package) = &current else {
                // An AtomArg has no parents to walk (:6437).
                break;
            };
            let mut selected_parent = None;
            let mut parent_arg = None;
            let mut parent_merge = None;
            let mut parent_unsatisfied = None;
            let mut seen: Vec<&ConflictParent> = Vec::new();
            let entries = self.parent_atoms_with_arguments(package);
            for entry in &entries {
                if seen.contains(&&entry.parent) {
                    continue;
                }
                seen.push(&entry.parent);
                let parent = node_of(&entry.parent);
                if traversed.contains(&parent) {
                    continue;
                }
                match &entry.parent {
                    ConflictParent::Argument(_) => parent_arg = Some(parent),
                    ConflictParent::Package(parent_package) => {
                        if !parent_package.installed {
                            parent_merge = Some(parent.clone());
                        }
                        if package == start {
                            // :6445-6453.
                            if let Some(first) =
                                start_set.iter().find(|pair| pair.parent == entry.parent)
                                && !matches_start(first)
                            {
                                parent_unsatisfied = Some(parent);
                            }
                        } else {
                            selected_parent = Some(parent);
                        }
                    }
                }
            }
            // :6457-6469.
            node = if parent_unsatisfied.is_some() {
                parent_unsatisfied
            } else if parent_merge.is_some() {
                parent_merge
            } else if let Some(Node::Argument(argument)) = parent_arg {
                match argument {
                    ArgumentParent::Atom(argument) => {
                        chain.target = Some(argument);
                        None
                    }
                    ArgumentParent::Set(_) => return None,
                }
            } else {
                selected_parent
            };
        }
        Some(chain)
    }

    /// Records in the trace the package tracker's slot conflicts with what
    /// `slot_conflict_handler` reads of them. `processed`: the graph was
    /// complete, so `_process_slot_conflicts` ran (`altlist` ->
    /// `_resolve_conflicts`), and `_process_slot_conflict` added to each
    /// conflicting package's `_parent_atoms` every parent atom of the slot
    /// that matches it (`parent_atoms.add(parent_atom)`,
    /// `_emerge/depgraph.py:2183-2197`). A run that failed in `_create_graph`
    /// never gets there.
    fn record_conflict_graph(&mut self, processed: bool) {
        let conflicts = self.trace.tracker.slot_conflicts();
        if conflicts.is_empty() {
            self.trace.conflict_graph = None;
            return;
        }
        let mut parent_atoms: BTreeMap<PackageInstance, Vec<crate::slot_conflict::ParentAtom>> =
            BTreeMap::new();
        for conflict in &conflicts {
            for package in &conflict.packages {
                parent_atoms.insert(package.clone(), self.parent_atoms_with_arguments(package));
            }
            if !processed {
                continue;
            }
            let mut slot_parent_atoms: Vec<crate::slot_conflict::ParentAtom> = Vec::new();
            for package in &conflict.packages {
                for entry in &parent_atoms[package] {
                    if !slot_parent_atoms
                        .iter()
                        .any(|other| other.parent == entry.parent && other.atom == entry.atom)
                    {
                        slot_parent_atoms.push(entry.clone());
                    }
                }
            }
            for package in &conflict.packages {
                for entry in &slot_parent_atoms {
                    let present = parent_atoms[package]
                        .iter()
                        .any(|other| other.parent == entry.parent && other.atom == entry.atom);
                    // `if atom.match(pkg.with_use(self._pkg_use_enabled(pkg)))`
                    // (depgraph.py:2193).
                    if !present
                        && self.resolver.parent_atom_matches_enabled(
                            entry,
                            &package.cpv,
                            package.installed,
                        )
                    {
                        parent_atoms
                            .get_mut(package)
                            .expect("conflict package recorded above")
                            .push(entry.clone());
                    }
                }
            }
        }
        let mut packages = BTreeMap::new();
        let mut involved: Vec<PackageInstance> = parent_atoms.keys().cloned().collect();
        for entries in parent_atoms.values() {
            for entry in entries {
                if let ConflictParent::Package(parent) = &entry.parent {
                    involved.push(parent.clone());
                }
            }
        }
        let recorded_use = self.trace.all_use_changes();
        for package in involved {
            if packages.contains_key(&package) {
                continue;
            }
            if let Some(info) = self.resolver.conflict_package(&package, &recorded_use) {
                packages.insert(package, info);
            }
        }
        self.trace.conflict_graph = Some(crate::slot_conflict::ConflictGraph {
            conflicts,
            parent_atoms,
            packages,
            eroot: self.resolver.params.eroot.clone(),
            allow_backtracking: self.resolver.params.allow_backtracking,
        });
    }

    /// `_iter_atoms_for_pkg(pkg)` with this graph's `_greedy_slots` atoms and
    /// `_visible_pkgs`.
    fn argument_parents_for(&self, package: &PackageInstance) -> Vec<(Atom, ArgumentParent)> {
        self.resolver.arguments_for_package(
            &package.cpv,
            package.installed,
            &self.greedy_argument_atoms,
            &|atom| self.visible_packages(atom),
        )
    }

    fn expand_cpv(
        &mut self,
        cpv: &str,
        is_target: bool,
        depth: usize,
    ) -> Result<(), ResolveFailure> {
        self.expand_cpv_at(cpv, is_target, depth, false)
    }

    /// [`Self::expand_cpv`] for an `_add_pkg` call whose REQUIRED_USE check
    /// sees the USE of [`Self::required_use_failure_at_add`].
    fn expand_cpv_at(
        &mut self,
        cpv: &str,
        is_target: bool,
        depth: usize,
        before_change: bool,
    ) -> Result<(), ResolveFailure> {
        if is_target {
            let root = PackageInstance::available(cpv);
            if !self.roots.contains(&root) {
                self.roots.push(root);
            }
        }
        if self
            .expanded_selected
            .get(cpv)
            .is_some_and(|expanded_depth| *expanded_depth <= depth)
        {
            // `_add_pkg` checks REQUIRED_USE on every call, also for a
            // package already in the graph (depgraph.py:3641-3673). Within a
            // run a package's USE only changes through a LateUseChange, so
            // only such a package can fail a later call after passing the
            // first.
            if self.resolver.params.late_use_changes.contains_key(cpv)
                && let Some(failure) = self.required_use_failure_at_add(cpv, before_change)
            {
                return Err(failure);
            }
            return Ok(());
        }
        self.expanded_selected.insert(cpv.to_string(), depth);

        if self.selected.insert(cpv.to_string()) {
            self.trace.record_selection(cpv, true);
        }
        self.edges
            .entry(PackageInstance::available(cpv))
            .or_default();
        // depgraph._add_pkg checks an unbuilt package's REQUIRED_USE before
        // adding its dependencies; an unmet one fails the run right there.
        if let Some(failure) = self.required_use_failure_at_add(cpv, before_change) {
            return Err(failure);
        }
        if let Some(deferred) = self.deferred.as_mut() {
            deferred.push(DeferredExpansion::Package {
                cpv: cpv.to_string(),
                is_target,
                depth,
            });
            return Ok(());
        }
        self.add_package_dependencies(cpv, is_target, depth)
    }

    /// The packages the current selection pushed on `_dep_stack`, in push
    /// order.
    fn take_deferred(&mut self) -> Vec<DeferredExpansion> {
        self.deferred
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// Pops one `_dep_stack` entry: adds the package's dependencies unless
    /// it was meanwhile reached (and expanded) at a smaller depth.
    fn run_deferred(&mut self, item: DeferredExpansion) -> Result<(), ResolveFailure> {
        match item {
            DeferredExpansion::Package {
                cpv,
                is_target,
                depth,
            } => {
                if self
                    .expanded_selected
                    .get(&cpv)
                    .is_some_and(|expanded_depth| *expanded_depth < depth)
                {
                    return Ok(());
                }
                self.add_package_dependencies(&cpv, is_target, depth)
            }
            DeferredExpansion::Installed {
                installed_cpv,
                depth,
            } => {
                if self
                    .expanded_installed
                    .get(&installed_cpv)
                    .is_some_and(|expanded_depth| *expanded_depth < depth)
                {
                    return Ok(());
                }
                self.add_installed_dependencies(&installed_cpv, depth)
            }
        }
    }

    /// Portage `_add_pkg_deps` for a selected package popped from
    /// `_dep_stack`.
    fn add_package_dependencies(
        &mut self,
        cpv: &str,
        is_target: bool,
        depth: usize,
    ) -> Result<(), ResolveFailure> {
        self.trace.deps_added.insert(cpv.to_string());
        // `_add_pkg_deps` reduces the dependency strings with
        // `_pkg_use_enabled(pkg)` as it is when the package is popped
        // (depgraph.py:4179): the USE before a LateUseChange when the
        // dependencies were added before it was recorded.
        let before_change = self
            .resolver
            .params
            .late_use_changes
            .get(cpv)
            .is_some_and(|late| late.deps_added);
        let (dep_atoms, disjunctions) = match self.resolver.available.metadata(cpv) {
            Some(metadata) => {
                let argument_package = self.is_argument_package(cpv, false);
                self.dependency_parts_at(cpv, metadata, false, argument_package, before_change)?
            }
            None => (Vec::new(), Vec::new()),
        };
        // _add_pkg_dep_string adds only what _queue_disjunctive_deps yields;
        // the `virtual/` atoms (marked `disjunctive`) wait on
        // _dep_disjunctive_stack with the || ( ) groups, so _create_graph
        // pops them only once the _dep_stack is empty.
        // A binary package's build-time dependencies have an optional
        // priority (`optional=(pkg.built or ...)`, depgraph.py:4286-4305):
        // as for an installed parent (expand_installed_dependency_atoms), one
        // nothing selects without autounmask is dropped instead of failing it.
        let binary = self
            .resolver
            .available
            .metadata(cpv)
            .is_some_and(PackageMetadata::is_binary);
        let dep_atoms: Vec<DependencyAtom> = dep_atoms
            .into_iter()
            .filter(|dependency| {
                !binary
                    || dependency.blocker.is_some()
                    || !dependency.kind.is_build()
                    || dependency.test
                    || self.selectable_without_autounmask(dependency)
            })
            .collect();
        let (virtual_atoms, dep_atoms): (Vec<DependencyAtom>, Vec<DependencyAtom>) = dep_atoms
            .into_iter()
            .partition(|dependency| dependency.disjunctive);
        self.queue_disjunctions(cpv, false, disjunctions, virtual_atoms, is_target, depth);
        self.expand_dependency_atoms(cpv, dep_atoms, is_target, depth)?;

        if self.resolver.params.soname_deps
            && let Some(requires) = self
                .resolver
                .available
                .metadata(cpv)
                .and_then(|metadata| metadata.raw("REQUIRES"))
        {
            let requirements = parse_soname_deps(requires).map_err(|error| {
                ResolveFailure::InvalidDependency(format!("{cpv} REQUIRES: {error}"))
            })?;
            self.soname_requirements
                .extend(requirements.into_iter().map(|atom| (cpv.to_string(), atom)));
        }

        Ok(())
    }

    /// Portage `_queue_disjunctive_deps` for every dependency string of
    /// `owner` (an ebuild, or with `installed` the installed package): the
    /// `|| ( )` groups of each string (`disjunctions`) and the `virtual/`
    /// atoms wait on `_dep_disjunctive_stack`.
    fn queue_disjunctions(
        &mut self,
        owner: &str,
        installed: bool,
        mut disjunctions: Vec<StringDisjunctions>,
        mut virtual_atoms: Vec<DependencyAtom>,
        is_target: bool,
        depth: usize,
    ) {
        // _add_pkg_deps calls _queue_disjunctive_deps once per dependency
        // string, in RDEPEND, PDEPEND, DEPEND, BDEPEND order, and each call
        // queues one entry for that string (_queue_disjunction). _create_graph
        // pops one entry (_pop_disjunction: _dep_disjunctive_stack.pop()) and
        // then drains _dep_stack, so the BDEPEND groups are chosen, and the
        // packages they pull in walked, before the RDEPEND groups are chosen.
        // A key's --with-test-deps string is queued on its own, before the
        // key's plain string (depgraph.py:4344-4354, 4397-4402).
        let group_count: usize = disjunctions.iter().map(|string| string.choices.len()).sum();
        let mut strings: Vec<DepString> = disjunctions
            .iter()
            .map(|string| string.string)
            .chain(virtual_atoms.iter().map(DependencyAtom::string))
            .collect();
        strings.sort_by_key(|string| string.add_order());
        strings.dedup();
        for dep_string in strings {
            let (choices, first_choice) = match disjunctions
                .iter()
                .position(|string| string.string == dep_string)
            {
                Some(index) => {
                    let string = disjunctions.swap_remove(index);
                    (string.choices, string.first_choice)
                }
                None => (Vec::new(), group_count),
            };
            let string_virtual_atoms;
            (string_virtual_atoms, virtual_atoms) = virtual_atoms
                .into_iter()
                .partition(|dependency| dependency.string() == dep_string);
            self.disjunctions.push(PendingDisjunction {
                owner: owner.to_string(),
                installed,
                choices,
                first_choice,
                virtual_atoms: string_virtual_atoms,
                is_target,
                depth,
                path: self.expansion_path.clone(),
                target: self.current_target.clone(),
            });
        }
    }

    /// Portage `_pop_disjunction`: resolves the queued `|| ( ... )` groups,
    /// last queued first, each once every dependency added before it (and
    /// what those pulled in) is in the graph, so dep_zapdeps'
    /// preferred_in_graph sees them. The chosen atoms are expanded like the
    /// owner's other dependencies; a failure names the owner's dependency
    /// chain as recorded when the group was queued.
    fn drain_disjunctions(&mut self) -> Result<(), ResolveFailure> {
        while let Some(pending) = self.disjunctions.pop() {
            let saved_path = std::mem::replace(&mut self.expansion_path, pending.path.clone());
            let saved_target = std::mem::replace(&mut self.current_target, pending.target.clone());
            let mut atoms = pending.virtual_atoms;
            if !pending.choices.is_empty() {
                self.resolve_or_choices(
                    &pending.owner,
                    pending.installed,
                    &pending.choices,
                    pending.first_choice,
                    &mut atoms,
                    pending.depth,
                );
            }
            let result = if pending.installed {
                self.expand_installed_dependency_atoms(&pending.owner, atoms, pending.depth)
            } else {
                self.expand_dependency_atoms(
                    &pending.owner,
                    atoms,
                    pending.is_target,
                    pending.depth,
                )
            };
            self.expansion_path = saved_path;
            self.current_target = saved_target;
            if let Err(failure) = result {
                for (parent, atom, unevaluated) in pending.path.iter().rev() {
                    if matches!(
                        failure,
                        ResolveFailure::Unsatisfied(_) | ResolveFailure::PolicyRejected { .. }
                    ) {
                        self.trace.missing_chain.push(parent.clone());
                    }
                    if matches!(failure, ResolveFailure::Unsatisfied(_)) {
                        self.trace.chain_entry(&failure).parents.push(ChainParent {
                            cpv: parent.clone(),
                            atom: atom_to_request(atom),
                            unevaluated: unevaluated.clone(),
                        });
                    }
                }
                if let Some(target) = &pending.target {
                    if matches!(failure, ResolveFailure::Unsatisfied(_)) {
                        self.trace.chain_entry(&failure).target = Some(atom_to_request(target));
                    }
                    self.trace.missing_argument = Some(atom_to_request(target));
                }
                return Err(failure);
            }
        }
        Ok(())
    }

    /// `mypriority.satisfied` (depgraph.py:4559-4584): an installed package
    /// matches the atom; for a `:=` atom only one in the selected child's
    /// slot and sub-slot ("Do not allow slotted deps to be satisfied by wrong
    /// slots").
    fn installed_satisfies(&self, atom: &Atom, child: &GraphNode) -> bool {
        let matches = self.resolver.installed_matches(atom);
        if atom.slot_operator() != Some("=") {
            return !matches.is_empty();
        }
        let db = if child.installed {
            self.resolver.installed
        } else {
            self.resolver.available
        };
        let child_slot = package_slot_identity(db, &child.cpv);
        matches.iter().any(|installed| {
            package_slot_identity(self.resolver.installed, installed) == child_slot
        })
    }

    /// Selects and expands a package's dependency atoms (its plain ones, or
    /// the atoms an `|| ( ... )` choice picked), recording each edge.
    fn expand_dependency_atoms(
        &mut self,
        cpv: &str,
        dep_atoms: Vec<DependencyAtom>,
        is_target: bool,
        depth: usize,
    ) -> Result<(), ResolveFailure> {
        let child_depth = dependency_depth(cpv, depth);
        self.record_selection_changes(&dep_atoms);
        let (dep_atoms, probed) = self.unselectable_first(dep_atoms, child_depth);
        self.record_probed(probed);
        let dep_atoms = self.minimize_packages(dep_atoms, child_depth);
        // `_add_pkg_deps` selects a package for every atom of the popped
        // package (`_add_dep` -> `_add_pkg`) before `_create_graph` pops any
        // of them: each package newly added to the graph is pushed on
        // `_dep_stack`, and the last one pushed has its dependencies added
        // first. So every sibling is in the graph (its REQUIRED_USE checked,
        // its keyword or USE change recorded) before a child's own dependency
        // can fail.
        let outer = self.deferred.replace(Vec::new());
        let mut pushed: Vec<(usize, DeferredExpansion)> = Vec::new();
        for (index, dependency) in dep_atoms.iter().enumerate() {
            if dependency.blocker.is_some() {
                // "Slot collision nodes are not allowed to block other
                // packages since blocker validation is only able to account
                // for one package per slot" (_add_dep, depgraph.py:3367-3378):
                // no Blocker for a parent in `conflict.pkgs[1:]` of a slot
                // conflict the tracker holds when its deps are added.
                if self.is_slot_conflict_parent(&PackageInstance::available(cpv), &[]) {
                    self.slot_conflict_parent_blockers
                        .push((dependency.atom.clone(), cpv.to_string()));
                    continue;
                }
                // Portage never merges an --onlydeps argument package, so
                // _validate_blockers has no blocker of its to resolve.
                if !(self.resolver.params.onlydeps && is_target && depth == 0) {
                    self.blockers
                        .push((dependency.atom.clone(), cpv.to_string(), false));
                }
                continue;
            }
            if dependency.priority_kind().is_build()
                && self.installed_self_bootstrap_satisfies(
                    cpv,
                    &dependency.atom,
                    &dependency.required_iuse,
                )
            {
                continue;
            }
            self.expansion_path.push((
                cpv.to_string(),
                dependency.atom.clone(),
                dependency.unevaluated.clone(),
            ));
            // expand_dependency_atoms' owners are the ebuilds expand_cpv
            // selected (their plain atoms and their || ( ) choices alike).
            let owner = PackageInstance::available(cpv);
            let parent = ConflictParent::Package(owner.clone());
            let expanded = self.expand_atom(
                &dependency.atom,
                &dependency.required_iuse,
                false,
                None,
                child_depth,
                DepParent {
                    parent: &parent,
                    unevaluated: &dependency.unevaluated,
                    child: dependency.child.as_ref(),
                },
            );
            self.expansion_path.pop();
            pushed.extend(self.take_deferred().into_iter().map(|item| (index, item)));
            if let Err(failure) = &expanded
                && *failure == ResolveFailure::Unsatisfied(atom_to_request(&dependency.atom))
                && self.is_binary_node(cpv)
                && self.slot_operator_unsatisfied(&owner, &dependency.atom)
            {
                continue;
            }
            let child = match expanded {
                Ok(child) => child,
                Err(failure) => {
                    self.deferred = outer;
                    self.note_dependency_failure(cpv, dependency, &failure, false);
                    return Err(failure);
                }
            };
            if let Some(child) = child {
                self.record_dependency_edge(&owner, dependency, child);
            }
        }
        self.deferred = outer;
        self.run_pushed(cpv, &dep_atoms, pushed, false)
    }

    /// Pops what one package's dependencies pushed on `_dep_stack`, last
    /// pushed first, each under the dependency that pushed it.
    fn run_pushed(
        &mut self,
        cpv: &str,
        dep_atoms: &[DependencyAtom],
        mut pushed: Vec<(usize, DeferredExpansion)>,
        installed: bool,
    ) -> Result<(), ResolveFailure> {
        while let Some((index, item)) = pushed.pop() {
            let dependency = &dep_atoms[index];
            // expand_installed_dependencies keeps no frames for an installed
            // parent.
            if !installed {
                self.expansion_path.push((
                    cpv.to_string(),
                    dependency.atom.clone(),
                    dependency.unevaluated.clone(),
                ));
            }
            let expanded = self.run_deferred(item);
            if !installed {
                self.expansion_path.pop();
            }
            if let Err(failure) = expanded {
                self.note_dependency_failure(cpv, dependency, &failure, installed);
                return Err(failure);
            }
        }
        Ok(())
    }

    /// Records `cpv` (and the dependency it was adding) in the failure's
    /// dependency chain, the way `_add_dep` names the parent of the
    /// unsatisfied atom; an installed parent is named `[installed]`.
    fn note_dependency_failure(
        &mut self,
        cpv: &str,
        dependency: &DependencyAtom,
        failure: &ResolveFailure,
        installed: bool,
    ) {
        // An unmet REQUIRED_USE (`_add_pkg`'s show_req_use) is shown with
        // the same dependency chain, but records no backtrack info.
        let required_use = matches!(failure, ResolveFailure::RequiredUseUnsatisfied { .. });
        if required_use
            || matches!(
                failure,
                ResolveFailure::Unsatisfied(_) | ResolveFailure::PolicyRejected { .. }
            )
        {
            if !required_use && self.trace.missing_parent.is_none() {
                self.trace.missing_parent = Some(FailedParent {
                    cpv: cpv.to_string(),
                    installed,
                    source: if installed {
                        ResolvedPackageSource::Source
                    } else {
                        resolved_package_source(self.resolver.available, cpv)
                    },
                });
            }
            if self.trace.missing_chain.is_empty()
                && !self.trace.missing_chain_broken
                && (required_use
                    || *failure == ResolveFailure::Unsatisfied(atom_to_request(&dependency.atom)))
            {
                self.trace.missing_atom = Some(dependency.unevaluated.clone());
            }
            self.trace.missing_chain.push(cpv.to_string());
            if installed {
                self.trace.missing_chain_installed.push(cpv.to_string());
            }
        }
        if required_use || matches!(failure, ResolveFailure::Unsatisfied(_)) {
            self.trace.chain_entry(failure).parents.push(ChainParent {
                cpv: cpv.to_string(),
                atom: atom_to_request(&dependency.atom),
                unevaluated: dependency.unevaluated.clone(),
            });
        }
    }

    /// Records the packages `_minimize_children`'s `_select_package` calls
    /// picked (see minimize_children): each is selected, and its USE change,
    /// if it needed one, is recorded.
    fn record_probed(&mut self, probed: Vec<ProbedSelection>) {
        for ProbedSelection {
            cpv: probed_cpv,
            use_change,
            in_graph,
        } in probed
        {
            match use_change {
                ProbedUseChange::None => {}
                ProbedUseChange::Override(changes) => {
                    self.record_use_change(UseChangeKind::Selected, probed_cpv.clone(), changes);
                }
                ProbedUseChange::Sibling(changes) => {
                    self.record_use_change(UseChangeKind::Sibling, probed_cpv.clone(), changes);
                }
            }
            self.trace.record_selection(&probed_cpv, in_graph);
        }
    }

    /// Orders a package's dependency atoms the way `_add_pkg_deps` and
    /// `depgraph._minimize_children` reach them (see minimize_children): an
    /// atom no package can be selected for (not even with an autounmask USE
    /// change) fails the package before any selectable sibling's own
    /// dependencies are walked, in its string or an earlier one. So a missing
    /// dependency of a package is reported before a sibling's failure, and
    /// before a USE change a later sibling would need.
    ///
    /// The generator still calls `_select_package` on the atoms before the
    /// first missing one, which records their keyword changes and their USE
    /// changes (`_select_pkg_highest_available_imp` puts a package selected
    /// only with a USE change in `_needed_use_config_changes`); those
    /// packages are returned second, each with the USE change it was
    /// selected with.
    fn unselectable_first(
        &self,
        dep_atoms: Vec<DependencyAtom>,
        child_depth: usize,
    ) -> (Vec<DependencyAtom>, Vec<ProbedSelection>) {
        // `_add_pkg_deps` adds a package's dependency strings in the order
        // RDEPEND, PDEPEND, DEPEND, BDEPEND (each key's test string first)
        // and stops at the first string that has a missing atom, so a USE
        // change an RDEPEND atom needs is recorded before a missing DEPEND
        // atom ends the run.
        //
        // The || ( ) choices are not part of this order: `_add_pkg_dep_string`
        // queues them (`_queue_disjunctive_deps`, see drain_disjunctions) and
        // `_pop_disjunction` resolves them once the plain atoms are in the
        // graph, so a DEPEND atom's package can satisfy an RDEPEND choice.
        let strings = dependency_strings(&dep_atoms);
        self.minimize_children(&dep_atoms, strings, child_depth)
    }

    /// `depgraph._minimize_children` over each dependency string (the atoms
    /// of one `DepString`), the strings taken in `strings` order up to the first one
    /// with a missing atom: the atoms Portage acts on before that failure
    /// come first, then the atoms that select a package. Also returns the
    /// packages `_select_package` picked before the first missing atom (every
    /// selectable atom of the earlier strings and those before it in its own
    /// string), with whether each needed a USE change.
    fn minimize_children(
        &self,
        dep_atoms: &[DependencyAtom],
        strings: Vec<DepString>,
        child_depth: usize,
    ) -> (Vec<DependencyAtom>, Vec<ProbedSelection>) {
        // `_add_pkg_deps` calls `_add_pkg_dep_string` for each string in
        // turn, and `_add_dep` only adds a selected child to the graph and
        // pushes it on `_dep_stack`: no child's own dependencies are walked
        // until every string of the parent has been added. The first string
        // with an atom nothing can be selected for ends the parent
        // (`return 0`) before any selectable sibling, in that string or an
        // earlier one, is expanded, and the later strings are never read.
        // This port expands a selected child at once, so the atoms Portage
        // reaches before that failure go first:
        // - from each string before the failing one, its blockers and the
        //   atoms only an autounmask USE change selects (`_add_dep` adds
        //   those with the change, which then stops backtracking; here they
        //   fail this pass so the session reruns with the change);
        // - from the failing string, its blockers and missing atoms
        //   (`_minimize_children` yields those at once, the selectable
        //   atoms only after the loop).
        // The atoms that select a package as they are follow, in order, and
        // then those of the strings never read.
        let mut first = Vec::with_capacity(dep_atoms.len());
        let mut rest = Vec::new();
        let mut unreached = Vec::new();
        let mut probed = Vec::new();
        let mut missing_seen = false;
        for dep_string in strings {
            let string: Vec<&DependencyAtom> = dep_atoms
                .iter()
                .filter(|dependency| dependency.string() == dep_string)
                .collect();
            if missing_seen {
                unreached.extend(string.into_iter().cloned());
                continue;
            }
            let selectable: Vec<bool> = string
                .iter()
                .map(|dependency| !self.add_dep_fails(dependency))
                .collect();
            let string_fails = selectable.iter().any(|selectable| !selectable);
            let mut missing_in_string = false;
            for (dependency, selectable) in string.into_iter().zip(selectable) {
                if dependency.blocker.is_some() {
                    first.push(dependency.clone());
                } else if !selectable {
                    missing_in_string = true;
                    first.push(dependency.clone());
                } else if self
                    .plain_selection_keeps_installed(&dependency.atom, &dependency.required_iuse)
                {
                    rest.push(dependency.clone());
                } else if let Some(cpv) = self.select_dependency(dependency) {
                    // `_select_package` has picked it: in an earlier
                    // string, and in the failing one before its first
                    // missing atom. When it keeps the installed package
                    // (`predicted_child`, as `expand_atom` will), it
                    // selects no ebuild and records no change.
                    let keeps_installed = self
                        .predicted_child(dependency, child_depth)
                        .is_some_and(|child| child.installed);
                    if !missing_in_string && !keeps_installed {
                        let use_change = if self
                            .resolver
                            .use_dep_met_only_by_override(&cpv, &dependency.atom)
                        {
                            ProbedUseChange::Override(self.resolver.use_override_changes(&cpv))
                        } else {
                            ProbedUseChange::None
                        };
                        probed.push(ProbedSelection {
                            cpv,
                            use_change,
                            in_graph: !string_fails,
                        });
                    }
                    rest.push(dependency.clone());
                } else if self
                    .resolver
                    .installed_satisfies_for(&dependency.atom, &dependency.required_iuse)
                {
                    rest.push(dependency.clone());
                } else if !string_fails {
                    first.push(dependency.clone());
                } else {
                    // dependency_selectable's autounmask USE level: ahead of
                    // the missing atom in the failing string, the package is
                    // selected with the USE change, which is recorded but
                    // does not stop backtracking (SearchTrace's
                    // sibling_use_changes).
                    if !missing_in_string
                        && let Some((cpv, changes)) =
                            self.resolver.use_change_candidate(&dependency.atom)
                    {
                        probed.push(ProbedSelection {
                            cpv,
                            use_change: ProbedUseChange::Sibling(changes),
                            in_graph: false,
                        });
                    }
                    rest.push(dependency.clone());
                }
            }
            missing_seen = string_fails;
        }
        if !missing_seen {
            // Every selected child is expanded below, which records it; only
            // the changes must be known before a child's own failure
            // (_have_autounmask_changes sees every change the parent's
            // strings recorded): the USE changes, and the keyword and
            // package.mask changes of the children unmask_change_selection
            // picks.
            let unmask_changes: BTreeSet<String> = dep_atoms
                .iter()
                .filter(|dependency| dependency.blocker.is_none())
                .filter_map(|dependency| {
                    self.unmask_change_selection(&dependency.atom, &dependency.required_iuse)
                })
                .collect();
            probed.retain(|probe| {
                probe.use_change != ProbedUseChange::None || unmask_changes.contains(&probe.cpv)
            });
        }
        first.extend(rest);
        first.extend(unreached);
        (first, probed)
    }

    /// [`Self::dependency_selectable`] with autounmask off: an installed
    /// match, or a package selected without a keyword or mask change.
    fn selectable_without_autounmask(&self, dependency: &DependencyAtom) -> bool {
        self.resolver
            .installed_satisfies_for(&dependency.atom, &dependency.required_iuse)
            || self
                .select_dependency(dependency)
                .is_some_and(|cpv| !self.resolver.selected_by_autounmask(&cpv))
    }

    /// Whether Portage's `_select_package` would find a package for the
    /// dependency: a visible ebuild, an installed or provided match, or an
    /// ebuild after an autounmask USE change.
    fn dependency_selectable(&self, dependency: &DependencyAtom) -> bool {
        let atom = &dependency.atom;
        self.resolver
            .installed_satisfies_for(atom, &dependency.required_iuse)
            || self.select_dependency(dependency).is_some()
            || self.resolver.use_change_candidate(atom).is_some()
    }

    /// Portage `depgraph._is_argument(pkg)` (depgraph.py:7291-7295): true
    /// when `_iter_atoms_for_pkg` yields an AtomArg or PackageArg for the
    /// package (`cpv`, from the installed db when `installed`), i.e. a
    /// command-line atom or one of the `_greedy_slots` atoms select_files
    /// adds for it; set members (SetArg, e.g. @world) never count.
    fn is_argument_package(&self, cpv: &str, installed: bool) -> bool {
        self.resolver
            .arguments_for_package(cpv, installed, &self.greedy_argument_atoms, &|atom| {
                self.visible_packages(atom)
            })
            .iter()
            .any(|(_, argument)| matches!(argument, ArgumentParent::Atom(_)))
    }

    /// `Resolver::installed_wanted_for_argument` with this graph's
    /// `_greedy_slots` atoms and `_visible_pkgs`.
    fn installed_wanted_for_argument(&self, atom: &Atom, required_iuse: &BTreeSet<String>) -> bool {
        self.resolver.installed_wanted_for_argument(
            atom,
            required_iuse,
            &self.greedy_argument_atoms,
            &|atom| self.visible_packages(atom),
        )
    }

    /// `depgraph._dynamic_config._visible_pkgs[root].match_pkgs(atom)`:
    /// `_select_pkg_highest_available` injects every visible package it
    /// returns (`cpv_inject(pkg)`, depgraph.py:7285-7288). depgraph._resolve
    /// selects each argument before any dependency, so what the arguments
    /// selected (`roots`: an ebuild, or the installed package `_select_package`
    /// kept) is there, next to the packages already selected (merges) or
    /// kept (installed). An ebuild no selection returned is not: under
    /// --noreplace an argument that keeps its installed package injects that
    /// package, not the best ebuild of another slot. Each entry is
    /// `(cpv, installed)`.
    fn visible_packages(&self, atom: &Atom) -> Vec<(String, bool)> {
        let mut visible: BTreeSet<(String, bool)> = BTreeSet::new();
        let argument_ebuilds = self
            .roots
            .iter()
            .filter(|root| !root.installed)
            .map(|root| root.cpv.clone());
        for cpv in self.selected.iter().cloned().chain(argument_ebuilds) {
            if self
                .resolver
                .package_matches_with_own_use(atom, &cpv, false)
            {
                visible.insert((cpv, false));
            }
        }
        let kept_roots = self
            .roots
            .iter()
            .filter(|root| root.installed && !self.selected.contains(&root.cpv))
            .map(|root| &root.cpv);
        for cpv in self.expanded_installed.keys().chain(kept_roots) {
            if self.resolver.package_matches_with_own_use(atom, cpv, true) {
                visible.insert((cpv.clone(), true));
            }
        }
        visible.into_iter().collect()
    }

    fn installed_self_bootstrap_satisfies(
        &self,
        owner: &str,
        atom: &Atom,
        required_iuse: &BTreeSet<String>,
    ) -> bool {
        if !self.resolver.installed_satisfies_for(atom, required_iuse) {
            return false;
        }
        let (owner_cp, _) = crate::version::split_cpv(owner);
        if owner_cp != atom.cp() {
            return false;
        }
        let owner_slot = package_slot_key(self.resolver.available, owner);
        self.resolver
            .installed
            .match_atom(atom)
            .iter()
            .any(|cpv| package_slot_key(self.resolver.installed, cpv) == owner_slot)
    }

    fn expand_satisfied_dependencies(
        &mut self,
        atom: &Atom,
        depth: usize,
    ) -> Result<(), ResolveFailure> {
        let Some(installed_cpv) = self.resolver.installed_matches(atom).last().cloned() else {
            return Ok(());
        };
        self.expand_installed_dependencies(&installed_cpv, depth)
    }

    /// Adds the dependencies of the installed (nomerge) package
    /// `installed_cpv`, as `_add_pkg_deps` does for an installed package
    /// in the graph.
    fn expand_installed_dependencies(
        &mut self,
        installed_cpv: &str,
        depth: usize,
    ) -> Result<(), ResolveFailure> {
        let installed_cpv = installed_cpv.to_string();
        if self
            .expanded_installed
            .get(&installed_cpv)
            .is_some_and(|expanded_depth| *expanded_depth <= depth)
        {
            return Ok(());
        }
        self.expanded_installed.insert(installed_cpv.clone(), depth);
        if let Some(deferred) = self.deferred.as_mut() {
            deferred.push(DeferredExpansion::Installed {
                installed_cpv,
                depth,
            });
            return Ok(());
        }
        self.add_installed_dependencies(&installed_cpv, depth)
    }

    /// Portage `_add_pkg_deps` for an installed package popped from
    /// `_dep_stack` (traversed under --deep).
    fn add_installed_dependencies(
        &mut self,
        installed_cpv: &str,
        depth: usize,
    ) -> Result<(), ResolveFailure> {
        let installed_cpv = installed_cpv.to_string();
        let Some(metadata) = self
            .resolver
            .installed_dependency_metadata_shared(&installed_cpv)
        else {
            return Ok(());
        };
        if self.resolver.params.soname_deps
            && self.resolver.params.update
            && let Some(rebuild_cpv) = self.initially_unsatisfied_soname_rebuild(&installed_cpv)?
        {
            self.expand_cpv(&rebuild_cpv, false, depth)?;
            return Ok(());
        }
        // _add_pkg_deps adds --with-test-deps test dependencies for any
        // package _is_argument matches, the installed (nomerge) one included.
        let argument_package = self.is_argument_package(&installed_cpv, true);
        let (dependencies, disjunctions) =
            self.dependency_parts(&installed_cpv, &metadata, true, argument_package)?;
        // An installed parent's || ( ) groups and virtual/ atoms wait on
        // _dep_disjunctive_stack like an ebuild's (_add_pkg_deps calls
        // _queue_disjunctive_deps for every package it walks).
        let (virtual_atoms, dependencies): (Vec<DependencyAtom>, Vec<DependencyAtom>) =
            dependencies
                .into_iter()
                .partition(|dependency| dependency.disjunctive);
        self.queue_disjunctions(
            &installed_cpv,
            true,
            disjunctions,
            virtual_atoms,
            false,
            depth,
        );
        self.expand_installed_dependency_atoms(&installed_cpv, dependencies, depth)
    }

    /// Selects and expands an installed (nomerge) package's dependency atoms
    /// (its plain ones, or the atoms an `|| ( ... )` choice picked).
    fn expand_installed_dependency_atoms(
        &mut self,
        installed_cpv: &str,
        dependencies: Vec<DependencyAtom>,
        depth: usize,
    ) -> Result<(), ResolveFailure> {
        let installed_cpv = installed_cpv.to_string();
        let child_depth = dependency_depth(&installed_cpv, depth);
        // Portage's _add_pkg_deps sets ignore_build_time_deps for a built
        // package unless the "bdeps" param is "y" or "auto"; those deps get
        // `ignored=True` and _add_pkg_dep_string puts them in _ignored_deps
        // instead of adding them. Otherwise it gives a built package's
        // build-time dependencies an optional priority, and _add_dep drops an
        // optional dependency nothing can satisfy ("This is an unnecessary
        // build-time dep") instead of failing on it. Neither can fail the
        // parent, so they are left out before ordering.
        //
        // A --with-test-deps string read from DEPEND/BDEPEND is skipped with
        // its key when the key was emptied (`if not dep_string: continue`,
        // depgraph.py:4311-4312, after `edepend["DEPEND"] = ""`,
        // :4258-4262), but otherwise it is added with
        // `self._priority(cross=..., runtime_post=True)` (:4356-4365), which
        // is not optional, so an unsatisfiable test dependency fails the
        // parent like a runtime one.
        // `_add_pkg_dep_string` turns autounmask off for an optional or
        // ignored dependency ("Temporarily disable autounmask for deps that
        // don't necessarily need to be satisfied", depgraph.py:4426-4436),
        // so only a package selectable without a USE, keyword or mask
        // change keeps a built package's build-time dependency.
        let dependencies: Vec<DependencyAtom> = dependencies
            .into_iter()
            .filter(|dependency| {
                dependency.blocker.is_some()
                    || !dependency.kind.is_build()
                    || (self.resolver.params.built_build_deps
                        && (dependency.test || self.selectable_without_autounmask(dependency)))
            })
            .collect();
        // _add_pkg_deps walks an installed parent's dependency strings
        // through the same _add_pkg_dep_string / _minimize_children path as
        // an ebuild's, in the same RDEPEND, PDEPEND, DEPEND, BDEPEND order,
        // so which atom fails the parent (and which USE changes come before
        // it) is decided in that order, and the selected children are pushed
        // on _dep_stack in it.
        let strings = dependency_strings(&dependencies);
        let (dependencies, probed) = self.minimize_children(&dependencies, strings, child_depth);
        self.record_probed(probed);
        let dependencies = self.minimize_packages(dependencies, child_depth);
        // As for an ebuild (expand_dependency_atoms): every atom selects its
        // package before the pushed children are popped, last first.
        let outer = self.deferred.replace(Vec::new());
        let mut pushed: Vec<(usize, DeferredExpansion)> = Vec::new();
        for (index, dependency) in dependencies.iter().enumerate() {
            // The blockers of every installed package are collected in
            // `collect_installed_blockers`, traversed or not.
            if dependency.blocker.is_some() {
                continue;
            }
            let owner = PackageInstance::installed(installed_cpv.clone());
            let parent = ConflictParent::Package(owner.clone());
            let first_choice = self.trace.versions.len();
            let expanded = self.expand_atom(
                &dependency.atom,
                &dependency.required_iuse,
                false,
                Some(&installed_cpv),
                child_depth,
                DepParent {
                    parent: &parent,
                    unevaluated: &dependency.unevaluated,
                    child: dependency.child.as_ref(),
                },
            );
            // A built package's build-time dependency is optional
            // (depgraph.py:4286-4305).
            if dependency.kind.is_build() {
                for choice in &mut self.trace.versions[first_choice..] {
                    if choice.atom == dependency.atom {
                        choice.optional = true;
                    }
                }
            }
            pushed.extend(self.take_deferred().into_iter().map(|item| (index, item)));
            if let Err(failure) = &expanded
                && *failure == ResolveFailure::Unsatisfied(atom_to_request(&dependency.atom))
                && self.slot_operator_unsatisfied(&owner, &dependency.atom)
            {
                continue;
            }
            let child = match expanded {
                Ok(child) => child,
                Err(failure) => {
                    // Portage's _add_dep records "missing dependency" backtrack
                    // info for the installed parent too (runtime_pkg_mask then
                    // masks that installed instance), and _show_unsatisfied_dep
                    // names it in the chain as `[installed]`. Its branch for a
                    // parent already in runtime_pkg_mask (`if
                    // dep.parent.installed and dep.parent in
                    // self._dynamic_config._runtime_pkg_mask and not
                    // any(self._iter_match_pkgs_any(...))`: the dependency goes to
                    // `_initially_unsatisfied_deps`, depgraph.py:3478-3486) is not
                    // reached: a runtime-masked installed package is left out of
                    // the installed db this pass selects from, so its
                    // dependencies are never walked here, and `_complete_graph`
                    // walks the ones it adds with `allow_unsatisfied=True`.
                    self.deferred = outer;
                    self.note_dependency_failure(&installed_cpv, dependency, &failure, true);
                    return Err(failure);
                }
            };
            if let Some(child) = child {
                self.record_dependency_edge(&owner, dependency, child);
            }
        }
        self.deferred = outer;
        self.run_pushed(&installed_cpv, &dependencies, pushed, true)
    }

    fn initially_unsatisfied_soname_rebuild(
        &self,
        installed_cpv: &str,
    ) -> Result<Option<String>, ResolveFailure> {
        let Some(installed) = self.resolver.installed.metadata(installed_cpv) else {
            return Ok(None);
        };
        let Some(installed_requires) = installed.raw("REQUIRES") else {
            return Ok(None);
        };
        let requirements = parse_soname_deps(installed_requires).map_err(|error| {
            ResolveFailure::InvalidDependency(format!("{installed_cpv} REQUIRES: {error}"))
        })?;
        let mut missing = false;
        for requirement in &requirements {
            if !self.resolver.params.soname_provided.contains(requirement)
                && self
                    .resolver
                    .installed
                    .match_soname(requirement)
                    .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?
                    .is_empty()
            {
                missing = true;
                break;
            }
        }
        if !missing {
            return Ok(None);
        }

        let (cp, _) = crate::version::split_cpv(installed_cpv);
        let slot = installed.slot.as_deref().unwrap_or("0");
        let atom = Atom::parse_with_options(&format!("{cp}:{slot}"), DEPENDENCY_ATOM_OPTIONS)
            .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?;
        let Some(rebuild_cpv) = self.select_available(&atom) else {
            return Ok(None);
        };
        let Some(source) = self.resolver.source_metadata(&rebuild_cpv) else {
            return Ok(None);
        };
        let final_db = self.final_package_db();
        if let Some(source_requires) = source.raw("REQUIRES") {
            for requirement in parse_soname_deps(source_requires).map_err(|error| {
                ResolveFailure::InvalidDependency(format!("{rebuild_cpv} REQUIRES: {error}"))
            })? {
                if !self.resolver.params.soname_provided.contains(&requirement)
                    && final_db
                        .match_soname(&requirement)
                        .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?
                        .is_empty()
                {
                    return Ok(None);
                }
            }
        }
        Ok(Some(rebuild_cpv))
    }

    fn record_constraint(&mut self, cpv: &str, constraint: ProviderConstraint) {
        let constraints = self
            .constraints_by_slot
            .entry(package_slot_key(self.resolver.available, cpv))
            .or_default();
        if !constraints.contains(&constraint) {
            constraints.push(constraint);
        }
    }

    /// Resolves deferred SONAME requirements after package dependencies. This
    /// lets an already-selected package satisfy the requirement before another
    /// provider is added and makes same-slot provider conflicts backtrackable.
    fn resolve_soname_requirements(&mut self) -> Result<(), ResolveFailure> {
        let mut index = 0;
        while index < self.soname_requirements.len() {
            let (owner, atom) = self.soname_requirements[index].clone();
            index += 1;
            self.ensure_soname_requirement(owner, atom)?;
        }

        // A later selected provider can replace an installed provider that
        // satisfied an earlier requirement. Recheck against the final plan and
        // add the old provider so ordinary slot backtracking can reconcile it.
        loop {
            let mut missing = None;
            for (owner, atom) in self.soname_requirements.clone() {
                if !self.soname_requirement_satisfied(&atom)? {
                    missing = Some((owner, atom));
                    break;
                }
            }
            let Some((owner, atom)) = missing else {
                return Ok(());
            };
            self.ensure_soname_requirement(owner, atom)?;
            while index < self.soname_requirements.len() {
                let (owner, atom) = self.soname_requirements[index].clone();
                index += 1;
                self.ensure_soname_requirement(owner, atom)?;
            }
        }
    }

    fn ensure_soname_requirement(
        &mut self,
        owner: String,
        atom: SonameAtom,
    ) -> Result<(), ResolveFailure> {
        if self.resolver.params.soname_provided.contains(&atom) {
            return Ok(());
        }
        if let Some(provider) = self.selected_soname_provider(&atom)? {
            self.record_constraint(&provider, ProviderConstraint::Soname(atom));
            self.add_edge(
                PackageInstance::available(owner),
                PackageInstance::available(provider),
                DependencyPriority {
                    kind: DependencyKind::Rdepend,
                    satisfied: false,
                    slot_operator: false,
                },
            );
            return Ok(());
        }
        if self.installed_soname_provider_survives(&atom)? {
            return Ok(());
        }

        let Some(provider) = self.resolver.select_soname_provider_pinned(
            &atom,
            &self.pins,
            &self.rejected_versions,
        )?
        else {
            return Err(ResolveFailure::Unsatisfied(atom.to_string()));
        };
        self.record_constraint(&provider, ProviderConstraint::Soname(atom));
        self.add_edge(
            PackageInstance::available(owner),
            PackageInstance::available(provider.clone()),
            DependencyPriority {
                kind: DependencyKind::Rdepend,
                satisfied: false,
                slot_operator: false,
            },
        );
        self.expand_cpv(&provider, false, 0)?;
        Ok(())
    }

    fn soname_requirement_satisfied(&self, atom: &SonameAtom) -> Result<bool, ResolveFailure> {
        Ok(self.resolver.params.soname_provided.contains(atom)
            || self.selected_soname_provider(atom)?.is_some()
            || self.installed_soname_provider_survives(atom)?)
    }

    fn selected_soname_provider(
        &self,
        atom: &SonameAtom,
    ) -> Result<Option<String>, ResolveFailure> {
        for cpv in &self.selected {
            let Some(metadata) = self.resolver.available.metadata(cpv) else {
                continue;
            };
            if metadata.provides_soname(atom).map_err(|error| {
                ResolveFailure::InvalidDependency(format!("{cpv} PROVIDES: {error}"))
            })? {
                return Ok(Some(cpv.clone()));
            }
        }
        Ok(None)
    }

    fn installed_soname_provider_survives(
        &self,
        atom: &SonameAtom,
    ) -> Result<bool, ResolveFailure> {
        let installed = self
            .resolver
            .installed
            .match_soname(atom)
            .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?;
        Ok(installed.into_iter().any(|cpv| {
            let installed_slot = package_slot_key(self.resolver.installed, &cpv);
            !self.selected.iter().any(|selected| {
                package_slot_key(self.resolver.available, selected) == installed_slot
            })
        }))
    }

    /// Rebuilds retained installed packages whose previously-satisfied SONAME
    /// requirements are broken by the selected provider replacements.
    fn apply_soname_reverse_rebuilds(&mut self) -> Result<(), ResolveFailure> {
        if !self.resolver.params.soname_deps || self.selected.is_empty() {
            return Ok(());
        }

        let final_db = self.final_package_db();
        let replaced_slots: BTreeSet<SlotKey> = self
            .selected
            .iter()
            .map(|cpv| package_slot_key(self.resolver.available, cpv))
            .collect();
        let installed: Vec<(String, crate::dbapi::PackageMetadata)> = self
            .resolver
            .installed
            .iter()
            .filter(|(cpv, _)| {
                !replaced_slots.contains(&package_slot_key(self.resolver.installed, cpv))
            })
            .map(|(cpv, metadata)| (cpv.to_string(), metadata.clone()))
            .collect();

        for (installed_cpv, metadata) in installed {
            let Some(requires) = metadata.raw("REQUIRES") else {
                continue;
            };
            let requirements = parse_soname_deps(requires).map_err(|error| {
                ResolveFailure::InvalidDependency(format!("{installed_cpv} REQUIRES: {error}"))
            })?;
            let mut broken = false;
            for requirement in requirements {
                if self.resolver.params.soname_provided.contains(&requirement) {
                    continue;
                }
                let satisfied_before = !self
                    .resolver
                    .installed
                    .match_soname(&requirement)
                    .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?
                    .is_empty();
                let satisfied_after = !final_db
                    .match_soname(&requirement)
                    .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?
                    .is_empty();
                if satisfied_before && !satisfied_after {
                    broken = true;
                    break;
                }
            }
            if !broken {
                continue;
            }

            let (consumer_cp, _) = crate::version::split_cpv(&installed_cpv);
            let consumer_slot = metadata.slot.as_deref().unwrap_or("0");
            let atom = Atom::parse_with_options(
                &format!("{consumer_cp}:{consumer_slot}"),
                DEPENDENCY_ATOM_OPTIONS,
            )
            .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?;
            let Some(rebuild_cpv) = self.select_available(&atom) else {
                if self.resolver.params.complete_graph {
                    continue;
                }
                if !self.resolver.matching_available(&atom).is_empty() {
                    self.trace.forced_rebuild_missing = true;
                    self.trace.forced_soname_rebuild_missing = true;
                }
                return Err(ResolveFailure::Unsatisfied(atom_to_request(&atom)));
            };

            let slot_key = package_slot_key(self.resolver.available, &rebuild_cpv);
            let constraint = ProviderConstraint::Package {
                atom: atom.clone(),
                required_iuse: BTreeSet::new(),
            };
            let is_new_constraint = self
                .constraints_by_slot
                .get(&slot_key)
                .is_none_or(|constraints| !constraints.contains(&constraint));
            if is_new_constraint {
                self.trace.versions.push(VersionChoice {
                    atom,
                    required_iuse: BTreeSet::new(),
                    slot_key,
                    selected: rebuild_cpv.clone(),
                    is_target: false,
                    optional: false,
                });
                self.record_constraint(&rebuild_cpv, constraint);
            }
            self.expand_cpv(&rebuild_cpv, false, 0)?;
        }
        Ok(())
    }

    fn apply_build_dependency_rebuilds(&mut self) -> Result<(), ResolveFailure> {
        if !self.resolver.params.rebuild.enabled() {
            return Ok(());
        }
        let roots = self
            .rebuild_triggers
            .get_or_insert_with(|| self.selected.clone())
            .clone();
        let triggers: Vec<String> = roots
            .into_iter()
            .filter(|cpv| self.resolver.selected_triggers_rebuild(cpv))
            .collect();
        if triggers.is_empty() {
            return Ok(());
        }

        for (installed_cpv, installed_metadata) in self.resolver.installed.iter() {
            if self.selected.iter().any(|selected| {
                package_slot_key(self.resolver.available, selected)
                    == package_slot_key(self.resolver.installed, installed_cpv)
            }) || filter_list_matches(
                &self.resolver.params.rebuild.exclude,
                installed_cpv,
                installed_metadata,
            ) {
                continue;
            }
            let (cp, _) = crate::version::split_cpv(installed_cpv);
            let slot = installed_metadata.slot.as_deref().unwrap_or("0");
            let atom = Atom::parse_with_options(&format!("{cp}:{slot}"), DEPENDENCY_ATOM_OPTIONS)
                .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?;
            let Some(rebuild_cpv) = self.select_available(&atom) else {
                continue;
            };
            let Some(metadata) = self.resolver.source_metadata(&rebuild_cpv).cloned() else {
                continue;
            };
            let use_flags = self.resolver.effective_use_for(&rebuild_cpv, &metadata);
            let build_deps =
                dependency_atoms_for_keys(&metadata, &["BDEPEND", "DEPEND"], &use_flags)?;
            let Some(trigger) = triggers.iter().find(|trigger| {
                build_deps.iter().any(|dependency| {
                    package_matches_atom(self.resolver.available, trigger, dependency)
                })
            }) else {
                continue;
            };

            let slot_key = package_slot_key(self.resolver.available, &rebuild_cpv);
            let constraint = ProviderConstraint::Package {
                atom: atom.clone(),
                required_iuse: BTreeSet::new(),
            };
            if self
                .constraints_by_slot
                .get(&slot_key)
                .is_none_or(|constraints| !constraints.contains(&constraint))
            {
                self.trace.versions.push(VersionChoice {
                    atom,
                    required_iuse: BTreeSet::new(),
                    slot_key,
                    selected: rebuild_cpv.clone(),
                    is_target: false,
                    optional: false,
                });
                self.record_constraint(&rebuild_cpv, constraint);
            }
            self.expand_cpv(&rebuild_cpv, false, 0)?;
            self.add_edge(
                PackageInstance::available(rebuild_cpv),
                PackageInstance::available(trigger.clone()),
                DependencyPriority {
                    kind: DependencyKind::Bdepend,
                    satisfied: false,
                    slot_operator: false,
                },
            );
        }
        Ok(())
    }

    /// A package's plain dependency atoms and, separately, the branches of
    /// each of its `|| ( ... )` groups (what `_queue_disjunctive_deps` yields
    /// and what it queues).
    ///
    /// `metadata` is the available ebuild's, or with `installed` the
    /// installed package's `Resolver::installed_dependency_metadata`; the
    /// answer depends only on that and the resolver, so it is kept per
    /// resolver.
    fn dependency_parts(
        &self,
        cpv: &str,
        metadata: &PackageMetadata,
        installed: bool,
        argument_package: bool,
    ) -> DependencyPartsResult {
        self.dependency_parts_at(cpv, metadata, installed, argument_package, false)
    }

    /// [`Self::dependency_parts`]; `before_change` reduces an ebuild's
    /// strings with the USE it had before its [`LateUseChange`].
    fn dependency_parts_at(
        &self,
        cpv: &str,
        metadata: &PackageMetadata,
        installed: bool,
        argument_package: bool,
        before_change: bool,
    ) -> DependencyPartsResult {
        let key = (cpv.to_string(), installed, argument_package, before_change);
        let cached = self.resolver.dependency_parts.borrow().get(&key).cloned();
        let parts = cached.unwrap_or_else(|| {
            // depgraph._pkg_use_enabled (depgraph.py:7707-7708): a built
            // package (installed or binary) is reduced with its recorded USE
            // (`pkg.use.enabled`, see built_use_enabled), never with the
            // configured USE or autounmask changes. An installed package's
            // Package, and so its iuse, comes from the vdb entry; dynamic deps
            // only replace its dependencies.
            let built = if installed {
                self.resolver.installed.metadata(cpv).or(Some(metadata))
            } else {
                metadata.is_binary().then_some(metadata)
            };
            let selected_use = if let Some(built) = built {
                Rc::new(self.resolver.params.built_use_enabled(built))
            } else {
                match before_change
                    .then(|| self.resolver.use_before_late_change(cpv))
                    .flatten()
                {
                    Some(previous) => Rc::new(previous),
                    None => self.resolver.effective_use_for(cpv, metadata),
                }
            };
            let parts = Rc::new(self.compute_dependency_parts(
                metadata,
                built.is_some(),
                argument_package,
                &selected_use,
            ));
            self.resolver
                .dependency_parts
                .borrow_mut()
                .insert(key, Rc::clone(&parts));
            parts
        });
        (*parts).clone()
    }

    fn compute_dependency_parts(
        &self,
        metadata: &PackageMetadata,
        built: bool,
        argument_package: bool,
        selected_use: &BTreeSet<String>,
    ) -> DependencyPartsResult {
        let use_list: Vec<&str> = selected_use.iter().map(String::as_str).collect();
        let options = UseReduceOptions {
            uselist: &use_list,
            ..UseReduceOptions::default()
        };
        // _add_pkg_deps: with_test_deps, "test" not enabled, a valid test
        // flag and _is_argument(pkg) (see `GraphBuilder::is_argument_package`).
        let include_test_deps = argument_package
            && self.resolver.params.with_test_deps
            && !selected_use.contains("test")
            && metadata.iuse.iter().any(|flag| flag == "test");
        let test_subset = ["test"];

        let mut atoms = Vec::new();
        let mut disjunctions: Vec<StringDisjunctions> = Vec::new();
        let mut group_count = 0;
        let mut test_use_list = use_list.clone();
        test_use_list.extend_from_slice(&test_subset);
        let test_options = UseReduceOptions {
            uselist: &test_use_list,
            subset: Some(&test_subset),
            ..UseReduceOptions::default()
        };
        // The test string's use_reduce (depgraph.py:4334-4342) takes
        // `uselist=use_enabled | {"test"}` and token_class=Atom, so it also
        // evaluates each atom's conditional USE deps (`flag?`, `!flag?`,
        // `flag=`) with test enabled (`token.evaluate_conditionals(uselist)`,
        // portage/dep/__init__.py:984-985); dep_check leaves the evaluated
        // atoms alone.
        let mut test_selected_use = selected_use.clone();
        test_selected_use.extend(test_subset.iter().map(|flag| flag.to_string()));
        for key in &self.resolver.params.dep_keys {
            let Some(kind) = DependencyKind::from_key(key) else {
                continue;
            };
            // `ignore_build_time_deps` for a built package unless the bdeps
            // param is "y" or "auto" (depgraph.py:4209-4221, 4258-4262).
            if metadata.is_binary() && kind.is_build() && !self.resolver.params.built_build_deps {
                continue;
            }
            // `if not pkg.built and "--buildpkgonly" in myopts and "deep" not
            // in myparams`: RDEPEND, PDEPEND and IDEPEND become ""
            // (depgraph.py:4191-4198).
            if !built
                && self.resolver.params.buildpkgonly_shallow
                && matches!(key.as_str(), "RDEPEND" | "PDEPEND" | "IDEPEND")
            {
                continue;
            }
            let Some(dep_str) = metadata.deps.get(key) else {
                continue;
            };
            if dep_str.trim().is_empty() {
                continue;
            }
            // `_add_pkg_deps` adds the test string (when with_test_deps) and
            // then the plain string, each through its own
            // `_add_pkg_dep_string` (depgraph.py:4328-4418).
            let test_pass = include_test_deps.then_some((true, &test_options, &test_selected_use));
            for (test, reduce_options, string_use) in
                test_pass
                    .into_iter()
                    .chain([(false, &options, selected_use)])
            {
                self.collect_string_parts(
                    dep_str,
                    DepString { kind, test },
                    reduce_options,
                    string_use,
                    &mut atoms,
                    &mut disjunctions,
                    &mut group_count,
                )?;
            }
        }
        Ok((atoms, disjunctions))
    }

    /// One dependency string of `compute_dependency_parts`: `dep_str`
    /// reduced with `reduce_options`, its plain atoms appended to `atoms` and
    /// its `|| ( )` groups, when it has any, to `disjunctions` as one
    /// `StringDisjunctions` numbered from `group_count`. `selected_use` is
    /// the `uselist` of that reduction, which binds the atoms' conditional
    /// USE deps.
    #[allow(clippy::too_many_arguments)]
    fn collect_string_parts(
        &self,
        dep_str: &str,
        string: DepString,
        reduce_options: &UseReduceOptions<'_>,
        selected_use: &BTreeSet<String>,
        atoms: &mut Vec<DependencyAtom>,
        disjunctions: &mut Vec<StringDisjunctions>,
        group_count: &mut usize,
    ) -> Result<(), ResolveFailure> {
        let DepString { kind, test } = string;
        let mut key_atoms = Vec::new();
        let mut key_choices = Vec::new();
        let reduced = use_reduce(dep_str, reduce_options)
            .map_err(|err| ResolveFailure::InvalidDependency(err.to_string()))?;
        self.collect_atoms(&reduced, &mut key_atoms, &mut key_choices)?;
        let key_required_iuse: Vec<(BTreeSet<String>, String)> = key_atoms
            .iter()
            .map(|(atom, _)| (atom_required_iuse(atom), atom_to_request(atom)))
            .collect();
        bind_parent_use_deps(&mut key_atoms, selected_use)?;
        atoms.extend(key_atoms.into_iter().zip(key_required_iuse).map(
            |((atom, blocker), (required_iuse, unevaluated))| DependencyAtom {
                disjunctive: atom.category == "virtual",
                atom,
                unevaluated,
                blocker,
                kind,
                required_iuse,
                child: None,
                test,
            },
        ));
        let mut string_choices = Vec::new();
        for mut branches in key_choices {
            let mut bound_branches = Vec::new();
            for mut branch in branches.drain(..) {
                let required_iuse: Vec<(BTreeSet<String>, String)> = branch
                    .iter()
                    .map(|(atom, _)| (atom_required_iuse(atom), atom_to_request(atom)))
                    .collect();
                bind_parent_use_deps(&mut branch, selected_use)?;
                bound_branches.push(
                    branch
                        .into_iter()
                        .zip(required_iuse)
                        .map(
                            |((atom, blocker), (required_iuse, unevaluated))| DependencyAtom {
                                atom,
                                unevaluated,
                                blocker,
                                kind,
                                required_iuse,
                                disjunctive: true,
                                child: None,
                                test,
                            },
                        )
                        .collect(),
                );
            }
            string_choices.push(bound_branches);
        }
        if !string_choices.is_empty() {
            *group_count += string_choices.len();
            disjunctions.push(StringDisjunctions {
                string,
                first_choice: *group_count - string_choices.len(),
                choices: string_choices,
            });
        }
        Ok(())
    }

    /// Walks a reduced dependency structure, pushing plain atoms into `out` and
    /// collecting each `|| ( ... )` choice's branch list into `or_choices` for
    /// later overlap-aware resolution.
    fn collect_atoms(
        &self,
        nodes: &[Dep],
        out: &mut Vec<(Atom, Option<bool>)>,
        or_choices: &mut Vec<Vec<Vec<(Atom, Option<bool>)>>>,
    ) -> Result<(), ResolveFailure> {
        let mut iter = nodes.iter().peekable();
        while let Some(node) = iter.next() {
            match node {
                Dep::Token(token) if token == "||" => {
                    if let Some(Dep::Group(choices)) = iter.next() {
                        or_choices.push(self.choice_branches(choices)?);
                    }
                }
                Dep::Token(token) => {
                    let (atom, blocker) = parse_dep_token(token)?;
                    out.push((atom, blocker));
                }
                Dep::Group(inner) => self.collect_atoms(inner, out, or_choices)?,
            }
        }
        Ok(())
    }

    /// Reduces an `|| ( ... )` group into its branches; each branch is a flat
    /// atom list (a parenthesized branch contributes all of its atoms).
    fn choice_branches(
        &self,
        choices: &[Dep],
    ) -> Result<Vec<Vec<(Atom, Option<bool>)>>, ResolveFailure> {
        let mut branches = Vec::new();
        for choice in choices {
            let mut branch = Vec::new();
            let mut nested = Vec::new();
            match choice {
                Dep::Token(token) => {
                    let (atom, blocker) = parse_dep_token(token)?;
                    branch.push((atom, blocker));
                }
                Dep::Group(inner) => self.collect_atoms(inner, &mut branch, &mut nested)?,
            }
            branches.push(branch);
        }
        Ok(branches)
    }

    /// The packages the arguments select in this pass (see
    /// `argument_packages`); pins and rejections are fixed for a pass, so
    /// the selection is computed once.
    fn argument_packages(&mut self) -> Rc<[String]> {
        if let Some(packages) = &self.argument_packages {
            return Rc::clone(packages);
        }
        let packages: Vec<String> = self
            .argument_atoms
            .iter()
            .filter(|atom| {
                !self.resolver.params.update_if_installed
                    || !self.resolver.installed.match_atom(atom).is_empty()
            })
            .filter_map(|atom| self.select_available(atom))
            .collect();
        let packages: Rc<[String]> = packages.into();
        self.argument_packages = Some(Rc::clone(&packages));
        packages
    }

    /// Resolves every collected `|| ( ... )` choice of one dependency string,
    /// after `overlap_dnf`, preferring (in order):
    /// 1. a branch already in the graph or installed (dep_zapdeps'
    ///    preferred_in_graph, aliased by preferred_installed);
    /// 2. the first available branch that pulls in no downgrade (after
    ///    upgrade promotion; preferred_non_installed);
    /// 3. the unsat_use bins;
    /// 4. an available branch of `other` (a downgrade, or a USE change
    ///    use.mask/use.force forbid);
    /// 5. with nothing available, the first branch of the first non-empty
    ///    dep_zapdeps bin: other_installed, other_installed_some,
    ///    other_installed_any_slot, other.
    ///
    /// With `minimize_slots` each bin is first sorted (stably) by
    /// `new_slot_count`.
    fn resolve_or_choices(
        &mut self,
        owner: &str,
        owner_installed: bool,
        or_choices: &[Vec<Vec<DependencyAtom>>],
        first_index: usize,
        out: &mut Vec<DependencyAtom>,
        depth: usize,
    ) {
        if or_choices.is_empty() {
            // Selects the argument packages when this is the pass's first
            // dependency walk, as before, without building the committed set.
            self.argument_packages();
            return;
        }
        // depgraph._resolve adds every argument's package to the graph before
        // _create_graph expands any dependency, so dep_zapdeps already finds
        // a later argument's package in the graph.
        let argument_packages = self.argument_packages();
        let mut committed = Committed {
            selected: &self.selected,
            owner,
            added: argument_packages
                .iter()
                .filter(|cpv| cpv.as_str() != owner)
                .cloned()
                .collect(),
            onlydeps_nodes: self
                .selected
                .iter()
                .filter(|cpv| self.onlydeps_node(cpv))
                .cloned()
                .collect(),
        };
        let (groups, minimize_slots) = string_or_groups(or_choices);
        for (index, branches) in &groups {
            // The group's place among all of the owner's groups (see
            // `dependency_parts`; a DNF group takes its first group's), so a
            // rejected choice keeps its key from one pass to the next.
            let key = (owner.to_string(), first_index + index);
            let viable = self.viable_branch_indices(owner, branches);
            let parent = CircularNode {
                cpv: owner.to_string(),
                installed: owner_installed,
            };
            let (selected, chosen) = self.pick_branch(
                &key,
                &parent,
                depth,
                branches,
                &viable,
                &committed,
                minimize_slots,
            );
            self.trace.choices.push(ChoicePoint {
                key,
                selected,
                viable,
            });
            for dependency in &chosen {
                if dependency.blocker.is_none()
                    && let Some(cpv) = self.select_dependency(dependency)
                {
                    committed.added.insert(cpv);
                }
            }
            out.extend(chosen);
        }
    }

    /// Picks the best branch of one `|| ( ... )` choice given the providers
    /// already committed by earlier choices and the remaining choices.
    #[allow(clippy::too_many_arguments)]
    fn pick_branch<'b>(
        &self,
        key: &ChoiceKey,
        parent: &CircularNode,
        depth: usize,
        branches: &'b [Vec<DependencyAtom>],
        viable: &BTreeSet<usize>,
        committed: &Committed<'_>,
        minimize_slots: bool,
    ) -> (usize, Vec<DependencyAtom>) {
        let owner = parent.cpv.as_str();
        // dep_zapdeps bins an all_available choice with a circular_atom in
        // `other` (dep_check.py:691-692), ahead of every use_satisfied and
        // unsat_use bin it would otherwise join (:693-712).
        let circular = |branch: &[DependencyAtom]| self.circular_choice(parent, branch);
        let candidates = || {
            branches
                .iter()
                .enumerate()
                .filter(|(branch, _)| viable.contains(branch) && !self.is_rejected(key, *branch))
        };
        // dep_zapdeps (portage/dep/dep_check.py), before its promotion loop:
        // `if minimize_slots: ... choices.sort(key=operator.attrgetter(
        // "new_slot_count"))` for every bin with two or more choices. The
        // sort is stable.
        let slot_count = |branch: &[DependencyAtom]| {
            if minimize_slots {
                self.new_slot_count(owner, branch, committed)
            } else {
                0
            }
        };
        let minimize = |mut bin: Vec<(usize, &'b Vec<DependencyAtom>)>| {
            if minimize_slots {
                bin.sort_by_cached_key(|(_, branch)| self.new_slot_count(owner, branch, committed));
            }
            bin
        };
        // 1. dep_zapdeps' first bin. In portage/dep/dep_check.py,
        // `preferred_installed = preferred_in_graph` and
        // `preferred_any_slot = preferred_in_graph` alias one list, so a
        // choice whose atoms all have a match in the graph and a choice whose
        // atoms' cps are all installed (`vardb.match(Atom(atom.cp))`, not
        // version specific) share one bin in the order the ebuild lists
        // them. The promotion loop over the bin then decides which comes
        // first (see `promote_preferred`).
        // A choice that pulls in a version lower than the installed or
        // graph package of its slot (installed_downgrade) goes to
        // dep_zapdeps' `other` bin instead.
        let preferred: Vec<(usize, &Vec<DependencyAtom>)> = candidates()
            .filter(|(_, b)| {
                (self.choice_in_graph(b, committed) || self.choice_all_installed(b))
                    && !self.branch_downgrades_unmasked(owner, b)
                    && !circular(b)
            })
            .collect();
        if let Some((selected, branch)) = self
            .promote_preferred(minimize(preferred), committed, owner, depth)
            .first()
        {
            return (*selected, (*branch).clone());
        }
        // 2. dep_zapdeps' preferred_non_installed bin: the remaining
        // all_available, all_use_satisfied choices, except those that pull
        // in a lower version than the installed or graph package of their
        // slot (`installed_downgrade`, portage/dep/dep_check.py:531-541),
        // which `elif conflict_downgrade or installed_downgrade:
        // other.append(this_choice)` (:634-635) bins in `other`. dep_zapdeps
        // runs the same promotion loop over every bin (:745-810): a choice
        // moves in front of an earlier one when it upgrades a package they
        // share (e.g. `|| ( B:1 B:2 )`), or by the all_installed_slots /
        // all_in_graph rules. A choice with a circular_atom goes to `other`
        // too (:691-692).
        let (non_installed, downgrades): (Vec<_>, Vec<_>) = candidates()
            .partition(|(_, b)| !self.branch_downgrades_unmasked(owner, b) && !circular(b));
        if let Some((selected, branch)) = self
            .promote_preferred(minimize(non_installed), committed, owner, depth)
            .first()
        {
            return (*selected, (*branch).clone());
        }
        // 3. dep_zapdeps' unsat_use bins (unsat_use_in_graph,
        // unsat_use_installed, unsat_use_non_installed) come after
        // preferred_non_installed and before `other` in choice_bins
        // (dep_check.py:392-402), and the first `for allow_masked in (False,
        // True)` pass (:812-816) returns their all_available choices.
        let unsat_use: Vec<(usize, &'b Vec<DependencyAtom>, ChoiceBin)> = branches
            .iter()
            .enumerate()
            .filter(|(branch, _)| !viable.contains(branch) && !self.is_rejected(key, *branch))
            .filter_map(|(index, atoms)| {
                self.unsat_use_choice_bin(owner, atoms, committed)
                    .map(|bin| {
                        // An unsat_use choice is all_available (USE deps are
                        // ignored there, :467-478), so a circular_atom bins it
                        // in `other` as well.
                        if bin < ChoiceBin::OtherAvailable && circular(atoms) {
                            (index, atoms, ChoiceBin::OtherAvailable)
                        } else {
                            (index, atoms, bin)
                        }
                    })
            })
            .collect();
        if let Some((selected, branch, _)) = unsat_use
            .iter()
            .filter(|(_, _, bin)| *bin < ChoiceBin::OtherAvailable)
            .min_by_key(|(_, atoms, bin)| (*bin, slot_count(atoms)))
        {
            return (*selected, (*branch).clone());
        }
        // 4. The all_available choices of `other`, which the first pass
        // returns before any choice that is not all_available: the
        // installed_downgrade choices, the circular_atom choices and the
        // unsat-USE choices whose change
        // use.mask/use.force forbid (`if not all_use_unmasked:
        // other.append(this_choice)`, :705-706), in ebuild order, then
        // promoted (:765-810).
        let mut other_available: Vec<(usize, &'b Vec<DependencyAtom>)> = downgrades;
        other_available.extend(
            unsat_use
                .iter()
                .filter(|(_, _, bin)| *bin == ChoiceBin::OtherAvailable)
                .map(|(index, atoms, _)| (*index, *atoms)),
        );
        other_available.sort_by_key(|(index, _)| *index);
        if let Some((selected, branch)) = self
            .promote_preferred(minimize(other_available), committed, owner, depth)
            .first()
        {
            return (*selected, (*branch).clone());
        }
        // 5. Reuse a previously tried viable branch before selecting an
        // unavailable branch merely to manufacture a different failure.
        viable
            .iter()
            .next()
            .and_then(|selected| branches.get(*selected).map(|branch| (*selected, branch)))
            .or_else(|| {
                // 6. With nothing selectable as it is, dep_zapdeps
                // (portage/dep/dep_check.py) walks its remaining choice_bins
                // in order: unsat_use_in_graph, unsat_use_installed and
                // unsat_use_non_installed (choices available once USE deps
                // are ignored; the USE change is then autounmask's), then
                // other_installed (every atom matches an installed package),
                // other_installed_some (some atom does),
                // other_installed_any_slot (some atom's cp is installed) and
                // other. Its first pass (allow_masked False) returns the first
                // all_available choice, which includes an unsat-USE choice
                // whose change use.mask/use.force forbid (binned in `other`);
                // the allow_masked pass returns the first choice of the first
                // non-empty bin. The failure then names that choice's USE
                // deps, masked or missing ebuild, not the first choice's.
                branches
                    .iter()
                    .enumerate()
                    .filter(|(branch, _)| !self.is_rejected(key, *branch))
                    .min_by_key(|(_, atoms)| {
                        (
                            self.unsat_use_choice_bin(owner, atoms, committed)
                                .unwrap_or_else(|| self.unavailable_choice_bin(atoms)),
                            slot_count(atoms),
                        )
                    })
            })
            .map(|(selected, branch)| (selected, branch.clone()))
            .unwrap_or_default()
    }

    /// The dep_zapdeps bin of a choice that is not all_available:
    /// other_installed, other_installed_some, other_installed_any_slot or
    /// other. Like Portage, it asks the vardb of the trees
    /// ([`Self::choice_vardb_match`]: vardb.match(atom), USE deps included,
    /// then vardb.match(Atom(atom.cp))), whatever --emptytree says.
    fn unavailable_choice_bin(&self, atoms: &[DependencyAtom]) -> ChoiceBin {
        unavailable_choice_bin(
            |atom| self.choice_vardb_match(atom),
            atoms
                .iter()
                .filter(|dependency| dependency.blocker.is_none())
                .map(|dependency| &dependency.atom),
        )
    }

    /// Installed packages `_dep_check_composite_db.match_pkgs` can return for
    /// an `|| ( ... )` atom. None under --emptytree. Under --update, an
    /// installed package whose ebuild still exists but is not visible
    /// (_equiv_ebuild_visible fails) is passed over by
    /// _select_pkg_highest_available_imp, so the choice is not available
    /// through it; one with no ebuild of its cpv at all (only binaries, or
    /// nothing) is still returned. (Portage applies that visibility test
    /// only once another visible package matched, `matched_packages`,
    /// depgraph.py:8021-8076; this port does not track that.) And when
    /// _select_pkg_highest_available passes over the installed matches for
    /// a higher ebuild that fails the atom's USE deps
    /// (`update_passes_over_installed`), the composite db gets no installed
    /// package for the atom. An installed package with masks (an installed
    /// ~arch one, say) also needs _equiv_ebuild_visible under --update
    /// (`_visible`), so with its ebuild gone the choice is not available
    /// through it. It selects with no parent
    /// ([`SelectionCaller::DepCheckDb`]), so the depth limit never keeps the
    /// installed match, and its match_pkgs (`_visible`, `_pkg_use_enabled`
    /// without an autounmask level) never takes the ebuild with a USE
    /// change: the choice is not all_available and dep_zapdeps takes a
    /// later one.
    fn choice_installed_matches(&self, dependency: &DependencyAtom) -> Vec<String> {
        if self.resolver.update_passes_over_installed(
            &dependency.atom,
            &dependency.required_iuse,
            &self.pins,
            &self.rejected_versions,
            SelectionCaller::DepCheckDb,
        ) {
            return Vec::new();
        }
        let mut matches = self
            .resolver
            .installed_matches_for(&dependency.atom, &dependency.required_iuse);
        if self.resolver.params.update {
            let binary = &self.resolver.params.binary;
            let usepkgonly = binary.mode == BinarySelectionMode::Only;
            let use_ebuild_visibility = binary.ebuild_visibility == EbuildVisibility::Enforce;
            matches.retain(|cpv| {
                // _dep_check_composite_db._visible (depgraph.py:12054-12072):
                // an installed package with masks (`pkg.masks`, e.g. the
                // KEYWORDS its visibility ignores, or failing
                // _pkg_visibility_check) is visible under --update only when
                // `not (not use_ebuild_visibility and usepkgonly)` and
                // _equiv_ebuild_visible(pkg) holds.
                let masked = self
                    .resolver
                    .installed
                    .metadata(cpv)
                    .is_some_and(|metadata| self.resolver.installed_has_masks(cpv, metadata));
                if masked
                    && ((!use_ebuild_visibility && usepkgonly)
                        || !self.resolver.equiv_ebuild_visible(cpv))
                {
                    return false;
                }
                self.resolver.equiv_ebuild_visible(cpv)
                    || self
                        .resolver
                        .available
                        .candidates_for_cpv(cpv)
                        .iter()
                        .all(|candidate| candidate.metadata.is_binary())
            });
        }
        matches
    }

    /// dep_zapdeps' circular_atom test (dep_check.py:673-689): a non-blocker
    /// atom of the choice that no installed package satisfies
    /// (`vardb.match(atom)`) and that matches (`atom.match(circular_child)`,
    /// with the child's own USE) a child `circular_dependency` recorded for
    /// `parent`. dep_zapdeps also reads the entry of `virt_parent`, the
    /// new-style virtual whose dependencies it is expanding
    /// (_expand_new_virtuals); this port does not expand virtuals into their
    /// dependencies, so the parent is always the package itself.
    fn circular_choice(&self, parent: &CircularNode, branch: &[DependencyAtom]) -> bool {
        let Some(children) = self.circular_dependency.get(parent) else {
            return false;
        };
        children.iter().any(|child| {
            branch.iter().any(|dependency| {
                dependency.blocker.is_none()
                    && !self.choice_vardb_match(&dependency.atom)
                    && self.resolver.package_matches_with_own_use(
                        &dependency.atom,
                        &child.cpv,
                        child.installed,
                    )
            })
        })
    }

    /// dep_zapdeps' `all_in_graph`: every atom of the choice has a match
    /// already in the graph (blockers skipped). dep_zapdeps also skips
    /// new-style virtuals here, but it sees them expanded into their own
    /// dependencies (_expand_new_virtuals), which this port does not do, so
    /// a virtual atom is judged like any other package.
    ///
    /// The test is `any(pkg in graph for pkg in graph_db.match_pkgs(atom))`
    /// (dep_check.py:646). Over the graph trees ([`ChoiceTrees::Graph`]) it
    /// reads the final db and the package tracker, the owner included (it
    /// is in the graph); otherwise the packages this pass committed.
    fn choice_in_graph(&self, branch: &[DependencyAtom], committed: &Committed<'_>) -> bool {
        branch.iter().all(|dependency| {
            dependency.blocker.is_some()
                || match &self.choice_trees {
                    ChoiceTrees::Graph { final_db, .. } => self
                        .final_db_matches(final_db, &dependency.atom)
                        .iter()
                        .any(|cpv| self.trace.tracker.contains(&self.graph_tree_instance(cpv))),
                    ChoiceTrees::Filtered => self
                        .resolver
                        .matching_available_for(&dependency.atom, &dependency.required_iuse)
                        .iter()
                        .any(|cpv| committed.contains(cpv)),
                }
        })
    }

    /// dep_zapdeps' `all_installed`: "The 'all installed' criterion is not
    /// version or slot specific": every atom's cp has a package in the
    /// trees' vardb (`vardb.match(Atom(atom.cp))`, dep_check.py:603-608; the
    /// real vardb whatever --emptytree says, or the final db over the graph
    /// trees). Virtual atoms are judged like any other package (see
    /// `choice_in_graph`).
    fn choice_all_installed(&self, branch: &[DependencyAtom]) -> bool {
        branch.iter().all(|dependency| {
            dependency.blocker.is_some() || self.choice_vardb_match(&cp_only_atom(&dependency.atom))
        })
    }

    /// `vardb.match(atom)` of the trees dep_zapdeps reads (dep_check.py:
    /// 420): `trees[myroot]["vartree"]` is the FakeVartree in
    /// `_filtered_trees` (depgraph.py:798-800) and the package tracker's
    /// `PackageTrackerDbapiWrapper` in `_graph_trees` (:767).
    fn choice_vardb_match(&self, atom: &Atom) -> bool {
        match &self.choice_trees {
            ChoiceTrees::Graph { final_db, .. } => {
                !self.final_db_matches(final_db, atom).is_empty()
            }
            ChoiceTrees::Filtered => !self.resolver.installed.match_atom(atom).is_empty(),
        }
    }

    /// `graph_db.match_pkgs(slot_atom)` (dep_check.py:481, 584, and
    /// mydbapi's at :532 over the graph trees): `graph_db` is the
    /// `PackageTrackerDbapiWrapper` in both trees (depgraph.py:768, 796),
    /// whose `PackageTracker.match` (resolver/package_tracker.py:230-258)
    /// returns the tracker's packages of the slot plus the installed ones no
    /// tracked package replaces (same slot_atom or cpv, :139-143), sorted
    /// ascending by version (a stable sort).
    fn graph_db_slot_packages(&self, slot: &SlotKey) -> Vec<PackageInstance> {
        let (cp, slot_name) = slot;
        let tracked: Vec<(&PackageInstance, &str)> =
            self.trace.tracker.packages_with_slots_of(cp).collect();
        let mut packages: Vec<PackageInstance> = tracked
            .iter()
            .filter(|(_, other)| other == slot_name)
            .map(|(package, _)| (*package).clone())
            .collect();
        for installed in self.resolver.vardb.cp_list(cp) {
            let (_, installed_slot) = package_slot_key(self.resolver.vardb, &installed);
            let replaced = tracked
                .iter()
                .any(|(package, other)| *other == installed_slot || package.cpv == installed);
            if installed_slot == *slot_name && !replaced {
                packages.push(PackageInstance {
                    cpv: installed,
                    installed: true,
                });
            }
        }
        packages.sort_by(|left, right| crate::version::cpv_cmp(&left.cpv, &right.cpv));
        packages
    }

    /// Whether `branch` of the `|| ( )` group `key` was rejected by an
    /// earlier backtracking pass.
    fn is_rejected(&self, key: &ChoiceKey, branch: usize) -> bool {
        self.rejected_choices
            .get(key)
            .is_some_and(|rejected| rejected.contains(&branch))
    }

    /// dep_zapdeps' `all_installed_slots`: `all_installed` and every
    /// avail_pkg's `(cp, slot)` (`slots`) has an installed package
    /// (`vardb.match(slot_atom)`, dep_check.py:617-633).
    fn choice_all_installed_slots(&self, branch: &[DependencyAtom], slots: &[SlotKey]) -> bool {
        self.choice_all_installed(branch)
            && match &self.choice_trees {
                ChoiceTrees::Graph { .. } => slots
                    .iter()
                    .all(|slot| !self.graph_db_slot_packages(slot).is_empty()),
                ChoiceTrees::Filtered => {
                    let installed_slots = self.resolver.installed_slot_keys();
                    slots.iter().all(|slot| installed_slots.contains(slot))
                }
            }
    }

    /// The db a `(cpv, installed)` package of a choice comes from: over the
    /// graph trees, the final db that holds it (a replaced child is only in
    /// the vardb).
    fn choice_db(&self, cpv: &str, installed: bool) -> &PackageDb {
        if let ChoiceTrees::Graph { final_db, .. } = &self.choice_trees
            && final_db.metadata(cpv).is_some()
        {
            return final_db;
        }
        if installed {
            self.resolver.installed
        } else {
            self.resolver.available
        }
    }

    /// The package dep_zapdeps' `mydbapi_match_pkgs(atom)` returns for one
    /// atom of a satisfiable choice (its avail_pkg), and whether it is the
    /// installed instance; for an atom without USE deps nothing matches,
    /// the child `owner` replaces (`if not avail_pkg and replacing: avail_pkg
    /// = [replacing]`, dep_check.py:461-471; the USE-dep match at :493 has no
    /// such fallback).
    fn choice_package(&self, owner: &str, dependency: &DependencyAtom) -> Option<(String, bool)> {
        self.trees_choice_package(dependency).or_else(|| {
            dependency
                .atom
                .use_deps
                .is_none()
                .then(|| self.replaced_child(owner, &dependency.atom))
                .flatten()
                .map(|child| (child, true))
        })
    }

    /// `mydbapi_match_pkgs(atom)[-1]` of the trees. Over the graph trees
    /// mydbapi is the `PackageTrackerDbapiWrapper` (depgraph.py:766), so the
    /// highest final db match. Over the filtered trees it is the
    /// `_dep_check_composite_db`: without --update, _select_pkg_highest_available
    /// avoids updates and returns the installed match; otherwise the best
    /// visible ebuild, falling back to the installed match.
    fn trees_choice_package(&self, dependency: &DependencyAtom) -> Option<(String, bool)> {
        if let ChoiceTrees::Graph { final_db, .. } = &self.choice_trees {
            return self
                .final_db_matches(final_db, &dependency.atom)
                .last()
                .map(|cpv| (cpv.clone(), self.graph_tree_instance(cpv).installed));
        }
        let installed = self
            .choice_installed_matches(dependency)
            .into_iter()
            .max_by(|left, right| crate::version::cpv_cmp(left, right));
        if !self.resolver.params.update
            && let Some(cpv) = &installed
        {
            return Some((cpv.clone(), true));
        }
        self.select_dependency(dependency)
            .filter(|cpv| {
                self.selected.contains(cpv) || self.resolver.visible_without_autounmask(cpv)
            })
            .map(|cpv| (cpv, false))
            .or_else(|| installed.map(|cpv| (cpv, true)))
    }

    /// Portage `depgraph._want_update_pkg(parent, pkg)`: an argument package
    /// (its depth reset to 0) or, with --update, a dependency not too deep
    /// (`_too_deep(parent.depth + 1)`).
    fn want_update_pkg(&self, owner: &str, depth: usize, cpv: &str, installed: bool) -> bool {
        self.want_update_at(dependency_depth(owner, depth), cpv, installed)
    }

    /// [`Self::want_update_pkg`] for a package reached at `child_depth`
    /// (`parent.depth + 1`). depgraph.py:7332-7362:
    ///
    /// ```text
    /// if self._frozen_config.excluded_pkgs.findAtomForPackage(pkg, ...):
    ///     return False
    /// ...
    /// return (not self._dynamic_config._complete_mode
    ///     and (arg_atoms or update) and not self._too_deep(depth))
    /// ```
    ///
    /// The port's GraphBuilder selects nothing in complete mode (the
    /// complete graph is checked by `check_complete_graph`, which reads the
    /// installed packages' deps without selecting), so `_complete_mode` is
    /// always False where this is asked.
    fn want_update_at(&self, child_depth: usize, cpv: &str, installed: bool) -> bool {
        if installed && self.resolver.params.excluded_installed.contains(cpv) {
            return false;
        }
        let db = if installed {
            self.resolver.installed
        } else {
            self.resolver.available
        };
        let cp = crate::version::split_cpv_str(cpv).0.split_once('/');
        let argument = self.argument_atoms.iter().any(|atom| {
            let wildcard = atom.category.contains('*') || atom.package.contains('*');
            (wildcard || cp == Some((atom.category.as_str(), atom.package.as_str())))
                && db.cpv_matches_atom(cpv, atom)
        });
        argument || (self.resolver.params.update && self.resolver.within_depth(child_depth))
    }

    /// Portage `dep_zapdeps`' promotion loop over its first bin
    /// (`promote_preferred_choices`), with each choice's facts taken from
    /// this pass's selections.
    fn promote_preferred<'b>(
        &self,
        choices: Vec<(usize, &'b Vec<DependencyAtom>)>,
        committed: &Committed<'_>,
        owner: &str,
        depth: usize,
    ) -> Vec<(usize, &'b Vec<DependencyAtom>)> {
        let facts = |branch: &&'b Vec<DependencyAtom>| -> ChoiceFacts {
            let mut cp_map: BTreeMap<String, String> = BTreeMap::new();
            let mut slots: Vec<(String, String)> = Vec::new();
            let mut want_update = false;
            for dependency in branch
                .iter()
                .filter(|dependency| dependency.blocker.is_none())
            {
                let Some((cpv, installed)) = self.choice_package(owner, dependency) else {
                    continue;
                };
                slots.push(package_slot_key(self.choice_db(&cpv, installed), &cpv));
                // The graph trees are read only in complete mode, where
                // `_want_update_pkg` returns False (`not
                // self._dynamic_config._complete_mode and ...`,
                // depgraph.py:7358-7362).
                if matches!(self.choice_trees, ChoiceTrees::Filtered)
                    && self.want_update_pkg(owner, depth, &cpv, installed)
                {
                    want_update = true;
                }
                let cp = dependency.atom.cp();
                let higher = cp_map.get(&cp).is_none_or(|current| {
                    crate::version::cpv_cmp(&cpv, current) == std::cmp::Ordering::Greater
                });
                if higher {
                    cp_map.insert(cp, cpv);
                }
            }
            ChoiceFacts {
                cp_map,
                all_installed_slots: self.choice_all_installed_slots(branch, &slots),
                all_in_graph: self.choice_in_graph(branch, committed),
                want_update,
            }
        };
        promote_preferred_choices(choices, facts)
    }

    fn viable_branch_indices(
        &self,
        owner: &str,
        branches: &[Vec<DependencyAtom>],
    ) -> BTreeSet<usize> {
        branches
            .iter()
            .enumerate()
            .filter(|(_, branch)| {
                branch.iter().all(|dependency| {
                    dependency.blocker.is_some() || self.choice_atom_available(owner, dependency)
                })
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// dep_zapdeps' per-atom `mydbapi_match_pkgs(atom)` test (with the
    /// replaced child, see [`Self::choice_package`]): over the graph trees a
    /// final db package matches; otherwise a provided, installed or visible
    /// package does.
    fn choice_atom_available(&self, owner: &str, dependency: &DependencyAtom) -> bool {
        if matches!(self.choice_trees, ChoiceTrees::Graph { .. }) {
            return self.choice_package(owner, dependency).is_some();
        }
        self.resolver.package_provided_satisfies(&dependency.atom)
            || !self.choice_installed_matches(dependency).is_empty()
            || self.select_dependency(dependency).is_some_and(|cpv| {
                // dep_zapdeps (portage/dep/dep_check.py) counts a
                // choice all_available only when
                // mydbapi_match_pkgs(atom) finds a package; the
                // depgraph's _dep_check_composite_db.match_pkgs
                // filters through _visible(), which calls
                // depgraph._pkg_visibility_check(pkg) with no
                // autounmask_level. That returns True for a
                // keyword-masked package only through
                // `trust_graph and pkg in self._dynamic_config.digraph`
                // (a change already recorded for it); otherwise,
                // with autounmask_level None, it returns False.
                // So an || choice needing a new keyword change
                // ranks after one that is visible as it is.
                self.selected.contains(&cpv) || self.resolver.visible_without_autounmask(&cpv)
            })
            || (dependency.atom.use_deps.is_none()
                && self.replaced_child(owner, &dependency.atom).is_some())
    }

    /// dep_zapdeps' bins for a choice that is all_available (portage/dep/
    /// dep_check.py: `avail_pkg = mydbapi_match_pkgs(atom.without_use)` for
    /// every atom, "Ignore USE dependencies here since we don't want USE
    /// settings to adversely affect || preference evaluation") but not
    /// all_use_satisfied (`mydbapi_match_pkgs(atom)` finds nothing for some
    /// atom). Such a choice goes to unsat_use_in_graph, unsat_use_installed
    /// (all_installed_slots) or unsat_use_non_installed, or, when a flag the
    /// atom needs (`atom.violated_conditionals`) is in the avail_pkg's
    /// use.mask (to enable) or use.force (to disable), to `other`. `None` for
    /// any other choice.
    fn unsat_use_choice_bin(
        &self,
        owner: &str,
        branch: &[DependencyAtom],
        committed: &Committed<'_>,
    ) -> Option<ChoiceBin> {
        let mut all_use_satisfied = true;
        let mut all_use_unmasked = true;
        let mut slots: Vec<(String, String)> = Vec::new();
        for dependency in branch
            .iter()
            .filter(|dependency| dependency.blocker.is_none())
        {
            let mut without_use = dependency.clone();
            without_use.atom.use_deps = None;
            without_use.required_iuse.clear();
            if !self.choice_atom_available(owner, &without_use) {
                return None;
            }
            let avail = if self.choice_atom_available(owner, dependency) {
                self.choice_package(owner, dependency)
            } else {
                all_use_satisfied = false;
                let avail = self.choice_package(owner, &without_use);
                if let Some((cpv, installed)) = &avail
                    && self.use_change_masked(cpv, *installed, &dependency.atom)
                {
                    all_use_unmasked = false;
                }
                avail
            };
            if let Some((cpv, installed)) = avail {
                slots.push(package_slot_key(self.choice_db(&cpv, installed), &cpv));
            }
        }
        if all_use_satisfied {
            return None;
        }
        if !all_use_unmasked {
            return Some(ChoiceBin::OtherAvailable);
        }
        if self.choice_in_graph(branch, committed) {
            return Some(ChoiceBin::UnsatUseInGraph);
        }
        if self.choice_all_installed_slots(branch, &slots) {
            Some(ChoiceBin::UnsatUseInstalled)
        } else {
            Some(ChoiceBin::UnsatUseNonInstalled)
        }
    }

    /// dep_zapdeps' `all_use_unmasked` test for one atom (dep_check.py:
    /// 500-523): of the flags `atom.violated_conditionals(pkg_use_enabled(
    /// avail_pkg), avail_pkg.iuse.is_valid_flag)` keeps, one the atom needs
    /// enabled is in `cpv`'s use.mask, or one it needs disabled is in its
    /// use.force and not masked.
    fn use_change_masked(&self, cpv: &str, installed: bool, atom: &Atom) -> bool {
        let Some(metadata) = self.choice_db(cpv, installed).metadata(cpv) else {
            return false;
        };
        let current = self.resolver.effective_use_for(cpv, metadata);
        self.resolver
            .use_change_masked_for(cpv, metadata, &current, atom)
    }

    /// dep_zapdeps' `conflict_downgrade or installed_downgrade` for a choice
    /// of `owner`'s `||` group (dep_check.py:480-490, 531-541, binned in
    /// `other` at :634-635), both skipped for an atom whose child the parent
    /// replaces (`replacing`, dep_check.py:461-466).
    fn branch_downgrades_unmasked(&self, owner: &str, branch: &[DependencyAtom]) -> bool {
        branch.iter().any(|dependency| {
            if dependency.blocker.is_some() || self.will_replace_child(owner, &dependency.atom) {
                return false;
            }
            if self.conflict_downgrade(owner, dependency) {
                return true;
            }
            if let ChoiceTrees::Graph { .. } = &self.choice_trees {
                return self.graph_installed_downgrade(owner, dependency);
            }
            let Some(candidate) = self.select_dependency(dependency) else {
                return false;
            };
            let slot_key = package_slot_key(self.resolver.available, &candidate);
            let higher = |cpv: &String| {
                crate::version::cpv_cmp(cpv, &candidate) == std::cmp::Ordering::Greater
            };
            // dep_check.py:531-541: installed_downgrade also holds when the
            // higher package of the slot is already in the graph
            // (`highest_in_slot.installed or highest_in_slot in graph`); a
            // selected package is visible, so `_downgrade_probe` (an
            // available package >= avail_pkg exists) does not excuse it. An
            // --onlydeps argument node is a `nomerge` Package, not the
            // `merge` one `mydbapi_match_pkgs` returns, so `in graph` never
            // holds for it.
            self.selected.iter().any(|selected| {
                package_slot_key(self.resolver.available, selected) == slot_key
                    && higher(selected)
                    && !self.onlydeps_node(selected)
            }) || self
                .resolver
                .installed
                .cp_list(&slot_key.0)
                .iter()
                .any(|installed| {
                    package_slot_key(self.resolver.installed, installed) == slot_key
                        && higher(installed)
                        && !self.resolver.is_masked(installed)
                        && self.installed_selected_for_slot(installed)
                })
        })
    }

    /// dep_zapdeps' `conflict_downgrade` for one atom (dep_check.py:480-490):
    /// the avail_pkg (`mydbapi_match_pkgs(atom.without_use)[-1]`) is lower
    /// than the highest of several graph_db packages of its slot and
    /// `_downgrade_probe(avail_pkg)` is false: "If a downgrade is not
    /// desirable, then avoid a choice that pulls in a lower version involved
    /// in a slot conflict (bug #531656)". graph_db is the package tracker's
    /// wrapper in both trees (depgraph.py:768, 796).
    fn conflict_downgrade(&self, owner: &str, dependency: &DependencyAtom) -> bool {
        // `len(slot_matches) > 1` needs two packages of the cp in the
        // tracker or the vardb.
        let cp = dependency.atom.cp();
        if self.trace.tracker.packages_of(&cp).nth(1).is_none()
            && self.resolver.vardb.cp_list(&cp).len() < 2
        {
            return false;
        }
        let mut without_use = dependency.clone();
        without_use.atom.use_deps = None;
        without_use.required_iuse.clear();
        let Some((avail, installed)) = self.choice_package(owner, &without_use) else {
            return false;
        };
        let slot = package_slot_key(self.choice_db(&avail, installed), &avail);
        let slot_matches = self.graph_db_slot_packages(&slot);
        slot_matches.len() > 1
            && slot_matches.last().is_some_and(|highest| {
                crate::version::cpv_cmp(&avail, &highest.cpv) == std::cmp::Ordering::Less
            })
            && !self.downgrade_probe(&PackageInstance {
                cpv: avail,
                installed,
            })
    }

    /// dep_zapdeps' `installed_downgrade` for one atom over the graph trees
    /// (dep_check.py:531-541): mydbapi is the package tracker's wrapper, so
    /// `highest_in_slot` is the highest graph_db package of the avail_pkg's
    /// slot (the USE-dep match when there is one, :492-529), and the choice
    /// is a downgrade when the avail_pkg is lower, `_downgrade_probe` is
    /// false and `highest_in_slot.installed or highest_in_slot in graph`.
    fn graph_installed_downgrade(&self, owner: &str, dependency: &DependencyAtom) -> bool {
        let mut without_use = dependency.clone();
        without_use.atom.use_deps = None;
        without_use.required_iuse.clear();
        let Some((avail, installed)) = self
            .choice_package(owner, dependency)
            .or_else(|| self.choice_package(owner, &without_use))
        else {
            return false;
        };
        let slot = package_slot_key(self.choice_db(&avail, installed), &avail);
        let Some(highest) = self.graph_db_slot_packages(&slot).pop() else {
            return false;
        };
        crate::version::cpv_cmp(&avail, &highest.cpv) == std::cmp::Ordering::Less
            && !self.downgrade_probe(&PackageInstance {
                cpv: avail,
                installed,
            })
            && (highest.installed || self.trace.tracker.contains(&highest))
    }

    /// Whether `highest_in_slot = mydbapi_match_pkgs(avail_slot)[-1]`
    /// (dep_check.py:532-533) can be the installed package: the composite
    /// db returns what `_select_package` picks for the slot atom
    /// (depgraph.py:11964-11977). Under --update an ebuild matches the slot
    /// atom (the choice's avail_pkg), so the installed package is checked
    /// (`matched_packages and not avoid_update`, :8024): it needs
    /// `_pkg_visibility_check` and `_equiv_ebuild_visible` (:8035-8076),
    /// else the ebuild is selected and there is no downgrade.
    fn installed_selected_for_slot(&self, installed: &str) -> bool {
        !self.resolver.params.update
            || (self
                .resolver
                .installed
                .metadata(installed)
                .is_some_and(|metadata| self.resolver.installed_visible(installed, metadata))
                && self.resolver.equiv_ebuild_visible(installed))
    }

    /// Whether `owner` replaces a child matching `atom`
    /// ([`Self::replaced_child`]).
    fn will_replace_child(&self, owner: &str, atom: &Atom) -> bool {
        self.replaced_child(owner, atom).is_some()
    }

    /// `depgraph._will_replace_child(parent, root, atom)`
    /// (depgraph.py:7364-7385), dep_zapdeps' `replacing` (dep_check.py:
    /// 461-471): when the parent has the atom's cp, the first installed
    /// package matching the atom in the parent's slot.
    fn replaced_child(&self, owner: &str, atom: &Atom) -> Option<String> {
        let owner_db = if self.resolver.available.metadata(owner).is_some() {
            self.resolver.available
        } else {
            self.resolver.installed
        };
        let owner_slot = package_slot_key(owner_db, owner);
        if owner_slot.0 != atom.cp() {
            return None;
        }
        self.resolver
            .installed_matches(atom)
            .iter()
            .find(|child| package_slot_key(self.resolver.installed, child) == owner_slot)
            .cloned()
    }

    /// The graph node of a final db package (`PackageTrackerDbapiWrapper`):
    /// a tracked merge, else the installed package.
    fn graph_tree_instance(&self, cpv: &str) -> PackageInstance {
        PackageInstance {
            cpv: cpv.to_string(),
            installed: !(self.selected.contains(cpv) && !self.onlydeps_node(cpv)),
        }
    }

    /// dep_zapdeps' `new_slot_count` (portage/dep/dep_check.py): the choice's
    /// slot_map holds `cp:slot` of each non-blocker atom's avail_pkg
    /// (`mydbapi_match_pkgs(atom.without_use)`, the loop breaking at the
    /// first atom with none), and the count is
    /// `sum(not graph_db.match_pkgs(slot_atom) for slot_atom in slot_map if
    /// not slot_atom.cp.startswith("virtual/"))`. graph_db is the depgraph's
    /// fakedb: the installed packages (_load_vdb's cpv_inject) plus the
    /// packages already in the graph. When the atom's USE deps select a
    /// package, its slot is the one counted: `avail_pkg_use =
    /// mydbapi_match_pkgs(atom)` ... `if avail_pkg_use != avail_pkg:
    /// avail_pkg = avail_pkg_use` / `avail_slot = Atom(f"{atom.cp}:
    /// {avail_pkg.slot}")` (:524-529), before `slot_map[avail_slot] =
    /// avail_pkg` (:543).
    ///
    /// The other branch, `if graph_interface is None or
    /// graph_interface.removal_action: new_slot_count = len(slot_map)`
    /// (:575-576), does not run here: depgraph always sets graph_interface
    /// (_emerge/depgraph.py:738-770) with `removal_action="remove" in
    /// myparams` (:740), and "remove" is set only by
    /// `create_depgraph_params(myopts, "remove")` (create_depgraph_params.py
    /// :122-123) in _calc_depclean (actions.py:1266), which this resolver
    /// does not serve.
    ///
    /// Over the graph trees the count reads `graph_db` directly
    /// ([`Self::graph_db_slot_packages`]).
    fn new_slot_count(
        &self,
        owner: &str,
        branch: &[DependencyAtom],
        committed: &Committed<'_>,
    ) -> usize {
        let mut slot_map: BTreeSet<SlotKey> = BTreeSet::new();
        for dependency in branch
            .iter()
            .filter(|dependency| dependency.blocker.is_none())
        {
            let mut without_use = dependency.clone();
            without_use.atom.use_deps = None;
            without_use.required_iuse.clear();
            let Some(avail) = self.choice_package(owner, &without_use) else {
                break;
            };
            let (cpv, installed) = if dependency.atom.use_deps.is_some() {
                self.choice_package(owner, dependency).unwrap_or(avail)
            } else {
                avail
            };
            slot_map.insert(package_slot_key(self.choice_db(&cpv, installed), &cpv));
        }
        if let ChoiceTrees::Graph { .. } = &self.choice_trees {
            return slot_map
                .iter()
                .filter(|(cp, _)| !cp.starts_with("virtual/"))
                .filter(|slot| self.graph_db_slot_packages(slot).is_empty())
                .count();
        }
        let installed_slots = self.resolver.installed_slot_keys();
        slot_map
            .iter()
            .filter(|(cp, _)| !cp.starts_with("virtual/"))
            .filter(|slot| {
                !installed_slots.contains(*slot)
                    && !self.resolver.available.cp_list(&slot.0).iter().any(|cpv| {
                        committed.contains(cpv)
                            && package_slot_key(self.resolver.available, cpv) == **slot
                    })
            })
            .count()
    }

    /// Finalizes the graph: triggers slot-operator rebuilds, checks blockers,
    /// then topologically orders the selected packages so dependencies precede
    /// dependents.
    ///
    /// A pass failing on blockers also returns the merge list Portage's
    /// `_serialize_tasks` still produces: the merges, then the unsolvable
    /// blockers.
    /// The serialized merge list, and whether `_resolve`'s --buildpkgonly
    /// check fails on it ([`Self::buildpkgonly_deps_unsatisfied`]).
    fn finish(mut self) -> Result<(Vec<ResolverPlanItem>, bool), SerializeFailure> {
        self.collect_installed_blockers();
        // Portage's _validate_blockers only records a blocker between two
        // merges (_unsolvable_blockers) and still plans the [uninstall] of
        // every installed package a weak blocker matches
        // (_blocker_uninstalls); the graph is then serialized as usual
        // (altlist -> _serialize_tasks), which lists the merges, the
        // uninstalls with their solved blockers, and last the unsolvable
        // blockers (_serialized_tasks_cache). A circular dependency found
        // there records circular_dependency for the backtracker
        // (depgraph.py:10293-10324) before any blocker is displayed, so an
        // ordering failure wins over the blocker. Both outcomes go through
        // blocker_uninstalls, the one place that decides which blockers stay
        // unsolved.
        let merge_blocked = self.check_blockers().err();
        if merge_blocked.is_none() {
            self.check_required_use()?;
            if !self.skip_installed_constraints {
                self.check_installed_constraints()?;
            }
            self.check_complete_graph()?;
        }
        let mut graph = self.serialize_graph();
        let order = self.merge_steps(&graph, &[])?.packages();
        let mut resolution = self.blocker_uninstalls(&order)?;
        // _validate_blockers adds each uninstall task to the digraph as a
        // child of the packages it waits for, and _serialize_tasks schedules
        // it only when no other node is selectable (see topological_order).
        // The uninstalls are anchored to the merge order, so they are
        // recomputed once against the order they produce.
        let mut serialized = None;
        let mut retried_complete = false;
        if !resolution.tasks.is_empty() {
            let order = self.merge_steps(&graph, &resolution.tasks)?.packages();
            resolution = self.blocker_uninstalls(&order)?;
            retried_complete =
                self.settle_first_pass_tasks(merge_blocked.is_some(), &mut resolution);
            if retried_complete {
                graph = self.serialize_graph_in(true);
            }
            serialized = Some(self.merge_steps(&graph, &resolution.tasks)?);
        }
        let Serialized { steps, dropped } = serialized.unwrap_or_else(|| Serialized {
            steps: order.into_iter().map(OrderStep::Package).collect(),
            dropped: Vec::new(),
        });
        let BlockerUninstalls {
            tasks,
            mut unsolved,
        } = resolution;
        // A dropped task's blocker "will still be counted as an unresolved
        // conflict": it stays in myblocker_uninstalls, and _serialize_tasks
        // adds myblocker_uninstalls.root_nodes() to unsolvable_blockers. A
        // refused task (no item) already has its blocker in `unsolved`.
        for index in dropped {
            if let Some(ResolverPlanItem::Uninstall {
                cpv,
                blocker,
                blocker_parent,
                ..
            }) = &tasks[index].item
            {
                unsolved.push(self.unsolved_blocker(blocker.clone(), blocker_parent, cpv, true));
            }
        }
        let mut plan = Vec::new();
        for step in steps {
            match step {
                OrderStep::Package(cpv) => {
                    let onlydeps_argument = self.onlydeps_node(&cpv);
                    let source = resolved_package_source(self.resolver.available, &cpv);
                    plan.push(ResolverPlanItem::Merge(MergeItem {
                        cpv,
                        already_installed: false,
                        onlydeps_argument,
                        source,
                    }));
                }
                OrderStep::Uninstall(index) => plan.extend(tasks[index].item.clone()),
                OrderStep::SolvedBlocker(index) => {
                    // A Blocker is one node per (root, atom, eapi): when
                    // another parent left it in `_unsolvable_blockers`, it is
                    // not a solved blocker (depgraph.py:10376-10377).
                    if let Some(ResolverPlanItem::Uninstall {
                        cpv,
                        blocker,
                        blocker_parent,
                        ..
                    }) = &tasks[index].item
                        && let Some(replacement) = &tasks[index].replaced_by
                        && !unsolved.iter().any(|entry| {
                            entry.text == *blocker
                                && entry.eapi == self.blocker_eapi(blocker_parent)
                        })
                    {
                        plan.push(ResolverPlanItem::SolvedBlocker {
                            blocker: blocker.clone(),
                            blocker_parent: blocker_parent.clone(),
                            uninstalled: cpv.clone(),
                            replacement: replacement.clone(),
                        });
                    }
                }
            }
        }
        let failure = merge_blocked.or_else(|| unsolved.first().map(|entry| entry.failure.clone()));
        if let Some(failure) = failure {
            let blocked_world = tasks
                .iter()
                .filter_map(|task| match &task.refusal {
                    Some((installed, Refusal::World(atom))) => {
                        Some((installed.clone(), atom.clone()))
                    }
                    _ => None,
                })
                .collect();
            let blockers = self.unsolvable_blocker_order(&unsolved);
            // _parent_atoms as _show_unsatisfied_blockers reads it: the main
            // pass's pairs, then those _complete_graph adds in complete mode
            // (altlist() runs _resolve_conflicts -> _complete_graph before
            // each _serialize_tasks, :9352-9361), from the start
            // (`complete_mode`) or after the retry (`retried_complete`);
            // `graph.ordering` is the last serialization's.
            let complete_parent_atoms = if self.complete_mode() || retried_complete {
                graph.ordering.complete_parent_atoms
            } else {
                Vec::new()
            };
            let mut parent_atoms: BTreeMap<PackageInstance, Vec<crate::slot_conflict::ParentAtom>> =
                BTreeMap::new();
            for package in blockers
                .iter()
                .flat_map(|blocker| blocker.blocked.iter().chain(&blocker.parents))
            {
                let mut entries = self.trace.tracker.parent_atoms(package).to_vec();
                for (child, entry) in &complete_parent_atoms {
                    if child == package && !entries.contains(entry) {
                        entries.push(entry.clone());
                    }
                }
                if !entries.is_empty() {
                    parent_atoms.insert(package.clone(), entries);
                }
            }
            return Err(SerializeFailure {
                failure,
                blocked: Some(Box::new(BlockedSerialization {
                    plan,
                    blockers,
                    blocked_world,
                    parent_atoms,
                    display_graph: DisplayGraph::default(),
                })),
                circular_dependency: None,
            });
        }
        let buildpkgonly_deps_unsatisfied = self.resolver.params.buildpkgonly_check
            && self.buildpkgonly_deps_unsatisfied(&graph, &plan);
        Ok((plan, buildpkgonly_deps_unsatisfied))
    }

    /// `_resolve`'s --buildpkgonly check (depgraph.py:5731-5746): the
    /// digraph without its nomerge (and non-Package) nodes must have
    /// `hasallzeros(ignore_priority=DepPrioritySatisfiedRange.ignore_medium)`,
    /// i.e. no package to merge may have a child to merge over an edge
    /// ignore_medium keeps. An uninstall task's edge has BlockerDepPriority
    /// (:9280-9283), which no DepPrioritySatisfiedRange function ignores
    /// (`if priority.__class__ is not DepPriority: return False`).
    fn buildpkgonly_deps_unsatisfied(
        &self,
        graph: &SerializeGraph,
        plan: &[ResolverPlanItem],
    ) -> bool {
        if plan
            .iter()
            .any(|item| matches!(item, ResolverPlanItem::Uninstall { .. }))
        {
            return true;
        }
        let merged = |node: &GraphNode| !node.installed && !self.onlydeps_node(&node.cpv);
        let inputs = SerializeInputs {
            insertion: &graph.insertion,
            tree_mode: self.resolver.params.tree_mode,
            cross: self.resolver.params.cross_root,
            built: &graph.built,
            hashes: &graph.hashes,
        };
        let range = PriorityRange::Satisfied;
        graph
            .ordering
            .edges
            .iter()
            .filter(|(owner, _)| merged(owner))
            .any(|(owner, children)| {
                children
                    .iter()
                    .filter(|(child, _)| merged(child))
                    .any(|(_, priorities)| {
                        priorities.iter().any(|priority| {
                            !range.ignores(range.medium(), &edge_priority(owner, priority, &inputs))
                        })
                    })
            })
    }

    /// The merge order with the blocker uninstall `tasks` placed where
    /// `_serialize_tasks` selects them, and the tasks it dropped.
    fn merge_steps(
        &self,
        graph: &SerializeGraph,
        tasks: &[UninstallTask],
    ) -> Result<Serialized, SerializeFailure> {
        let SerializeGraph {
            ordering: OrderingGraph { edges, .. },
            insertion,
            nodes,
            built,
            hashes,
        } = graph;
        topological_order(
            nodes,
            edges,
            tasks,
            &SerializeInputs {
                insertion,
                tree_mode: self.resolver.params.tree_mode,
                cross: self.resolver.params.cross_root,
                built,
                hashes,
            },
        )
    }

    /// The graph `_serialize_tasks` orders and what it reads about each
    /// node. It does not depend on the uninstall tasks, so `finish` builds
    /// it once for every serialization it runs.
    fn serialize_graph(&self) -> SerializeGraph {
        self.serialize_graph_in(self.complete_mode())
    }

    /// [`Self::serialize_graph`], with or without what `_complete_graph`
    /// adds in complete mode (see `ordering_graph_in`).
    fn serialize_graph_in(&self, complete_mode: bool) -> SerializeGraph {
        let ordering = self.ordering_graph_in(complete_mode);
        let insertion =
            self.serialization_order(&ordering.nomerge, &ordering.edges, &ordering.complete);
        let nodes: BTreeSet<GraphNode> = self.ordering_nodes(&ordering.nomerge).collect();
        // The built packages: the nomerge nodes and the selected binary
        // packages.
        let built: BTreeSet<GraphNode> = nodes
            .iter()
            .filter(|node| {
                node.installed
                    || self
                        .resolver
                        .available
                        .metadata(&node.cpv)
                        .is_some_and(PackageMetadata::is_binary)
            })
            .cloned()
            .collect();
        let hashes = nodes
            .iter()
            .map(|node| (node.clone(), self.resolver.package_hash(node)))
            .collect();
        SerializeGraph {
            ordering,
            insertion,
            nodes,
            built,
            hashes,
        }
    }

    /// The order in which Portage's digraph first meets each package, which
    /// is the order `digraph.leaf_nodes` (and so `_serialize_tasks`) lists
    /// ready packages in. `depgraph._resolve` adds every argument's package
    /// first and pushes it on `_dep_stack`; `_create_graph` then pops the
    /// stack (last in, first out) and `_add_pkg_deps` adds the popped
    /// package's dependencies in RDEPEND, PDEPEND, DEPEND, BDEPEND order,
    /// pushing each package it meets for the first time.
    fn digraph_insertion_order(&self) -> BTreeMap<GraphNode, usize> {
        self.dep_stack_walk().order
    }

    /// The order `_create_graph` pops packages off `_dep_stack` (and so
    /// runs their `_add_pkg_deps`, which records their blockers in
    /// `_blocker_parents`).
    fn dep_stack_pop_order(&self) -> BTreeMap<GraphNode, usize> {
        self.dep_stack_walk().popped
    }

    /// The package nodes of the final digraph and their package parents,
    /// for `depgraph._tree_display` (--tree). `_add_pkg` records each
    /// dependency edge with `digraph.add(pkg, myparent)` when
    /// `_add_pkg_deps` runs on the popped parent (a queued `|| ( )` edge
    /// when `_pop_disjunction` handles it), so each node's `parent_nodes`
    /// list the parents in that order. `_set_nodes` holds the packages the
    /// arguments selected: `_add_pkg` adds a package to it when
    /// `_iter_atoms_for_pkg` yields an argument atom for it.
    ///
    /// [`DisplayGraph`] names nodes by cpv, so the installed instance and
    /// the merge of one cpv share an entry there.
    fn display_graph(&self, nomerge: &BTreeSet<String>) -> DisplayGraph {
        let in_graph = |cpv: &String| self.selected.contains(cpv) || nomerge.contains(cpv);
        let walk = self.dep_stack_walk();
        let mut parents: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (owner, child) in walk.edges {
            let (owner, child) = (owner.cpv, child.cpv);
            if owner == child || !in_graph(&owner) || !in_graph(&child) {
                continue;
            }
            let list = parents.entry(child.clone()).or_default();
            if !list.contains(&owner) {
                list.push(owner.clone());
            }
            let list = children.entry(owner).or_default();
            if !list.contains(&child) {
                list.push(child);
            }
        }
        let mut nodes: Vec<(usize, String)> = walk
            .order
            .into_iter()
            .filter(|(node, _)| in_graph(&node.cpv))
            .map(|(node, index)| (index, node.cpv))
            .collect();
        nodes.sort();
        let mut listed: BTreeSet<String> = BTreeSet::new();
        nodes.retain(|(_, cpv)| listed.insert(cpv.clone()));
        let mut upgrade_blockers: Vec<(String, String, String)> = Vec::new();
        let mut owners: Vec<&String> = Vec::new();
        for (_, owner, owner_installed) in &self.blockers {
            if *owner_installed && !owners.contains(&owner) {
                owners.push(owner);
                if let Some(task) = self.replaced_owner_task(owner) {
                    upgrade_blockers.push((
                        task.blocker.to_string(),
                        (*owner).clone(),
                        task.replacement,
                    ));
                }
            }
        }
        DisplayGraph {
            parents,
            children,
            nodes: nodes.into_iter().map(|(_, cpv)| cpv).collect(),
            installed: nomerge.clone(),
            set_nodes: self.roots.iter().map(|root| root.cpv.clone()).collect(),
            upgrade_blockers,
        }
    }

    /// Replays `_dep_stack` (see `digraph_insertion_order`): the digraph
    /// insertion order, the pop order and the dependency edges in the order
    /// they join the digraph.
    fn dep_stack_walk(&self) -> DepStackWalk {
        let kind_rank = dependency_kind_rank;
        let mut order: BTreeMap<GraphNode, usize> = BTreeMap::new();
        let mut stack: Vec<GraphNode> = Vec::new();
        // Under --onlydeps an argument's package is a nomerge node of its
        // own (`Dependency(..., onlydeps=onlydeps)`, depgraph.py:5505-5516;
        // `operation = "nomerge"`, Package.py:288-291): the merge node of
        // the same package joins the digraph only when a dependency adds it
        // (see `onlydeps_node`), so the argument does not take its place in
        // the insertion order.
        let onlydeps = self.resolver.params.onlydeps;
        let mut root_seen: BTreeSet<&GraphNode> = BTreeSet::new();
        for root in &self.roots {
            if onlydeps {
                if root_seen.insert(root) {
                    stack.push(root.clone());
                }
            } else if !order.contains_key(root) {
                order.insert(root.clone(), order.len());
                stack.push(root.clone());
            }
        }
        // _create_graph drains _dep_stack, then pops one queued disjunction
        // (_pop_disjunction: _dep_disjunctive_stack.pop(), last in, first
        // out) and drains _dep_stack again; _add_pkg_deps queued each
        // package's || ( ) groups and virtual/ atoms there
        // (_queue_disjunctive_deps) instead of adding them right away, one
        // entry per dependency string (_queue_disjunction), whose chosen
        // packages _add_pkg_dep_string adds (and pushes) together.
        let mut disjunctions: Vec<(GraphNode, Vec<&GraphNode>)> = Vec::new();
        let mut popped: BTreeMap<GraphNode, usize> = BTreeMap::new();
        let mut edges: Vec<(GraphNode, GraphNode)> = Vec::new();
        loop {
            while let Some(node) = stack.pop() {
                let next = popped.len();
                popped.entry(node.clone()).or_insert(next);
                let mut children: Vec<&(DependencyKind, GraphNode)> =
                    self.children.get(&node).into_iter().flatten().collect();
                children.sort_by_key(|(kind, _)| kind_rank(*kind));
                let mut entry_kind = None;
                for (kind, child) in children {
                    if self
                        .disjunctive_children
                        .contains(&(node.clone(), *kind, child.clone()))
                    {
                        if entry_kind != Some(*kind) {
                            entry_kind = Some(*kind);
                            disjunctions.push((node.clone(), Vec::new()));
                        }
                        if let Some((_, entry)) = disjunctions.last_mut() {
                            entry.push(child);
                        }
                        continue;
                    }
                    edges.push((node.clone(), child.clone()));
                    if !order.contains_key(child) {
                        order.insert(child.clone(), order.len());
                        stack.push(child.clone());
                    }
                }
            }
            let Some((owner, entry)) = disjunctions.pop() else {
                break;
            };
            for child in entry {
                edges.push((owner.clone(), child.clone()));
                if !order.contains_key(child) {
                    order.insert(child.clone(), order.len());
                    stack.push(child.clone());
                }
            }
        }
        // Packages added outside dependency expansion (rebuilds and the
        // like) follow, in the order they were selected.
        for cpv in &self.trace.selected {
            let node = PackageInstance::available(cpv.clone());
            if !order.contains_key(&node) {
                order.insert(node.clone(), order.len());
            }
            if popped.contains_key(&node) {
                continue;
            }
            popped.insert(node.clone(), popped.len());
            for (_, child) in self.children.get(&node).into_iter().flatten() {
                edges.push((node.clone(), child.clone()));
            }
        }
        DepStackWalk {
            order,
            popped,
            edges,
        }
    }

    /// The installed (nomerge) packages Portage's digraph holds once this
    /// pass resolves, in the order they joined it, as two lists:
    /// - those `_add_pkg` added to the main graph: the installed packages an
    ///   argument or a dependency selected (the roots and recorded children
    ///   no selected package replaces in their slot) and the ones whose own
    ///   dependencies were traversed (`expanded_installed`);
    /// - the ones complete mode (`_complete_graph`) adds: every installed
    ///   package the required set "world" pulls in. `_complete_graph`
    ///   pushes its atoms on `_dep_stack`, sets `myparams["deep"] = True`
    ///   and `_traverse_ignored_deps`, so the dependencies of every
    ///   installed node are followed, and selects with
    ///   `_select_pkg_from_graph`: the highest graph package matching the
    ///   atom, else `_select_pkg_from_installed`'s installed one, which
    ///   joins the graph. Whether complete mode runs is decided after the
    ///   pass (see `GraphInstalled`), so this list is always built, unless
    ///   no installed package is masked: only `_masked_installed` reads it.
    fn graph_installed_packages(&self) -> GraphInstalled {
        let nodes = self.main_graph_installed();
        let any_masked = self
            .resolver
            .installed
            .iter()
            .any(|(cpv, metadata)| self.resolver.package_mask_matches(cpv, metadata));
        if !any_masked {
            return GraphInstalled {
                main: nodes,
                complete: Vec::new(),
            };
        }
        let complete = self.complete_mode_walk(&nodes).nodes;
        GraphInstalled {
            main: nodes,
            complete,
        }
    }

    /// The installed packages `_add_pkg` added to the main graph, in the
    /// order they joined it (the first list of
    /// [`Self::graph_installed_packages`]).
    fn main_graph_installed(&self) -> Vec<String> {
        self.graph_installed_in_order(false)
    }

    /// The installed packages whose dependencies `_complete_graph` walks
    /// from the main graph (`_ignored_deps`, depgraph.py:8792-8796): those of
    /// [`Self::main_graph_installed`] and the installed packages `_add_pkg`
    /// put in the package tracker next to a package replacing them (a slot
    /// conflict keeps both in the digraph).
    fn complete_walk_roots(&self) -> Vec<String> {
        self.graph_installed_in_order(true)
    }

    fn graph_installed_in_order(&self, with_conflicts: bool) -> Vec<String> {
        let selected_slots: BTreeSet<SlotKey> = self
            .selected
            .iter()
            .map(|cpv| package_slot_key(self.resolver.available, cpv))
            .collect();
        let installed_node = |cpv: &String| {
            !self.selected.contains(cpv)
                && self.resolver.installed.metadata(cpv).is_some()
                && !selected_slots.contains(&package_slot_key(self.resolver.installed, cpv))
        };
        let mut inserted: Vec<(GraphNode, usize)> = self
            .digraph_insertion_order()
            .into_iter()
            .filter(|(node, _)| node.installed)
            .collect();
        inserted.sort_by_key(|(_, index)| *index);
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut nodes: Vec<String> = Vec::new();
        for cpv in inserted
            .into_iter()
            .map(|(node, _)| node.cpv)
            .chain(self.expanded_installed.keys().cloned())
        {
            let in_conflict = with_conflicts
                && self.trace.tracker.contains(&PackageInstance {
                    cpv: cpv.clone(),
                    installed: true,
                });
            if (installed_node(&cpv) || in_conflict) && seen.insert(cpv.clone()) {
                nodes.push(cpv);
            }
        }
        // An installed package the main pass put in the package tracker
        // next to the merge of its slot is a digraph node too, and its
        // dependencies wait in `_ignored_deps` like those of any installed
        // node (depgraph.py:8792-8796), in the order the slot conflicts
        // formed.
        if with_conflicts {
            for package in self
                .trace
                .tracker
                .slot_conflicts()
                .into_iter()
                .flat_map(|conflict| conflict.packages)
            {
                if package.installed && seen.insert(package.cpv.clone()) {
                    nodes.push(package.cpv);
                }
            }
        }
        nodes
    }

    /// `depgraph._select_pkg_from_graph` (depgraph.py:8538-8559), the
    /// package selection `_complete_graph` switches to (:8709): of the final
    /// db's matches (`graph_db.match_pkgs(atom)`; none means no package),
    /// the highest one already in the digraph (`for pkg in
    /// reversed(matches): if pkg in self._dynamic_config.digraph: return
    /// pkg, pkg`), else [`Self::select_pkg_from_installed`]. So a dependency
    /// that a package merged in one slot satisfies keeps that package even
    /// when an installed package of a higher slot matches it too.
    fn select_pkg_from_graph(
        &self,
        final_db: &Rc<PackageDb>,
        atom: &Atom,
        in_digraph: impl Fn(&str) -> bool,
    ) -> Option<String> {
        // Sorted by version ascending (`match_atom`).
        let matches = self.final_db_matches(final_db, atom);
        if matches.is_empty() {
            return None;
        }
        if let Some(pkg) = matches.iter().rev().find(|cpv| in_digraph(cpv)) {
            return Some(pkg.clone());
        }
        self.select_pkg_from_installed(atom)
    }

    /// `final_db.match_atom(atom)`, once per atom for each final db.
    fn final_db_matches(&self, final_db: &Rc<PackageDb>, atom: &Atom) -> Rc<[String]> {
        let mut memo = self.final_matches.borrow_mut();
        if !memo
            .as_ref()
            .is_some_and(|(db, _)| Rc::ptr_eq(db, final_db))
        {
            *memo = Some((Rc::clone(final_db), HashMap::new()));
        }
        let Some((_, matches)) = memo.as_mut() else {
            unreachable!("the memo was set above");
        };
        Rc::clone(
            matches
                .entry(atom.clone())
                .or_insert_with(|| final_db.match_atom(atom).into()),
        )
    }

    /// `depgraph._select_pkg_from_installed` (depgraph.py:8561-8603): the
    /// highest installed match, after narrowing several matches to the
    /// visible ones (`_pkg_visibility_check`) when more than one is
    /// visible, then to those without masks (`not pkg.masks`: the KEYWORDS,
    /// package.mask, LICENSE and other masks `Package._eval_masks` records
    /// even for an installed package), then to those whose ebuild is
    /// visible (`_equiv_ebuild_visible`), each step only when it keeps some.
    ///
    /// The packages are the FakeVartree's: with dynamic deps their EAPI and
    /// KEYWORDS come from the repository ebuild
    /// (FakeVartree._apply_dynamic_deps, `_portdb_keys =
    /// Package._dep_keys + ("EAPI", "KEYWORDS")`), so `pkg.masks` reads
    /// those.
    fn select_pkg_from_installed(&self, atom: &Atom) -> Option<String> {
        if let Some(selected) = self.resolver.installed_selections.borrow().get(atom) {
            return selected.clone();
        }
        let selected = self.compute_select_pkg_from_installed(atom);
        self.resolver
            .installed_selections
            .borrow_mut()
            .insert(atom.clone(), selected.clone());
        selected
    }

    fn compute_select_pkg_from_installed(&self, atom: &Atom) -> Option<String> {
        let installed = |cpv: &str| self.resolver.installed_dependency_metadata_shared(cpv);
        let mut matches = self.resolver.vardb.match_atom(atom);
        matches.sort_by(|left, right| crate::version::cpv_cmp(left, right));
        if matches.len() > 1 {
            let visible = |cpv: &String| {
                installed(cpv)
                    .is_some_and(|metadata| self.resolver.installed_visible(cpv, &metadata))
            };
            let unmasked: Vec<String> =
                matches.iter().filter(|cpv| visible(cpv)).cloned().collect();
            if unmasked.len() == 1 {
                matches = unmasked;
            } else if !unmasked.is_empty() {
                let unmasked: Vec<String> = matches
                    .iter()
                    .filter(|cpv| {
                        visible(cpv)
                            && installed(cpv).is_some_and(|metadata| {
                                self.resolver.ebuild_copy_visible(cpv, &metadata)
                            })
                    })
                    .cloned()
                    .collect();
                if !unmasked.is_empty() {
                    matches = unmasked;
                    if matches.len() > 1 {
                        let unmasked: Vec<String> = matches
                            .iter()
                            .filter(|cpv| self.resolver.equiv_ebuild_visible(cpv))
                            .cloned()
                            .collect();
                        if !unmasked.is_empty() {
                            matches = unmasked;
                        }
                    }
                }
            }
        }
        matches.pop()
    }

    /// The installed packages of a pass that ends on a slot conflict: those
    /// of the main graph, and, when `_complete_graph` runs in complete mode
    /// (`altlist()` -> `_resolve_conflicts` -> `_complete_graph` runs before
    /// `_resolve`'s `have_slot_conflict` check, depgraph.py:5695-5705,
    /// 9482), the ones it adds.
    fn conflict_graph_installed(&self) -> Vec<String> {
        let GraphInstalled { mut main, complete } = self.graph_installed_packages();
        if self.complete_mode() {
            main.extend(complete);
        }
        main
    }

    /// Whether `_complete_graph` runs in complete mode for this pass
    /// (depgraph.py:8621-8694): `if "recurse" not in myparams: return 1`;
    /// then complete mode is on when "complete" is already in myparams
    /// (create_depgraph_params: --complete-graph and the --rebuild-if-*
    /// options) or when a merge changes an installed package
    /// (`installed_change_for_merges`).
    ///
    /// `_resolve_conflicts` also sets "complete" for an unsolved slot
    /// conflict (depgraph.py:9474-9480), but a pass with a slot conflict
    /// ends in `PassResult::Conflict` instead of serializing here.
    fn complete_mode(&self) -> bool {
        let params = &self.resolver.params;
        if !params.recurse {
            return false;
        }
        let merges: Vec<String> = self.selected.iter().cloned().collect();
        // `vardb.match_pkgs(Atom(node.cp))` (depgraph.py:8676-8679) reads
        // the FakeVartree, which runtime_pkg_mask does not change.
        params.complete_graph
            || installed_change_for_merges(
                self.resolver.available,
                self.resolver.vardb,
                params,
                &merges,
                params.complete_if_new,
            )
    }

    /// The installed packages `_complete_graph` adds to the digraph
    /// (depgraph.py:8696-8797), with the dependency edges it records from
    /// every installed package it traverses. `main` holds the installed
    /// packages already in the graph, in insertion order.
    ///
    /// `_complete_graph` sets `myparams["deep"] = True` and
    /// `_traverse_ignored_deps`, and selects with `_select_pkg_from_graph`:
    /// the highest graph package matching the atom, else the installed one
    /// (`best` over the final package db). It first `_add_dep`s the atoms of
    /// the required set "world", whose nested sets `_expand_set_args` pops
    /// last in, first out (`for token in sorted(arg.pset.getNonAtoms())`,
    /// :3335), each `for atom in sorted(arg.pset.getAtoms(), key=str)`
    /// (:8779), so the packages they add join the digraph in
    /// `protected_atoms` order and are pushed on `_dep_stack`. Then it
    /// extends `_dep_stack` with `_ignored_deps`, the dependencies of the
    /// installed packages already in the graph (:8792-8796), and
    /// `_create_graph` pops the stack last in, first out; `_add_pkg_deps`
    /// adds a package's RDEPEND, PDEPEND, DEPEND, BDEPEND (:4268-4306), the
    /// build-time ones of a built package only when the "bdeps" param is
    /// "y" or "auto" (:4209-4262).
    fn complete_mode_walk(&self, main: &[String]) -> CompleteWalk {
        let selected_slots: BTreeSet<SlotKey> = self
            .selected
            .iter()
            .map(|cpv| package_slot_key(self.resolver.available, cpv))
            .collect();
        let installed_node = |cpv: &String| {
            !self.selected.contains(cpv)
                && self.resolver.vardb.metadata(cpv).is_some()
                && !selected_slots.contains(&package_slot_key(self.resolver.vardb, cpv))
        };
        let final_db = self.final_package_db();
        // _select_pkg_from_graph: the highest match in the digraph (the
        // merges and the installed nodes already added), else the installed
        // one.
        let best = |atom: &Atom, seen: &BTreeSet<String>| {
            self.select_pkg_from_graph(&final_db, atom, |cpv| {
                self.selected.contains(cpv) || seen.contains(cpv)
            })
        };
        let mut walk = CompleteWalk {
            seen: main.iter().cloned().collect(),
            ..CompleteWalk::default()
        };
        let mut stack: Vec<String> = Vec::new();
        // The graph instance a selected child is: the merge, else the
        // installed node.
        let instance = |cpv: &String| PackageInstance {
            cpv: cpv.clone(),
            installed: !self.selected.contains(cpv),
        };
        for (set, text) in &self.resolver.params.protected_atoms {
            let Ok(atom) = Atom::parse_with_options(text, DEPENDENCY_ATOM_OPTIONS) else {
                continue;
            };
            let Some(cpv) = best(&atom, &walk.seen) else {
                continue;
            };
            if !self.selected.contains(&cpv) && !installed_node(&cpv) {
                continue;
            }
            // Dependency(atom=atom, parent=arg) for the set's SetArg
            // (depgraph.py:8778-8786).
            walk.parent_atoms.push((
                instance(&cpv),
                crate::slot_conflict::ParentAtom {
                    parent: ConflictParent::Argument(ArgumentParent::Set(set.clone())),
                    atom: atom.clone(),
                    unevaluated: atom,
                },
            ));
            if installed_node(&cpv) && walk.seen.insert(cpv.clone()) {
                walk.nodes.push(cpv.clone());
                stack.push(cpv);
            }
        }
        stack.extend(main.iter().cloned());
        // The installed packages the `_unsatisfied_deps` pass added
        // (`_add_pkg`, then `_create_graph` walks their dependencies).
        for cpv in &self.complete_added {
            if walk.seen.insert(cpv.clone()) {
                walk.nodes.push(cpv.clone());
                stack.push(cpv.clone());
            }
        }
        self.continue_complete_walk(&mut walk, stack);
        walk
    }

    /// `_create_graph(allow_unsatisfied=True)` over `stack` in complete
    /// mode, continuing `walk`: pops last in, first out and walks each
    /// installed package's dependencies (see [`Self::complete_mode_walk`]).
    fn continue_complete_walk(&self, walk: &mut CompleteWalk, mut stack: Vec<String>) {
        // The graph instance a selected child is: the merge, else the
        // installed node.
        let instance = |cpv: &String| PackageInstance {
            cpv: cpv.clone(),
            installed: !self.selected.contains(cpv),
        };
        let selected_slots: BTreeSet<SlotKey> = self
            .selected
            .iter()
            .map(|cpv| package_slot_key(self.resolver.available, cpv))
            .collect();
        // Whether `cpv` is an installed package no merge replaces, per cpv.
        let installed_nodes: RefCell<HashMap<String, bool>> = RefCell::default();
        let installed_node = |cpv: &String| {
            if let Some(node) = installed_nodes.borrow().get(cpv) {
                return *node;
            }
            let node = !self.selected.contains(cpv)
                && self.resolver.vardb.metadata(cpv).is_some()
                && !selected_slots.contains(&package_slot_key(self.resolver.vardb, cpv));
            installed_nodes.borrow_mut().insert(cpv.clone(), node);
            node
        };
        let final_db = self.final_package_db();
        let best = |atom: &Atom, seen: &BTreeSet<String>| {
            self.select_pkg_from_graph(&final_db, atom, |cpv| {
                self.selected.contains(cpv) || seen.contains(cpv)
            })
        };
        let mut seen = std::mem::take(&mut walk.seen);
        while let Some(cpv) = stack.pop() {
            let Some(deps) = self.resolver.installed_walk_deps(&cpv) else {
                continue;
            };
            for (kind, reduced) in &deps.deps {
                let mut tokens = Vec::new();
                select_depclean_choice_atoms(reduced, &mut tokens, &|token, in_graph| match deps
                    .atom(token)
                    .as_deref()
                {
                    Some(WalkAtom {
                        evaluated: atom, ..
                    }) if atom.blocker.is_none() => best(atom, &seen).is_some_and(|child| {
                        !in_graph || self.selected.contains(&child) || seen.contains(&child)
                    }),
                    _ => true,
                });
                for token in tokens {
                    let Some(parsed) = deps.atom(&token) else {
                        continue;
                    };
                    let WalkAtom {
                        evaluated: atom,
                        written: unevaluated,
                        satisfied,
                    } = &*parsed;
                    if atom.blocker.is_some() {
                        continue;
                    }
                    let Some(child) = best(atom, &seen) else {
                        // graph_db is `PackageTrackerDbapiWrapper` over the
                        // package tracker, whose `match` also yields the
                        // installed packages `_add_pkg` put in the graph
                        // (`_cp_pkg_map`), replaced in their slot or not.
                        let mut in_graph: Vec<String> = self
                            .resolver
                            .vardb
                            .match_atom(atom)
                            .into_iter()
                            .filter(|cpv| {
                                self.trace.tracker.contains(&PackageInstance {
                                    cpv: cpv.clone(),
                                    installed: true,
                                })
                            })
                            .collect();
                        in_graph.sort_by(|left, right| crate::version::cpv_cmp(left, right));
                        let in_graph = in_graph.pop();
                        if let Some(child) = &in_graph {
                            // `_select_pkg_from_graph` returns it, and
                            // `_add_pkg` records the pair in `_parent_atoms`
                            // and `_add_parent_atom`s the digraph edge to that
                            // node, whose own dependencies `_create_graph`
                            // walks when it first joins the graph.
                            walk.parent_atoms.push((
                                PackageInstance {
                                    cpv: child.clone(),
                                    installed: true,
                                },
                                crate::slot_conflict::ParentAtom {
                                    parent: ConflictParent::Package(PackageInstance {
                                        cpv: cpv.clone(),
                                        installed: true,
                                    }),
                                    atom: atom.clone(),
                                    unevaluated: unevaluated.clone(),
                                },
                            ));
                            walk.edges.push((
                                cpv.clone(),
                                PackageInstance::installed(child.clone()),
                                *kind,
                                true,
                            ));
                            if seen.insert(child.clone()) {
                                walk.nodes.push(child.clone());
                                stack.push(child.clone());
                            }
                        }
                        let in_graph = in_graph.is_some();
                        // `_add_dep`: `if dep.collapsed_priority.optional or
                        // dep.collapsed_priority.ignored: return 1` ("This is
                        // an unnecessary build-time dep", depgraph.py:
                        // 3410-3413) before `allow_unsatisfied` appends it:
                        // the build-time deps of a built (installed) package
                        // are optional (:4209-4219).
                        if !in_graph
                            && !matches!(kind, DependencyKind::Depend | DependencyKind::Bdepend)
                        {
                            walk.unsatisfied.push((cpv.clone(), atom.clone(), token));
                        }
                        continue;
                    };
                    // An installed package `_add_pkg` put in the package
                    // tracker next to a merge of its slot (a slot conflict)
                    // is a graph node too.
                    let node = installed_node(&child)
                        || (!self.selected.contains(&child)
                            && self.trace.tracker.contains(&PackageInstance {
                                cpv: child.clone(),
                                installed: true,
                            }));
                    if !self.selected.contains(&child) && !node {
                        continue;
                    }
                    walk.parent_atoms.push((
                        instance(&child),
                        crate::slot_conflict::ParentAtom {
                            parent: ConflictParent::Package(PackageInstance {
                                cpv: cpv.clone(),
                                installed: true,
                            }),
                            atom: atom.clone(),
                            unevaluated: unevaluated.clone(),
                        },
                    ));
                    // _add_pkg_dep_string: `mypriority.satisfied` is set
                    // when the vardb has a match for the atom.
                    let satisfied = *satisfied
                        .get_or_init(|| !self.resolver.installed_matches(atom).is_empty());
                    walk.edges
                        .push((cpv.clone(), instance(&child), *kind, satisfied));
                    if node && seen.insert(child.clone()) {
                        walk.nodes.push(child.clone());
                        stack.push(child);
                    }
                }
            }
        }
        walk.seen = seen;
    }

    /// `_iter_similar_available(graph_pkg, atom)` (depgraph.py:3030-3072):
    /// the packages of `cp` matching `atom` that could be installed, highest
    /// first (`_iter_match_pkgs_any`). Installed packages are skipped
    /// (`if pkg.installed: continue`), and so are the runtime-masked ones
    /// (`if pkg in self._dynamic_config._runtime_pkg_mask: continue`) and the
    /// invisible ones (`_pkg_visibility_check`), which the available db and
    /// `matching_visible` leave out. The check has no autounmask level
    /// (`_pkg_visibility_check(pkg, autounmask_level=None)`, :3070), so on
    /// the relaxed autounmask resolver a package only a level unmasks is
    /// left out too, unless it is in the graph (`trust_graph`).
    fn similar_available(&self, cp: &str, atom: &Atom) -> Vec<String> {
        let mut matches = self.similar_candidates(cp, atom);
        matches.retain(|cpv| self.probe_visibility_check(cpv, None));
        matches
    }

    /// The packages of `cp` matching `atom` in the resolver's visible set,
    /// highest first, before `_iter_similar_available`'s
    /// `_pkg_visibility_check` (see [`Self::probe_visibility_check`]).
    fn similar_candidates(&self, cp: &str, atom: &Atom) -> Vec<String> {
        let mut matches = self.resolver.matching_visible(atom);
        matches.retain(|cpv| crate::version::split_cpv(cpv).0 == cp);
        matches.sort_by(|left, right| crate::version::cpv_cmp(right, left));
        matches
    }

    /// [`Self::similar_candidates`] as package instances, in the order
    /// `_iter_match_pkgs_any` walks the depgraph's `dbs` (depgraph.py:
    /// 7113-7123, 813-821): every ebuild, then every binary package, each
    /// highest first. An instance is `(cpv, ebuild)`: `ebuild` names the
    /// ebuild of a cpv whose binary package the available db shows. The
    /// caller runs `_iter_similar_available`'s visibility check on each, as
    /// it walks them ([`Self::probe_visibility_check`]), since a check at an
    /// autounmask level records a change for every package it reaches.
    fn similar_available_instances(&self, cp: &str, atom: &Atom) -> Vec<(String, bool)> {
        let cpvs = self.similar_candidates(cp, atom);
        let mut ebuilds = Vec::new();
        let mut binaries = Vec::new();
        for cpv in cpvs {
            if self.is_binary_node(&cpv) {
                if ebuild_metadata(self.resolver.available, &cpv)
                    .is_some_and(|ebuild| self.resolver.ebuild_copy_visible(&cpv, ebuild))
                {
                    ebuilds.push((cpv.clone(), true));
                }
                binaries.push((cpv, false));
            } else {
                ebuilds.push((cpv, false));
            }
        }
        ebuilds.extend(binaries);
        ebuilds
    }

    /// Whether the package of the graph node `cpv` that is not installed is
    /// a binary package.
    fn is_binary_node(&self, cpv: &str) -> bool {
        self.resolver
            .available
            .metadata(cpv)
            .is_some_and(PackageMetadata::is_binary)
    }

    /// `pkg.slot_atom` of the package `cpv` (installed or not).
    fn slot_atom_of(&self, package: &PackageInstance) -> Option<Atom> {
        let db = if package.installed {
            self.resolver.vardb
        } else {
            self.resolver.available
        };
        let (cp, slot) = package_slot_key(db, &package.cpv);
        Atom::parse_with_options(&format!("{cp}:{slot}"), DEPENDENCY_ATOM_OPTIONS).ok()
    }

    /// `depgraph._downgrade_probe(pkg)` (depgraph.py:2961-2973): no similar
    /// available package of the same or a higher version, but some lower one.
    fn downgrade_probe(&self, package: &PackageInstance) -> bool {
        let Some(slot_atom) = self.slot_atom_of(package) else {
            return false;
        };
        let cp = slot_atom.cp();
        let available = self.similar_available(&cp, &slot_atom);
        self.record_similar_available_walk(&slot_atom, &available, |cpv| {
            crate::version::cpv_cmp(cpv, &package.cpv).is_ge()
        });
        if available
            .iter()
            .any(|cpv| crate::version::cpv_cmp(cpv, &package.cpv).is_ge())
        {
            return false;
        }
        !available.is_empty()
    }

    /// `depgraph._upgrade_available(pkg)` (depgraph.py:2950-2959).
    fn upgrade_available(&self, package: &PackageInstance) -> bool {
        let Some(slot_atom) = self.slot_atom_of(package) else {
            return false;
        };
        let available = self.similar_available(&slot_atom.cp(), &slot_atom);
        let is_upgrade = |cpv: &str| crate::version::cpv_cmp(cpv, &package.cpv).is_gt();
        self.record_similar_available_walk(&slot_atom, &available, is_upgrade);
        available.iter().any(|cpv| is_upgrade(cpv))
    }

    /// The `aux_get`s of a loop over `_iter_similar_available(pkg, atom)`
    /// that returns at the first package `stops_at` accepts, as
    /// `_upgrade_available` and `_downgrade_probe` do (depgraph.py:2950-2973).
    /// `_iter_match_pkgs_any` walks the porttree first (depgraph.py:
    /// 7113-7123), and its `_iter_match_pkgs_atom` reads the metadata of each
    /// cpv of the reversed `cp_list` the atom's version part matches, since
    /// the slot is only known from it: every corrupt ebuild above the first
    /// accepted ebuild runs its failing depend phase, all of them when no
    /// ebuild is accepted. `available` is [`Self::similar_available`]'s list.
    fn record_similar_available_walk(
        &self,
        atom: &Atom,
        available: &[String],
        stops_at: impl Fn(&str) -> bool,
    ) {
        let yields_ebuild = |cpv: &String| {
            !self.is_binary_node(cpv)
                || ebuild_metadata(self.resolver.available, cpv)
                    .is_some_and(|ebuild| self.resolver.ebuild_copy_visible(cpv, ebuild))
        };
        let stop = available
            .iter()
            .filter(|cpv| yields_ebuild(cpv))
            .find(|cpv| stops_at(cpv));
        self.resolver
            .available
            .record_reverse_cp_list_aux_gets(atom, stop.map(String::as_str));
    }

    /// The dependency strings of `package` reduced with its USE (the
    /// installed one's with its built USE): each key of `pkg._dep_keys`
    /// that is set.
    fn reduced_dependencies(&self, package: &PackageInstance) -> Vec<Dep> {
        let (metadata, use_enabled) = if package.installed {
            let Some(metadata) = self
                .resolver
                .installed_dependency_metadata_shared(&package.cpv)
            else {
                return Vec::new();
            };
            let use_enabled: BTreeSet<String> = metadata.use_enabled.iter().cloned().collect();
            (metadata, Rc::new(use_enabled))
        } else {
            return self.available_dependencies(&package.cpv, false);
        };
        reduce_dependency_keys(&metadata, &use_enabled)
    }

    /// [`Self::reduced_dependencies`] of the available package `cpv`, or of
    /// its ebuild when `ebuild` holds.
    fn available_dependencies(&self, cpv: &str, ebuild: bool) -> Vec<Dep> {
        let metadata = if ebuild {
            ebuild_metadata(self.resolver.available, cpv)
        } else {
            self.resolver.available.metadata(cpv)
        };
        let Some(metadata) = metadata else {
            return Vec::new();
        };
        let use_enabled = self.resolver.effective_use_for(cpv, metadata);
        reduce_dependency_keys(metadata, &use_enabled)
    }

    /// `depgraph._flatten_atoms(pkg, use)` (depgraph.py:2987-3028): every
    /// atom of the ebuild's dependencies, `||` groups flattened, as
    /// `(atom with its USE conditionals bound, atom as written)`, of the
    /// ebuild of `cpv` when `ebuild` holds (where a binary package of `cpv`
    /// is the one the available db shows).
    fn flatten_atoms_of(&self, cpv: &str, ebuild: bool) -> Vec<(Atom, Atom)> {
        let metadata = if ebuild {
            ebuild_metadata(self.resolver.available, cpv)
        } else {
            self.resolver.available.metadata(cpv)
        };
        let use_enabled = metadata
            .map(|metadata| self.resolver.effective_use_for(cpv, metadata))
            .unwrap_or_default();
        let mut atoms = Vec::new();
        collect_all_atoms(&self.available_dependencies(cpv, ebuild), &mut atoms);
        atoms
            .into_iter()
            .filter_map(|unevaluated| {
                let atom = evaluate_use_conditionals(&unevaluated, &use_enabled)?;
                Some((atom, unevaluated))
            })
            .collect()
    }

    /// `depgraph._select_atoms_probe(root, pkg)` (depgraph.py:2975-2985):
    /// the atoms (as written) `_select_atoms` keeps from the package's
    /// dependencies against the graph, `||` groups resolved the way
    /// [`select_depclean_choice_atoms`] resolves them for `_complete_graph`.
    fn select_atoms_probe(&self, package: &PackageInstance) -> BTreeSet<String> {
        self.select_atoms_probe_in(&self.reduced_dependencies(package))
    }

    /// [`Self::select_atoms_probe`] over the reduced `dependencies` of a
    /// package.
    fn select_atoms_probe_in(&self, dependencies: &[Dep]) -> BTreeSet<String> {
        let final_db = self.final_package_db();
        let satisfied = |token: &str, in_graph: bool| {
            Atom::parse_with_options(token, DEPENDENCY_ATOM_OPTIONS).is_ok_and(|atom| {
                let db = if in_graph {
                    &final_db
                } else {
                    self.resolver.vardb
                };
                atom.blocker.is_some() || !db.match_atom(&atom).is_empty()
            })
        };
        let mut selected = Vec::new();
        select_depclean_choice_atoms(dependencies, &mut selected, &satisfied);
        selected
            .into_iter()
            .filter_map(|token| {
                Atom::parse_with_options(&token, DEPENDENCY_ATOM_OPTIONS)
                    .ok()
                    .map(|atom| atom.to_string())
            })
            .collect()
    }

    /// `depgraph._too_deep(pkg.depth)` (depgraph.py:7387-7403) for a package
    /// in the graph. A package only `_complete_graph` added has
    /// `_UNREACHABLE_DEPTH` (`Dependency(..., depth=self._UNREACHABLE_DEPTH)`,
    /// :8785, and `_depth_increment` keeps it), which is always too deep;
    /// otherwise `complete` (`myparams["deep"] is True`) makes no depth too
    /// deep, else the --deep limit decides.
    fn too_deep(&self, package: &PackageInstance, complete: bool) -> bool {
        let depth = if package.installed {
            self.expanded_installed.get(&package.cpv)
        } else {
            self.expanded_selected.get(&package.cpv)
        };
        match depth {
            None => true,
            Some(_) if complete => false,
            Some(depth) => !self.resolver.within_depth(*depth),
        }
    }

    /// `depgraph._slot_operator_check_reverse_dependencies(existing_pkg,
    /// candidate_pkg, replacement_parent)` (depgraph.py:2487-2589): whether
    /// the ebuild `candidate` matches the atom of every parent of `existing`
    /// that stays. `parent_atoms` is `_parent_atoms[existing_pkg]`. The
    /// blocker-conflict exemption (`parent.installed and
    /// self._in_blocker_conflict(parent)`) needs `_validate_blockers`, which
    /// has not run when `_complete_graph` probes, so it is not taken.
    fn slot_operator_check_reverse_dependencies(
        &self,
        parent_atoms: &[crate::slot_conflict::ParentAtom],
        existing: &PackageInstance,
        candidate: &str,
        replacement_parent: Option<&str>,
        walk_edges: &[(String, GraphNode, DependencyKind, bool)],
        complete: bool,
    ) -> bool {
        let built_slot_operator =
            |atom: &Atom| atom.slot_operator() == Some("=") && atom.sub_slot().is_some();
        let built_parents: BTreeSet<&ConflictParent> = parent_atoms
            .iter()
            .filter(|entry| built_slot_operator(&entry.atom))
            .map(|entry| &entry.parent)
            .collect();
        for entry in parent_atoms {
            let mut atom = entry.atom.clone();
            if let ConflictParent::Package(parent) = &entry.parent {
                if built_parents.contains(&entry.parent) && built_slot_operator(&atom) {
                    // "This discards the slot/subslot component."
                    atom.slot = Some(SlotDependency {
                        slot: None,
                        sub_slot: None,
                        operator: Some("=".to_string()),
                    });
                }
                let parent_slot = self.slot_atom_of(parent);
                if let Some(replacement) = replacement_parent {
                    let replacement_slot = self.slot_atom_of(&PackageInstance {
                        cpv: replacement.to_string(),
                        installed: false,
                    });
                    if replacement_slot == parent_slot || replacement == parent.cpv {
                        continue;
                    }
                }
                let cp = crate::version::split_cpv(&parent.cpv).0;
                if self.trace.tracker.packages_of(&cp).any(|other| {
                    other != parent
                        && (self.slot_atom_of(other) == parent_slot || other.cpv == parent.cpv)
                }) {
                    continue;
                }
                if !self.too_deep(parent, complete) {
                    // "Check for common reasons that the parent's dependency
                    // might be irrelevant." (depgraph.py:2539-2564)
                    if self.upgrade_available(parent) {
                        continue;
                    }
                    // `self._dynamic_config.digraph.has_edge(parent, existing_pkg)`:
                    // `digraph.has_edge(child, parent)` (util/digraph.py:115-122),
                    // so the edge is existing_pkg's dependency on the parent,
                    // which `_add_pkg` recorded in the parent's `_parent_atoms`.
                    if walk_edges.iter().any(|(owner, child, _, _)| {
                        existing.installed && *owner == existing.cpv && child == parent
                    }) || self
                        .trace
                        .tracker
                        .parent_atoms(parent)
                        .iter()
                        .any(|other| other.parent == ConflictParent::Package(existing.clone()))
                    {
                        continue;
                    }
                }
            }
            if !self
                .resolver
                .package_matches_with_own_use(&atom, candidate, false)
            {
                return false;
            }
        }
        true
    }

    /// `depgraph._slot_operator_update_probe(dep, new_child_slot,
    /// slot_conflict)` (depgraph.py:2591-2830), as `_complete_graph` and
    /// `_slot_operator_trigger_reinstalls` (`slot_conflict=False`) and
    /// `_slot_conflict_backtrack_abi` (`slot_conflict=True`) call it, for the
    /// `parent`'s built slot operator atom on `child`: the
    /// replacement parent and the new child of the first update found, or
    /// None. `walk` holds the `_parent_atoms` complete mode recorded.
    /// `autounmask_level` is the level `_iter_similar_available` checks the
    /// replacement parents at (None outside
    /// `_slot_operator_update_probe_slot_conflict`'s level loop); the
    /// children are always checked without one (:2692).
    fn slot_operator_update_probe(
        &self,
        parent: &PackageInstance,
        child: &PackageInstance,
        new_child_slot: bool,
        slot_conflict: bool,
        walk: &CompleteWalk,
        autounmask_level: Option<AutounmaskLevel>,
    ) -> Option<(String, String)> {
        let parent_slot = self.slot_atom_of(parent)?;
        let child_db = if child.installed {
            self.resolver.vardb
        } else {
            self.resolver.available
        };
        let child_identity = package_slot_identity(child_db, &child.cpv);
        let child_cp = crate::version::split_cpv(&child.cpv).0;
        let selective = self.resolver.selective_target();
        let parent_atoms_of = |package: &PackageInstance| -> Vec<crate::slot_conflict::ParentAtom> {
            let mut atoms = self.trace.tracker.parent_atoms(package).to_vec();
            atoms.extend(
                walk.parent_atoms
                    .iter()
                    .filter(|(child, _)| child == package)
                    .map(|(_, entry)| entry.clone()),
            );
            atoms
        };
        let parent_parent_atoms = parent_atoms_of(parent);
        let child_parent_atoms = parent_atoms_of(child);
        // `_complete_graph` has set `myparams["deep"] = True` (depgraph.py:
        // 8711-8713) when complete mode is on, or when `_resolve_conflicts`
        // turned it on for a slot conflict (:9474-9480).
        let complete = self.complete_mode()
            || (self.resolver.params.allow_backtracking
                && !self.trace.tracker.slot_conflicts().is_empty());
        let mut want_downgrade: Option<bool> = None;
        let mut want_downgrade_parent: Option<bool> = None;
        let parent_binary = !parent.installed && self.is_binary_node(&parent.cpv);
        for (replacement, ebuild_view) in
            self.similar_available_instances(&parent_slot.cp(), &parent_slot)
        {
            // `_iter_similar_available`'s `_pkg_visibility_check(pkg,
            // autounmask_level=autounmask_level)` (depgraph.py:3070), which
            // records the change of a package a level unmasks as it is
            // yielded.
            if !self.probe_visibility_check(&replacement, autounmask_level) {
                continue;
            }
            let replacement_binary = !ebuild_view && self.is_binary_node(&replacement);
            // `if replacement_parent is dep.parent: continue`.
            if !parent.installed && replacement == parent.cpv && replacement_binary == parent_binary
            {
                continue;
            }
            if crate::version::cpv_cmp(&replacement, &parent.cpv).is_lt()
                && !*want_downgrade_parent.get_or_insert_with(|| self.downgrade_probe(parent))
            {
                continue;
            }
            if !self.slot_operator_check_reverse_dependencies(
                &parent_parent_atoms,
                parent,
                &replacement,
                None,
                &walk.edges,
                complete,
            ) {
                continue;
            }
            let mut selected_atoms: Option<BTreeSet<String>> = None;
            // The child, atom pairs each atom agrees on, and the children
            // every atom agrees on.
            let mut replacement_candidates: Vec<Vec<(String, Atom)>> = Vec::new();
            let mut all_candidate_pkgs: Option<BTreeSet<String>> = None;
            for (atom, unevaluated) in self.flatten_atoms_of(&replacement, ebuild_view) {
                if atom.blocker.is_some() || atom.cp() != child_cp {
                    continue;
                }
                // "Discard USE deps".
                let atom = atom.without_use();
                // `if replacement_parent.built and portage.dep._match_slot(atom,
                // dep.child): continue` (:2682-2688): a binary replacement
                // whose atom already pulls the child's slot/sub-slot.
                if replacement_binary
                    && atom.slot().is_some_and(|slot| {
                        child_identity.0 == slot
                            && atom
                                .sub_slot()
                                .is_none_or(|sub_slot| child_identity.1 == sub_slot)
                    })
                {
                    continue;
                }
                let mut atom_not_selected: Option<bool> = None;
                let mut candidate_pkg_atoms: Vec<(String, Atom)> = Vec::new();
                // `_iter_similar_available(dep.child, atom)` (:2692) checks
                // visibility without an autounmask level.
                for pkg in self.similar_available(&child_cp, &atom) {
                    let identity = package_slot_identity(self.resolver.available, &pkg);
                    // dep.atom.package: "If slot/sub-slot is identical, then
                    // there's no point in updating."
                    if identity == child_identity {
                        continue;
                    }
                    if new_child_slot {
                        // :2701-2707: "the new slot only matters if the
                        // package version is higher"
                        if identity.0 == child_identity.0
                            || crate::version::cpv_cmp(&pkg, &child.cpv).is_lt()
                        {
                            continue;
                        }
                    } else {
                        // :2708-2720
                        if identity.0 != child_identity.0 {
                            continue;
                        }
                        if crate::version::cpv_cmp(&pkg, &child.cpv).is_lt()
                            && !*want_downgrade.get_or_insert_with(|| self.downgrade_probe(child))
                        {
                            continue;
                        }
                        if !child.installed
                            && crate::version::split_cpv(&pkg).1
                                == crate::version::split_cpv(&child.cpv).1
                        {
                            continue;
                        }
                    }
                    let insignificant = !slot_conflict
                        && selective
                        && parent.installed
                        && child.installed
                        && crate::version::cpv_cmp(&parent.cpv, &replacement).is_ge()
                        && child.cpv == pkg;
                    if !insignificant {
                        let selected = selected_atoms.get_or_insert_with(|| {
                            self.select_atoms_probe_in(
                                &self.available_dependencies(&replacement, ebuild_view),
                            )
                        });
                        let not_selected = !selected.contains(&unevaluated.to_string());
                        atom_not_selected = Some(not_selected);
                        if not_selected {
                            break;
                        }
                    }
                    if !insignificant
                        && self.slot_operator_check_reverse_dependencies(
                            &child_parent_atoms,
                            child,
                            &pkg,
                            Some(&replacement),
                            &walk.edges,
                            complete,
                        )
                    {
                        candidate_pkg_atoms.push((pkg, unevaluated.clone()));
                    }
                }
                let atom_not_selected = *atom_not_selected.get_or_insert_with(|| {
                    !selected_atoms
                        .get_or_insert_with(|| {
                            self.select_atoms_probe_in(
                                &self.available_dependencies(&replacement, ebuild_view),
                            )
                        })
                        .contains(&unevaluated.to_string())
                });
                if atom_not_selected {
                    continue;
                }
                let candidate_pkgs: BTreeSet<String> = candidate_pkg_atoms
                    .iter()
                    .map(|(pkg, _)| pkg.clone())
                    .collect();
                replacement_candidates.push(candidate_pkg_atoms);
                match &mut all_candidate_pkgs {
                    None => all_candidate_pkgs = Some(candidate_pkgs),
                    Some(all) => all.retain(|pkg| candidate_pkgs.contains(pkg)),
                }
            }
            let Some(all_candidate_pkgs) = all_candidate_pkgs.filter(|all| !all.is_empty()) else {
                // "If the atoms that connect parent and child can't agree on
                // any replacement child, we can't do anything."
                continue;
            };
            // "Now select one of the pkgs as replacement. This is as easy as
            // selecting the highest version."
            let mut selected: Option<(String, usize)> = None;
            for candidate_pkg_atoms in &replacement_candidates {
                for (index, (pkg, _)) in candidate_pkg_atoms.iter().enumerate() {
                    if !all_candidate_pkgs.contains(pkg) {
                        continue;
                    }
                    let better = match &selected {
                        None => true,
                        Some((best, best_index)) => {
                            crate::version::cpv_cmp(best, pkg).is_lt()
                                || (best == pkg && index < *best_index)
                        }
                    };
                    if better {
                        selected = Some((pkg.clone(), index));
                    }
                }
            }
            return selected.map(|(pkg, _)| (replacement, pkg));
        }
        None
    }

    /// `depgraph._pkg_visibility_check(pkg, autounmask_level)` (depgraph.py:
    /// 7590-7695) for a package `similar_available` found: one in the graph
    /// passes (`trust_graph`, :7594-7600) before the resolver's own check
    /// (Resolver::autounmask_visibility_check). Outside the relaxed
    /// autounmask resolver every package it finds is visible.
    fn probe_visibility_check(&self, cpv: &str, autounmask_level: Option<AutounmaskLevel>) -> bool {
        self.resolver.visible_without_autounmask(cpv)
            || self.selected.contains(cpv)
            || self
                .resolver
                .autounmask_visibility_check(cpv, autounmask_level)
    }

    /// `depgraph._slot_operator_update_probe_slot_conflict(dep)`
    /// (depgraph.py:2468-2483): the probe without a level, then, when
    /// `self._dynamic_config._autounmask is True`, at each
    /// `_autounmask_levels` level until one finds an update. The port's
    /// strict resolver sees no package a level could unmask, so the levels
    /// only run on the relaxed autounmask resolver, where the packages
    /// they unmask are recorded as Portage's `_pkg_visibility_check` does.
    fn slot_operator_update_probe_slot_conflict(
        &self,
        parent: &PackageInstance,
        child: &PackageInstance,
        walk: &CompleteWalk,
    ) -> Option<(String, String)> {
        if let Some(update) =
            self.slot_operator_update_probe(parent, child, false, true, walk, None)
        {
            return Some(update);
        }
        // Only the relaxed resolver (`autounmask_strict_accept_keywords`)
        // sees packages a level unmasks.
        self.resolver
            .params
            .autounmask_strict_accept_keywords
            .as_ref()?;
        self.resolver.autounmask_levels().find_map(|level| {
            self.slot_operator_update_probe(parent, child, false, true, walk, level)
        })
    }

    /// `depgraph._replace_installed_atom(inst_pkg)` (depgraph.py:3074-3102):
    /// the slot atom of the ebuild of the installed package's version, else
    /// of the first similar ebuild in its slot. Only ebuilds are available
    /// here (no binary package is `built` and not installed).
    fn replace_installed_atom(&self, installed: &PackageInstance) -> Option<String> {
        let exact =
            Atom::parse_with_options(&format!("={}", installed.cpv), DEPENDENCY_ATOM_OPTIONS)
                .ok()?;
        let cp = crate::version::split_cpv(&installed.cpv).0;
        let slot_atom = self.slot_atom_of(installed)?;
        self.similar_available(&cp, &exact)
            .into_iter()
            .chain(self.similar_available(&cp, &slot_atom))
            .next()
            .and_then(|cpv| {
                self.slot_atom_of(&PackageInstance {
                    cpv,
                    installed: false,
                })
            })
            .map(|atom| atom.to_string())
    }

    /// `depgraph._want_installed_pkg(pkg)` (depgraph.py:7308-7330) in
    /// complete mode, where `_complete_graph`'s `_set_args` added the
    /// required sets' SetArg, so their atoms count as arguments too.
    fn complete_want_installed(&self, cpv: &str) -> bool {
        let visible = |atom: &Atom| self.visible_packages(atom);
        if !self
            .resolver
            .want_installed_pkg(cpv, &self.greedy_argument_atoms, &visible)
        {
            return false;
        }
        self.resolver.selective_target()
            || !self
                .resolver
                .params
                .protected_atoms
                .iter()
                .any(|(_, text)| {
                    Atom::parse_with_options(text, DEPENDENCY_ATOM_OPTIONS).is_ok_and(|atom| {
                        atom.cp() == crate::version::split_cpv(cpv).0
                            && self
                                .resolver
                                .atom_yielded_for_package(&atom, cpv, true, &visible)
                    })
                })
    }

    /// The pass ends on the slot conflict of `slot_key`: the conflicts of
    /// the package tracker with what `_process_slot_conflicts` makes of them
    /// (`_solve_non_slot_operator_slot_conflicts`, then
    /// `_slot_conflict_backtrack_abi`), and the merge list `_resolve`
    /// serialized before it failed on the conflict.
    /// `skip_installed_constraints` drops the broken installed constraint
    /// the conflict stands for from that serialization.
    fn conflict_result(
        mut self,
        slot_key: SlotKey,
        constraints: Vec<ProviderConstraint>,
        instances: Vec<PackageInstance>,
        skip_installed_constraints: bool,
    ) -> PassResult {
        // `_process_slot_conflicts` runs `_solve_non_slot_operator_slot_conflicts`
        // first (depgraph.py:2131), then `_process_slot_conflict` adds each
        // slot's matching parent atoms (:2183-2197).
        let (solution, broken) = self.solve_non_slot_operator_slot_conflicts();
        self.trace.conflict_solution = solution;
        self.readd_slot_conflict_parent_blockers();
        self.rewalk_after_conflict_solution(&broken);
        if let Err(failure) = self.rechoose_disjunctions_after_conflict_solution(&broken) {
            return PassResult::Failed {
                failure,
                trace: self.take_trace(false),
            };
        }
        self.record_conflict_graph(true);
        self.slot_conflict_backtrack_abi(false);
        self.skip_installed_constraints = skip_installed_constraints;
        let graph_installed = self.conflict_graph_installed();
        let mut trace = self.trace.clone();
        let force_reinstall = self.force_reinstall_merges();
        let forced_rebuilds = self.abi_rebuild_info();
        // A slot conflict fails `_resolve` before its --buildpkgonly check
        // (depgraph.py:5700-5705, 5731).
        // `altlist()` serializes the graph after `_resolve_conflicts`
        // (depgraph.py:9352-9361), so a cycle there records its
        // circular_dependency feedback (:10293-10324) next to the slot
        // conflict.
        let (plan, blocked) = match self.finish() {
            Ok((plan, _)) => (plan, None),
            Err(failure) => {
                trace.circular_dependency = failure.circular_dependency;
                match failure.blocked {
                    Some(blocked) => (blocked.plan.clone(), Some(*blocked)),
                    None => (Vec::new(), None),
                }
            }
        };
        trace.conflict_serialization = Some(ConflictSerialization {
            plan,
            blocked,
            force_reinstall,
            forced_rebuilds,
        });
        PassResult::Conflict {
            slot_key,
            constraints,
            instances,
            graph_installed,
            trace,
        }
    }

    /// `_add_dep`'s `is_slot_conflict_parent` (depgraph.py:3370-3373):
    /// `package` is in `conflict.pkgs[1:]` of a slot conflict of the package
    /// tracker, whose packages `removed` (`_remove_pkg` ->
    /// `_package_tracker.discard_pkg`, :4094) no longer counts.
    fn is_slot_conflict_parent(
        &self,
        package: &PackageInstance,
        removed: &[PackageInstance],
    ) -> bool {
        self.trace.tracker.slot_conflicts().iter().any(|conflict| {
            let packages: Vec<&PackageInstance> = conflict
                .packages
                .iter()
                .filter(|other| !removed.contains(other))
                .collect();
            packages.len() > 1 && packages[1..].contains(&package)
        })
    }

    /// The end of `_solve_non_slot_operator_slot_conflicts`
    /// (depgraph.py:2073-2100): after `_remove_pkg` of the packages it did
    /// not keep, the kept ones (`broken_packages |= forced`) go back on
    /// `_dep_stack` and `_create_graph` adds their dependencies again, so a
    /// kept package that `_add_dep` refused blockers for as a slot
    /// collision node gets them once its slot holds no other package. A
    /// package the solver kept next to another one in its slot is still a
    /// slot collision node then, and a removed one lost its blockers
    /// (`_blocker_parents.discard(pkg)`, :4121).
    fn readd_slot_conflict_parent_blockers(&mut self) {
        let removed = self.trace.removed_by_conflict_solution();
        let skipped = std::mem::take(&mut self.slot_conflict_parent_blockers);
        for (atom, cpv) in skipped {
            let owner = PackageInstance::available(&cpv);
            if removed.contains(&owner) || self.is_slot_conflict_parent(&owner, &removed) {
                self.slot_conflict_parent_blockers.push((atom, cpv));
                continue;
            }
            let entry = (atom, cpv, false);
            if !self.blockers.contains(&entry) {
                self.blockers.push(entry);
            }
        }
    }

    /// `depgraph._solve_non_slot_operator_slot_conflicts`
    /// (depgraph.py:1789-2121), which `_process_slot_conflicts` runs before
    /// it looks at any conflict (:2131): the packages it keeps ("forced") in
    /// each slot conflict of the package tracker whose slot is not in
    /// `_slot_operator_replace_installed` (:1802-1806). A conflict the
    /// returned set leaves one package of is solved in the run; the others
    /// remain for `_process_slot_conflict`.
    ///
    /// `digraph.child_nodes(pkg)` is read from `_parent_atoms`: every package
    /// that has `pkg` as a parent. Python pops `unexplored` and
    /// `unexplored_tuples` from sets; here they are explored in insertion
    /// order, which only changes the result when two `or_tuple`s are both
    /// unforced and choosing one's first package (`nodes[0]`, :2029)
    /// forces the other's.
    fn solve_non_slot_operator_slot_conflicts(
        &self,
    ) -> (Vec<SolvedSlotConflict>, Vec<PackageInstance>) {
        let replace_installed: BTreeSet<String> = self
            .resolver
            .auto_replace_atoms
            .borrow()
            .iter()
            .map(ToString::to_string)
            .collect();
        // `if slot_key not in self._dynamic_config._slot_operator_replace_installed:
        // conflicts.append(conflict)`
        let conflicts: Vec<crate::slot_conflict::SlotConflict> = self
            .trace
            .tracker
            .slot_conflicts()
            .into_iter()
            .filter(|conflict| !replace_installed.contains(&conflict.slot_atom))
            .collect();
        if conflicts.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let mut children: BTreeMap<PackageInstance, Vec<PackageInstance>> = BTreeMap::new();
        for (child, entries) in self.trace.tracker.all_parent_atoms() {
            for entry in entries {
                if let ConflictParent::Package(parent) = &entry.parent {
                    let list = children.entry(parent.clone()).or_default();
                    if !list.contains(child) {
                        list.push(child.clone());
                    }
                }
            }
        }
        let child_nodes =
            |package: &PackageInstance| children.get(package).cloned().unwrap_or_default();
        let parent_atoms: BTreeMap<PackageInstance, Vec<crate::slot_conflict::ParentAtom>> =
            BTreeMap::new();
        let mut parent_atoms = parent_atoms;
        let mut parents_of = |package: &PackageInstance| {
            parent_atoms
                .entry(package.clone())
                .or_insert_with(|| self.parent_atoms_with_arguments(package))
                .clone()
        };
        // "Get a set of all conflicting packages."
        let mut conflict_pkgs: Vec<PackageInstance> = Vec::new();
        for conflict in &conflicts {
            for package in &conflict.packages {
                if !conflict_pkgs.contains(package) {
                    conflict_pkgs.push(package.clone());
                }
            }
        }
        // "Get the list of other packages which are only required by
        // conflict packages."
        let mut candidates: Vec<PackageInstance> = Vec::new();
        for package in &conflict_pkgs {
            for child in child_nodes(package) {
                if !conflict_pkgs.contains(&child) && !candidates.contains(&child) {
                    candidates.push(child);
                }
            }
        }
        let mut indirect: Vec<PackageInstance> = Vec::new();
        while let Some(package) = candidates.pop() {
            let only_conflict_parents =
                parents_of(&package)
                    .iter()
                    .all(|entry| match &entry.parent {
                        ConflictParent::Package(parent) => {
                            conflict_pkgs.contains(parent) || indirect.contains(parent)
                        }
                        ConflictParent::Argument(_) => false,
                    });
            if !only_conflict_parents {
                continue;
            }
            indirect.push(package.clone());
            for child in child_nodes(&package) {
                if conflict_pkgs.contains(&child) || indirect.contains(&child) {
                    continue;
                }
                if !candidates.contains(&child) {
                    candidates.push(child);
                }
            }
        }
        let in_conflict = |package: &PackageInstance| {
            conflict_pkgs.contains(package) || indirect.contains(package)
        };
        // The conflict graph: `(parent, child)` edges, a parent that is no
        // conflict package being `non_conflict_node` (None).
        let mut edges: Vec<(Option<PackageInstance>, ConflictGraphNode)> = Vec::new();
        let add_edge = |edges: &mut Vec<(Option<PackageInstance>, ConflictGraphNode)>,
                        parent: Option<PackageInstance>,
                        child: ConflictGraphNode| {
            if !edges.iter().any(|(p, c)| *p == parent && *c == child) {
                edges.push((parent, child));
            }
        };
        let mut non_matching_forced: Vec<PackageInstance> = Vec::new();
        for conflict in &conflicts {
            let mut all_parent_atoms: Vec<crate::slot_conflict::ParentAtom> = Vec::new();
            let mut inst_pkg = None;
            for package in &conflict.packages {
                if package.installed {
                    inst_pkg = Some(package.clone());
                }
                for entry in parents_of(package) {
                    if !all_parent_atoms
                        .iter()
                        .any(|other| other.parent == entry.parent && other.atom == entry.atom)
                    {
                        all_parent_atoms.push(entry);
                    }
                }
            }
            // `is_arg_parent = inst_pkg is not None and not
            // self._want_installed_pkg(inst_pkg)`
            let is_arg_parent = inst_pkg
                .as_ref()
                .is_some_and(|inst_pkg| !self.conflict_want_installed(&inst_pkg.cpv));
            for entry in &all_parent_atoms {
                let parent = match &entry.parent {
                    ConflictParent::Package(parent) if in_conflict(parent) => Some(parent.clone()),
                    _ => None,
                };
                let matched: Vec<PackageInstance> = conflict
                    .packages
                    .iter()
                    // `if atom.match(pkg.with_use(self._pkg_use_enabled(pkg)))
                    // and not (is_arg_parent and pkg.installed)`
                    // (depgraph.py:1931-1933).
                    .filter(|package| {
                        self.resolver.parent_atom_matches_enabled(
                            entry,
                            &package.cpv,
                            package.installed,
                        ) && !(is_arg_parent && package.installed)
                    })
                    .cloned()
                    .collect();
                match matched.len() {
                    0 => {
                        for package in &conflict.packages {
                            if !non_matching_forced.contains(package) {
                                non_matching_forced.push(package.clone());
                            }
                        }
                    }
                    1 => add_edge(
                        &mut edges,
                        parent,
                        ConflictGraphNode::Package(matched[0].clone()),
                    ),
                    _ => add_edge(&mut edges, parent, ConflictGraphNode::OrTuple(matched)),
                }
            }
        }
        for package in &indirect {
            for entry in parents_of(package) {
                let parent = match &entry.parent {
                    ConflictParent::Package(parent) if in_conflict(parent) => Some(parent.clone()),
                    _ => None,
                };
                add_edge(
                    &mut edges,
                    parent,
                    ConflictGraphNode::Package(package.clone()),
                );
            }
        }
        let graph_children = |node: &Option<PackageInstance>| -> Vec<ConflictGraphNode> {
            edges
                .iter()
                .filter(|(parent, _)| parent == node)
                .map(|(_, child)| child.clone())
                .collect()
        };
        // "Now select required packages. Collect them in the 'forced' set."
        let mut forced: Vec<PackageInstance> = non_matching_forced;
        let mut unexplored: Vec<Option<PackageInstance>> = vec![None];
        let mut unexplored_tuples: Vec<Vec<PackageInstance>> = Vec::new();
        let mut explored: Vec<ConflictGraphNode> = Vec::new();
        while !unexplored.is_empty() {
            while let Some(node) = (!unexplored.is_empty()).then(|| unexplored.remove(0)) {
                for child in graph_children(&node) {
                    if explored.contains(&child) {
                        continue;
                    }
                    explored.push(child.clone());
                    match child {
                        ConflictGraphNode::Package(package) => {
                            if !forced.contains(&package) {
                                forced.push(package.clone());
                            }
                            unexplored.push(Some(package));
                        }
                        ConflictGraphNode::OrTuple(nodes) => unexplored_tuples.push(nodes),
                    }
                }
            }
            while !unexplored_tuples.is_empty() {
                let nodes = unexplored_tuples.remove(0);
                if nodes.iter().any(|node| forced.contains(node)) {
                    continue;
                }
                // "For now choose the package that was pulled first"
                forced.push(nodes[0].clone());
                unexplored.push(Some(nodes[0].clone()));
                break;
            }
        }
        // "Add dependendencies of forced packages."
        let mut stack = forced.clone();
        let mut traversed: Vec<PackageInstance> = Vec::new();
        while let Some(package) = stack.pop() {
            traversed.push(package.clone());
            for child in graph_children(&Some(package)) {
                if let ConflictGraphNode::Package(child) = child
                    && !traversed.contains(&child)
                {
                    if !forced.contains(&child) {
                        forced.push(child.clone());
                    }
                    stack.push(child);
                }
            }
        }
        // `non_forced = {pkg for pkg in conflict_pkgs if pkg not in
        // forced}`; the Package parents of their `_parent_atoms` outside
        // `non_forced` are broken (:2047, :2073-2080), and with `forced`
        // they are "Process[ed] the dependencies of ... again" when the
        // package tracker still holds them (:2082-2100).
        let mut broken: Vec<PackageInstance> = Vec::new();
        for package in conflict_pkgs
            .iter()
            .filter(|package| !forced.contains(package))
        {
            for entry in parents_of(package) {
                if let ConflictParent::Package(parent) = &entry.parent
                    && (forced.contains(parent) || !conflict_pkgs.contains(parent))
                    && !broken.contains(parent)
                {
                    broken.push(parent.clone());
                }
            }
        }
        for package in &forced {
            if !broken.contains(package) {
                broken.push(package.clone());
            }
        }
        let solved = conflicts
            .into_iter()
            .map(|conflict| {
                let kept = conflict
                    .packages
                    .iter()
                    .filter(|package| forced.contains(package))
                    .cloned()
                    .collect();
                SolvedSlotConflict { conflict, kept }
            })
            .collect();
        (solved, broken)
    }

    /// `_solve_non_slot_operator_slot_conflicts`' `_create_graph()` over
    /// the broken and forced packages (depgraph.py:2082-2100):
    /// `_add_pkg_deps` walks each one's dependencies again, and every
    /// dependency `_select_package` now resolves to a package of the graph
    /// adds its (parent, atom) pair to that package's `_parent_atoms`
    /// (`_add_pkg`, :3784-3793). In complete mode the selection is
    /// `_select_pkg_from_graph` (:8705-8710), so an installed parent's
    /// dependency on an installed package a later `_add_pkg` put in the
    /// tracker (after the parent's first walk dropped it as unsatisfied)
    /// records the pair now. A merge's plain dependencies were selected by
    /// `_select_pkg_highest_available`, whose `find_existing_node` pass
    /// returns the same graph node again (:8223-8260), so their pairs are
    /// already recorded; its `|| ( )` groups are chosen again
    /// ([`Self::rechoose_disjunctions_after_conflict_solution`]).
    fn rewalk_after_conflict_solution(&mut self, packages: &[PackageInstance]) {
        if !self.complete_mode() {
            return;
        }
        let installed: Vec<String> = packages
            .iter()
            .filter(|package| package.installed && self.trace.tracker.contains(package))
            .map(|package| package.cpv.clone())
            .rev()
            .collect();
        if installed.is_empty() {
            return;
        }
        let mut walk = CompleteWalk {
            seen: self.complete_walk_seen(),
            ..CompleteWalk::default()
        };
        self.continue_complete_walk(&mut walk, installed);
        for (package, entry) in walk.parent_atoms {
            if self.trace.tracker.contains(&package) {
                self.trace.tracker.add_parent_atom(&package, entry);
            }
        }
    }

    /// `_solve_non_slot_operator_slot_conflicts`' `_create_graph()` over the
    /// broken and forced packages (depgraph.py:2082-2100), for the `|| ( )`
    /// groups of the kept merges. `_add_pkg_deps` queues each dependency
    /// string's groups again (`_queue_disjunctive_deps`, :4872-4910), and
    /// `_pop_disjunction` hands them to `_add_pkg_dep_string`, whose
    /// `_select_atoms` is `_select_atoms_from_graph` by then
    /// (`_complete_graph`, :8704-8705, see [`Self::conflict_complete_mode`]).
    /// dep_zapdeps then chooses over the graph trees: the one chooser
    /// (`pick_branch`) reading [`ChoiceTrees::Graph`]. It can pick another
    /// choice than the first walk did: a package already in the graph rather
    /// than the one the circular_dependency feedback steered the first walk
    /// to, or not a lower version of a slot in conflict (conflict_downgrade).
    /// `_add_dep` selects with `_select_pkg_from_graph` (:8538-8559) and
    /// `_add_pkg` records the edge and the (parent, atom) pair to that
    /// package (:3784-3793). A package not in the graph yet is the installed
    /// one `_select_pkg_from_installed` returns (:8557): `_add_pkg` adds it
    /// to the package tracker (:3750-3751) and pushes it on `_dep_stack`
    /// (:3841-3842), and `_create_graph` walks its dependencies in complete
    /// mode ([`Self::continue_complete_walk`]).
    ///
    /// The plain atoms select the graph packages they selected before, whose
    /// pairs are recorded.
    fn rechoose_disjunctions_after_conflict_solution(
        &mut self,
        packages: &[PackageInstance],
    ) -> Result<(), ResolveFailure> {
        if !self.conflict_complete_mode() {
            return Ok(());
        }
        let final_db = self.final_package_db();
        // `self._select_atoms = self._select_atoms_from_graph`
        // (depgraph.py:8704-8705).
        self.choice_trees = ChoiceTrees::Graph {
            final_db: Rc::clone(&final_db),
        };
        let chosen = self.graph_tree_choices(packages);
        self.choice_trees = ChoiceTrees::Filtered;
        let mut added: Vec<String> = Vec::new();
        for (owner, dependency) in chosen? {
            let Some(child) = self.select_pkg_from_graph(&final_db, &dependency.atom, |cpv| {
                self.trace.tracker.contains(&self.graph_tree_instance(cpv))
            }) else {
                continue;
            };
            let node = self.graph_tree_instance(&child);
            let previously_added = self.trace.tracker.contains(&node);
            let parent = ConflictParent::Package(owner.clone());
            let Some(node) = self.track_package(
                node.clone(),
                &dependency.atom,
                DepParent {
                    parent: &parent,
                    unevaluated: &dependency.unevaluated,
                    child: Some(&node),
                },
            ) else {
                continue;
            };
            if !previously_added && node.installed && self.trace.tracker.contains(&node) {
                self.complete_added.push(node.cpv.clone());
                added.push(node.cpv.clone());
            }
            self.record_dependency_edge(&owner, &dependency, node);
        }
        if added.is_empty() {
            return Ok(());
        }
        let mut walk = CompleteWalk {
            seen: self.complete_walk_seen(),
            ..CompleteWalk::default()
        };
        walk.seen.extend(added.iter().cloned());
        added.reverse();
        self.continue_complete_walk(&mut walk, added);
        let mut tracked = 0;
        self.track_complete_nodes(&walk, &mut tracked);
        // `_add_pkg` puts each edge of the walked packages in the digraph
        // (`digraph.add(pkg, dep.parent, priority=priority)`, depgraph.py:
        // 3785), which `_serialize_tasks` orders; the walk records them as
        // in `add_complete_mode_nodes`.
        for (owner, child, kind, satisfied) in std::mem::take(&mut walk.edges) {
            let owner = PackageInstance::installed(owner);
            if owner != child {
                self.add_edge(
                    owner,
                    child,
                    DependencyPriority {
                        kind,
                        satisfied,
                        slot_operator: false,
                    },
                );
            }
        }
        for (package, entry) in walk.parent_atoms {
            if self.trace.tracker.contains(&package) {
                self.trace.tracker.add_parent_atom(&package, entry);
            }
        }
        Ok(())
    }

    /// The atoms dep_zapdeps chooses over the graph trees for the `|| ( )`
    /// groups of each kept merge of `packages`, with their owner, in
    /// `_add_pkg_deps` string order.
    fn graph_tree_choices(
        &self,
        packages: &[PackageInstance],
    ) -> Result<Vec<(PackageInstance, DependencyAtom)>, ResolveFailure> {
        let mut chosen = Vec::new();
        for package in packages
            .iter()
            .filter(|package| !package.installed && self.trace.tracker.contains(package))
        {
            let Some(metadata) = self.resolver.available.metadata(&package.cpv) else {
                continue;
            };
            let argument_package = self.is_argument_package(&package.cpv, false);
            let (_, strings) =
                self.dependency_parts(&package.cpv, metadata, false, argument_package)?;
            let parent = CircularNode {
                cpv: package.cpv.clone(),
                installed: false,
            };
            // Only the graph trees' packages count (`choice_in_graph`).
            let committed = Committed {
                selected: &self.selected,
                owner: &package.cpv,
                added: BTreeSet::new(),
                onlydeps_nodes: BTreeSet::new(),
            };
            for string in &strings {
                let (groups, minimize_slots) = string_or_groups(&string.choices);
                for (index, branches) in &groups {
                    let key = (package.cpv.clone(), string.first_choice + index);
                    let viable = self.viable_branch_indices(&package.cpv, branches);
                    // `depth` only feeds `_want_update_pkg`, which is False
                    // in complete mode (see `promote_preferred`).
                    let (_, branch) = self.pick_branch(
                        &key,
                        &parent,
                        0,
                        branches,
                        &viable,
                        &committed,
                        minimize_slots,
                    );
                    chosen.extend(
                        branch
                            .into_iter()
                            .filter(|dependency| dependency.blocker.is_none())
                            .map(|dependency| (package.clone(), dependency)),
                    );
                }
            }
        }
        Ok(chosen)
    }

    /// The installed packages a complete-mode walk has reached: those of
    /// the pass's last walk, and every installed package with a recorded
    /// pair in the package tracker.
    fn complete_walk_seen(&self) -> BTreeSet<String> {
        let mut seen: BTreeSet<String> = self
            .complete_walk
            .as_ref()
            .map(|walk| walk.seen.clone())
            .unwrap_or_default();
        seen.extend(
            self.trace
                .tracker
                .all_parent_atoms()
                .map(|(package, _)| package)
                .filter(|package| package.installed && self.trace.tracker.contains(package))
                .map(|package| package.cpv.clone()),
        );
        seen
    }

    /// `_want_installed_pkg(inst_pkg)` as `_solve_non_slot_operator_slot_conflicts`
    /// asks it: after `_resolve_conflicts` turned on complete mode for the
    /// conflict (depgraph.py:9474-9480) when backtracking is allowed, so
    /// `_complete_graph`'s `_set_args` made the required sets arguments.
    fn conflict_want_installed(&self, cpv: &str) -> bool {
        if self.conflict_complete_mode() {
            return self.complete_want_installed(cpv);
        }
        self.want_installed_pkg(cpv)
    }

    /// Whether a pass with a slot conflict is in complete mode when
    /// `_process_slot_conflicts` runs: `_resolve_conflicts` sets "complete"
    /// for a slot conflict when backtracking is allowed
    /// (`_accept_blocker_conflicts()` is False then, depgraph.py:9308-9309,
    /// 9474-9480), and `_complete_graph` switches to `_select_atoms_from_graph`
    /// / `_select_pkg_from_graph` unless "recurse" is off (:8621-8622,
    /// 8693-8710).
    fn conflict_complete_mode(&self) -> bool {
        self.resolver.params.allow_backtracking && self.resolver.params.recurse
            || self.complete_mode()
    }

    /// `depgraph._want_installed_pkg(pkg)` (depgraph.py:7308-7330) for the
    /// installed package `cpv`, with this pass's `_greedy_slots` atoms and
    /// `_visible_pkgs` (see [`Resolver::want_installed_pkg`]).
    fn want_installed_pkg(&self, cpv: &str) -> bool {
        let visible = |atom: &Atom| self.visible_packages(atom);
        self.resolver
            .want_installed_pkg(cpv, &self.greedy_argument_atoms, &visible)
    }

    /// `_process_slot_conflict`'s `_slot_conflict_backtrack_abi`
    /// (depgraph.py:2149-2219, 2297-2330) for every slot conflict of the
    /// package tracker, in its order: a conflict package (one some parent
    /// atom of the slot does not match) is handled when a built parent's
    /// built slot operator atom among the conflict atoms can be updated
    /// against another package of the slot
    /// (`_slot_operator_update_probe_slot_conflict(dep)`, which retries the
    /// probe at each autounmask level), which `_slot_operator_update_backtrack`
    /// records as `slot_operator_replace_installed` atoms ("config":
    /// "slot_conflict_abi"). Only installed parents are built here.
    /// `_accept_blocker_conflicts()` is False whenever backtracking is
    /// allowed (:9308-9309).
    fn slot_conflict_backtrack_abi(&mut self, complete_added_only: bool) {
        if !self.resolver.params.allow_backtracking {
            return;
        }
        let walk = self.complete_walk.take().unwrap_or_default();
        // `_solve_non_slot_operator_slot_conflicts` has removed the packages
        // it does not keep (`self._remove_pkg(pkg)`, depgraph.py:2073-2080):
        // they leave the package tracker and the `_parent_atoms` of their
        // children (`_remove_pkg`, :4094-4107), so a conflict it solved is gone and a
        // removed parent's atoms take no part.
        let removed = self.trace.removed_by_conflict_solution();
        for conflict in self.trace.tracker.slot_conflicts() {
            if self.trace.conflict_solution.iter().any(|solved| {
                solved.conflict.slot_atom == conflict.slot_atom && solved.kept.len() == 1
            }) {
                continue;
            }
            // A pass that resolves despite a tracker conflict settled it
            // in-run (the port's stand-in for
            // `_solve_non_slot_operator_slot_conflicts`), except a conflict
            // with an installed package `_complete_graph` added.
            if complete_added_only
                && !conflict
                    .packages
                    .iter()
                    .any(|package| package.installed && self.complete_added.contains(&package.cpv))
            {
                continue;
            }
            let mut slot_parent_atoms: Vec<crate::slot_conflict::ParentAtom> = Vec::new();
            let kept_parent = |entry: &crate::slot_conflict::ParentAtom| match &entry.parent {
                ConflictParent::Package(parent) => !removed.contains(parent),
                ConflictParent::Argument(_) => true,
            };
            for package in &conflict.packages {
                for entry in self.trace.tracker.parent_atoms(package) {
                    if kept_parent(entry)
                        && !slot_parent_atoms
                            .iter()
                            .any(|other| other.parent == entry.parent && other.atom == entry.atom)
                    {
                        slot_parent_atoms.push(entry.clone());
                    }
                }
            }
            let mut conflict_atoms: Vec<(crate::slot_conflict::ParentAtom, Vec<PackageInstance>)> =
                Vec::new();
            let mut conflict_pkgs: Vec<PackageInstance> = Vec::new();
            for package in &conflict.packages {
                let own = self.trace.tracker.parent_atoms(package);
                let mut all_match = true;
                for entry in &slot_parent_atoms {
                    // `atom.match(pkg.with_use(self._pkg_use_enabled(pkg)))`
                    // (depgraph.py:2190-2197).
                    if own
                        .iter()
                        .any(|other| other.parent == entry.parent && other.atom == entry.atom)
                        || self.resolver.parent_atom_matches_enabled(
                            entry,
                            &package.cpv,
                            package.installed,
                        )
                    {
                        continue;
                    }
                    all_match = false;
                    match conflict_atoms
                        .iter_mut()
                        .find(|(other, _)| other.parent == entry.parent && other.atom == entry.atom)
                    {
                        Some((_, packages)) => packages.push(package.clone()),
                        None => conflict_atoms.push((entry.clone(), vec![package.clone()])),
                    }
                }
                if !all_match {
                    conflict_pkgs.push(package.clone());
                }
            }
            for package in conflict_pkgs {
                let mut found_update = false;
                for (entry, packages) in &conflict_atoms {
                    let ConflictParent::Package(parent) = &entry.parent else {
                        continue;
                    };
                    if !parent.installed
                        || !(entry.atom.slot_operator() == Some("=")
                            && entry.atom.sub_slot().is_some())
                    {
                        continue;
                    }
                    for other in &conflict.packages {
                        if packages.contains(other) {
                            continue;
                        }
                        if let Some((replacement, _)) =
                            self.slot_operator_update_probe_slot_conflict(parent, other, &walk)
                        {
                            self.record_slot_operator_update_backtrack(
                                parent,
                                other,
                                Some(&replacement),
                                false,
                            );
                            found_update = true;
                        }
                    }
                }
                if found_update && !self.trace.abi_handled.contains(&package) {
                    self.trace.abi_handled.push(package);
                }
            }
        }
        self.complete_walk = Some(walk);
    }

    /// `_slot_operator_update_backtrack(dep, new_child_slot, new_dep)`
    /// (depgraph.py:2415-2466) for an installed `parent` (the only built
    /// parents here): the parent's replacement atom (`new_dep.parent.slot_atom`
    /// when the probe's new parent is given, else
    /// `_replace_installed_atom(dep.parent)`) and, unless the update is to a
    /// new child slot, `_replace_installed_atom(child)` for an installed
    /// child go into `slot_operator_replace_installed`. A child that is not
    /// installed would be masked ("slot_operator_mask_built", `if not
    /// child.installed`) only when it is built; an ebuild child is not.
    fn record_slot_operator_update_backtrack(
        &mut self,
        parent: &PackageInstance,
        child: &PackageInstance,
        new_parent: Option<&str>,
        new_child_slot: bool,
    ) {
        // "mask unwanted binary packages if necessary" (:2438-2446): a binary
        // parent, and a binary child unless the update is to a new child
        // slot, get "slot_operator_mask_built". The masking of an ebuild
        // child the same lines call for is not modeled.
        let child_masked = (!new_child_slot && !child.installed && self.is_binary_node(&child.cpv))
            .then_some(child);
        let parent_masked =
            (!parent.installed && self.is_binary_node(&parent.cpv)).then_some(parent);
        for package in child_masked.into_iter().chain(parent_masked) {
            let mask = (
                package.cpv.clone(),
                resolved_package_source(self.resolver.available, &package.cpv),
            );
            if !self.trace.mask_built.contains(&mask) {
                self.trace.mask_built.push(mask);
            }
        }
        let parent_atom = if !parent.installed {
            None
        } else if let Some(new_parent) = new_parent {
            self.slot_atom_of(&PackageInstance {
                cpv: new_parent.to_string(),
                installed: false,
            })
            .map(|atom| atom.to_string())
        } else {
            self.replace_installed_atom(parent)
        };
        let child_atom = (!new_child_slot && child.installed)
            .then(|| self.replace_installed_atom(child))
            .flatten();
        for atom in parent_atom.into_iter().chain(child_atom) {
            if !self.trace.replace_atoms.contains(&atom) {
                self.trace.replace_atoms.push(atom);
            }
        }
    }

    /// `depgraph._slot_operator_trigger_reinstalls` (depgraph.py:3104-3147),
    /// which `_process_slot_conflicts` runs when backtracking is allowed:
    /// for each dependency with a built slot operator atom
    /// (`_slot_operator_deps`, the `(parent, atom)` pairs `_add_pkg`
    /// recorded in this pass's graph) whose parent is built and whose
    /// `dep.want_update` holds (`not _complete_mode and (arg_atoms or update)
    /// and not _too_deep(depth)`, :3820-3824), probe for an update to a new
    /// child slot (with `rebuild_if_new_slot`), then within the child's slot,
    /// and record each one found. Only installed parents are built here: a
    /// binary parent's "slot_operator_mask_built" is not modeled. The
    /// `:=` atoms that are not built (`_slot_change_probe`, :3118-3122) are
    /// reconsidered in the pass itself ([`Resolver::slot_change_probe`]).
    fn slot_operator_trigger_reinstalls(&mut self) {
        if !self.resolver.params.allow_backtracking {
            return;
        }
        let mut deps: Vec<(PackageInstance, PackageInstance)> = Vec::new();
        for (child, entries) in self.trace.tracker.all_parent_atoms() {
            for entry in entries {
                let ConflictParent::Package(parent) = &entry.parent else {
                    continue;
                };
                // `dep.parent.built`: installed, or a binary package.
                if !(parent.installed || self.is_binary_node(&parent.cpv))
                    || entry.atom.slot_operator() != Some("=")
                    || entry.atom.sub_slot().is_none()
                {
                    continue;
                }
                // `want_update_probe = dep.want_update or not
                // dep.parent.installed`: "If the parent is not installed,
                // check if it needs to be rebuilt against an installed
                // instance, since otherwise it could trigger downgrade of an
                // installed instance as in bug #652938" (:3129-3133).
                let want_update_probe = !parent.installed
                    || self
                        .expanded_installed
                        .get(&parent.cpv)
                        .is_some_and(|depth| {
                            self.want_update_pkg(&parent.cpv, *depth, &child.cpv, child.installed)
                        });
                if !want_update_probe {
                    continue;
                }
                if !deps.contains(&(parent.clone(), child.clone())) {
                    deps.push((parent.clone(), child.clone()));
                }
            }
        }
        // A dependency `_add_dep` met in complete mode has `want_update`
        // False, so only the main graph's dependencies are probed here.
        let walk = CompleteWalk::default();
        for (parent, child) in deps {
            if self.resolver.params.complete_if_new.slot
                && self
                    .slot_operator_update_probe(&parent, &child, true, false, &walk, None)
                    .is_some()
            {
                self.record_slot_operator_update_backtrack(&parent, &child, None, true);
            }
            if self
                .slot_operator_update_probe(&parent, &child, false, false, &walk, None)
                .is_some()
            {
                self.record_slot_operator_update_backtrack(&parent, &child, None, false);
            }
        }
    }

    /// `depgraph._compute_abi_rebuild_info` (depgraph.py:931-1144): for each
    /// atom of a `force_reinstall` argument (the
    /// `@__auto_slot_operator_replace_installed__` set, in the order the
    /// `atoms[root]` set iterates), the installed package in its slot and
    /// the package replacing it; when the installed one's selected
    /// dependencies hold built slot operator atoms, each slot operator
    /// dependency on the slot (`_slot_operator_deps`, the `:=` atoms
    /// `_add_pkg` recorded) and each child of the replacement those atoms
    /// match, whose child changed slot or sub-slot, forces a rebuild of its
    /// parent (the replacement of an installed parent). Soname
    /// dependencies (`inst_pkg.requires`) are not modeled here.
    fn abi_rebuild_info(&self) -> Vec<ForcedRebuild> {
        use crate::pyset::{PySet, str_hash};
        let atoms = self.resolver.auto_replace_atoms.borrow().clone();
        let mut ordered: PySet<usize> = PySet::new();
        for (index, atom) in atoms.iter().enumerate() {
            ordered.add(str_hash(&atom.to_string()), index);
        }
        let in_graph_replacement = |package: &PackageInstance| -> Option<PackageInstance> {
            let slot_atom = self.slot_atom_of(package)?;
            let mut in_slot: Vec<&PackageInstance> = self
                .trace
                .tracker
                .packages_of(&slot_atom.cp())
                .filter(|other| {
                    !other.installed && self.slot_atom_of(other) == Some(slot_atom.clone())
                })
                .collect();
            in_slot.sort_by(|left, right| crate::version::cpv_cmp(&left.cpv, &right.cpv));
            in_slot.first().map(|package| (*package).clone())
        };
        let built_slot_operator =
            |atom: &Atom| atom.slot_operator() == Some("=") && atom.sub_slot().is_some();
        let mut forced: Vec<(PackageInstance, PySet<PackageInstance>)> = Vec::new();
        for index in ordered.iter() {
            let slot_atom = &atoms[*index];
            let Some(inst_cpv) = self.select_pkg_from_installed(slot_atom) else {
                continue;
            };
            let inst_pkg = PackageInstance {
                cpv: inst_cpv,
                installed: true,
            };
            // `_select_pkg_from_installed`'s `in_graph`:
            // `next(_package_tracker.match(root, pkg.slot_atom,
            // installed=False))` (depgraph.py:8596-8601), the lowest version
            // of the slot among the graph's packages, an installed one in
            // the graph included (package_tracker.py:230-258); `if inst_pkg
            // is reinst_pkg or reinst_pkg is None: continue` (:968-969).
            let (cp, slot) = package_slot_key(self.resolver.vardb, &inst_pkg.cpv);
            let Some(reinst_pkg) = self.trace.tracker.lowest_in_slot(&cp, &slot).cloned() else {
                continue;
            };
            if reinst_pkg == inst_pkg {
                continue;
            }
            let built_slot_op_atoms: Vec<Atom> = self
                .select_atoms_probe(&inst_pkg)
                .iter()
                .filter_map(|text| Atom::parse_with_options(text, DEPENDENCY_ATOM_OPTIONS).ok())
                .filter(|atom| built_slot_operator(atom))
                .collect();
            if built_slot_op_atoms.is_empty() {
                continue;
            }
            // `_slot_operator_deps[(root, slot_atom)]`: the `:=`
            // dependencies whose child is in the slot.
            let mut deps: Vec<(PackageInstance, Atom, PackageInstance)> = Vec::new();
            for child in self.trace.tracker.packages_of(&slot_atom.cp()) {
                if self.slot_atom_of(child).as_ref() != Some(slot_atom) {
                    continue;
                }
                for entry in self.trace.tracker.parent_atoms(child) {
                    if let ConflictParent::Package(parent) = &entry.parent
                        && entry.atom.slot_operator() == Some("=")
                    {
                        deps.push((parent.clone(), entry.atom.clone(), child.clone()));
                    }
                }
            }
            for child in self
                .edges
                .get(&reinst_pkg)
                .into_iter()
                .flat_map(|children| children.keys())
            {
                if child.installed || !self.selected.contains(&child.cpv) {
                    continue;
                }
                let child_slot = package_slot_key(self.resolver.available, &child.cpv);
                for atom in &built_slot_op_atoms {
                    // "simply use atom.cp and atom.slot for matching"
                    if atom.cp() != child_slot.0 {
                        continue;
                    }
                    if atom.slot().is_some_and(|slot| slot != child_slot.1) {
                        continue;
                    }
                    deps.push((reinst_pkg.clone(), atom.clone(), child.clone()));
                }
            }
            for (parent, _, child) in deps {
                let (child, inst_child) = if child.installed {
                    let Some(replacement) = in_graph_replacement(&child) else {
                        continue;
                    };
                    (replacement, Some(child.cpv.clone()))
                } else {
                    let inst_child = self
                        .slot_atom_of(&child)
                        .and_then(|slot_atom| self.select_pkg_from_installed(&slot_atom));
                    (child, inst_child)
                };
                // "Make sure the child's slot/subslot has changed."
                if let Some(inst_child) = inst_child
                    && package_slot_identity(self.resolver.vardb, &inst_child)
                        == package_slot_identity(self.resolver.available, &child.cpv)
                {
                    continue;
                }
                let parent = if parent.installed {
                    let Some(replacement) = in_graph_replacement(&parent) else {
                        continue;
                    };
                    replacement
                } else {
                    parent
                };
                let hash = self.resolver.package_hash(&parent);
                match forced.iter_mut().find(|(other, _)| *other == child) {
                    Some((_, parents)) => parents.add(hash, parent),
                    None => {
                        let mut parents = PySet::new();
                        parents.add(hash, parent);
                        forced.push((child, parents));
                    }
                }
            }
        }
        forced
            .into_iter()
            .map(|(child, parents)| ForcedRebuild {
                child: child.cpv,
                parents: parents.iter().map(|parent| parent.cpv.clone()).collect(),
            })
            .collect()
    }

    /// The merges `Display` marks "r" (output.py:813-817): `for arg, atom
    /// in depgraph._iter_atoms_for_pkg(pkg): if arg.force_reinstall`.
    fn force_reinstall_merges(&self) -> BTreeSet<String> {
        if self.resolver.auto_replace_atoms.borrow().is_empty() {
            return BTreeSet::new();
        }
        self.selected
            .iter()
            .filter(|cpv| {
                self.resolver
                    .arguments_for_package(cpv, false, &self.greedy_argument_atoms, &|atom| {
                        self.visible_packages(atom)
                    })
                    .iter()
                    .any(|(_, argument)| is_force_reinstall(argument))
            })
            .cloned()
            .collect()
    }

    /// `_add_dep`'s branch for an unsatisfied built slot operator
    /// dependency (depgraph.py:3462-3470): `if
    /// self._dynamic_config._allow_backtracking: if dep.parent not in
    /// self._dynamic_config._runtime_pkg_mask and dep.atom.package and
    /// dep.atom.slot_operator_built and
    /// self._slot_operator_unsatisfied_probe(dep):
    /// self._slot_operator_unsatisfied_backtrack(dep); return 1`. The
    /// installed parent is not runtime-masked (a masked installed package is
    /// not in the selectable installed db, so its dependencies are not
    /// walked); a binary parent this run took is not either (a masked
    /// instance is not selected). `_slot_operator_unsatisfied_backtrack`
    /// (:2896-2931) schedules the replacement of an installed parent
    /// (`_replace_installed_atom(parent)`) and masks a binary one
    /// ("slot_operator_mask_built").
    fn slot_operator_unsatisfied(&mut self, parent: &PackageInstance, atom: &Atom) -> bool {
        if !self.resolver.params.allow_backtracking
            || !(atom.slot_operator() == Some("=") && atom.sub_slot().is_some())
        {
            return false;
        }
        if !self.slot_operator_unsatisfied_probe(parent, atom) {
            return false;
        }
        if !parent.installed {
            let mask = (
                parent.cpv.clone(),
                resolved_package_source(self.resolver.available, &parent.cpv),
            );
            if !self.trace.mask_built.contains(&mask) {
                self.trace.mask_built.push(mask);
            }
            return true;
        }
        if let Some(replacement) = self.replace_installed_atom(parent)
            && !self.trace.replace_atoms.contains(&replacement)
        {
            self.trace
                .unsatisfied_replace_atoms
                .push(replacement.clone());
            self.trace.replace_atoms.push(replacement);
        }
        true
    }

    /// `depgraph._slot_operator_unsatisfied_probe(dep)` (depgraph.py:
    /// 2832-2894): a similar available replacement of the parent with a
    /// `:=` atom on the same cp (`replacement_parent.validated_atoms`, every
    /// atom of its dependencies, conditionals included) for which
    /// `_select_package(atom.without_use)` finds a package.
    fn slot_operator_unsatisfied_probe(&self, parent: &PackageInstance, dep_atom: &Atom) -> bool {
        let Some(parent_slot) = self.slot_atom_of(parent) else {
            return false;
        };
        for (replacement, ebuild_view) in
            self.similar_available_instances(&parent_slot.cp(), &parent_slot)
        {
            // `_iter_similar_available(dep.parent, dep.parent.slot_atom)`
            // (:2843-2845) checks visibility without an autounmask level.
            if !self.probe_visibility_check(&replacement, None) {
                continue;
            }
            let metadata = if ebuild_view {
                ebuild_metadata(self.resolver.available, &replacement)
            } else {
                self.resolver.available.metadata(&replacement)
            };
            let Some(metadata) = metadata else {
                continue;
            };
            let options = UseReduceOptions {
                matchall: true,
                ..UseReduceOptions::default()
            };
            let mut atoms = Vec::new();
            for key in ["BDEPEND", "DEPEND", "IDEPEND", "PDEPEND", "RDEPEND"] {
                if let Some(Ok(nodes)) = metadata.raw(key).map(|value| use_reduce(value, &options))
                {
                    collect_all_atoms(&nodes, &mut atoms);
                }
            }
            for atom in atoms {
                if atom.slot_operator() != Some("=") || atom.cp() != dep_atom.cp() {
                    continue;
                }
                // "Discard USE deps".
                let atom = atom.without_use();
                if self.select_available(&atom).is_some()
                    || !self.resolver.installed.match_atom(&atom).is_empty()
                {
                    return true;
                }
            }
        }
        false
    }

    /// Adds the installed packages `walk` added since `tracked` to the
    /// package tracker, in the order the walk added them (`_add_pkg`'s
    /// `add_pkg`, depgraph.py:3750-3751).
    fn track_complete_nodes(&mut self, walk: &CompleteWalk, tracked: &mut usize) {
        for cpv in &walk.nodes[*tracked..] {
            let (_, slot) = package_slot_key(self.resolver.vardb, cpv);
            self.trace.tracker.add(
                PackageInstance {
                    cpv: cpv.clone(),
                    installed: true,
                },
                slot,
            );
        }
        *tracked = walk.nodes.len();
    }

    /// `_complete_graph`'s pass over `_unsatisfied_deps` (depgraph.py:
    /// 8799-8837): the dependencies [`Self::complete_mode_walk`] found
    /// nothing for in the graph, popped last first (`while
    /// self._dynamic_config._unsatisfied_deps: dep = ....pop()`):
    ///
    /// ```text
    /// matches = vardb.match_pkgs(dep.atom)
    /// if not matches:
    ///     self._dynamic_config._initially_unsatisfied_deps.append(dep)
    ///     continue
    /// # An scheduled installation broke a deep dependency.
    /// # Add the installed package to the graph so that it
    /// # will be appropriately reported as a slot collision
    /// # (possibly solvable via backtracking).
    /// pkg = matches[-1]  # highest match
    /// ...
    /// if not self._add_pkg(pkg, dep):
    ///     return 0
    /// if not self._create_graph(allow_unsatisfied=True):
    ///     return 0
    /// ```
    ///
    /// `vardb` is the whole installed db: runtime_pkg_mask does not apply
    /// here. `_add_pkg` puts the installed package in the package tracker
    /// next to the package replacing it, a slot conflict, and
    /// `_create_graph` walks its dependencies, whose own unsatisfied ones
    /// are appended to the list (and popped next).
    fn complete_graph_unsatisfied(&mut self) {
        if !self.complete_mode() {
            return;
        }
        let main = self.complete_walk_roots();
        // (parent, atom as written) of every dependency already appended,
        // so a walk after an `_add_pkg` appends only the new ones.
        let mut appended: BTreeSet<(String, String)> = BTreeSet::new();
        let mut pending: Vec<(String, Atom, String)> = Vec::new();
        let mut walk = self.complete_mode_walk(&main);
        // `_add_dep` -> `_add_pkg` puts every installed package the walk adds
        // in the package tracker (`self._dynamic_config._package_tracker.
        // add_pkg(pkg)`, depgraph.py:3750-3751), in the order it adds them;
        // a cp that gets its second package (in any slot) joins
        // `_multi_pkgs` then (resolver/package_tracker.py:132-137), which
        // orders the slot conflicts `_process_slot_conflicts` walks.
        let mut tracked = 0;
        self.track_complete_nodes(&walk, &mut tracked);
        let mut added: Option<String> = None;
        loop {
            if let Some(cpv) = added.take() {
                // `_create_graph(allow_unsatisfied=True)` after `_add_pkg`
                // (depgraph.py:8836): the added package's dependencies are
                // walked, and those nothing satisfies are appended.
                walk.seen.insert(cpv.clone());
                self.continue_complete_walk(&mut walk, vec![cpv]);
                self.track_complete_nodes(&walk, &mut tracked);
            }
            for (parent, atom, unevaluated) in std::mem::take(&mut walk.unsatisfied) {
                if appended.insert((parent.clone(), unevaluated.clone())) {
                    pending.push((parent, atom, unevaluated));
                }
            }
            let Some((parent, atom, unevaluated)) = pending.pop() else {
                break;
            };
            let mut matches = self.resolver.vardb.match_atom(&atom);
            matches.sort_by(|left, right| crate::version::cpv_cmp(left, right));
            let Some(pkg) = matches.pop() else {
                continue;
            };
            let package = PackageInstance {
                cpv: pkg,
                installed: true,
            };
            let parent = PackageInstance {
                cpv: parent,
                installed: true,
            };
            // `dep.atom.soname or (dep.atom.package and
            // dep.atom.slot_operator_built)`
            let slot_operator_built =
                atom.slot_operator() == Some("=") && atom.sub_slot().is_some();
            if self.resolver.params.allow_backtracking
                && slot_operator_built
                && !self.complete_want_installed(&package.cpv)
                && let Some((replacement, _new_child)) =
                    self.slot_operator_update_probe(&parent, &package, false, false, &walk, None)
            {
                // "If pkg was already scheduled for rebuild by the previous
                // calculation, then pulling in the installed instance will
                // trigger a slot conflict that may go unsolved. Therefore,
                // trigger a rebuild of the parent if appropriate."
                self.record_slot_operator_update_backtrack(
                    &parent,
                    &package,
                    Some(&replacement),
                    false,
                );
                continue;
            }
            let previously_added = self.trace.tracker.contains(&package);
            let parent = ConflictParent::Package(parent);
            // `_add_pkg(pkg, dep)`: the package tracker and `_parent_atoms`;
            // `installed_slot_conflict` reports the slot conflict it makes.
            self.track_package(
                package.clone(),
                &atom,
                DepParent {
                    parent: &parent,
                    unevaluated: &unevaluated,
                    child: Some(&package),
                },
            );
            if !previously_added && self.trace.tracker.contains(&package) {
                self.complete_added.push(package.cpv.clone());
                added = Some(package.cpv);
            }
        }
        // `_add_pkg` records each complete-mode (parent, atom) pair of a
        // package in the graph in `_parent_atoms`, which
        // `_process_slot_conflicts` reads.
        for (package, entry) in &walk.parent_atoms {
            if self.trace.tracker.contains(package) {
                self.trace.tracker.add_parent_atom(package, entry.clone());
            }
        }
        self.complete_walk = Some(walk);
    }

    /// The installed (nomerge) packages Portage's digraph keeps for merge
    /// ordering: those a selected package's dependencies ended on, and the
    /// ones their own traversed dependencies did. `_add_dep` adds the
    /// installed package that satisfies a dependency to the digraph as a
    /// nomerge node, and `_serialize_tasks` ("Prune any root nodes that are
    /// irrelevant") removes only nomerge nodes that are root nodes, so those
    /// with a parent stay and order that parent after their own
    /// dependencies. Each edge is the one `_add_pkg` recorded to the node the
    /// dependency selected (`record_dependency_edge`), so an installed
    /// package and the ebuild of the same cpv are separate nodes.
    /// `complete_mode` adds what `_complete_graph` adds in complete mode.
    fn ordering_graph_in(&self, complete_mode: bool) -> OrderingGraph {
        // An installed package a selected package replaces in its slot is
        // not kept as a nomerge node. One a selected package blocks is: a
        // dependency `_add_dep` resolved to it put it in the digraph, and
        // `_validate_blockers` leaves such a blocker unsolved
        // (depgraph.py:9259-9267).
        let selected_slots: BTreeSet<SlotKey> = self
            .selected
            .iter()
            .map(|cpv| package_slot_key(self.resolver.available, cpv))
            .collect();
        // An installed package `_add_pkg` put in the package tracker next to
        // a selected package of its slot (a slot conflict) is a node too.
        let conflict_instances: BTreeSet<String> = self
            .trace
            .tracker
            .slot_conflicts()
            .into_iter()
            .flat_map(|conflict| conflict.packages)
            .filter(|package| package.installed)
            .map(|package| package.cpv)
            .collect();
        let keeps = |cpv: &String| {
            self.resolver.installed.metadata(cpv).is_some()
                && (conflict_instances.contains(cpv)
                    || !selected_slots.contains(&package_slot_key(self.resolver.installed, cpv)))
        };
        let mut nomerge: BTreeSet<String> = BTreeSet::new();
        let mut stack: Vec<&GraphNode> = Vec::new();
        let selected_nodes: Vec<GraphNode> = self
            .selected
            .iter()
            .map(|cpv| PackageInstance::available(cpv.clone()))
            .collect();
        for owner in &selected_nodes {
            for (_, child) in self.children.get(owner).into_iter().flatten() {
                if child.installed && keeps(&child.cpv) && nomerge.insert(child.cpv.clone()) {
                    stack.push(child);
                }
            }
        }
        while let Some(node) = stack.pop() {
            for (_, child) in self.children.get(node).into_iter().flatten() {
                if child.installed && keeps(&child.cpv) && nomerge.insert(child.cpv.clone()) {
                    stack.push(child);
                }
            }
        }
        // The installed nodes nothing merged reaches (an installed argument,
        // the installed dependencies --deep walks from it) are in the digraph
        // too; the root pruning below keeps those in a cycle.
        let main_installed = self.main_graph_installed();
        nomerge.extend(main_installed.into_iter().filter(|cpv| keeps(cpv)));
        let mut edges = self.edges.clone();
        let (complete, complete_parent_atoms) = if complete_mode {
            self.add_complete_mode_nodes(&mut nomerge, &mut edges, &keeps)
        } else {
            self.prune_installed_roots(&mut nomerge, &edges);
            (Vec::new(), Vec::new())
        };
        OrderingGraph {
            nomerge,
            edges,
            complete,
            complete_parent_atoms,
        }
    }

    /// Whether `node` is in the digraph `_serialize_tasks` orders: a
    /// selected merge, or one of the installed `nomerge` nodes.
    fn in_ordering_graph(&self, node: &GraphNode, nomerge: &BTreeSet<String>) -> bool {
        if node.installed {
            nomerge.contains(&node.cpv)
        } else {
            self.selected.contains(&node.cpv)
        }
    }

    /// Adds what `_complete_graph` adds to the digraph in complete mode (see
    /// `complete_mode_walk`) to the ordering graph: the installed packages
    /// it pulls in as nomerge nodes and the edges from every installed
    /// package it traverses. Then `_serialize_tasks` "Prune[s] "nomerge"
    /// root nodes if nothing depends on them" (depgraph.py:9535-9548):
    /// `for node in mygraph.root_nodes(): if ... node.installed ...:
    /// removed_nodes.add(node)`, repeated until no root is installed, so an
    /// installed package stays only while a merge or a remaining installed
    /// package (e.g. one in a cycle) depends on it. Returns the remaining
    /// added packages in the order they joined the digraph, and the
    /// `_parent_atoms` pairs the walk recorded (pruning a root node leaves
    /// `_parent_atoms` alone).
    fn add_complete_mode_nodes(
        &self,
        nomerge: &mut BTreeSet<String>,
        edges: &mut DependencyEdges,
        keeps: &dyn Fn(&String) -> bool,
    ) -> (
        Vec<String>,
        Vec<(PackageInstance, crate::slot_conflict::ParentAtom)>,
    ) {
        let insertion = self.digraph_insertion_order();
        let mut main: Vec<String> = nomerge.iter().cloned().collect();
        main.sort_by_key(|cpv| {
            insertion
                .get(&PackageInstance::installed(cpv.clone()))
                .copied()
                .unwrap_or(usize::MAX)
        });
        let walk = self.complete_mode_walk(&main);
        let parent_atoms = walk.parent_atoms;
        let mut added: Vec<String> = Vec::new();
        for cpv in walk.nodes {
            if keeps(&cpv) && nomerge.insert(cpv.clone()) {
                added.push(cpv);
            }
        }
        for (owner, child, kind, satisfied) in walk.edges {
            let owner = PackageInstance::installed(owner);
            if owner == child
                || !nomerge.contains(&owner.cpv)
                || !self.in_ordering_graph(&child, nomerge)
            {
                continue;
            }
            edges
                .entry(owner)
                .or_default()
                .entry(child)
                .or_default()
                .insert(DependencyPriority {
                    kind,
                    satisfied,
                    slot_operator: false,
                });
        }
        self.prune_installed_roots(nomerge, edges);
        added.retain(|cpv| nomerge.contains(cpv));
        (added, parent_atoms)
    }

    /// `_serialize_tasks`' "Prune "nomerge" root nodes if nothing depends on
    /// them" (depgraph.py:9535-9548): `for node in mygraph.root_nodes(): if
    /// ... node.installed ...: removed_nodes.add(node)`, repeated until no
    /// root is installed. An installed package stays only while a merge or a
    /// remaining installed package (e.g. one in a cycle) depends on it.
    fn prune_installed_roots(&self, nomerge: &mut BTreeSet<String>, edges: &DependencyEdges) {
        let installed_child = |owner: &GraphNode, child: &GraphNode| {
            child != owner && child.installed && nomerge.contains(&child.cpv)
        };
        let mut parents: BTreeMap<String, usize> = BTreeMap::new();
        for owner in self.ordering_nodes(nomerge) {
            for child in edges.get(&owner).into_iter().flat_map(BTreeMap::keys) {
                if installed_child(&owner, child) {
                    *parents.entry(child.cpv.clone()).or_default() += 1;
                }
            }
        }
        let mut roots: Vec<String> = nomerge
            .iter()
            .filter(|cpv| !parents.contains_key(*cpv))
            .cloned()
            .collect();
        let mut removed: BTreeSet<String> = BTreeSet::new();
        while let Some(root) = roots.pop() {
            if !removed.insert(root.clone()) {
                continue;
            }
            let owner = PackageInstance::installed(root);
            for child in edges.get(&owner).into_iter().flat_map(BTreeMap::keys) {
                if !installed_child(&owner, child) || removed.contains(&child.cpv) {
                    continue;
                }
                if let Some(count) = parents.get_mut(&child.cpv) {
                    *count -= 1;
                    if *count == 0 {
                        roots.push(child.cpv.clone());
                    }
                }
            }
        }
        nomerge.retain(|cpv| !removed.contains(cpv));
    }

    /// `_find_deep_system_runtime_deps(mygraph)` with the default "deep"
    /// scope (_emerge/_find_deep_system_runtime_deps.py:31-82): the graph's
    /// packages an @system atom matches (`findAtomForPackage`), and
    /// everything they reach through runtime or runtime_post edges.
    /// `_merge_order_bias` runs it only when implicit_system_deps is on
    /// (depgraph.py:9322-9328, see [`Self::serialization_order`]).
    fn deep_system_runtime_deps(
        &self,
        nomerge: &BTreeSet<String>,
        edges: &DependencyEdges,
    ) -> BTreeSet<GraphNode> {
        let atoms: Vec<Atom> = self
            .resolver
            .params
            .system_atoms
            .iter()
            .filter_map(|text| Atom::parse_with_options(text, DEPENDENCY_ATOM_OPTIONS).ok())
            .collect();
        let mut stack: Vec<GraphNode> = self
            .ordering_nodes(nomerge)
            .filter(|node| {
                let db = if node.installed {
                    self.resolver.installed
                } else {
                    self.resolver.available
                };
                atoms
                    .iter()
                    .any(|atom| package_matches_atom(db, &node.cpv, atom))
            })
            .collect();
        let mut deep = BTreeSet::new();
        while let Some(node) = stack.pop() {
            if !deep.insert(node.clone()) {
                continue;
            }
            for (child, priorities) in edges.get(&node).into_iter().flatten() {
                if priorities.iter().any(|priority| {
                    matches!(
                        priority.kind,
                        DependencyKind::Rdepend | DependencyKind::Pdepend
                    )
                }) && self.in_ordering_graph(child, nomerge)
                {
                    stack.push(child.clone());
                }
            }
        }
        deep
    }

    /// The nodes of the digraph `_serialize_tasks` orders: the selected
    /// merges, then the installed `nomerge` nodes.
    fn ordering_nodes<'b>(
        &'b self,
        nomerge: &'b BTreeSet<String>,
    ) -> impl Iterator<Item = GraphNode> + 'b {
        self.selected
            .iter()
            .map(|cpv| PackageInstance::available(cpv.clone()))
            .chain(
                nomerge
                    .iter()
                    .map(|cpv| PackageInstance::installed(cpv.clone())),
            )
    }

    /// The order `_serialize_tasks` lists ready packages in: before
    /// serializing it sorts `mygraph.order` (the digraph's insertion order,
    /// see `digraph_insertion_order`) stably with
    /// `cmp_sort_key(cmp_merge_preference)`, whose final rule puts the node
    /// with more `parent_nodes` first; `leaf_nodes` then yields leaves in
    /// that order. `complete` holds the nodes complete mode added.
    fn serialization_order(
        &self,
        nomerge: &BTreeSet<String>,
        edges: &DependencyEdges,
        complete: &[String],
    ) -> BTreeMap<GraphNode, usize> {
        // The packages complete mode adds join the digraph after every node
        // of the main graph, in the order `complete_mode_walk` meets them.
        let mut insertion = self.digraph_insertion_order();
        let next = insertion.values().max().map_or(0, |last| last + 1);
        for (offset, cpv) in complete.iter().enumerate() {
            insertion.insert(PackageInstance::installed(cpv.clone()), next + offset);
        }
        let mut nodes: Vec<(&GraphNode, usize)> = insertion
            .iter()
            .map(|(node, index)| (node, *index))
            .collect();
        // `if not self._dynamic_config.myparams["implicit_system_deps"]:
        // return` (depgraph.py:9322-9323): the order stays unsorted.
        if !self.resolver.params.implicit_system_deps {
            nodes.sort_by_key(|(_, index)| *index);
            return nodes
                .into_iter()
                .enumerate()
                .map(|(rank, (node, _))| (node.clone(), rank))
                .collect();
        }
        // Parents in the graph: the merges and the installed (nomerge)
        // packages that depend on a node (argument nodes are pruned as root
        // nodes before the count).
        let mut parents: BTreeMap<&GraphNode, usize> = BTreeMap::new();
        let owners: Vec<GraphNode> = self.ordering_nodes(nomerge).collect();
        for owner in &owners {
            for dependency in edges.get(owner).into_iter().flat_map(BTreeMap::keys) {
                if dependency != owner {
                    *parents.entry(dependency).or_default() += 1;
                }
            }
        }
        let deep_system = self.deep_system_runtime_deps(nomerge, edges);
        // cmp_merge_preference (depgraph.py:9330-9348): deep system runtime
        // dependencies first, then more parents first.
        nodes.sort_by_key(|(node, index)| {
            (
                !deep_system.contains(*node),
                std::cmp::Reverse(parents.get(node).copied().unwrap_or(0)),
                *index,
            )
        });
        nodes
            .into_iter()
            .enumerate()
            .map(|(rank, (node, _))| (node.clone(), rank))
            .collect()
    }

    /// Returns the uninstall operations and the unsolvable blockers (with the
    /// failure each one reports). This is the one place that decides which
    /// blockers `_validate_blockers` / `_serialize_tasks` leave unsolved, for
    /// the successful and the failing merge list alike. `order` is the merge
    /// order the uninstalls are anchored to.
    fn blocker_uninstalls(&self, order: &[String]) -> Result<BlockerUninstalls, ResolveFailure> {
        let positions: BTreeMap<&str, usize> = order
            .iter()
            .enumerate()
            .map(|(index, cpv)| (cpv.as_str(), index))
            .collect();
        let mut planned = BTreeSet::new();
        let mut tasks: Vec<UninstallTask> = Vec::new();
        let mut unsolved = Vec::new();
        // The installed packages with a refused uninstall task (see
        // `serialize_refuses`): one task per installed package, like
        // Portage's uninstall Package nodes.
        let mut refused: BTreeSet<String> = BTreeSet::new();
        let popped = self.dep_stack_pop_order();
        for (blocker, owner, owner_installed) in &self.blockers {
            // _add_pkg_deps adds a package's blockers to _blocker_parents
            // when _create_graph pops it off _dep_stack, and
            // _validate_blockers adds those of the other installed packages
            // after that; it creates the uninstall tasks in that order.
            let owner_node = PackageInstance {
                cpv: owner.clone(),
                installed: *owner_installed,
            };
            let blocker_order = (
                *owner_installed,
                popped.get(&owner_node).copied().unwrap_or(usize::MAX),
            );
            // Portage's _validate_blockers: an installed (nomerge) package
            // blocking a package selected for merge is uninstalled once the
            // blocked merges are done, unless the blocker is strong or the
            // final graph still needs it (installed_blocker_unsolved); its
            // blockers against other installed packages are ignored (the
            // damage is done).
            // The blockers of an installed package a merge replaces still
            // count: _validate_blockers reads every installed package's
            // (depgraph.py:8983-9118), and for a merge one blocks
            // (`parent.operation == "nomerge"`, :9247-9249) adds an uninstall
            // task the merge waits for (:9269-9289). The owner is not in the
            // digraph (the replacement holds its slot), so the "Make sure we
            // don't unmerge any package that have been pulled into the graph"
            // check (:9261-9267) passes. The replacement's merge removes the
            // task again (`replaced_by`).
            if *owner_installed && self.slot_replacement(owner).is_some() {
                if planned.contains(owner) {
                    continue;
                }
                let Some(task) = self.replaced_owner_task(owner) else {
                    continue;
                };
                planned.insert(owner.clone());
                // The uninstall selection refuses the task for a strong
                // blocker (forbid_overlap, :10069-10073), a package portage
                // needs or an @system package (heuristic_overlap,
                // :10075-10128). The world check (:10137-10169) is satisfied
                // by the replacement: a @selected atom names a cp,
                // optionally with a slot, which the merge in the same slot
                // matches.
                let refusal = self.overlap_refusal(owner, task.strong, std::slice::from_ref(owner));
                tasks.push(UninstallTask {
                    blocker_order,
                    owners: task.blocked,
                    refusal: refusal.map(|refusal| (owner.clone(), refusal)),
                    first_pass_item: None,
                    replaced_by: Some(task.replacement.clone()),
                    item: Some(ResolverPlanItem::Uninstall {
                        cpv: owner.clone(),
                        blocker: task.blocker.to_string(),
                        blocker_parent: owner.clone(),
                        replacement: task.replacement,
                    }),
                });
                continue;
            }
            if *owner_installed {
                let blocked = self.blocked_merges(blocker, owner, true);
                let Some(first_blocked) = blocked.first() else {
                    continue;
                };
                if planned.contains(owner) {
                    continue;
                }
                // _validate_blockers' depends_on_order pairs (parent, pkg):
                // the installed owner's one uninstall task is a child of
                // every merge any of its blockers blocks.
                let mut waiting: Vec<String> = Vec::new();
                for (other, other_owner, other_installed) in &self.blockers {
                    if *other_installed && other_owner == owner {
                        for cpv in self.blocked_merges(other, owner, true) {
                            if !waiting.contains(cpv) {
                                waiting.push(cpv.clone());
                            }
                        }
                    }
                }
                let essential = self.portage_essential(owner, std::slice::from_ref(owner));
                if essential || self.installed_blocker_unsolved(blocker, owner)? {
                    unsolved.push(self.unsolved_blocker(
                        blocker.to_string(),
                        owner,
                        first_blocked,
                        false,
                    ));
                    let strong = blocker.blocker == Some(Blocker::Strong);
                    let first_pass_item = blocked
                        .iter()
                        .max_by_key(|cpv| positions.get(cpv.as_str()).copied())
                        .map(|anchor| ResolverPlanItem::Uninstall {
                            cpv: owner.clone(),
                            blocker: blocker.to_string(),
                            blocker_parent: owner.clone(),
                            replacement: (*anchor).clone(),
                        });
                    self.push_refused_task(
                        owner,
                        (strong, std::slice::from_ref(owner)),
                        blocker_order,
                        waiting,
                        first_pass_item,
                        &mut refused,
                        &mut tasks,
                    );
                    continue;
                }
                let Some(anchor) = blocked
                    .iter()
                    .max_by_key(|cpv| positions.get(cpv.as_str()).copied())
                    .map(|cpv| (*cpv).clone())
                else {
                    continue;
                };
                planned.insert(owner.clone());
                tasks.push(UninstallTask {
                    blocker_order,
                    owners: waiting,
                    refusal: None,
                    first_pass_item: None,
                    replaced_by: None,
                    item: Some(ResolverPlanItem::Uninstall {
                        cpv: owner.clone(),
                        blocker: blocker.to_string(),
                        // The installed owner holds the blocker, so it is
                        // both the uninstalled package and the blocker's
                        // parent (`blocker_parents.parent_nodes`).
                        blocker_parent: owner.clone(),
                        replacement: anchor,
                    }),
                });
                continue;
            }
            if !self.selected.contains(owner) {
                continue;
            }
            // A blocker between two merges cannot be solved by an uninstall
            // (_validate_blockers adds it to _unsolvable_blockers). It sets
            // unresolved_blocks (depgraph.py:9250-9252), so none of the
            // blocker's depends_on_order pairs becomes an uninstall task
            // (`if not unresolved_blocks and depends_on_order`, :9269).
            if let Some(blocked) = self.blocked_merge(blocker, owner, false) {
                unsolved.push(self.unsolved_blocker(blocker.to_string(), owner, blocked, false));
                continue;
            }
            let mut bare = blocker.clone();
            bare.blocker = None;
            for installed in self.resolver.vardb.match_atom(&bare) {
                if planned.contains(&installed) {
                    continue;
                }
                let (blocked_cp, _) = crate::version::split_cpv(&installed);
                // An --onlydeps node is nomerge and never joins the package
                // tracker (depgraph.py:3675-3756), so it replaces nothing.
                let replacement = self
                    .selected
                    .iter()
                    .filter(|selected| {
                        crate::version::split_cpv(selected).0 == blocked_cp
                            && !self.onlydeps_node(selected)
                    })
                    .max_by(|left, right| crate::version::cpv_cmp(left, right))
                    .cloned();
                let Some(replacement) = replacement else {
                    // Portage's _validate_blockers: an installed package that a
                    // weak blocker matches and nothing replaces is uninstalled
                    // after every package blocking it is merged, unless the
                    // blocker is strong or a required set still needs it.
                    let essential =
                        self.portage_essential(&installed, &self.blocking_owners(&installed));
                    let last_owner = if essential {
                        None
                    } else {
                        self.uninstallable_blocked(&installed, &positions)?
                    };
                    let Some(last_owner) = last_owner else {
                        // Portage keeps such a blocker unsolved and still
                        // checks the remaining ones.
                        unsolved.push(self.unsolved_blocker(
                            blocker.to_string(),
                            owner,
                            &installed,
                            true,
                        ));
                        let strong = self.blocked_strongly(&installed);
                        let owners = self.blocking_owners(&installed);
                        self.push_refused_task(
                            &installed,
                            (strong, &owners),
                            blocker_order,
                            owners.clone(),
                            None,
                            &mut refused,
                            &mut tasks,
                        );
                        continue;
                    };
                    planned.insert(installed.clone());
                    tasks.push(UninstallTask {
                        blocker_order,
                        owners: self.blocking_owners(&installed),
                        refusal: None,
                        first_pass_item: None,
                        replaced_by: None,
                        item: Some(ResolverPlanItem::Uninstall {
                            cpv: installed,
                            blocker: blocker.to_string(),
                            blocker_parent: owner.clone(),
                            replacement: last_owner,
                        }),
                    });
                    continue;
                };
                let installed_slot = package_slot_key(self.resolver.vardb, &installed);
                // A weak blocker ignores a package in its parent's own slot
                // (`pkg.slot_atom == parent.slot_atom and not
                // blocker.atom.blocker.overlap.forbid`, depgraph.py:9196-9206).
                if blocker.blocker != Some(Blocker::Strong)
                    && installed_slot == package_slot_key(self.resolver.available, owner)
                {
                    continue;
                }
                let same_slot =
                    installed_slot == package_slot_key(self.resolver.available, &replacement);
                // A merge in another slot leaves the blocked package installed,
                // and _validate_blockers never uninstalls a package the final
                // graph still needs (a required set, or a dependency of it).
                // The same slot's merge replaces it ("except through
                // replacement"); a task for another slot's package is checked
                // by heuristic_overlap.
                // "Make sure we don't unmerge any package that have been
                // pulled into the graph" (depgraph.py:9259-9267): a slot
                // conflict keeps the installed package in the package
                // tracker, and so in the digraph, next to the merge of its
                // slot; the blocker stays unsolved and gets no task.
                if same_slot
                    && self.trace.tracker.contains(&PackageInstance {
                        cpv: installed.clone(),
                        installed: true,
                    })
                {
                    unsolved.push(self.unsolved_blocker(
                        blocker.to_string(),
                        owner,
                        &installed,
                        true,
                    ));
                    continue;
                }
                let essential =
                    self.portage_essential(&installed, &self.blocking_owners(&installed));
                if !same_slot && (essential || self.final_graph_needs(&installed)?) {
                    unsolved.push(self.unsolved_blocker(
                        blocker.to_string(),
                        owner,
                        &installed,
                        true,
                    ));
                    let strong = blocker.blocker == Some(Blocker::Strong);
                    let owners = self.blocking_owners(&installed);
                    let first_pass_item = ResolverPlanItem::Uninstall {
                        cpv: installed.clone(),
                        blocker: blocker.to_string(),
                        blocker_parent: owner.clone(),
                        replacement: replacement.clone(),
                    };
                    self.push_refused_task(
                        &installed,
                        (strong, &owners),
                        blocker_order,
                        owners.clone(),
                        Some(first_pass_item),
                        &mut refused,
                        &mut tasks,
                    );
                    continue;
                }
                planned.insert(installed.clone());
                // The owners wait for the uninstall task (depends_on_order,
                // depgraph.py:9216-9220, 9269-9289). _serialize_tasks never
                // schedules it for a strong blocker (forbid_overlap,
                // :10069-10073), a package portage needs or an @system
                // package (heuristic_overlap, :10075-10128); a merge in the
                // package's slot removes it (:10345-10377, `replaced_by`),
                // listing its blocker when it was scheduled (:10381-10388).
                let refusal = self.overlap_refusal(
                    &installed,
                    self.task_forbids_overlap(&installed),
                    &self.blocking_owners(&installed),
                );
                tasks.push(UninstallTask {
                    blocker_order,
                    owners: self.blocking_owners(&installed),
                    refusal: refusal.map(|refusal| (installed.clone(), refusal)),
                    first_pass_item: None,
                    replaced_by: same_slot.then(|| replacement.clone()),
                    item: Some(ResolverPlanItem::Uninstall {
                        cpv: installed,
                        blocker: blocker.to_string(),
                        blocker_parent: owner.clone(),
                        replacement,
                    }),
                });
            }
        }
        tasks.sort_by_key(|task| task.blocker_order);
        Ok(BlockerUninstalls { tasks, unsolved })
    }

    /// The selected packages whose blockers match `installed`, in blocker
    /// order: the parents `_validate_blockers` gives its uninstall task
    /// (`digraph.addnode(uninst_task, inst_task,
    /// priority=BlockerDepPriority.instance)` for each depends_on_order pair).
    fn blocking_owners(&self, installed: &str) -> Vec<String> {
        let mut owners: Vec<String> = Vec::new();
        for (_, owner) in self.blockers_of(installed) {
            if !owners.contains(owner) {
                owners.push(owner.clone());
            }
        }
        owners
    }

    /// `forbid_overlap` of the uninstall task of `installed`: a strong
    /// blocker among its parents in `_blocker_uninstalls`
    /// (depgraph.py:10064-10073). A blocker that also blocks a merge is
    /// unresolved and gives the task no edge (:9250-9252, 9269), so it does
    /// not count.
    fn task_forbids_overlap(&self, installed: &str) -> bool {
        self.blockers_of(installed).any(|(blocker, owner)| {
            blocker.blocker == Some(Blocker::Strong)
                && self.blocked_merge(blocker, owner, false).is_none()
        })
    }

    /// Whether a strong blocker of a selected package matches `installed`.
    fn blocked_strongly(&self, installed: &str) -> bool {
        self.blockers_of(installed)
            .any(|(blocker, _)| blocker.blocker == Some(Blocker::Strong))
    }

    /// The (blocker, owner) pairs of the selected packages whose blocker
    /// matches `installed`.
    fn blockers_of<'s>(
        &'s self,
        installed: &'s str,
    ) -> impl Iterator<Item = (&'s Atom, &'s String)> {
        self.blockers
            .iter()
            .filter(move |(blocker, owner, owner_installed)| {
                !*owner_installed
                    && self.selected.contains(owner)
                    && package_matches_atom(self.resolver.vardb, installed, blocker)
            })
            .map(|(blocker, owner, _)| (blocker, owner))
    }

    /// The merge-list tail _serialize_tasks appends for `unsolved`:
    ///
    /// ```text
    /// unsolvable_blockers = set(self._dynamic_config._unsolvable_blockers.leaf_nodes())
    /// unsolvable_blockers.update(myblocker_uninstalls.root_nodes())  # dropped tasks
    /// retlist.extend(unsolvable_blockers)
    /// ```
    ///
    /// A Blocker hashes and compares by `_hash_key = ("blocks", root, atom,
    /// eapi)` (root is `RootConfig.root`, i.e. EROOT), so the set drops
    /// duplicates of the same atom and EAPI and iterates in CPython's set
    /// order, which src/pyset.rs reproduces for PYTHONHASHSEED=0. Each
    /// Blocker carries the `_blocker_parents` and `_blocked_pkgs` edges of
    /// every entry with its key, in the order they were recorded.
    fn unsolvable_blocker_order(&self, unsolved: &[UnsolvedBlocker]) -> Vec<UnsolvableBlocker> {
        let blocks = crate::pyset::str_hash("blocks");
        let root = crate::pyset::str_hash(&self.resolver.params.eroot);
        let mut set = crate::pyset::PySet::new();
        for entry in unsolved {
            let hash = crate::pyset::tuple_hash(&[
                blocks,
                root,
                crate::pyset::str_hash(&entry.text),
                crate::pyset::str_hash(&entry.eapi),
            ]);
            set.add(hash, (entry.text.clone(), entry.eapi.clone()));
        }
        set.iter()
            .map(|(text, eapi)| {
                let mut blocker = UnsolvableBlocker {
                    atom: text.clone(),
                    parents: Vec::new(),
                    blocked: Vec::new(),
                };
                for entry in unsolved
                    .iter()
                    .filter(|entry| entry.text == *text && entry.eapi == *eapi)
                {
                    if !blocker.parents.contains(&entry.owner) {
                        blocker.parents.push(entry.owner.clone());
                    }
                    if !blocker.blocked.contains(&entry.blocked) {
                        blocker.blocked.push(entry.blocked.clone());
                    }
                }
                blocker
            })
            .collect()
    }

    /// `Blocker.eapi` of a blocker `owner` holds: the owner's EAPI (the
    /// selected package, or the installed one nothing replaces), "0" when
    /// unset.
    fn blocker_eapi(&self, owner: &str) -> String {
        let db = if self.selected.contains(owner) {
            self.resolver.available
        } else {
            self.resolver.vardb
        };
        db.metadata(owner)
            .and_then(|metadata| metadata.eapi.as_deref().map(|eapi| eapi.trim().to_string()))
            .filter(|eapi| !eapi.is_empty())
            .unwrap_or_else(|| "0".to_string())
    }

    /// The unsolved-blocker entry for `blocker`, held by `owner`, blocking
    /// `blocked` (`_unsolvable_blockers`, shown as "<blocked> (from <owner>)").
    /// `blocked_installed` says whether `blocked` is an installed package
    /// (the owner is installed when it is not selected, as in
    /// [`Self::blocker_eapi`]).
    fn unsolved_blocker(
        &self,
        blocker: String,
        owner: &str,
        blocked: &str,
        blocked_installed: bool,
    ) -> UnsolvedBlocker {
        UnsolvedBlocker {
            eapi: self.blocker_eapi(owner),
            owner: PackageInstance {
                cpv: owner.to_string(),
                installed: !self.selected.contains(owner),
            },
            blocked: PackageInstance {
                cpv: blocked.to_string(),
                installed: blocked_installed,
            },
            failure: ResolveFailure::Blocked {
                blocker: blocker.clone(),
                blocked: format!("{blocked} (from {owner})"),
            },
            text: blocker,
        }
    }

    /// Records the uninstall task of `installed` that `_serialize_tasks`
    /// refuses (see [`Self::serialize_refusal`]), once per package: a task
    /// with no item whose owners wait until it is dropped. `checks` holds
    /// whether a strong blocker matches it and the owners of the blockers
    /// behind the task (their EAPIs decide heuristic_overlap).
    /// The caller has found that the final graph keeps the package, so when
    /// the walk lets the first serialization schedule the task, the
    /// complete-mode retry refuses it (`Refusal::FinalGraph`); in complete
    /// mode there is no retry and `_validate_blockers` already left the
    /// blocker unsolved without a task. An `InGraph` package has no task.
    /// `first_pass_item` is the task's `[uninstall]` entry where the caller
    /// knows it (see [`UninstallTask::first_pass_item`]).
    fn push_refused_task(
        &self,
        installed: &str,
        checks: (bool, &[String]),
        blocker_order: (bool, usize),
        owners: Vec<String>,
        first_pass_item: Option<ResolverPlanItem>,
        refused: &mut BTreeSet<String>,
        tasks: &mut Vec<UninstallTask>,
    ) {
        let (strong, blocker_owners) = checks;
        let refusal = match self.serialize_refusal(installed, strong, blocker_owners) {
            Some(Refusal::InGraph) => return,
            Some(refusal) => refusal,
            None if self.complete_mode() => return,
            None => Refusal::FinalGraph,
        };
        if refused.insert(installed.to_string()) {
            let first_pass_item = matches!(refusal, Refusal::FinalGraph)
                .then_some(first_pass_item)
                .flatten();
            tasks.push(UninstallTask {
                blocker_order,
                owners,
                refusal: Some((installed.to_string(), refusal)),
                item: None,
                first_pass_item,
                replaced_by: None,
            });
        }
    }

    /// Why `_serialize_tasks`' uninstall selection skips the task of
    /// `installed` (depgraph.py:10042-10169), walked in source order; None
    /// when it may schedule the task. `strong` says whether a strong blocker
    /// matches the package (forbid_overlap) and `blocker_owners` are the
    /// packages holding the task's blockers (their `Blocker.eapi` decides
    /// heuristic_overlap):
    ///
    /// ```text
    /// if self._dynamic_config.digraph.contains(inst_pkg):
    ///     continue
    /// forbid_overlap = False
    /// heuristic_overlap = False
    /// for blocker in myblocker_uninstalls.parent_nodes(task):
    ///     if not eapi_has_strong_blocks(blocker.eapi):
    ///         heuristic_overlap = True
    ///     elif blocker.atom.blocker.overlap.forbid:
    ///         forbid_overlap = True
    ///         break
    /// if forbid_overlap and running_root == task.root:
    ///     continue
    /// if heuristic_overlap and running_root == task.root:
    ///     ...  # runtime_deps: the only installed portage dependency
    ///     if skip:
    ///         continue
    ///     skip = False
    ///     if self._dynamic_config.myparams["implicit_system_deps"] and any(
    ///         root_config.sets["system"].iterAtomsForPackage(task)):
    ///         skip = True
    ///     if skip:
    ///         continue
    /// if not (complete or ignore_world):
    ///     ...  # the world check, see blocked_world_atom
    /// ```
    ///
    /// `digraph.contains(inst_pkg)` is the `in_graph` test: the installed
    /// package is in the graph when a dependency selected it or an argument
    /// matches it. `ignore_world` (:9562) is never set: the port refuses
    /// --ignore-world before it resolves (`session_option_unwired`), and
    /// create_depgraph_params sets the param only from that option
    /// (create_depgraph_params.py:128-129). `complete` is the run-time
    /// complete mode (`complete_mode`).
    fn serialize_refusal(
        &self,
        installed: &str,
        strong: bool,
        blocker_owners: &[String],
    ) -> Option<Refusal> {
        let node = PackageInstance::installed(installed);
        let in_graph = self.children.iter().any(|(owner, children)| {
            *owner != node && children.iter().any(|(_, child)| *child == node)
        }) || self
            .argument_atoms
            .iter()
            .any(|atom| package_matches_atom(self.resolver.vardb, installed, atom));
        if in_graph {
            return Some(Refusal::InGraph);
        }
        if let Some(refusal) = self.overlap_refusal(installed, strong, blocker_owners) {
            return Some(refusal);
        }
        if !self.complete_mode() {
            return self.blocked_world_atom(installed).map(Refusal::World);
        }
        None
    }

    /// The forbid_overlap and heuristic_overlap part of
    /// [`Self::serialize_refusal`] (depgraph.py:10064-10128): a strong
    /// blocker, then, when a blocker's EAPI has no strong blocks, the only
    /// installed package satisfying portage's runtime deps
    /// ([`Self::portage_essential`]) and, under implicit_system_deps, an
    /// @system package. `running_root == task.root` holds: under
    /// PORTAGE_OVERRIDE_EPREFIX the running root is the target root.
    fn overlap_refusal(
        &self,
        installed: &str,
        strong: bool,
        blocker_owners: &[String],
    ) -> Option<Refusal> {
        if strong {
            return Some(Refusal::ForbidOverlap);
        }
        // `if not eapi_has_strong_blocks(blocker.eapi): heuristic_overlap =
        // True` (:10066-10068).
        let heuristic_overlap = blocker_owners
            .iter()
            .any(|owner| !eapi_has_strong_blocks(&self.blocker_eapi(owner)));
        if heuristic_overlap {
            if self.portage_essential(installed, blocker_owners) {
                return Some(Refusal::Essential);
            }
            if self.resolver.params.implicit_system_deps && self.system_refuses_uninstall(installed)
            {
                return Some(Refusal::System);
            }
        }
        None
    }

    /// The world check's atom (depgraph.py:10137-10159):
    ///
    /// ```text
    /// for atom in root_config.sets["selected"].iterAtomsForPackage(task):
    ///     satisfied = False
    ///     for pkg in self._dynamic_config._package_tracker.match(task.root, atom):
    ///         if pkg == inst_pkg:
    ///             continue
    ///         satisfied = True
    ///         break
    ///     if not satisfied:
    ///         skip = True
    ///         self._dynamic_config._blocked_world_pkgs[inst_pkg] = atom
    ///         break
    /// ```
    ///
    /// `iterAtomsForPackage` walks `_atommap[cp]`, a set of atoms, so they
    /// come in Python's set order of their strings.
    fn blocked_world_atom(&self, installed: &str) -> Option<String> {
        let cp = crate::version::split_cpv(installed).0;
        let atoms: Vec<&String> = self
            .resolver
            .params
            .selected_atoms
            .iter()
            .filter(|text| {
                Atom::parse_with_options(text, DEPENDENCY_ATOM_OPTIONS).is_ok_and(|atom| {
                    atom.cp() == cp && package_matches_atom(self.resolver.vardb, installed, &atom)
                })
            })
            .collect();
        crate::pyset::str_set_order(&atoms)
            .into_iter()
            .find(|text| {
                let Ok(atom) = Atom::parse_with_options(text, DEPENDENCY_ATOM_OPTIONS) else {
                    return false;
                };
                !self.trace.tracker.packages_of(&cp).any(|package| {
                    let db = if package.installed {
                        if package.cpv == installed {
                            return false;
                        }
                        self.resolver.vardb
                    } else {
                        self.resolver.available
                    };
                    package_matches_atom(db, &package.cpv, &atom)
                })
            })
    }

    /// `_serialize_tasks`' heuristic_overlap refusal of an uninstall task
    /// whose blockers `blocker_owners` hold (their `Blocker.eapi`):
    ///
    /// ```text
    /// for blocker in myblocker_uninstalls.parent_nodes(task):
    ///     if not eapi_has_strong_blocks(blocker.eapi):
    ///         heuristic_overlap = True
    ///     elif blocker.atom.blocker.overlap.forbid:
    ///         forbid_overlap = True
    ///         break
    /// ...
    /// if heuristic_overlap and running_root == task.root:
    ///     # Never uninstall sys-apps/portage or it's essential
    ///     # dependencies, except through replacement.
    ///     runtime_dep_atoms = list(runtime_deps.iterAtomsForPackage(task))
    ///     # Don't uninstall a runtime dep if it appears
    ///     # to be the only suitable one installed.
    ///     for atom in runtime_dep_atoms:
    ///         other_version = None
    ///         for pkg in vardb.match_pkgs(atom):
    ///             if pkg.cpv == task.cpv and pkg.counter == task.counter:
    ///                 continue
    ///             other_version = pkg
    ///             break
    ///         if other_version is None:
    ///             skip = True
    /// ```
    ///
    /// (a forbid_overlap blocker is strong, so it never reaches here: the
    /// strong paths are refused before). `runtime_deps` is
    /// `InternalPackageSet(initial_atoms=[PORTAGE_PACKAGE_ATOM])` updated with
    /// the non-blocker atoms `_select_atoms_highest_available` picks from the
    /// running portage's RDEPEND (`_running_portage`, the highest installed
    /// sys-apps/portage, with its built USE). `running_root == task.root`
    /// holds: under PORTAGE_OVERRIDE_EPREFIX the running root's EROOT is the
    /// target EROOT.
    fn portage_essential(&self, installed: &str, blocker_owners: &[String]) -> bool {
        if blocker_owners
            .iter()
            .all(|owner| eapi_has_strong_blocks(&self.blocker_eapi(owner)))
        {
            return false;
        }
        let Ok(portage_atom) = Atom::parse(PORTAGE_PACKAGE_ATOM) else {
            return false;
        };
        let mut runtime_deps = vec![portage_atom.clone()];
        if let Some(running) = self.resolver.vardb.match_atom(&portage_atom).pop() {
            if let Some(metadata) = self.resolver.installed_dependency_metadata(&running) {
                // The built USE (`_pkg_use_enabled`, depgraph.py:7707-7708).
                let use_enabled = self.resolver.params.built_use_enabled(
                    self.resolver
                        .installed
                        .metadata(&running)
                        .unwrap_or(&metadata),
                );
                let use_list: Vec<&str> = use_enabled.iter().map(String::as_str).collect();
                let options = UseReduceOptions {
                    uselist: &use_list,
                    ..UseReduceOptions::default()
                };
                // `except portage.exception.InvalidDependString`: Portage
                // writes the error and keeps the atoms it already has.
                if let Some(reduced) = metadata
                    .raw("RDEPEND")
                    .and_then(|dep_str| use_reduce(dep_str, &options).ok())
                {
                    let final_db = self.final_package_db();
                    let mut atoms = Vec::new();
                    if collect_dep_check_atoms(
                        &reduced,
                        &final_db,
                        DepCheckAtoms::Selected,
                        &mut atoms,
                    )
                    .is_ok()
                    {
                        runtime_deps.extend(atoms);
                    }
                }
            }
        }
        runtime_deps
            .iter()
            .filter(|atom| package_matches_atom(self.resolver.vardb, installed, atom))
            .any(|atom| {
                !self
                    .resolver
                    .installed
                    .match_atom(atom)
                    .iter()
                    .any(|other| other != installed)
            })
    }

    /// Whether the blocker of an installed (nomerge) owner stays unsolved, as
    /// Portage's `depgraph._validate_blockers` decides: it blocks a package
    /// selected for merge, and the owner cannot be uninstalled after that
    /// merge, either because the blocker is strong
    /// (`blocker.atom.blocker.overlap.forbid`: even the temporary overlap of
    /// the owner and the blocked merge is forbidden) or because the final
    /// graph still needs the owner. `_serialize_tasks` lists every such
    /// blocker, so both the uninstall planning and the failure merge list use
    /// this one rule.
    fn installed_blocker_unsolved(
        &self,
        blocker: &Atom,
        owner: &str,
    ) -> Result<bool, ResolveFailure> {
        if self.blocked_merges(blocker, owner, true).is_empty() {
            return Ok(false);
        }
        Ok(blocker.blocker == Some(Blocker::Strong) || self.final_graph_needs(owner)?)
    }

    /// For an installed package that blockers match and no selected package
    /// replaces, the selected owner after which it can be uninstalled: the last
    /// one in merge order. `None` when a strong blocker matches it or the final
    /// graph still needs it (mirrors `depgraph._validate_blockers`).
    fn uninstallable_blocked(
        &self,
        installed: &str,
        positions: &BTreeMap<&str, usize>,
    ) -> Result<Option<String>, ResolveFailure> {
        let mut last_owner: Option<&String> = None;
        for (blocker, owner, owner_installed) in &self.blockers {
            if *owner_installed
                || !self.selected.contains(owner)
                || !package_matches_atom(self.resolver.vardb, installed, blocker)
            {
                continue;
            }
            if blocker.blocker == Some(Blocker::Strong) {
                return Ok(None);
            }
            if last_owner
                .is_none_or(|last| positions.get(last.as_str()) < positions.get(owner.as_str()))
            {
                last_owner = Some(owner);
            }
        }
        let Some(last_owner) = last_owner.cloned() else {
            return Ok(None);
        };
        if self.final_graph_needs(installed)? {
            return Ok(None);
        }
        Ok(Some(last_owner))
    }

    /// True when _serialize_tasks keeps `installed`: @system refuses its
    /// uninstall ([`Self::system_refuses_uninstall`], checked first as
    /// _serialize_tasks does), or the final graph (the selected packages plus
    /// everything installed that the required sets reach) is satisfied
    /// through it: it is the best match of an atom on the branch each
    /// `|| ( ... )` keeps.
    fn final_graph_needs(&self, installed: &str) -> Result<bool, ResolveFailure> {
        if self.system_refuses_uninstall(installed) {
            return Ok(true);
        }
        let size = self.selected.len();
        if let Some((cached_size, needed)) = self.graph_needs.borrow().get(installed)
            && *cached_size == size
        {
            return Ok(*needed);
        }
        let needed = self.walk_final_graph_needs(installed)?;
        self.graph_needs
            .borrow_mut()
            .insert(installed.to_string(), (size, needed));
        Ok(needed)
    }

    /// _serialize_tasks: "For packages in the system set, don't take any
    /// chances. If the conflict can't be resolved by a normal replacement
    /// operation then abort." Any @system atom matching the installed
    /// package refuses its uninstall, even when another slot satisfies it.
    fn system_refuses_uninstall(&self, installed: &str) -> bool {
        self.resolver
            .params
            .system_atoms
            .iter()
            .filter_map(|text| Atom::parse_with_options(text, DEPENDENCY_ATOM_OPTIONS).ok())
            .any(|atom| package_matches_atom(self.resolver.vardb, installed, &atom))
    }

    /// Whether the final graph reaches `installed` (see
    /// [`Self::final_graph_needs`]), without the @system refusal.
    fn walk_final_graph_needs(&self, installed: &str) -> Result<bool, ResolveFailure> {
        let final_db = self.final_package_db();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut frontier: Vec<String> = Vec::new();
        for cpv in &self.selected {
            if seen.insert(cpv.clone()) {
                frontier.push(cpv.clone());
            }
        }
        let protected = self
            .resolver
            .params
            .protected_atoms
            .iter()
            .filter_map(|(_, text)| Atom::parse_with_options(text, DEPENDENCY_ATOM_OPTIONS).ok());
        // An argument atom puts the one package it selects in the graph, not
        // every installed slot it matches: the package selected for merge, or,
        // when the argument is satisfied without a merge (selective mode,
        // e.g. --noreplace or --update), the installed package that
        // depgraph._select_pkg_highest_available returns for it, which
        // _add_pkg then adds to the graph as a nomerge argument node (the
        // best installed match; installed packages are the only members of
        // the final db not selected for merge). _validate_blockers then
        // treats it as needed, so a blocker against it stays unsolved.
        // A required-set atom (@selected, @system, @profile) is a SetArg that
        // _complete_graph adds the same way: it too puts the one package it
        // selects in the graph, so an installed package in another slot that
        // the atom also matches has no parent there. _serialize_tasks
        // schedules its uninstall and, outside complete mode, lets it go when
        // another package in graph_db still satisfies the @selected atom
        // (`for pkg in graph_db.match_pkgs(atom): if pkg == inst_pkg:
        // continue; satisfied = True`), retrying with myparams["complete"]
        // (_serialize_tasks_retry), where only digraph parents keep it.
        // Complete mode selects every package with _select_pkg_from_graph:
        // the highest match already in the digraph (the merges, the
        // installed packages the main graph holds, and those this walk has
        // added), else the installed one.
        let main_installed: BTreeSet<String> = self.main_graph_installed().into_iter().collect();
        let atoms: Vec<Atom> = protected
            .chain(self.argument_atoms.iter().cloned())
            .collect();
        for atom in atoms {
            let Some(cpv) = self.select_pkg_from_graph(&final_db, &atom, |cpv| {
                seen.contains(cpv) || main_installed.contains(cpv)
            }) else {
                continue;
            };
            if cpv == installed {
                return Ok(true);
            }
            if seen.insert(cpv.clone()) {
                frontier.push(cpv);
            }
        }
        while let Some(cpv) = frontier.pop() {
            if cpv == installed {
                continue;
            }
            // _complete_graph traverses installed packages through the
            // FakeVartree, whose _apply_dynamic_deps gives them the deps of
            // their repository ebuild (dynamic deps are on unless
            // --dynamic-deps=n), so an installed package not replaced by a
            // merge contributes installed_dependency_metadata, not its vdb
            // deps.
            let dynamic;
            let metadata = if self.selected.contains(&cpv) {
                final_db.metadata(&cpv)
            } else {
                // Every other final_db entry is an installed package.
                dynamic = self.resolver.installed_dependency_metadata_shared(&cpv);
                dynamic.as_deref()
            };
            let Some(metadata) = metadata else {
                continue;
            };
            // A selected node's final_db entry carries its effective USE; an
            // installed node uses its built USE (`_pkg_use_enabled`,
            // depgraph.py:7707-7708).
            let parent_use: BTreeSet<String> = if self.selected.contains(&cpv) {
                metadata.use_enabled.iter().cloned().collect()
            } else {
                self.resolver
                    .params
                    .built_use_enabled(self.resolver.installed.metadata(&cpv).unwrap_or(metadata))
            };
            let use_list: Vec<&str> = parent_use.iter().map(String::as_str).collect();
            let options = UseReduceOptions {
                uselist: &use_list,
                ..UseReduceOptions::default()
            };
            for key in &self.resolver.params.dep_keys {
                let Some(expression) = metadata.raw(key) else {
                    continue;
                };
                if expression.trim().is_empty() {
                    continue;
                }
                let reduced = use_reduce(expression, &options)
                    .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?;
                // dep_check evaluates conditional USE deps with the parent's
                // USE (see `evaluate_use_conditionals`); blockers are
                // _validate_blockers' business, not a node's children.
                let plain_atom = |token: &str| {
                    let (atom, blocker) = parse_dep_token(token).ok()?;
                    if blocker.is_some() {
                        return None;
                    }
                    evaluate_use_conditionals(&atom, &parent_use)
                };
                // `_select_atoms_from_graph` (depgraph.py:6009-6016): each
                // `|| ( )` group keeps the choice dep_zapdeps picks over the
                // graph, the one the complete-mode walk takes too
                // (select_depclean_choice_atoms): a choice satisfied by
                // packages already in the digraph comes before one only the
                // installed packages satisfy. So an `|| ( c d )` whose `d` is
                // merged does not keep an installed `c` that a blocker hits.
                let in_digraph = |cpv: &str| seen.contains(cpv) || main_installed.contains(cpv);
                let mut tokens = Vec::new();
                select_depclean_choice_atoms(&reduced, &mut tokens, &|token, in_graph| {
                    plain_atom(token).is_none_or(|atom| {
                        self.select_pkg_from_graph(&final_db, &atom, in_digraph)
                            .is_some_and(|child| !in_graph || in_digraph(&child))
                    })
                });
                for token in tokens {
                    let Some(atom) = plain_atom(&token) else {
                        continue;
                    };
                    let Some(child) = self.select_pkg_from_graph(&final_db, &atom, |cpv| {
                        seen.contains(cpv) || main_installed.contains(cpv)
                    }) else {
                        continue;
                    };
                    if child == installed {
                        return Ok(true);
                    }
                    if seen.insert(child.clone()) {
                        frontier.push(child);
                    }
                }
            }
        }
        Ok(false)
    }

    /// The installed packages the selection does not replace plus the
    /// selected packages with their USE, built once per selection size
    /// (`selected` only grows, and nothing else it reads changes in a pass).
    fn final_package_db(&self) -> Rc<PackageDb> {
        // The tracked set only grows (a selection, or an --onlydeps node a
        // dependency now pulls in as a merge), so its size keys the cache.
        let tracked = self.tracked_merges().count();
        if let Some((size, final_db)) = &*self.final_db.borrow()
            && *size == tracked
        {
            return Rc::clone(final_db);
        }
        let final_db = Rc::new(self.build_final_package_db());
        *self.final_db.borrow_mut() = Some((tracked, Rc::clone(&final_db)));
        final_db
    }

    /// The selected packages in Portage's package tracker: every one but an
    /// --onlydeps node, which `_add_pkg` keeps out of it (`if not
    /// pkg.onlydeps:` ... `self._dynamic_config._package_tracker.add_pkg(pkg)`,
    /// depgraph.py:3675-3751).
    fn tracked_merges(&self) -> impl Iterator<Item = &String> {
        self.selected.iter().filter(|cpv| !self.onlydeps_node(cpv))
    }

    /// Portage's final db (`PackageTrackerDbapiWrapper` over the package
    /// tracker, depgraph.py:8977-8979): the installed packages no tracked
    /// merge replaces, plus the tracked merges.
    fn build_final_package_db(&self) -> PackageDb {
        let replaced_slots: BTreeSet<SlotKey> = self
            .tracked_merges()
            .map(|cpv| package_slot_key(self.resolver.available, cpv))
            .collect();
        let mut final_db = PackageDb::new();
        // Keep the installed entries' identity: they are built packages,
        // which match USE deps on their recorded USE (valid_iuse).
        for candidate in self.resolver.vardb.shared_candidates() {
            let cpv = candidate.identity.cpv.as_str();
            if !replaced_slots.contains(&package_slot_key(self.resolver.vardb, cpv)) {
                final_db.insert_shared(std::sync::Arc::clone(candidate));
            }
        }
        for cpv in self.tracked_merges() {
            let Some(metadata) = self.resolver.available.metadata(cpv) else {
                continue;
            };
            let use_enabled = self.resolver.effective_use_for(cpv, metadata);
            let mut metadata = metadata.clone();
            metadata.use_enabled = use_enabled.iter().cloned().collect();
            final_db.insert(cpv, metadata);
        }
        final_db
    }

    /// The slot of the first installed package this pass kept for an atom
    /// (`keep_installed`) that the package selected for merge in its slot
    /// no longer satisfies, when the package tracker holds both: Portage's
    /// `_add_pkg` put the installed instance in the graph next to the
    /// ebuild (`_check_slot_conflict` found the ebuild not matching the
    /// atom), a slot conflict `_resolve` fails on, where
    /// `check_installed_constraints` would report the broken atom.
    fn installed_slot_conflict(&self) -> Option<(SlotKey, Vec<PackageInstance>, Atom)> {
        let final_db = self.final_package_db();
        let conflicts = self.trace.tracker.slot_conflicts();
        for constraint in &self.installed_constraints {
            let stale_owner_replaced = constraint.stale_owner.as_ref().is_some_and(|owner| {
                let owner_slot = package_slot_key(self.resolver.installed, owner);
                self.selected.iter().any(|selected| {
                    package_slot_key(self.resolver.available, selected) == owner_slot
                })
            });
            if stale_owner_replaced || !final_db.match_atom(&constraint.atom).is_empty() {
                continue;
            }
            let mut matches = self.resolver.vardb.match_atom(&constraint.atom);
            matches.sort_by(|left, right| crate::version::cpv_cmp(left, right));
            let Some(kept) = matches.pop() else {
                continue;
            };
            let slot_key = package_slot_key(self.resolver.vardb, &kept);
            let kept = PackageInstance {
                cpv: kept,
                installed: true,
            };
            let slot_atom = format!("{}:{}", slot_key.0, slot_key.1);
            if let Some(conflict) = conflicts.iter().find(|conflict| {
                conflict.slot_atom == slot_atom && conflict.packages.contains(&kept)
            }) {
                return Some((slot_key, conflict.packages.clone(), constraint.atom.clone()));
            }
        }
        // The installed packages `_complete_graph`'s `_unsatisfied_deps`
        // pass added next to the package replacing them, with the atom that
        // pulled each in.
        for cpv in &self.complete_added {
            let kept = PackageInstance {
                cpv: cpv.clone(),
                installed: true,
            };
            let Some(conflict) = conflicts
                .iter()
                .find(|conflict| conflict.packages.contains(&kept))
            else {
                continue;
            };
            let Some(entry) = self.trace.tracker.parent_atoms(&kept).first() else {
                continue;
            };
            return Some((
                package_slot_key(self.resolver.vardb, cpv),
                conflict.packages.clone(),
                entry.atom.clone(),
            ));
        }
        None
    }

    fn check_installed_constraints(&self) -> Result<(), ResolveFailure> {
        let final_db = self.final_package_db();
        for constraint in &self.installed_constraints {
            let stale_owner_replaced = constraint.stale_owner.as_ref().is_some_and(|owner| {
                let owner_slot = package_slot_key(self.resolver.installed, owner);
                self.selected.iter().any(|selected| {
                    package_slot_key(self.resolver.available, selected) == owner_slot
                })
            });
            if !stale_owner_replaced && final_db.match_atom(&constraint.atom).is_empty() {
                return Err(ResolveFailure::Unsatisfied(atom_to_request(
                    &constraint.atom,
                )));
            }
        }
        Ok(())
    }

    fn first_broken_installed_constraint(&self) -> Option<(SlotKey, ProviderConstraint)> {
        let final_db = self.final_package_db();
        for constraint in &self.installed_constraints {
            let Some(stale_owner) = constraint.stale_owner.as_ref() else {
                continue;
            };
            let owner_slot = package_slot_key(self.resolver.installed, stale_owner);
            let stale_owner_replaced = self
                .selected
                .iter()
                .any(|selected| package_slot_key(self.resolver.available, selected) == owner_slot);
            if stale_owner_replaced || !final_db.match_atom(&constraint.atom).is_empty() {
                continue;
            }
            let Some(selected) = self
                .selected
                .iter()
                .find(|cpv| crate::version::split_cpv(cpv).0 == constraint.atom.cp())
            else {
                continue;
            };
            return Some((
                package_slot_key(self.resolver.available, selected),
                ProviderConstraint::Package {
                    atom: constraint.atom.clone(),
                    required_iuse: BTreeSet::new(),
                },
            ));
        }
        None
    }

    /// Each selected package's `REQUIRED_USE` must be satisfied by the active
    /// USE flags (restricted to the package's IUSE domain). Mirrors emerge
    /// rejecting a package whose REQUIRED_USE fails.
    fn check_required_use(&self) -> Result<(), ResolveFailure> {
        for cpv in &self.selected {
            if let Some(failure) = self.resolver.required_use_failure(cpv) {
                return Err(failure);
            }
        }
        Ok(())
    }

    /// Builds the post-merge package view and verifies dependencies of every
    /// installed package that the plan does not replace in the same cp+slot.
    fn check_complete_graph(&self) -> Result<(), ResolveFailure> {
        if !self.resolver.params.complete_graph {
            return Ok(());
        }

        let replaced_slots: BTreeSet<SlotKey> = self
            .selected
            .iter()
            .map(|cpv| package_slot_key(self.resolver.available, cpv))
            .collect();
        let retained: Vec<String> = self
            .resolver
            .installed
            .iter()
            .map(|(cpv, _)| cpv.to_string())
            .filter(|cpv| !replaced_slots.contains(&package_slot_key(self.resolver.installed, cpv)))
            .collect();

        let final_db = self.final_package_db();
        // `PackageTrackerDbapiWrapper.match` (package_tracker.py:230-258)
        // also yields the installed packages `_add_pkg` put in the graph
        // (`_cp_pkg_map`), next to the merge of their slot in a slot
        // conflict, which `final_db` (one package per cpv) leaves out.
        let mut tracked_installed = PackageDb::new();
        for candidate in self.resolver.vardb.shared_candidates() {
            if self
                .trace
                .tracker
                .contains(&PackageInstance::installed(candidate.identity.cpv.as_str()))
            {
                tracked_installed.insert_shared(std::sync::Arc::clone(candidate));
            }
        }
        let graph_dbs = [final_db.as_ref(), &tracked_installed];

        for dependent in retained {
            // _complete_graph reads installed packages through the
            // FakeVartree (_apply_dynamic_deps): their repository ebuild's
            // deps, unless --dynamic-deps=n.
            let Some(metadata) = self
                .resolver
                .installed_dependency_metadata_shared(&dependent)
            else {
                continue;
            };
            // The built USE (`_pkg_use_enabled`, depgraph.py:7707-7708).
            let use_enabled = self.resolver.params.built_use_enabled(
                self.resolver
                    .installed
                    .metadata(&dependent)
                    .unwrap_or(&metadata),
            );
            let use_list: Vec<&str> = use_enabled.iter().map(String::as_str).collect();
            let options = UseReduceOptions {
                uselist: &use_list,
                ..UseReduceOptions::default()
            };
            for key in &self.resolver.params.dep_keys {
                let Some(expression) = metadata.raw(key) else {
                    continue;
                };
                if expression.trim().is_empty() {
                    continue;
                }
                let reduced = use_reduce(expression, &options)
                    .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?;
                let satisfied_before = dependency_nodes_satisfied(
                    &reduced,
                    &[self.resolver.installed],
                    BlockerTruth::AtomAbsent,
                )?;
                if satisfied_before
                    && !dependency_nodes_satisfied(&reduced, &graph_dbs, BlockerTruth::AtomAbsent)?
                {
                    return Err(ResolveFailure::CompleteGraphBreakage {
                        dependent,
                        dependency: expression.trim().to_string(),
                    });
                }
            }

            if self.resolver.params.soname_deps
                && let Some(requires) = metadata.raw("REQUIRES")
            {
                for atom in parse_soname_deps(requires).map_err(|error| {
                    ResolveFailure::InvalidDependency(format!("{dependent} REQUIRES: {error}"))
                })? {
                    if self.resolver.params.soname_provided.contains(&atom) {
                        continue;
                    }
                    let satisfied_before = !self
                        .resolver
                        .installed
                        .match_soname(&atom)
                        .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?
                        .is_empty();
                    if satisfied_before
                        && final_db
                            .match_soname(&atom)
                            .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?
                            .is_empty()
                    {
                        return Err(ResolveFailure::CompleteGraphBreakage {
                            dependent,
                            dependency: atom.to_string(),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Returns the first slot conflict: two or more package instances
    /// occupying the same cp+slot, with those instances in the order the
    /// pass added them. Other slots remain independently selectable.
    ///
    /// The instances are the ebuilds this pass selected for merge
    /// (`selected`): an installed package kept for an atom stays out of the
    /// slot here, and one a selected ebuild breaks fails the pass in
    /// `check_installed_constraints` instead. An --onlydeps argument node is
    /// in no slot (`_add_pkg`: `if not pkg.onlydeps:`, depgraph.py:3675).
    fn first_conflicting_slot(&self) -> Option<(SlotKey, Vec<PackageInstance>)> {
        let mut by_cp_slot: BTreeMap<SlotKey, Vec<PackageInstance>> = BTreeMap::new();
        for cpv in &self.trace.selected {
            // An --onlydeps node never joins the package tracker (`_add_pkg`'s
            // `if not pkg.onlydeps:` block, depgraph.py:3675-3756), whose
            // slots `_add_pkg` checks for a conflict.
            if !self.selected.contains(cpv) || self.onlydeps_node(cpv) {
                continue;
            }
            let instances = by_cp_slot
                .entry(package_slot_key(self.resolver.available, cpv))
                .or_default();
            let instance = PackageInstance {
                cpv: cpv.clone(),
                installed: false,
            };
            if !instances.contains(&instance) {
                instances.push(instance);
            }
        }
        by_cp_slot
            .into_iter()
            .find(|(_, instances)| instances.len() > 1)
    }

    /// The package selected for merge that a blocker leaves unresolved, as
    /// Portage's `depgraph._validate_blockers` decides for its final state:
    /// the blockers of an installed package whose slot a selected package
    /// replaces are gone with it, and a weak (`!atom`) blocker never blocks a
    /// package in its owner's own slot (`pkg.slot_atom == parent.slot_atom`).
    fn blocked_merge(&self, blocker: &Atom, owner: &str, owner_installed: bool) -> Option<&String> {
        self.blocked_merges(blocker, owner, owner_installed)
            .into_iter()
            .next()
    }

    /// Whether package `cpv` selected for merge matches `blocker`.
    /// _validate_blockers matches a blocker atom against the graph's
    /// packages, whose USE is the configured one (`_pkg_use_enabled`), so
    /// the blocker's USE deps are judged against that, not the ebuild's IUSE
    /// defaults.
    /// Tests `cpv` alone, the answer matching_available would give for it,
    /// without reading the other versions of the blocked package.
    fn merge_matches_blocker(&self, cpv: &str, blocker: &BlockerAtoms) -> bool {
        if !self
            .resolver
            .available
            .cpv_matches_atom(cpv, &blocker.structural)
        {
            return false;
        }
        let Some(bare) = &blocker.with_use else {
            return true;
        };
        self.resolver
            .selected_use(cpv)
            .is_some_and(|use_enabled| self.resolver.matches_with_use(cpv, bare, &use_enabled))
    }

    /// Every package selected for merge that the blocker leaves unresolved
    /// (see `blocked_merge`).
    fn blocked_merges(&self, blocker: &Atom, owner: &str, owner_installed: bool) -> Vec<&String> {
        let owner_slot = if owner_installed {
            package_slot_key(self.resolver.vardb, owner)
        } else {
            package_slot_key(self.resolver.available, owner)
        };
        // An --onlydeps node never joins the package tracker (_add_pkg's
        // `if not pkg.onlydeps:` block, depgraph.py:3675-3756): it replaces
        // no installed package, and blocked_final
        // (`self._dynamic_config._package_tracker.match(myroot, atom)`,
        // :9174-9180) never holds it.
        if owner_installed && self.slot_replacement(owner).is_some() {
            return Vec::new();
        }
        self.blocked_final(blocker, &owner_slot)
    }

    /// `blocked_final` of `_validate_blockers` (depgraph.py:9174-9180,
    /// 9224-9234): the tracked merges `blocker` matches, less those in the
    /// blocker parent's slot `owner_slot` unless the blocker is strong.
    fn blocked_final(&self, blocker: &Atom, owner_slot: &SlotKey) -> Vec<&String> {
        let weak = blocker.blocker != Some(Blocker::Strong);
        let atoms = BlockerAtoms::new(blocker);
        self.tracked_merges()
            .filter(|cpv| {
                self.merge_matches_blocker(cpv, &atoms)
                    && !(weak && package_slot_key(self.resolver.available, cpv) == *owner_slot)
            })
            .collect()
    }

    /// The uninstall task `_validate_blockers` adds for the installed
    /// package `owner` that a merge replaces, when its blockers block a
    /// merge (see `blocker_uninstalls`): the first such blocker, the merges
    /// that wait for the task, and whether one of those blockers is strong.
    fn replaced_owner_task(&self, owner: &str) -> Option<ReplacedOwnerTask<'_>> {
        let replacement = self.slot_replacement(owner)?.clone();
        let owner_slot = package_slot_key(self.resolver.installed, owner);
        let mut first: Option<&Atom> = None;
        let mut blocked: Vec<String> = Vec::new();
        let mut strong = false;
        for (blocker, other_owner, owner_installed) in &self.blockers {
            if !*owner_installed || other_owner != owner {
                continue;
            }
            let matched = self.blocked_final(blocker, &owner_slot);
            if matched.is_empty() {
                continue;
            }
            first.get_or_insert(blocker);
            strong |= blocker.blocker == Some(Blocker::Strong);
            for cpv in matched {
                if !blocked.contains(cpv) {
                    blocked.push(cpv.clone());
                }
            }
        }
        Some(ReplacedOwnerTask {
            blocker: first?,
            blocked,
            strong,
            replacement,
        })
    }

    /// Settles the tasks refused as `World(None)` (an installed package only
    /// the completed graph keeps) the way `_serialize_tasks` does, and
    /// returns whether it retried in complete mode (see `retried_complete`):
    /// - after the retry the graph is serialized again in complete mode, the
    ///   package has no uninstall task (:9259-9267) and its blocker stays
    ///   unsolved, so the task leaves and nothing waits for it;
    /// - without it (another blocker is unsolvable), the first serialization
    ///   stands: the world check (:10137-10169) did not refuse the task, so
    ///   it is scheduled like any other and its blocker is solved by it.
    fn settle_first_pass_tasks(
        &self,
        between_merges: bool,
        resolution: &mut BlockerUninstalls,
    ) -> bool {
        let retried =
            self.retried_complete(between_merges, &resolution.tasks, &resolution.unsolved);
        if retried {
            resolution.tasks.retain(|task| !task.retried_away());
            return true;
        }
        for task in &mut resolution.tasks {
            if !task.retried_away() {
                continue;
            }
            let Some(item) = task.first_pass_item.take() else {
                continue;
            };
            if let Some((installed, _)) = task.refusal.take() {
                resolution.unsolved.retain(|entry| {
                    let side = if entry.blocked.installed {
                        &entry.blocked
                    } else {
                        &entry.owner
                    };
                    !(side.installed && side.cpv == installed)
                });
            }
            task.item = Some(item);
        }
        false
    }

    /// Whether `_serialize_tasks` turned complete mode on and serialized
    /// again: `if have_uninstall_task and not complete and not
    /// unsolvable_blockers: self._dynamic_config.myparams["complete"] = True
    /// ... raise self._serialize_tasks_retry("")` (depgraph.py:10400-10416).
    /// That retry happened when the first, incomplete serialization
    /// scheduled an uninstall and left no blocker unsolved, i.e. every
    /// unsolved blocker is one whose installed package only the completed
    /// graph keeps (an uninstall task refused as `World(None)`, see
    /// `serialize_refusal`).
    fn retried_complete(
        &self,
        between_merges: bool,
        tasks: &[UninstallTask],
        unsolved: &[UnsolvedBlocker],
    ) -> bool {
        !self.complete_mode()
            && !between_merges
            && !unsolved.is_empty()
            && unsolved.iter().all(|entry| {
                let installed = if entry.blocked.installed {
                    &entry.blocked
                } else {
                    &entry.owner
                };
                installed.installed
                    && tasks
                        .iter()
                        .any(|task| task.retried_away_for(&installed.cpv))
            })
    }

    /// The tracked merge in the slot of the installed package `installed`,
    /// the package that replaces it.
    fn slot_replacement(&self, installed: &str) -> Option<&String> {
        let slot = package_slot_key(self.resolver.installed, installed);
        self.tracked_merges()
            .find(|cpv| package_slot_key(self.resolver.available, cpv) == slot)
    }

    /// Whether the selected `cpv` is only an `--onlydeps` argument node:
    /// depgraph._resolve adds every argument atom with
    /// `Dependency(atom=atom, onlydeps=onlydeps, ...)` (depgraph.py:5505-5516),
    /// so the argument's package is a `nomerge` Package (Package.py:288-291).
    /// A dependency on the same package selects it with onlydeps=False
    /// (`_select_package(dep.root, dep.atom, onlydeps=dep.onlydeps)`,
    /// :3396-3398), a separate merge node, so a package another selected
    /// package depends on is merged as usual.
    fn onlydeps_node(&self, cpv: &str) -> bool {
        // Any package's dependency, an installed one's too, selects the
        // merge node (`onlydeps=dep.onlydeps`, False for a dependency).
        let node = PackageInstance::available(cpv);
        self.resolver.params.onlydeps
            && self.roots.contains(&node)
            && !self
                .edges
                .iter()
                .any(|(owner, dependencies)| *owner != node && dependencies.contains_key(&node))
    }

    /// Portage's `_validate_blockers` takes the blockers of every installed
    /// package, whether the graph traversed it or not, from its runtime
    /// dependency keys (`Package._runtime_keys`, read through the FakeVartree
    /// so dynamic deps apply) reduced with its built USE flags and passed to
    /// `portage.dep_check` against the final graph db
    /// (`self._dynamic_config.mydbapi`, through `_graph_trees`), so a
    /// blocker inside an `|| ( )` group counts only when no choice is
    /// satisfied there and dep_zapdeps picks its choice
    /// (`collect_dep_check_blockers`). Build-time blockers of installed
    /// packages are ignored.
    fn collect_installed_blockers(&mut self) {
        self.blockers
            .retain(|(_, _, owner_installed)| !owner_installed);
        let final_db = self.final_package_db();
        let installed_cpvs = self.resolver.vardb.cpv_all();
        if self.resolver.params.dynamic_deps {
            // installed_dependency_metadata reads each installed package's
            // ebuild from the portdb (dynamic deps); load those ebuilds'
            // metadata in parallel first instead of one at a time in the
            // loop below. The portdb, not `available`: under --usepkg
            // `available` also holds the binary packages, which would all
            // be selected here.
            self.resolver
                .portdb
                .preload(installed_cpvs.iter().map(String::as_str));
        }
        for cpv in installed_cpvs {
            let Some(metadata) = self.resolver.installed_dependency_metadata(&cpv) else {
                continue;
            };
            // myuse=self._pkg_use_enabled(pkg): the built USE
            // (depgraph.py:7707-7708), with the vdb entry's EAPI and IUSE.
            let use_enabled = self
                .resolver
                .params
                .built_use_enabled(self.resolver.installed.metadata(&cpv).unwrap_or(&metadata));
            let use_list: Vec<&str> = use_enabled.iter().map(String::as_str).collect();
            let options = UseReduceOptions {
                uselist: &use_list,
                ..UseReduceOptions::default()
            };
            for key in INSTALLED_BLOCKER_KEYS {
                let Some(dep_str) = metadata.raw(key) else {
                    continue;
                };
                // Portage warns about an invalid atom and skips the package's
                // blockers.
                let Ok(reduced) = use_reduce(dep_str, &options) else {
                    continue;
                };
                let mut atoms = Vec::new();
                if collect_dep_check_blockers(&reduced, &final_db, &mut atoms).is_err() {
                    continue;
                }
                // _validate_blockers reads them through portage.dep_check with
                // myuse=self._pkg_use_enabled(pkg), and _expand_new_virtuals
                // evaluates each atom's conditional USE deps (`flag?`,
                // `!flag=`, ...) against those flags, so the blocker matches
                // and is listed in its evaluated form.
                let mut bound: Vec<(Atom, Option<bool>)> =
                    atoms.into_iter().map(|atom| (atom, None)).collect();
                if bind_parent_use_deps(&mut bound, &use_enabled).is_err() {
                    continue;
                }
                for (atom, _) in bound {
                    let entry = (atom, cpv.clone(), true);
                    if !self.blockers.contains(&entry) {
                        self.blockers.push(entry);
                    }
                }
            }
        }
    }

    /// A blocker atom of a package selected for merge must not match another
    /// package selected for merge. An installed owner's blockers are resolved
    /// by uninstalling it (`blocker_uninstalls`).
    fn check_blockers(&self) -> Result<(), ResolveFailure> {
        for (blocker, owner, owner_installed) in &self.blockers {
            if *owner_installed {
                continue;
            }
            if let Some(cpv) = self.blocked_merge(blocker, owner, *owner_installed) {
                return Err(ResolveFailure::Blocked {
                    blocker: format!("!{}", atom_to_request(blocker)),
                    blocked: format!("{cpv} (from {owner})"),
                });
            }
        }
        Ok(())
    }
}

/// A blocker `_serialize_tasks` lists as unsolvable (`_unsolvable_blockers`
/// plus the uninstalls it refuses).
struct UnsolvedBlocker {
    /// The blocker as the merge list shows it.
    text: String,
    /// The EAPI of the package whose dependencies hold the blocker
    /// (`Blocker.eapi`, part of its `_hash_key`).
    eapi: String,
    /// The package whose dependencies hold the blocker (an edge of
    /// `_blocker_parents`).
    owner: PackageInstance,
    /// The package it blocks (an edge of `_blocked_pkgs`).
    blocked: PackageInstance,
    /// The failure it reports.
    failure: ResolveFailure,
}

/// One Blocker of `_serialize_tasks`' `unsolvable_blockers`
/// (`_unsatisfied_blockers_for_display`), with the graph edges
/// `Display._blockers` and `_show_unsatisfied_blockers` read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsolvableBlocker {
    /// `str(blocker.atom)`, with its `!` or `!!`.
    pub atom: String,
    /// `_blocker_parents.parent_nodes(blocker)`: the packages whose
    /// dependencies hold it, in edge order.
    pub parents: Vec<PackageInstance>,
    /// `_blocked_pkgs.child_nodes(blocker)`: the packages it blocks, in
    /// edge order.
    pub blocked: Vec<PackageInstance>,
}

/// The `_serialized_tasks_cache` of a run whose `_serialize_tasks` raised
/// on unsolvable blockers (depgraph.py:10425-10445): the tasks, then the
/// unsolvable blockers, which `display_problems` shows through
/// `_show_unsatisfied_blockers` (:11277-11281, :10652-10766).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockedSerialization {
    /// The serialized merges and uninstalls (with their solved blockers).
    pub plan: Vec<ResolverPlanItem>,
    /// `unsolvable_blockers`, in the order Python iterates that set.
    pub blockers: Vec<UnsolvableBlocker>,
    /// `_blocked_world_pkgs`: the installed packages whose uninstall the
    /// world check refused, with the @selected atom it found unsatisfied
    /// (:10137-10159).
    pub blocked_world: BTreeMap<String, String>,
    /// `_parent_atoms` of the packages the blockers involve.
    pub parent_atoms: BTreeMap<PackageInstance, Vec<crate::slot_conflict::ParentAtom>>,
    /// Under --tree: the digraph `_tree_display` walks.
    pub display_graph: DisplayGraph,
}

impl BlockedSerialization {
    /// The string merge list: the tasks, then the unsolvable blockers. An
    /// --onlydeps argument node is a `nomerge` Package, which
    /// `_serialize_tasks` leaves out of the tasks it caches before raising on
    /// the blockers (`if isinstance(node, Package) and node.operation ==
    /// "nomerge": continue`, depgraph.py:10333-10335, :10425-10445). A
    /// serialized plan keeps the node, flagged, for the session's IDEPEND
    /// walk, which then drops it.
    pub fn mergelist(&self) -> Vec<String> {
        let tasks: Vec<ResolverPlanItem> = self
            .plan
            .iter()
            .filter(
                |item| !matches!(item, ResolverPlanItem::Merge(merge) if merge.onlydeps_argument),
            )
            .cloned()
            .collect();
        let mut mergelist = plan_mergelist(&tasks);
        mergelist.extend(self.blockers.iter().map(|blocker| blocker.atom.clone()));
        mergelist
    }
}

/// Why `_serialize_tasks` refuses an uninstall task, in the order its
/// checks run (depgraph.py:10061-10169).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Refusal {
    /// `if self._dynamic_config.digraph.contains(inst_pkg): continue`
    /// (:10061-10062).
    InGraph,
    /// `if forbid_overlap and running_root == task.root: continue`
    /// (:10072-10073): a strong blocker.
    ForbidOverlap,
    /// The heuristic_overlap runtime-deps check (:10075-10106): the only
    /// installed package satisfying an essential portage dependency.
    Essential,
    /// The heuristic_overlap @system check, under implicit_system_deps
    /// (:10108-10128).
    System,
    /// The world check (:10137-10169), outside complete mode: the @selected
    /// atom no other graph package satisfies, which
    /// `_blocked_world_pkgs[inst_pkg] = atom` records.
    World(String),
    /// The walk lets the first serialization schedule the task, but the
    /// final-graph walk (`final_graph_needs`) keeps the package: the
    /// uninstall sets "complete" and retries (:10400-10416), and the
    /// completed graph holds the package (see `settle_first_pass_tasks`).
    FinalGraph,
}

/// Portage's `Package._runtime_keys`: the keys `_validate_blockers` reads
/// an installed package's blockers from.
const INSTALLED_BLOCKER_KEYS: [&str; 3] = ["IDEPEND", "PDEPEND", "RDEPEND"];

/// The blocker atoms `portage.dep_check` returns for a reduced dependency
/// structure evaluated against `packages` (portage/dep/dep_check.py):
/// dep_wordreduce makes every blocker False and every plain atom true when
/// `packages` matches it, and dep_zapdeps keeps the unsatisfied terms. A
/// plain blocker is always kept. An `|| ( )` group some choice satisfies
/// contributes nothing; otherwise the choice dep_zapdeps prefers is kept:
/// the first whose plain atoms all match `packages` (all_available, which
/// skips blockers, so a blocker-only choice qualifies), else the first.
fn collect_dep_check_blockers(
    nodes: &[Dep],
    packages: &PackageDb,
    out: &mut Vec<Atom>,
) -> Result<(), ResolveFailure> {
    collect_dep_check_atoms(nodes, packages, DepCheckAtoms::Blockers, out)
}

/// Which atoms `collect_dep_check_atoms` returns from dep_check's choice.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DepCheckAtoms {
    /// The blockers of the unsatisfied terms (`collect_dep_check_blockers`).
    Blockers,
    /// The plain atoms of every term, a satisfied `|| ( )` group's first
    /// satisfied choice included (the atoms `_select_atoms_highest_available`
    /// selects).
    Selected,
}

/// dep_check's `|| ( )` choice (see `collect_dep_check_blockers`), returning
/// the atoms `kind` names.
fn collect_dep_check_atoms(
    nodes: &[Dep],
    packages: &PackageDb,
    kind: DepCheckAtoms,
    out: &mut Vec<Atom>,
) -> Result<(), ResolveFailure> {
    let mut iter = nodes.iter();
    while let Some(node) = iter.next() {
        match node {
            Dep::Token(token) if token == "||" => {
                let Some(Dep::Group(choices)) = iter.next() else {
                    return Err(ResolveFailure::InvalidDependency(
                        "|| without a choice group".to_string(),
                    ));
                };
                let mut satisfied = None;
                for choice in choices {
                    if dependency_node_satisfied(choice, &[packages], BlockerTruth::Unsatisfied)? {
                        satisfied = Some(choice);
                        break;
                    }
                }
                let chosen = match (satisfied, kind) {
                    (Some(_), DepCheckAtoms::Blockers) => continue,
                    (Some(choice), DepCheckAtoms::Selected) => Some(choice),
                    (None, _) => {
                        let mut chosen = choices.first();
                        for choice in choices {
                            if dependency_node_satisfied(
                                choice,
                                &[packages],
                                BlockerTruth::Ignored,
                            )? {
                                chosen = Some(choice);
                                break;
                            }
                        }
                        chosen
                    }
                };
                if let Some(choice) = chosen {
                    collect_dep_check_atoms(std::slice::from_ref(choice), packages, kind, out)?;
                }
            }
            Dep::Token(token) => {
                let (atom, blocker) = parse_dep_token(token)?;
                if blocker.is_some() == (kind == DepCheckAtoms::Blockers) {
                    out.push(atom);
                }
            }
            Dep::Group(inner) => collect_dep_check_atoms(inner, packages, kind, out)?,
        }
    }
    Ok(())
}

/// Dependency keys Portage's `Package._dep_keys` validates.
const VALIDATED_DEP_KEYS: [&str; 5] = ["BDEPEND", "DEPEND", "IDEPEND", "PDEPEND", "RDEPEND"];

/// Portage `Package._use_conditional_misc_keys` (`_emerge/Package.py:116`),
/// each with the qacat `_metadata_exception` gives a key that does not end
/// in DEPEND (`k + ".syntax"`, Package.py:550-553).
const USE_CONDITIONAL_MISC_KEYS: [(&str, &str); 3] = [
    ("LICENSE", "LICENSE.syntax"),
    ("PROPERTIES", "PROPERTIES.syntax"),
    ("RESTRICT", "RESTRICT.syntax"),
];

/// Portage `Package._metadata_exception(k, e)` (`_emerge/Package.py:549-572`)
/// with `qacat` already chosen for `k`. Not installed: every categorized
/// error of `e.errors` is filed under its own category as "k: error", and
/// without one the whole error goes under `qacat` as "k: e". Installed: the
/// whole error goes under `qacat`; Portage appends " in '<vdb path of k>'"
/// to the message, which no caller of an installed package's entries
/// prints (they only test `Package.invalid` for emptiness: installed_has_masks
/// and the FakeVartree visibility check), so the path is left out.
fn record_metadata_exception(
    recorded: &mut Vec<InvalidMetadata>,
    installed: bool,
    key: &str,
    qacat: &'static str,
    error: crate::dep::InvalidDependString,
) {
    if !installed && !error.errors.is_empty() {
        recorded.extend(error.errors.into_iter().map(|error| InvalidMetadata {
            category: error.category,
            message: format!("{key}: {}", error.message),
        }));
    } else {
        recorded.push(InvalidMetadata {
            category: qacat,
            message: format!("{key}: {}", error.message),
        });
    }
}

/// Portage `Atom.slot_operator_built`: a dependency atom carrying a
/// sub-slot together with the `=` slot operator (`:slot/sub=`; a plain
/// `:slot=` is not "built").
fn slot_operator_built_token(token: &str) -> bool {
    if !token.contains('/') || token.ends_with('?') {
        return false;
    }
    Atom::parse_with_options(token, DEPENDENCY_ATOM_OPTIONS)
        .is_ok_and(|atom| atom.slot_operator() == Some("=") && atom.sub_slot().is_some())
}

/// Portage `versions._get_slot_re`: `[\w][\w+.-]*`, followed by an optional
/// `/sub-slot` of the same form when the EAPI has slot operators. The
/// pattern is compiled with `re.ASCII` (versions.py:86), so `\w` is
/// `[A-Za-z0-9_]` and a non-ASCII letter makes the SLOT invalid.
fn valid_slot_value(slot: &str, sub_slots: bool) -> bool {
    let name = |part: &str| {
        let mut chars = part.chars();
        chars
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric() || first == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '.' | '-'))
    };
    match slot.split_once('/') {
        Some((slot, sub)) => sub_slots && name(slot) && name(sub),
        None => name(slot),
    }
}

/// `portage.eapi.eapi_has_strong_blocks`: strong blocks (and USE deps) came
/// with EAPI 2.
fn eapi_has_strong_blocks(eapi: &str) -> bool {
    !["0", "1"].contains(&eapi)
}

/// Portage `Atom.__init__(token, eapi=eapi, is_valid_flag=is_valid_flag)`
/// as `use_reduce`'s `token_class` in `Package._validate_deps`.
///
/// A token the EAPI's atom regex rejects (malformed, a repository dep in
/// any EAPI, a sub-slot or slot operator before EAPI 5) raises a bare
/// `InvalidAtom(self)`, which use_reduce words as `Invalid atom (...)`;
/// `_use_dep.__init__` then refuses a conflicting default with a bare
/// `InvalidAtom("Invalid use dep: '...'")`. The EAPI feature checks raise
/// `category="EAPI.incompatible"`, in this order: slot deps need EAPI 1, USE
/// deps EAPI 2, USE dep defaults EAPI 4, strong blocks EAPI 2. Last,
/// a conditional USE dep flag outside IUSE raises
/// `category="IUSE.missing"`; the flags are visited by
/// `_use_dep._conditionals_class.items()`, which walks its `__slots__`
/// (enabled, disabled, equal, not_equal) and formats the conditional with
/// `_use_dep._conditional_strings` (`%s?`, `!%s?`, `%s=`, `!%s=`). That
/// order was checked against emerge (`[!a=,b?,!c?,d=]` reports `b?`,
/// `[d=,!c?]` reports `!c?`).
fn portage_atom_check(
    eapi: &str,
    token: &str,
    is_valid_flag: &dyn Fn(&str) -> bool,
) -> Result<(), InvalidAtomError> {
    let malformed = || InvalidAtomError {
        message: token.to_string(),
        category: None,
    };
    let Ok(atom) = Atom::parse_syntax(token, DEPENDENCY_ATOM_OPTIONS) else {
        // The atom regex takes any `[...]`; _use_dep.__init__ then raises
        // InvalidAtom("Invalid use dep: '<item>'") for an item failing
        // _get_usedep_re.
        if let Some(item) = crate::atom::invalid_use_dep_item(token, DEPENDENCY_ATOM_OPTIONS) {
            return Err(InvalidAtomError {
                message: format!("Invalid use dep: '{item}'"),
                category: None,
            });
        }
        return Err(malformed());
    };
    // _use_dep.__init__, run once the regex matched: a default conflicting
    // with an earlier one for the same flag.
    if let Some(item) = atom.conflicting_use_default() {
        return Err(InvalidAtomError {
            message: format!("Invalid use dep: '{item}'"),
            category: None,
        });
    }
    let pre = |names: &[&str]| names.contains(&eapi);
    let slot_deps = !pre(&["0"]);
    let strong_blocks_and_use_deps = eapi_has_strong_blocks(eapi);
    let use_dep_defaults = !pre(&["0", "1", "2", "3", "3_pre1", "3_pre2"]);
    let slot_operator = !pre(&["0", "1", "2", "3", "4", "3_pre1", "3_pre2", "4_pre1"]);
    // A build id (`=cat/pkg-1-2`) is only accepted with allow_build_id,
    // which Atom.__init__ defaults to True only when eapi is None
    // (dep/__init__.py:1984-1995); with the package's EAPI it stays None and
    // the op branch raises a bare InvalidAtom (:2067-2081).
    if atom.repo.is_some()
        || atom.build_id.is_some()
        || ((atom.sub_slot().is_some() || atom.slot_operator().is_some()) && !slot_operator)
    {
        return Err(malformed());
    }
    let incompatible = |message: String| InvalidAtomError {
        message,
        category: Some("EAPI.incompatible"),
    };
    if atom.slot.is_some() && !slot_deps {
        return Err(incompatible(format!(
            "Slot deps are not allowed in EAPI {eapi}: '{token}'"
        )));
    }
    if let Some(use_deps) = atom.parsed_use_deps() {
        if !strong_blocks_and_use_deps {
            return Err(incompatible(format!(
                "Use deps are not allowed in EAPI {eapi}: '{token}'"
            )));
        }
        if !use_dep_defaults && use_deps.tokens.iter().any(|token| token.default.is_some()) {
            return Err(incompatible(format!(
                "Use dep defaults are not allowed in EAPI {eapi}: '{token}'"
            )));
        }
    }
    // Checked after the slot and USE dep checks (emerge reports
    // `!!cat/pkg:1` in EAPI 0 as a slot dep, `!!cat/pkg[x]` in EAPI 1 as a
    // USE dep).
    if atom.blocker == Some(crate::atom::Blocker::Strong) && !strong_blocks_and_use_deps {
        return Err(incompatible(format!(
            "Strong blocks are not allowed in EAPI {eapi}: '{token}'"
        )));
    }
    if atom.use_deps.is_none() {
        return Ok(());
    }
    let body = atom.use_deps.as_deref().unwrap_or_default();
    let body = body
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(body);
    let mut typed: [Vec<(String, String)>; 4] = Default::default();
    for item in body.split(',') {
        let (negated, item) = match item.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, item),
        };
        let (equal, item) = if let Some(rest) = item.strip_suffix('?') {
            (false, rest)
        } else if let Some(rest) = item.strip_suffix('=') {
            (true, rest)
        } else {
            continue;
        };
        let flag = item
            .strip_suffix("(+)")
            .or_else(|| item.strip_suffix("(-)"))
            .unwrap_or(item);
        let (index, conditional) = match (negated, equal) {
            (false, false) => (0, format!("{flag}?")),
            (true, false) => (1, format!("!{flag}?")),
            (false, true) => (2, format!("{flag}=")),
            (true, true) => (3, format!("!{flag}=")),
        };
        typed[index].push((flag.to_string(), conditional));
    }
    if let Some((flag, conditional)) = typed
        .into_iter()
        .flatten()
        .find(|(flag, _)| !is_valid_flag(flag))
    {
        return Err(InvalidAtomError {
            message: format!(
                "USE flag '{flag}' referenced in conditional '{conditional}' in atom '{token}' is not in IUSE"
            ),
            category: Some("IUSE.missing"),
        });
    }
    Ok(())
}

/// The flags `atom`'s USE dependency names without a `(+)`/`(-)` default
/// (`atom.use.required`).
pub(crate) fn atom_required_iuse(atom: &Atom) -> BTreeSet<String> {
    atom.parsed_use_deps()
        .into_iter()
        .flat_map(|deps| deps.tokens)
        .filter(|token| token.default.is_none())
        .map(|token| token.name)
        .collect()
}

pub(crate) fn bind_parent_use_deps(
    atoms: &mut [(Atom, Option<bool>)],
    parent_use: &BTreeSet<String>,
) -> Result<(), ResolveFailure> {
    for (atom, _) in atoms {
        let Some(raw) = atom.use_deps.clone() else {
            continue;
        };
        *atom = evaluate_use_conditionals(atom, parent_use)
            .ok_or(ResolveFailure::InvalidDependency(raw))?;
    }
    Ok(())
}

/// `Atom.evaluate_conditionals(use)` (dep/__init__.py:2304-2323), which
/// `use_reduce(..., token_class=Atom)` applies to every atom it keeps
/// (`if not matchall and hasattr(token, "evaluate_conditionals"): token =
/// token.evaluate_conditionals(uselist)`, :984-985): the parent's USE turns
/// each conditional USE dep (`flag?`, `!flag?`, `flag=`, `!flag=`) into a
/// plain one or drops it. None when the USE dep does not parse.
pub(crate) fn evaluate_use_conditionals(
    atom: &Atom,
    parent_use: &BTreeSet<String>,
) -> Option<Atom> {
    let Some(raw) = atom.use_deps.as_deref() else {
        return Some(atom.clone());
    };
    let use_dep = UseDep::parse(raw)?;
    Some(atom.with_use_dep(&use_dep.evaluate_conditionals(parent_use)))
}

fn metadata_number(metadata: &PackageMetadata, key: &str) -> Option<u64> {
    metadata.raw(key)?.trim().parse().ok()
}

/// `depgraph._reinstall_for_flags` (depgraph.py:3149-3176) for an ebuild
/// (`binpkg_respect_use` needs `pkg.built`): under --newuse
/// `(orig_iuse ^ cur_iuse) - forced_flags | (orig_iuse & orig_use) ^
/// (cur_iuse & cur_use)`; under `--reinstall=changed-use` alone
/// (`changed_use_only`) just the enabled-flag difference. Empty where
/// Portage returns None.
pub(crate) fn reinstall_flags(
    orig_iuse: &[String],
    orig_use: &[String],
    cur_iuse: &[String],
    cur_use: &BTreeSet<String>,
    forced_flags: &BTreeSet<String>,
    changed_use_only: bool,
) -> BTreeSet<String> {
    let orig_iuse: BTreeSet<&String> = orig_iuse.iter().collect();
    let cur_iuse: BTreeSet<&String> = cur_iuse.iter().collect();
    let orig_enabled: BTreeSet<&String> = orig_use
        .iter()
        .filter(|flag| orig_iuse.contains(flag))
        .collect();
    let cur_enabled: BTreeSet<&String> = cur_use
        .iter()
        .filter(|flag| cur_iuse.contains(flag))
        .collect();
    let mut flags: BTreeSet<String> = orig_enabled
        .symmetric_difference(&cur_enabled)
        .map(|flag| (*flag).clone())
        .collect();
    if !changed_use_only {
        flags.extend(
            orig_iuse
                .symmetric_difference(&cur_iuse)
                .filter(|flag| !forced_flags.contains(**flag))
                .map(|flag| (*flag).clone()),
        );
    }
    flags
}

/// Portage's `pkg.iuse.is_valid_flag(atom.unevaluated_atom.use.required)`
/// test in depgraph's package selection: every flag the atom references
/// must be valid IUSE. A built (installed or binary) package also accepts
/// the flags recorded in its USE (`PackageMetadata::valid_iuse`).
pub(crate) fn metadata_has_required_iuse(
    metadata: &PackageMetadata,
    required_iuse: &BTreeSet<String>,
    built: bool,
) -> bool {
    let valid = metadata.valid_iuse(built);
    required_iuse
        .iter()
        .all(|flag| valid.contains(flag.as_str()))
}

/// The dependency keys of `pkg._dep_keys` that `metadata` sets, reduced with
/// `use_enabled`.
fn reduce_dependency_keys(metadata: &PackageMetadata, use_enabled: &BTreeSet<String>) -> Vec<Dep> {
    let use_list: Vec<&str> = use_enabled.iter().map(String::as_str).collect();
    let options = UseReduceOptions {
        uselist: &use_list,
        ..UseReduceOptions::default()
    };
    let mut reduced = Vec::new();
    for key in ["BDEPEND", "DEPEND", "IDEPEND", "PDEPEND", "RDEPEND"] {
        if let Some(Ok(nodes)) = metadata.raw(key).map(|value| use_reduce(value, &options)) {
            reduced.extend(nodes);
        }
    }
    reduced
}

/// The ebuild of `cpv` in `db`: the metadata `db` shows for it, or, where a
/// binary package stands in for it, the ebuild candidate kept beside it.
fn ebuild_metadata<'a>(db: &'a PackageDb, cpv: &str) -> Option<&'a PackageMetadata> {
    match db.metadata(cpv) {
        Some(metadata) if !metadata.is_binary() => Some(metadata),
        _ => db
            .candidates_for_cpv(cpv)
            .into_iter()
            .rev()
            .map(|candidate| &candidate.metadata)
            .find(|metadata| !metadata.is_binary()),
    }
}

/// Whether `metadata` is a binary package the resolver took from a binhost
/// (`Package.remote`).
pub(crate) fn is_remote_binary(metadata: &PackageMetadata) -> bool {
    metadata.is_binary() && metadata.raw(BINARY_REMOTE_MARKER) == Some("1")
}

/// The package type `db` shows for `cpv`.
pub(crate) fn resolved_package_source(db: &PackageDb, cpv: &str) -> ResolvedPackageSource {
    let Some(metadata) = db.metadata(cpv) else {
        return ResolvedPackageSource::Source;
    };
    if !metadata.is_binary() {
        return ResolvedPackageSource::Source;
    }
    ResolvedPackageSource::Binary {
        build_id: metadata_number(metadata, "BUILD_ID"),
        build_time: metadata_number(metadata, "BUILD_TIME"),
        remote: metadata.raw(BINARY_REMOTE_MARKER) == Some("1"),
    }
}

fn binary_profile_pins(
    targets: &[&str],
    candidates: &BinaryPackages,
) -> BTreeMap<String, (String, u64)> {
    let requested: BTreeSet<&str> = targets.iter().copied().collect();
    let mut pins = BTreeMap::new();
    for candidate in candidates.iter() {
        let Some(build_id) = candidate.build_id() else {
            continue;
        };
        let plain = format!("={}-{}", candidate.cpv, build_id);
        if requested.contains(plain.as_str()) {
            pins.insert(plain, (candidate.cpv.clone(), build_id));
        }
        if let Some(repo) = candidate.metadata.repo.as_deref() {
            let qualified = format!("={}-{}::{repo}", candidate.cpv, build_id);
            if requested.contains(qualified.as_str()) {
                pins.insert(qualified, (candidate.cpv.clone(), build_id));
            }
        }
    }
    pins
}

fn binary_filter_allows(
    policy: &BinarySelectionPolicy,
    cpv: &str,
    metadata: &PackageMetadata,
) -> bool {
    let included = policy.include.is_empty() || filter_list_matches(&policy.include, cpv, metadata);
    let explicitly_included = filter_list_matches(&policy.include, cpv, metadata);
    included && (!filter_list_matches(&policy.exclude, cpv, metadata) || explicitly_included)
}

fn filter_list_matches(filters: &[String], cpv: &str, metadata: &PackageMetadata) -> bool {
    filters
        .iter()
        .flat_map(|value| value.split_whitespace())
        .any(|value| {
            let value = if value.contains('/') {
                value.to_string()
            } else {
                format!("*/{value}")
            };
            Atom::parse_with_options(&value, POLICY_ATOM_OPTIONS)
                .ok()
                .is_some_and(|atom| metadata.matches_atom(cpv, &atom))
        })
}

/// The metadata `config.setcpv(pkg)` configures for a binary package: its
/// IUSE with the `+` defaults the Packages entry recorded (pkginternal USE,
/// config.py:1897-1902), not its built USE.
fn binary_config_view(binary: &PackageMetadata) -> PackageMetadata {
    let mut view = binary.clone();
    view.use_enabled = binary
        .raw("IUSE")
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|flag| flag.strip_prefix('+').map(str::to_string))
        .collect();
    view
}

/// The `token.evaluate_conditionals(uselist)` step of `use_reduce(...,
/// uselist=pkg.use.enabled, token_class=Atom)` (dep/__init__.py:984-985)
/// that `_changed_deps` (depgraph.py:3221-3226, :3238-3243) relies on, at
/// every nesting level: an atom whose USE dep has conditionals (`x?`,
/// `!x?`, `x=`, `!x=`) is rebuilt by `Atom.evaluate_conditionals`
/// (:2304-2331) from its USE-less, repo-less form (`remove_slot`), its
/// slot part and the evaluated `_use_dep`; any other atom is kept as it is
/// (`if not (self.use and self.use.conditional): return self`, :2312-2313).
/// So a binary's built `c[x]` equals its ebuild's `c[x?]` under USE=x.
fn evaluate_token_conditionals(nodes: &mut [Dep], use_enabled: &BTreeSet<String>) {
    for node in nodes {
        match node {
            Dep::Group(inner) => evaluate_token_conditionals(inner, use_enabled),
            Dep::Token(token) => {
                let Ok(atom) = Atom::parse_with_options(token, DEPENDENCY_ATOM_OPTIONS) else {
                    continue;
                };
                let Some(use_dep) = atom.use_deps.as_deref().and_then(UseDep::parse) else {
                    continue;
                };
                if use_dep.conditional.is_none() {
                    continue;
                }
                let mut evaluated = atom.with_use_dep(&use_dep.evaluate_conditionals(use_enabled));
                evaluated.repo = None;
                *token = evaluated.to_string();
            }
        }
    }
}

/// Portage's `strip_slots` (dep/_slot_operator.py:11-21): an atom with the
/// `=` slot operator and a slot loses its slot and sub-slot and keeps the
/// operator (`x.with_slot("=")`), at every nesting level.
fn strip_slots(nodes: &mut [Dep]) {
    for node in nodes {
        match node {
            Dep::Group(inner) => strip_slots(inner),
            Dep::Token(token) => {
                let Ok(mut atom) = Atom::parse_with_options(token, DEPENDENCY_ATOM_OPTIONS) else {
                    continue;
                };
                let Some(slot) = atom.slot.as_mut() else {
                    continue;
                };
                if slot.operator.as_deref() == Some("=") && slot.slot.is_some() {
                    slot.slot = None;
                    slot.sub_slot = None;
                    *token = atom.to_string();
                }
            }
        }
    }
}

/// Portage's `expand_new_virt` (dbapi/_expand_new_virt.py:9-78): the
/// recursively expanded RDEPEND atoms of the installed new-style virtual
/// `atom` matches, or `atom` itself when it is not a virtual or no installed
/// package satisfies it. Each virtual's RDEPEND is reduced with its built
/// USE; dep_check over the vartree takes the first `||` choice the vardb
/// satisfies, else the first one.
pub(crate) fn expand_new_virt(vardb: &PackageDb, atom: &str) -> Vec<Atom> {
    let mut yielded = Vec::new();
    let Ok(start) = Atom::parse_with_options(atom, DEPENDENCY_ATOM_OPTIONS) else {
        return yielded;
    };
    let mut traversed = BTreeSet::new();
    let mut stack = vec![start];
    while let Some(atom) = stack.pop() {
        if atom.blocker.is_some() || atom.category != "virtual" {
            yielded.push(atom);
            continue;
        }
        let Some(virt_cpv) = vardb
            .match_atom(&atom)
            .pop()
            .filter(|cpv| cpv.starts_with("virtual/"))
        else {
            yielded.push(atom);
            continue;
        };
        if !traversed.insert(virt_cpv.clone()) {
            continue;
        }
        let Some(metadata) = vardb.metadata(&virt_cpv) else {
            yielded.push(atom);
            continue;
        };
        let use_list: Vec<&str> = metadata.use_enabled.iter().map(String::as_str).collect();
        let options = UseReduceOptions {
            uselist: &use_list,
            ..UseReduceOptions::default()
        };
        match use_reduce(metadata.raw("RDEPEND").unwrap_or_default(), &options) {
            Ok(reduced) => stack.extend(vardb_dep_check_atoms(vardb, &reduced)),
            Err(_) => yielded.push(atom),
        }
    }
    yielded
}

/// The atoms `dep_check` selects from `nodes` against the vardb alone: every
/// plain atom, and of each `||` group the first choice whose atoms the vardb
/// all satisfies (else its first choice).
fn vardb_dep_check_atoms(vardb: &PackageDb, nodes: &[Dep]) -> Vec<Atom> {
    let mut atoms = Vec::new();
    let mut index = 0;
    while index < nodes.len() {
        match &nodes[index] {
            Dep::Token(token) if token == "||" => {
                if let Some(Dep::Group(choices)) = nodes.get(index + 1) {
                    let pick = |choice: &Dep| match choice {
                        Dep::Group(inner) => vardb_dep_check_atoms(vardb, inner),
                        Dep::Token(_) => vardb_dep_check_atoms(vardb, std::slice::from_ref(choice)),
                    };
                    let chosen = choices
                        .iter()
                        .map(pick)
                        .find(|atoms| atoms.iter().all(|atom| !vardb.match_atom(atom).is_empty()))
                        .or_else(|| choices.first().map(pick));
                    atoms.extend(chosen.unwrap_or_default());
                }
                index += 2;
                continue;
            }
            Dep::Token(token) => {
                if let Ok(atom) = Atom::parse_with_options(token, DEPENDENCY_ATOM_OPTIONS) {
                    atoms.push(atom);
                }
            }
            Dep::Group(inner) => atoms.extend(vardb_dep_check_atoms(vardb, inner)),
        }
        index += 1;
    }
    atoms
}

fn dependency_atoms_for_keys(
    metadata: &PackageMetadata,
    keys: &[&str],
    use_flags: &BTreeSet<String>,
) -> Result<Vec<Atom>, ResolveFailure> {
    let use_list: Vec<&str> = use_flags.iter().map(String::as_str).collect();
    let options = UseReduceOptions {
        uselist: &use_list,
        ..UseReduceOptions::default()
    };
    let mut atoms = Vec::new();
    for key in keys {
        let expression = metadata.raw(key).unwrap_or_default();
        if expression.trim().is_empty() {
            continue;
        }
        let reduced = use_reduce(expression, &options)
            .map_err(|error| ResolveFailure::InvalidDependency(error.to_string()))?;
        collect_all_atoms(&reduced, &mut atoms);
    }
    Ok(atoms)
}

fn version_without_revision(version: &str) -> &str {
    version
        .rsplit_once("-r")
        .filter(|(_, revision)| revision.chars().all(|character| character.is_ascii_digit()))
        .map_or(version, |(base, _)| base)
}

/// dep_zapdeps (portage/dep/dep_check.py): the bin of a choice that is not
/// all_available, judged against the tree's vardb: other_installed (every
/// atom has a vardb match), other_installed_some (some atom does),
/// other_installed_any_slot (some atom's cp is installed,
/// `vardb.match(Atom(atom.cp))`) or other. `atoms` are the choice's
/// non-blocker atoms; `vardb_has(atom)` is whether the vardb matches one.
pub(crate) fn unavailable_choice_bin<'a>(
    vardb_has: impl Fn(&Atom) -> bool,
    atoms: impl Iterator<Item = &'a Atom> + Clone,
) -> ChoiceBin {
    let mut all_installed = true;
    let mut some_installed = false;
    for atom in atoms.clone() {
        if vardb_has(atom) {
            some_installed = true;
        } else {
            all_installed = false;
        }
    }
    if all_installed {
        ChoiceBin::OtherInstalled
    } else if some_installed {
        ChoiceBin::OtherInstalledSome
    } else if atoms.into_iter().any(|atom| vardb_has(&cp_only_atom(atom))) {
        ChoiceBin::OtherInstalledAnySlot
    } else {
        ChoiceBin::Other
    }
}

/// dep_check runs `_overlap_dnf` on a dependency string's `|| ( )` groups
/// and passes `minimize_slots=dnf` (dnf: the string was rewritten) to
/// dep_zapdeps (dep_check.py:917, 934), with the groups' atoms keyed by cp
/// and compared by text.
fn string_or_groups(
    or_choices: &[Vec<Vec<DependencyAtom>>],
) -> (Vec<(usize, Vec<Vec<DependencyAtom>>)>, bool) {
    overlap_dnf(
        or_choices,
        |dependency| {
            if dependency.blocker.is_none() {
                vec![dependency.atom.cp()]
            } else {
                Vec::new()
            }
        },
        |dependency| {
            format!(
                "{:?}{}",
                dependency.blocker,
                atom_to_request(&dependency.atom)
            )
        },
    )
}

/// Portage `_overlap_dnf` (portage/dep/dep_check.py) over one dependency
/// string's `|| ( )` groups, each paired with its index in `groups`.
/// "Combine overlapping || groups using disjunctive normal form (DNF), in
/// order to minimize the number of packages chosen to satisfy cases like
/// '|| ( foo bar ) || ( bar baz )' as in bug #632026": groups connected
/// through a shared non-blocker cp form one component (`cp_map`,
/// `overlap_graph`); a component of several groups is deduplicated by its
/// text (`paren_enclose`) and, if more than one group remains, replaced by
/// `_dnf_convert`'s product of their choices (itertools.product order, the
/// last group varying fastest). Groups of only blockers come first, then the
/// components in `overlap_graph` order (their first group's). When no
/// component has two groups the string is returned unchanged, and the bool
/// (dep_check's `dnf = mysplit is not orig_split`, passed to dep_zapdeps as
/// `minimize_slots`) is false.
pub(crate) fn overlap_dnf<T: Clone>(
    groups: &[Vec<Vec<T>>],
    cps_of: impl Fn(&T) -> Vec<String>,
    repr_of: impl Fn(&T) -> String,
) -> (Vec<(usize, Vec<Vec<T>>)>, bool) {
    let unchanged = || groups.iter().cloned().enumerate().collect::<Vec<_>>();
    let group_cps: Vec<Vec<String>> = groups
        .iter()
        .map(|group| group.iter().flatten().flat_map(&cps_of).collect())
        .collect();
    let mut result: Vec<(usize, Vec<Vec<T>>)> = Vec::new();
    let mut cp_order: Vec<&str> = Vec::new();
    let mut cp_groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, cps) in group_cps.iter().enumerate() {
        if cps.is_empty() {
            result.push((index, groups[index].clone()));
            continue;
        }
        for cp in cps {
            let entry = cp_groups.entry(cp.as_str()).or_insert_with(|| {
                cp_order.push(cp.as_str());
                Vec::new()
            });
            entry.push(index);
        }
    }
    let text = |index: usize| -> Vec<Vec<String>> {
        groups[index]
            .iter()
            .map(|branch| branch.iter().map(&repr_of).collect())
            .collect()
    };
    let mut traversed: BTreeSet<&str> = BTreeSet::new();
    let mut overlap = false;
    for cp in &cp_order {
        if traversed.contains(cp) {
            continue;
        }
        let mut component: BTreeSet<usize> = BTreeSet::new();
        let mut stack = vec![*cp];
        while let Some(cp) = stack.pop() {
            traversed.insert(cp);
            for index in &cp_groups[cp] {
                component.insert(*index);
                for other in &group_cps[*index] {
                    if !traversed.contains(other.as_str()) {
                        stack.push(other.as_str());
                    }
                }
            }
        }
        if component.len() < 2 {
            let index = *component.first().expect("a cp belongs to a group");
            result.push((index, groups[index].clone()));
            continue;
        }
        overlap = true;
        let mut seen = Vec::new();
        let mut unique: Vec<usize> = Vec::new();
        for index in component {
            let repr = text(index);
            if !seen.contains(&repr) {
                seen.push(repr);
                unique.push(index);
            }
        }
        if unique.len() == 1 {
            result.push((unique[0], groups[unique[0]].clone()));
            continue;
        }
        let mut product: Vec<Vec<T>> = vec![Vec::new()];
        for index in &unique {
            product = product
                .iter()
                .flat_map(|prefix| {
                    groups[*index].iter().map(move |branch| {
                        let mut combined = prefix.clone();
                        combined.extend(branch.iter().cloned());
                        combined
                    })
                })
                .collect();
        }
        result.push((unique[0], product));
    }
    if overlap {
        (result, true)
    } else {
        (unchanged(), false)
    }
}

/// What `_backtrack_depgraph` shows when backtracking runs out: unless the
/// last run stopped on need_config_change (`config_change`, returned as it
/// is), Backtracker.get_best_run reruns the deepest terminal node: the root
/// node when every step was a mask feedback (_feedback_missing_dep and
/// _feedback_slot_conflict create nodes with terminal=False), else the last
/// _feedback_config node taken before any mask. That run's problems are its
/// missing dependency (`best_run_failure`). `None` when that rule does not
/// decide.
fn best_run_outcome(
    config_change: bool,
    best_run_failure: &mut Option<ResolvePlanOutcome>,
) -> Option<ResolvePlanOutcome> {
    if config_change {
        None
    } else {
        best_run_failure.take()
    }
}

/// The `_feedback_config` side of [`Resolver::resolve_runs`]: the config
/// steps taken and the circular_dependency parameter of the node the next
/// pass runs.
struct ConfigFeedback {
    steps: usize,
    circular_dependency: CircularDependency,
    /// BacktrackParameter.slot_operator_replace_installed: the atoms
    /// `_slot_operator_update_backtrack` records (`abi_reinstalls`), which
    /// `_gen_reinstall_sets` turns into the
    /// `@__auto_slot_operator_replace_installed__` argument.
    replace_atoms: BTreeSet<String>,
    /// BacktrackParameter.slot_operator_mask_built: the binary package
    /// instances `_slot_operator_update_backtrack` masked.
    mask_built: Vec<(String, ResolvedPackageSource)>,
}

/// What dep_zapdeps' promotion loop knows about one choice of its first bin.
pub(crate) struct ChoiceFacts {
    /// cp -> the highest package the choice selects for it.
    pub(crate) cp_map: BTreeMap<String, String>,
    pub(crate) all_installed_slots: bool,
    pub(crate) all_in_graph: bool,
    pub(crate) want_update: bool,
}

/// Portage `dep_zapdeps`' promotion loop over its first bin
/// (preferred_in_graph, aliased by preferred_installed and
/// preferred_any_slot). For each later choice_1, in the bin's original
/// order, and each earlier choice_2, choice_1 moves in front of choice_2
/// when:
/// - choice_1.all_installed_slots and not choice_2.all_installed_slots
///   and not choice_2.want_update (bug 706278: upgrade to a new slot);
/// - its versions of the packages they share only upgrade; or
/// - choice_1.all_in_graph and not choice_2.all_in_graph, unless that
///   only downgrades a shared package.
pub(crate) fn promote_preferred_choices<T>(
    choices: Vec<(usize, T)>,
    facts: impl Fn(&T) -> ChoiceFacts,
) -> Vec<(usize, T)> {
    // Each choice's facts are computed once and move with it.
    let mut choices: Vec<(usize, T, ChoiceFacts)> = choices
        .into_iter()
        .map(|(index, choice)| {
            let facts = facts(&choice);
            (index, choice, facts)
        })
        .collect();
    let originals: Vec<usize> = choices.iter().skip(1).map(|(index, ..)| *index).collect();
    for choice_1 in originals {
        let position_1 = choices
            .iter()
            .position(|(index, ..)| *index == choice_1)
            .expect("choice present");
        let promote_before = choices[..position_1]
            .iter()
            .position(|(_, _, facts_2)| promotes(&choices[position_1].2, facts_2));
        if let Some(position_2) = promote_before {
            let moved = choices.remove(position_1);
            choices.insert(position_2, moved);
        }
    }
    choices
        .into_iter()
        .map(|(index, choice, _)| (index, choice))
        .collect()
}

/// Whether dep_zapdeps' promotion loop moves choice_1 in front of choice_2
/// (dep_check.py:771-805).
fn promotes(facts_1: &ChoiceFacts, facts_2: &ChoiceFacts) -> bool {
    if facts_1.all_installed_slots && !facts_2.all_installed_slots && !facts_2.want_update {
        return true;
    }
    let mut has_upgrade = false;
    let mut has_downgrade = false;
    for (cp, version_1) in &facts_1.cp_map {
        if let Some(version_2) = facts_2.cp_map.get(cp) {
            match crate::version::cpv_cmp(version_1, version_2) {
                std::cmp::Ordering::Greater => has_upgrade = true,
                std::cmp::Ordering::Less => has_downgrade = true,
                std::cmp::Ordering::Equal => {}
            }
        }
    }
    (has_upgrade && !has_downgrade)
        || (facts_1.all_in_graph && !facts_2.all_in_graph && !(has_downgrade && !has_upgrade))
}

/// `Atom(atom.cp)`: the atom's category and package with nothing else.
fn cp_only_atom(atom: &Atom) -> Atom {
    Atom {
        blocker: None,
        operator: None,
        category: atom.category.clone(),
        package: atom.package.clone(),
        version: None,
        slot: None,
        use_deps: None,
        repo: None,
        build_id: None,
    }
}

fn cached_matches(
    cache: &RefCell<HashMap<Atom, Rc<[String]>>>,
    db: &PackageDb,
    atom: &Atom,
) -> Rc<[String]> {
    if let Some(matches) = cache.borrow().get(atom) {
        return Rc::clone(matches);
    }
    let matches: Rc<[String]> = db.match_atom(atom).into();
    cache.borrow_mut().insert(atom.clone(), Rc::clone(&matches));
    matches
}

pub(crate) fn package_slot_key(db: &PackageDb, cpv: &str) -> SlotKey {
    let (cp, _) = crate::version::split_cpv(cpv);
    let slot = db
        .metadata(cpv)
        .and_then(|metadata| metadata.slot.clone())
        .unwrap_or_else(|| "0".to_string());
    (cp, slot)
}

fn package_slot_identity(db: &PackageDb, cpv: &str) -> (String, String) {
    let metadata = db.metadata(cpv);
    let slot = metadata
        .and_then(|metadata| metadata.slot.clone())
        .unwrap_or_else(|| "0".to_string());
    let sub_slot = metadata
        .and_then(|metadata| metadata.sub_slot.clone())
        .unwrap_or_else(|| slot.clone());
    (slot, sub_slot)
}

/// How a blocker atom counts when a dependency expression is evaluated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockerTruth {
    /// Satisfied only when its atom matches nothing.
    AtomAbsent,
    /// Never satisfied: `portage.dep.dep_check.dep_wordreduce` reduces
    /// every `!atom` token to False, so an `|| ( )` group is satisfied
    /// only through a choice of plain atoms.
    Unsatisfied,
    /// Always satisfied: `dep_zapdeps` skips blocker atoms when it asks
    /// whether a choice's packages are available (`all_available`).
    Ignored,
}

/// Evaluates a USE-reduced package dependency expression against a concrete
/// package database. Sequences require every term; `||` groups require one
/// complete branch. `blockers` says how a blocker counts.
/// Whether `nodes` hold when an atom is satisfied by a match in any of
/// `packages`.
fn dependency_nodes_satisfied(
    nodes: &[Dep],
    packages: &[&PackageDb],
    blockers: BlockerTruth,
) -> Result<bool, ResolveFailure> {
    let mut iter = nodes.iter();
    while let Some(node) = iter.next() {
        let satisfied = match node {
            Dep::Token(token) if token == "||" => {
                let Some(Dep::Group(choices)) = iter.next() else {
                    return Err(ResolveFailure::InvalidDependency(
                        "|| without a choice group".to_string(),
                    ));
                };
                let mut any = false;
                for choice in choices {
                    if dependency_node_satisfied(choice, packages, blockers)? {
                        any = true;
                        break;
                    }
                }
                any
            }
            Dep::Token(_) => dependency_node_satisfied(node, packages, blockers)?,
            Dep::Group(inner) => dependency_nodes_satisfied(inner, packages, blockers)?,
        };
        if !satisfied {
            return Ok(false);
        }
    }
    Ok(true)
}

fn dependency_node_satisfied(
    node: &Dep,
    packages: &[&PackageDb],
    blockers: BlockerTruth,
) -> Result<bool, ResolveFailure> {
    match node {
        Dep::Token(token) => {
            let (atom, blocker) = parse_dep_token(token)?;
            if blocker.is_some() {
                match blockers {
                    BlockerTruth::Unsatisfied => return Ok(false),
                    BlockerTruth::Ignored => return Ok(true),
                    BlockerTruth::AtomAbsent => {}
                }
            }
            let matched = packages
                .iter()
                .any(|db| package_matches_atom_set(db, &atom));
            Ok(if blocker.is_some() { !matched } else { matched })
        }
        Dep::Group(inner) => dependency_nodes_satisfied(inner, packages, blockers),
    }
}

fn package_matches_atom_set(db: &PackageDb, atom: &Atom) -> bool {
    let mut bare = atom.clone();
    bare.blocker = None;
    !db.match_atom(&bare).is_empty()
}

/// The dependency priority ranges `_serialize_tasks` retries leaf
/// selection with (research/portage/lib/_emerge/DepPriorityNormalRange.py
/// and DepPrioritySatisfiedRange.py). Each level names the priorities it
/// ignores; `digraph.child_nodes(node, ignore_priority)` keeps an edge when
/// any of its priorities is not ignored. diverge never records an
/// `optional` priority, so the `_ignore_optional` levels ignore nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PriorityRange {
    Normal,
    Satisfied,
}

/// One entry of a range's `ignore_priority` tuple; `None` ignores nothing.
type IgnoreLevel = Option<(PriorityRange, usize)>;

impl PriorityRange {
    /// `SOFT` (both ranges: `_ignore_optional`).
    fn soft(self) -> usize {
        1
    }

    /// `MEDIUM_POST`: the first level of find_smallest_cycle's search.
    fn medium_post(self) -> usize {
        match self {
            Self::Normal => 2,
            Self::Satisfied => 3,
        }
    }

    /// `MEDIUM_SOFT` (`ignore_medium_soft`).
    fn medium_soft(self) -> usize {
        match self {
            Self::Normal => 2,
            Self::Satisfied => 6,
        }
    }

    /// `MEDIUM` (`ignore_medium`).
    fn medium(self) -> usize {
        match self {
            Self::Normal => 3,
            Self::Satisfied => 7,
        }
    }

    fn level(self, index: usize) -> IgnoreLevel {
        (index > 0).then_some((self, index))
    }

    /// `ignore_priority[level](priority)` of DepPriorityNormalRange and
    /// DepPrioritySatisfiedRange as written
    /// (_emerge/DepPriorityNormalRange.py:20-58,
    /// _emerge/DepPrioritySatisfiedRange.py:27-129).
    fn ignores(self, level: usize, priority: &EdgePriority) -> bool {
        let EdgePriority {
            buildtime,
            buildtime_slot_op,
            runtime,
            runtime_post,
            runtime_slot_op,
            optional,
            satisfied,
            cross,
        } = *priority;
        match (self, level) {
            (_, 0) => false,
            // _ignore_optional
            (_, 1) => optional,
            // _ignore_runtime_post
            (Self::Normal, 2) => optional || runtime_post,
            // _ignore_runtime
            (Self::Normal, _) => !(runtime_slot_op && !cross) && (optional || !buildtime),
            // _ignore_satisfied_runtime_post
            (Self::Satisfied, 2) => {
                optional || (satisfied && !buildtime && !runtime && runtime_post)
            }
            // _ignore_runtime_post
            (Self::Satisfied, 3) => optional || (!buildtime && !runtime && runtime_post),
            // _ignore_satisfied_runtime
            (Self::Satisfied, 4) => optional || (!buildtime && (!runtime || satisfied)),
            // _ignore_satisfied_buildtime
            (Self::Satisfied, 5) => optional || (!buildtime_slot_op && satisfied),
            // _ignore_satisfied_buildtime_slot_op
            (Self::Satisfied, 6) => optional || satisfied || (!buildtime && !runtime),
            // _ignore_runtime
            (Self::Satisfied, _) => {
                (!runtime_slot_op || satisfied || cross) && (satisfied || optional || !buildtime)
            }
        }
    }
}

/// The DepPriority attributes the ignore functions read, for one edge
/// (`depgraph._add_pkg_deps` and `_add_pkg_dep_string`,
/// depgraph.py:4268-4306, 4551-4584).
#[derive(Debug, Clone, Copy)]
struct EdgePriority {
    buildtime: bool,
    buildtime_slot_op: bool,
    runtime: bool,
    runtime_post: bool,
    runtime_slot_op: bool,
    /// `optional=(pkg.built or ignore_depend_deps)` for DEPEND and BDEPEND.
    optional: bool,
    satisfied: bool,
    cross: bool,
}

/// An uninstall task `depgraph._validate_blockers` adds to the digraph for
/// a blocker an uninstall resolves ("Enforce correct merge order with a hard
/// dep": `digraph.addnode(uninst_task, inst_task,
/// priority=BlockerDepPriority.instance)`), recorded in
/// `_blocker_uninstalls` in blocker order.
#[derive(Clone)]
struct UninstallTask {
    /// Where the blocker that created the task stands in
    /// `_blocker_parents`: (owner is an installed package outside the
    /// graph, position of the owner in the `_dep_stack` pop order).
    blocker_order: (bool, usize),
    /// The packages whose merge waits for the uninstall (its digraph
    /// parents).
    owners: Vec<String>,
    /// The `[uninstall]` entry, or `None` for a task `_serialize_tasks`
    /// refuses to schedule (see `GraphBuilder::serialize_refusal`); its
    /// owners then wait until it is dropped.
    item: Option<ResolverPlanItem>,
    /// For a refused task: the installed package and why it is refused.
    refusal: Option<(String, Refusal)>,
    /// For a task refused as `FinalGraph`: the `[uninstall]` entry the
    /// first, incomplete serialization schedules when `_serialize_tasks`
    /// does not retry in complete mode (see `settle_first_pass_tasks`).
    first_pass_item: Option<ResolverPlanItem>,
    /// The merge in the uninstalled package's slot. When `_serialize_tasks`
    /// pops it, "The package will be replaced by this one, so remove the
    /// corresponding Uninstall task if necessary" (depgraph.py:10345-10377):
    /// the task leaves the graph, and a scheduled one lists the blockers it
    /// solves after that merge (:10381-10388).
    replaced_by: Option<String>,
}

/// `GraphBuilder::replaced_owner_task`.
struct ReplacedOwnerTask<'a> {
    blocker: &'a Atom,
    blocked: Vec<String>,
    strong: bool,
    replacement: String,
}

/// The uninstalls the blockers need, as `GraphBuilder::blocker_uninstalls`
/// plans them.
struct BlockerUninstalls {
    /// The uninstall tasks of the serialization, in `_blocker_uninstalls`
    /// order.
    tasks: Vec<UninstallTask>,
    /// The unsolvable blockers, with the failure each one reports.
    unsolved: Vec<UnsolvedBlocker>,
}

impl UninstallTask {
    /// A task the first serialization would schedule for a package only the
    /// completed graph keeps (see `GraphBuilder::retried_complete`).
    fn retried_away(&self) -> bool {
        matches!(&self.refusal, Some((_, Refusal::FinalGraph)))
    }

    fn retried_away_for(&self, installed: &str) -> bool {
        matches!(&self.refusal, Some((cpv, Refusal::FinalGraph)) if cpv == installed)
    }
}

/// One entry of the serialized merge list.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OrderStep {
    Package(String),
    /// The `UninstallTask` at this index.
    Uninstall(usize),
    /// The blocker of the scheduled `UninstallTask` at this index, solved
    /// by the merge that replaced its package (`replaced_by`).
    SolvedBlocker(usize),
}

/// Why a pass's graph could not be serialized (`GraphBuilder::finish`).
struct SerializeFailure {
    failure: ResolveFailure,
    /// For unsolvable blockers: what `_serialize_tasks` still produces (the
    /// merges, then the blockers).
    blocked: Option<Box<BlockedSerialization>>,
    /// For a cycle no priority level breaks: the circular_dependency
    /// `_serialize_tasks` records (see [`circular_dependency_feedback`]).
    circular_dependency: Option<CircularDependency>,
}

impl From<ResolveFailure> for SerializeFailure {
    fn from(failure: ResolveFailure) -> Self {
        Self {
            failure,
            blocked: None,
            circular_dependency: None,
        }
    }
}

/// The serialized merge list and the uninstall tasks `_serialize_tasks`
/// dropped on the way (`ignored_uninstall_tasks`, by index).
struct Serialized {
    steps: Vec<OrderStep>,
    dropped: Vec<usize>,
}

impl Serialized {
    /// The packages of the merge list, in order.
    fn packages(self) -> Vec<String> {
        self.steps
            .into_iter()
            .filter_map(|step| match step {
                OrderStep::Package(cpv) => Some(cpv),
                OrderStep::Uninstall(_) | OrderStep::SolvedBlocker(_) => None,
            })
            .collect()
    }
}

/// A blocker's atom without its `!` and USE deps (what a package must
/// match before its USE is read), and without its `!` only, when it has USE
/// deps.
struct BlockerAtoms {
    structural: Atom,
    with_use: Option<Atom>,
}

impl BlockerAtoms {
    fn new(blocker: &Atom) -> Self {
        let mut bare = blocker.clone();
        bare.blocker = None;
        let mut structural = bare.clone();
        structural.use_deps = None;
        Self {
            structural,
            with_use: blocker.use_deps.is_some().then_some(bare),
        }
    }
}

/// Where an uninstall task stands in `_serialize_tasks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UninstallState {
    /// In the graph, a child of its owners.
    Pending,
    /// In `scheduled_uninstalls`: the parent of its owners, selected once
    /// they are merged.
    Scheduled,
    /// Selected, or dropped (`ignored_uninstall_tasks`).
    Gone,
}

/// The number of distinct `IgnoreLevel`s `_serialize_tasks` reads: NONE,
/// DepPriorityNormalRange 1..=MEDIUM and DepPrioritySatisfiedRange
/// 1..=MEDIUM.
const IGNORE_LEVELS: usize = 11;

/// The bit of an edge's kept-levels mask that stands for `ignore`.
fn ignore_level_bit(ignore: IgnoreLevel) -> usize {
    match ignore {
        None => 0,
        Some((PriorityRange::Normal, level)) => level,
        Some((PriorityRange::Satisfied, level)) => PriorityRange::Normal.medium() + level,
    }
}

/// Every `IgnoreLevel` with its bit, NONE first.
fn ignore_levels() -> impl Iterator<Item = IgnoreLevel> {
    std::iter::once(None)
        .chain((1..=PriorityRange::Normal.medium()).map(|index| PriorityRange::Normal.level(index)))
        .chain(
            (1..=PriorityRange::Satisfied.medium())
                .map(|index| PriorityRange::Satisfied.level(index)),
        )
}

/// The part of the merge graph `_serialize_tasks` still has to pop.
///
/// Nodes are numbered in `BTreeSet` order of their cpvs, so iterating ids
/// in ascending order is iterating the cpvs in order. Each edge carries the
/// set of ignore levels that keep it (`digraph.child_nodes(node,
/// ignore_priority)` keeps an edge when any of its priorities is not
/// ignored), and `kept_children` counts, per node and level, the kept
/// children still remaining, which is what `leaf_nodes` tests.
struct OrderGraph<'a> {
    names: Vec<&'a GraphNode>,
    /// Each node's children among the nodes (a self edge included), in id
    /// order, with the mask of levels that keep the edge.
    children: Vec<Vec<(usize, u16)>>,
    /// Each node's parents among the nodes, in id order, with the same mask.
    parents: Vec<Vec<(usize, u16)>>,
    remaining: Vec<bool>,
    remaining_count: usize,
    /// Per node and level: the remaining children the level keeps.
    kept_children: Vec<[u32; IGNORE_LEVELS]>,
    uninstalls: &'a [UninstallTask],
    /// Each task's owners that are nodes.
    uninstall_owners: Vec<Vec<usize>>,
    /// Each task's `replaced_by` merge, when it is a node.
    uninstall_replacements: Vec<Option<usize>>,
    uninstall_state: Vec<UninstallState>,
}

impl<'a> OrderGraph<'a> {
    fn new(
        nodes: &'a BTreeSet<GraphNode>,
        edges: &DependencyEdges,
        uninstalls: &'a [UninstallTask],
        inputs: &SerializeInputs<'_>,
    ) -> Self {
        let names: Vec<&GraphNode> = nodes.iter().collect();
        let ids: HashMap<&GraphNode, usize> = names
            .iter()
            .enumerate()
            .map(|(id, node)| (*node, id))
            .collect();
        // The uninstall tasks' owners and replacements are merges.
        let merge_id = |cpv: &String| ids.get(&PackageInstance::available(cpv.clone())).copied();
        let levels: Vec<IgnoreLevel> = ignore_levels().collect();
        let mut children: Vec<Vec<(usize, u16)>> = vec![Vec::new(); names.len()];
        let mut parents: Vec<Vec<(usize, u16)>> = vec![Vec::new(); names.len()];
        for (owner, owner_name) in names.iter().enumerate() {
            for (dependency, priorities) in edges.get(*owner_name).into_iter().flatten() {
                let Some(&child) = ids.get(dependency) else {
                    continue;
                };
                let mut mask = 0u16;
                for ignore in &levels {
                    let kept = priorities.iter().any(|priority| {
                        ignore.is_none_or(|(range, level)| {
                            !range.ignores(level, &edge_priority(owner_name, priority, inputs))
                        })
                    });
                    if kept {
                        mask |= 1 << ignore_level_bit(*ignore);
                    }
                }
                if mask != 0 {
                    children[owner].push((child, mask));
                    parents[child].push((owner, mask));
                }
            }
        }
        for list in &mut parents {
            list.sort_unstable();
        }
        let kept_children = children
            .iter()
            .map(|list| {
                let mut counts = [0u32; IGNORE_LEVELS];
                for (_, mask) in list {
                    for (bit, count) in counts.iter_mut().enumerate() {
                        *count += u32::from(mask >> bit & 1);
                    }
                }
                counts
            })
            .collect();
        let uninstall_owners = uninstalls
            .iter()
            .map(|task| task.owners.iter().filter_map(merge_id).collect())
            .collect();
        let uninstall_replacements = uninstalls
            .iter()
            .map(|task| task.replaced_by.as_ref().and_then(merge_id))
            .collect();
        Self {
            uninstall_replacements,
            remaining: vec![true; names.len()],
            remaining_count: names.len(),
            names,
            children,
            parents,
            kept_children,
            uninstalls,
            uninstall_owners,
            uninstall_state: vec![UninstallState::Pending; uninstalls.len()],
        }
    }

    /// Takes the node out of the graph (`mygraph.remove(node)`).
    fn remove(&mut self, id: usize) {
        if !std::mem::replace(&mut self.remaining[id], false) {
            return;
        }
        self.remaining_count -= 1;
        for &(parent, mask) in &self.parents[id] {
            for (bit, count) in self.kept_children[parent].iter_mut().enumerate() {
                *count -= u32::from(mask >> bit & 1);
            }
        }
    }

    fn kept(&self, owner: usize, dependency: usize, ignore: IgnoreLevel) -> bool {
        let bit = ignore_level_bit(ignore);
        self.children[owner]
            .binary_search_by_key(&dependency, |(child, _)| *child)
            .is_ok_and(|index| self.children[owner][index].1 >> bit & 1 == 1)
    }

    /// `mygraph.child_nodes(node, ignore_priority)` among `within` (a
    /// self edge, as in a virtual's own cycle, included).
    fn children(
        &self,
        id: usize,
        ignore: IgnoreLevel,
        within: impl Fn(usize) -> bool,
    ) -> Vec<usize> {
        let bit = ignore_level_bit(ignore);
        self.children[id]
            .iter()
            .filter(|(child, mask)| mask >> bit & 1 == 1 && within(*child))
            .map(|(child, _)| *child)
            .collect()
    }

    /// No remaining child is kept at `ignore`.
    fn is_leaf(&self, id: usize, ignore: IgnoreLevel) -> bool {
        self.kept_children[id][ignore_level_bit(ignore)] == 0
    }

    /// `mygraph.parent_nodes(node, ignore_priority)`. A scheduled uninstall
    /// is the parent of its owners ("Reverse the parent -> uninstall edges",
    /// `mygraph.add(blocked_pkg, uninst_task, ...)`, depgraph.py:10223-10232)
    /// and of the merge in its slot (`mygraph.add(slot_node, uninst_task,
    /// ...)`, :10244-10252); those BlockerDepPriority edges are never ignored
    /// (`priority.__class__ is not DepPriority`, DepPriorityNormalRange.py:26,
    /// DepPrioritySatisfiedRange.py:30).
    fn has_parent(&self, id: usize, ignore: IgnoreLevel) -> bool {
        let bit = ignore_level_bit(ignore);
        self.parents[id]
            .iter()
            .any(|(parent, mask)| self.remaining[*parent] && mask >> bit & 1 == 1)
            || self
                .uninstall_owners
                .iter()
                .zip(&self.uninstall_replacements)
                .zip(&self.uninstall_state)
                .any(|((owners, replacement), state)| {
                    *state == UninstallState::Scheduled
                        && (owners.contains(&id) || *replacement == Some(id))
                })
    }

    /// The package still has a pending uninstall task as a child. Its
    /// BlockerDepPriority edge is no plain DepPriority, so no level of
    /// DepPriorityNormalRange or DepPrioritySatisfiedRange ignores it.
    fn waits_for_uninstall(&self, id: usize) -> bool {
        self.uninstall_owners
            .iter()
            .zip(&self.uninstall_state)
            .any(|(owners, state)| *state == UninstallState::Pending && owners.contains(&id))
    }

    /// The scheduled uninstall tasks whose owners are all merged. A task
    /// whose package a merge replaces also waits for that merge ("a merge
    /// node will render an uninstall node unnecessary (due to occupying the
    /// same SLOT)": `mygraph.add(slot_node, uninst_task)`,
    /// depgraph.py:10240-10252), which then removes it.
    fn ready_uninstalls(&self) -> Vec<usize> {
        self.uninstall_owners
            .iter()
            .zip(&self.uninstall_state)
            .enumerate()
            .filter(|(index, (owners, state))| {
                **state == UninstallState::Scheduled
                    && !owners
                        .iter()
                        .chain(&self.uninstall_replacements[*index])
                        .any(|owner| self.remaining[*owner])
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// `parent in mergeable_nodes and gather_deps(ignore_uninst_or_med_soft,
    /// mergeable_nodes, set(), parent)` (depgraph.py:10198-10201,
    /// 9670-9698): `mergeable_nodes` are the leaves at `ignore_uninst_or_med`
    /// (:10037), which also ignores the uninstall-task edges
    /// (BlockerDepPriority, :9700-9708); every node reachable from `start`
    /// through the edges `ignore_uninst_or_med_soft` keeps must be one.
    fn gather_deps(&self, start: usize, medium: IgnoreLevel, medium_soft: IgnoreLevel) -> bool {
        let mut selected: BTreeSet<usize> = BTreeSet::new();
        let mut stack = vec![start];
        while let Some(node) = stack.pop() {
            if selected.contains(&node) {
                continue;
            }
            if !self.is_leaf(node, medium) {
                return false;
            }
            stack.extend(self.children(node, medium_soft, |id| self.remaining[id]));
            selected.insert(node);
        }
        true
    }

    /// _serialize_tasks' uninstall selection ("An Uninstall task needs to
    /// be executed in order to avoid conflict if possible"): among the
    /// pending tasks in `_blocker_uninstalls` order, skipping refused ones,
    /// the one whose parents' remaining dependencies (`parent_deps`, the
    /// task plus `child_nodes(parent, ignore_uninst_or_med_soft)`) are
    /// fewest, with a parent in `get_nodes(ignore_uninst_or_med)`; a task
    /// with one is taken at once.
    fn select_uninstall(&self, range: PriorityRange) -> Option<usize> {
        let medium_soft = range.level(range.medium_soft());
        let medium = range.level(range.medium());
        let mut best: Option<(usize, usize)> = None;
        for (index, (task, state)) in self
            .uninstalls
            .iter()
            .zip(&self.uninstall_state)
            .enumerate()
        {
            if *state != UninstallState::Pending || task.refusal.is_some() {
                continue;
            }
            let mut parent_deps: BTreeSet<usize> = BTreeSet::new();
            let mut mergeable_parent = false;
            let mut no_better = false;
            for &owner in self.uninstall_owners[index]
                .iter()
                .filter(|owner| self.remaining[**owner])
            {
                parent_deps.extend(self.children(owner, medium_soft, |id| self.remaining[id]));
                if best.is_some_and(|(_, min)| 1 + parent_deps.len() >= min) {
                    no_better = true;
                    break;
                }
                if self.gather_deps(owner, medium, medium_soft) {
                    mergeable_parent = true;
                }
            }
            if no_better || !mergeable_parent {
                continue;
            }
            let count = 1 + parent_deps.len();
            if best.is_none_or(|(_, min)| count < min) {
                best = Some((index, count));
            }
            if count == 1 {
                break;
            }
        }
        best.map(|(index, _)| index)
    }

    /// The remaining nodes.
    fn remaining_names(&self) -> BTreeSet<GraphNode> {
        (0..self.names.len())
            .filter(|id| self.remaining[*id])
            .map(|id| self.names[id].clone())
            .collect()
    }
}

/// The DepPriority of one of the owner's edges to a dependency.
fn edge_priority(
    owner: &GraphNode,
    priority: &DependencyPriority,
    inputs: &SerializeInputs<'_>,
) -> EdgePriority {
    let buildtime = priority.kind.is_build();
    let runtime = priority.kind == DependencyKind::Rdepend;
    EdgePriority {
        buildtime,
        buildtime_slot_op: buildtime && priority.slot_operator,
        runtime,
        runtime_post: priority.kind == DependencyKind::Pdepend,
        runtime_slot_op: runtime && priority.slot_operator,
        optional: buildtime && inputs.built.contains(owner),
        satisfied: priority.satisfied,
        cross: inputs.cross,
    }
}

/// The graph `_serialize_tasks` orders (`GraphBuilder::serialize_graph`).
struct SerializeGraph {
    ordering: OrderingGraph,
    /// See `GraphBuilder::serialization_order`.
    insertion: BTreeMap<GraphNode, usize>,
    /// The selected packages and the nomerge nodes.
    nodes: BTreeSet<GraphNode>,
    /// The built packages: the nomerge nodes and the selected binary
    /// packages.
    built: BTreeSet<GraphNode>,
    /// Each node's `Package.__hash__` (`Resolver::package_hash`).
    hashes: BTreeMap<GraphNode, i64>,
}

/// What `_serialize_tasks` reads besides the graph: the order `leaf_nodes`
/// lists nodes in (`insertion`, see `serialization_order`), `--tree`,
/// whether the root is cross, the built packages and each node's
/// `Package.__hash__` (for the order Python iterates sets of nodes in).
struct SerializeInputs<'a> {
    insertion: &'a BTreeMap<GraphNode, usize>,
    tree_mode: bool,
    cross: bool,
    built: &'a BTreeSet<GraphNode>,
    hashes: &'a BTreeMap<GraphNode, i64>,
}

/// Each node's place in the order `leaf_nodes` lists nodes in: by
/// `insertion` rank, then by cpv (a node without a rank goes last).
struct NodeRanks {
    /// Per id, its `insertion` rank.
    rank: Vec<usize>,
    /// Per id, its position in `by_rank`.
    position: Vec<usize>,
    /// The ids in that order.
    by_rank: Vec<usize>,
}

impl NodeRanks {
    fn new(graph: &OrderGraph<'_>, inputs: &SerializeInputs<'_>) -> Self {
        let rank: Vec<usize> = graph
            .names
            .iter()
            .map(|cpv| inputs.insertion.get(*cpv).copied().unwrap_or(usize::MAX))
            .collect();
        let mut by_rank: Vec<usize> = (0..graph.names.len()).collect();
        by_rank.sort_by_key(|id| (rank[*id], *id));
        let mut position = vec![0; by_rank.len()];
        for (index, id) in by_rank.iter().enumerate() {
            position[*id] = index;
        }
        Self {
            rank,
            position,
            by_rank,
        }
    }

    fn sort(&self, ids: &mut [usize]) {
        ids.sort_by_key(|id| self.position[*id]);
    }
}

/// Orders the merge graph the way `depgraph._serialize_tasks` pops it
/// (depgraph.py:9710-10331). Each of `uninstalls` keeps its owners from
/// merging until it is scheduled, dropped, or removed by the merge that
/// replaces its package; a scheduled one is listed once they are merged. Returns a circular-dependency
/// error when no priority level frees a node.
///
/// Each iteration, as written:
/// - with asap nodes pending (`prefer_asap and asap_nodes`), the first one
///   that is a leaf at DepPrioritySatisfiedRange SOFT..MEDIUM_SOFT;
/// - otherwise the leaves at DepPriorityNormalRange NONE..MEDIUM_SOFT: all of
///   them when there is one, or at NONE outside --tree with no asap nodes;
///   else one with an asap parent (through edges ignore_medium_soft keeps),
///   then one with any parent, else the next level;
/// - then find_smallest_cycle over the leaves at each range's ignore_medium
///   (DepPriorityNormalRange, the asap range, DepPrioritySatisfiedRange once
///   drop_satisfied is set);
/// - then an uninstall task, then the root nodes, then drop_satisfied, then
///   dropping an uninstall task, before the circular dependency.
///
/// The replacement_portage special case (`gather_deps` and
/// find_smallest_cycle's blocked_nodes, depgraph.py:9680-9691, 9865-9877) is
/// not ported: it needs sys-apps/portage installed in the running root, and
/// diverge resolves only the configured root.
fn topological_order(
    nodes: &BTreeSet<GraphNode>,
    edges: &DependencyEdges,
    uninstalls: &[UninstallTask],
    inputs: &SerializeInputs<'_>,
) -> Result<Serialized, SerializeFailure> {
    if let Some(cycle) = virtual_runtime_cycle(nodes, edges) {
        return Err(ResolveFailure::CircularDependency(cycle_cpvs(cycle)).into());
    }
    let mut graph = OrderGraph::new(nodes, edges, uninstalls, inputs);
    let ranks = NodeRanks::new(&graph, inputs);
    // get_nodes: mygraph.leaf_nodes(ignore_priority) in digraph order. A
    // package with a pending uninstall task as a child is no leaf.
    let get_nodes = |graph: &OrderGraph, ignore: IgnoreLevel| -> Vec<usize> {
        ranks
            .by_rank
            .iter()
            .copied()
            .filter(|id| {
                graph.remaining[*id]
                    && graph.is_leaf(*id, ignore)
                    && !graph.waits_for_uninstall(*id)
            })
            .collect()
    };
    let satisfied_medium_soft =
        PriorityRange::Satisfied.level(PriorityRange::Satisfied.medium_soft());

    let mut emitted = Vec::new();
    let mut dropped = Vec::new();
    let mut asap_nodes: Vec<usize> = Vec::new();
    let mut prefer_asap = true;
    let mut drop_satisfied = false;

    while graph.remaining_count > 0 || graph.uninstall_state.contains(&UninstallState::Scheduled) {
        let asap_range = prefer_asap && !asap_nodes.is_empty();
        let priority_range = if asap_range {
            PriorityRange::Satisfied
        } else {
            PriorityRange::Normal
        };
        let mut selected: Vec<usize> = Vec::new();
        let mut ignore_priority: IgnoreLevel = None;
        let mut cycle_group: Option<BTreeSet<usize>> = None;

        // A scheduled uninstall whose owners are merged is a leaf at every
        // level; at NONE "If there is a mixture of merges and uninstalls, do
        // the uninstalls first", popped together.
        let ready = graph.ready_uninstalls();
        if !asap_range && !ready.is_empty() {
            for index in ready {
                graph.uninstall_state[index] = UninstallState::Gone;
                emitted.push(OrderStep::Uninstall(index));
            }
            prefer_asap = true;
            drop_satisfied = false;
            continue;
        }

        if asap_range {
            // "ASAP nodes are merged before their soft deps."
            asap_nodes.retain(|id| graph.remaining[*id]);
            'levels: for index in priority_range.soft()..=priority_range.medium_soft() {
                ignore_priority = priority_range.level(index);
                for (position, id) in asap_nodes.iter().enumerate() {
                    if graph.is_leaf(*id, ignore_priority) && !graph.waits_for_uninstall(*id) {
                        selected = vec![asap_nodes.remove(position)];
                        break 'levels;
                    }
                }
            }
        }

        if selected.is_empty() && !(prefer_asap && !asap_nodes.is_empty()) {
            for index in 0..=priority_range.medium_soft() {
                ignore_priority = priority_range.level(index);
                let nodes = get_nodes(&graph, ignore_priority);
                if nodes.is_empty() {
                    continue;
                }
                if nodes.len() == 1 || (index == 0 && asap_nodes.is_empty() && !inputs.tree_mode) {
                    // "Greedily pop all of these nodes since no relationship
                    // has been ignored."
                    selected = nodes;
                    break;
                }
                // "For optimal merge order: Only pop one node. Removing a
                // root node (node without a parent) will not produce a leaf
                // node, so avoid it."
                let asap_parent = |id: usize| {
                    graph.parents[id].iter().any(|(parent, _)| {
                        graph.remaining[*parent]
                            && asap_nodes.contains(parent)
                            && graph.kept(*parent, id, satisfied_medium_soft)
                    })
                };
                let chosen = if asap_nodes.is_empty() {
                    None
                } else {
                    nodes.iter().find(|id| asap_parent(**id))
                }
                .or_else(|| nodes.iter().find(|id| graph.has_parent(**id, None)));
                if let Some(chosen) = chosen {
                    selected = vec![*chosen];
                    break;
                }
            }
        }

        if selected.is_empty() {
            let mut ranges = vec![PriorityRange::Normal];
            if priority_range != PriorityRange::Normal {
                ranges.push(priority_range);
            }
            if drop_satisfied && priority_range != PriorityRange::Satisfied {
                ranges.push(PriorityRange::Satisfied);
            }
            for local_range in ranges {
                let mergeable = get_nodes(&graph, local_range.level(local_range.medium()));
                if mergeable.is_empty() {
                    continue;
                }
                // "Sort nodes for deterministic results": `nodes =
                // sorted(nodes)` (depgraph.py:9879-9880) for the asap nodes
                // too, with Package.__lt__ (cp, then vercmp).
                let mut starts = if prefer_asap && !asap_nodes.is_empty() {
                    asap_nodes.clone()
                } else {
                    mergeable.clone()
                };
                starts.sort_by(|left, right| {
                    crate::version::cpv_cmp(&graph.names[*left].cpv, &graph.names[*right].cpv)
                });
                let mut is_mergeable = vec![false; graph.names.len()];
                for id in &mergeable {
                    is_mergeable[*id] = true;
                }
                let (group, ignore) =
                    find_smallest_cycle(&graph, &is_mergeable, starts, local_range, &ranks);
                ignore_priority = ignore;
                if let Some(group) = group {
                    cycle_group = Some(group);
                    break;
                }
            }
            match &cycle_group {
                None if prefer_asap && !asap_nodes.is_empty() => {
                    // "We failed to find any asap nodes to merge, so ignore
                    // them for the next iteration."
                    prefer_asap = false;
                    continue;
                }
                None => {}
                Some(group) => {
                    // "runtime cycle leaf": a leaf of the cycle's own
                    // subgraph is selected alone.
                    let mut members: Vec<usize> = group.iter().copied().collect();
                    ranks.sort(&mut members);
                    selected = match members.iter().find(|id| {
                        graph
                            .children(**id, None, |child| group.contains(&child))
                            .is_empty()
                    }) {
                        Some(leaf) => vec![*leaf],
                        None => members,
                    };
                }
            }
        }

        if !selected.is_empty() && ignore_priority.is_some() {
            // "Try to merge neglected medium_post deps as soon as possible if
            // they're not satisfied by installed packages" (bug #180045).
            for node in &selected {
                for child in medium_post_children(&graph, *node, inputs, &ranks) {
                    if selected.contains(&child) || asap_nodes.contains(&child) {
                        continue;
                    }
                    // "Merge PDEPEND asap for bug #180045."
                    asap_nodes.push(child);
                }
            }
        }

        if selected.len() > 1
            && let Some(group) = &cycle_group
        {
            selected = order_runtime_cycle(&graph, group, &ranks);
        }

        if selected.is_empty() {
            // "An Uninstall task needs to be executed in order to avoid
            // conflict if possible."
            let uninstall_range = if drop_satisfied {
                PriorityRange::Satisfied
            } else {
                PriorityRange::Normal
            };
            if let Some(index) = graph.select_uninstall(uninstall_range) {
                // "Reverse the parent -> uninstall edges since we want to do
                // the uninstall after blocking packages have been merged on
                // top of it", then "Reset the state variables for leaf node
                // selection and continue trying to select leaf nodes."
                graph.uninstall_state[index] = UninstallState::Scheduled;
                prefer_asap = true;
                drop_satisfied = false;
                continue;
            }
        }

        if selected.is_empty() {
            // "Only select root nodes as a last resort."
            selected = get_nodes(&graph, None);
        }

        if selected.is_empty() && !drop_satisfied {
            drop_satisfied = true;
            continue;
        }

        if selected.is_empty() {
            // "If possible, drop an uninstall task here in order to avoid
            // the circular deps code path. The corresponding blocker will
            // still be counted as an unresolved conflict.": the first of
            // `myblocker_uninstalls.leaf_nodes()` (the tasks in insertion
            // order) that `mygraph.remove(node)` still finds, scheduled or
            // not; it goes to ignored_uninstall_tasks and stays in
            // myblocker_uninstalls, whose root_nodes() end up in
            // unsolvable_blockers.
            if let Some(index) = graph
                .uninstall_state
                .iter()
                .position(|state| *state != UninstallState::Gone)
            {
                graph.uninstall_state[index] = UninstallState::Gone;
                dropped.push(index);
                prefer_asap = true;
                drop_satisfied = false;
                continue;
            }
            let cycle = shortest_cycle(&graph.remaining_names(), edges)
                .expect("a finite dependency graph without leaves contains a cycle");
            return Err(SerializeFailure {
                failure: ResolveFailure::CircularDependency(cycle_cpvs(cycle)),
                blocked: None,
                circular_dependency: Some(circular_dependency_feedback(&graph, inputs, &ranks)),
            });
        }

        prefer_asap = true;
        drop_satisfied = false;
        for id in selected {
            graph.remove(id);
            // A nomerge node leaves the graph without a merge-list entry.
            if graph.names[id].installed {
                continue;
            }
            let cpv = graph.names[id].cpv.clone();
            emitted.push(OrderStep::Package(cpv.clone()));
            // "The package will be replaced by this one, so remove the
            // corresponding Uninstall task if necessary" (depgraph.py:
            // 10345-10377); a scheduled one "Include[s] satisfied blockers in
            // the merge list" after the merge (:10381-10388).
            for (index, task) in uninstalls.iter().enumerate() {
                if task.replaced_by.as_ref() != Some(&cpv) {
                    continue;
                }
                match graph.uninstall_state[index] {
                    UninstallState::Pending => {}
                    UninstallState::Scheduled => emitted.push(OrderStep::SolvedBlocker(index)),
                    UninstallState::Gone => continue,
                }
                graph.uninstall_state[index] = UninstallState::Gone;
            }
        }
    }

    Ok(Serialized {
        steps: emitted,
        dropped,
    })
}

/// The circular_dependency `_serialize_tasks` records when it finds no node
/// to select (depgraph.py:10304-10317): for every cycle of
/// `mygraph.get_cycles(ignore_priority=DepPrioritySatisfiedRange.
/// ignore_medium_soft)` over the nodes still to pop, and every node of it,
/// `circular_child = cycle[-1] if index == 0 else cycle[index - 1]` (the
/// cycle member whose edge leads to the node) is added to the node's set.
///
/// `digraph.get_cycles` (util/digraph.py:444-467): for each node, in digraph
/// order, and each child, `shortest_path(child, node)`; it keeps every path
/// that is not longer than the shortest one found so far, then the ones of
/// the final shortest length. Which path `shortest_path` returns when two
/// tie is `bfs`'s order ([`bfs_shortest_path`]).
fn circular_dependency_feedback(
    graph: &OrderGraph,
    inputs: &SerializeInputs<'_>,
    ranks: &NodeRanks,
) -> CircularDependency {
    let ignore = PriorityRange::Satisfied.level(PriorityRange::Satisfied.medium_soft());
    // `child_nodes` in the order the edges joined the digraph, which follows
    // the order the nodes joined it.
    let children_of = |id: usize| {
        let mut children = graph.children(id, ignore, |child| graph.remaining[child]);
        ranks.sort(&mut children);
        children
    };
    let hashes: Vec<i64> = graph
        .names
        .iter()
        .map(|node| inputs.hashes.get(*node).copied().unwrap_or_default())
        .collect();
    let node_of = |id: usize| CircularNode {
        cpv: graph.names[id].cpv.clone(),
        installed: graph.names[id].installed,
    };
    let mut recorded = CircularDependency::new();
    for &node in ranks.by_rank.iter().filter(|id| graph.remaining[**id]) {
        let mut shortest: Option<usize> = None;
        let mut candidates: Vec<Vec<usize>> = Vec::new();
        for child in children_of(node) {
            let Some(path) = bfs_shortest_path(child, node, &children_of, &hashes) else {
                continue;
            };
            // `if not shortest_path or len(shortest_path) >= len(path)`
            if shortest.is_none_or(|length| length >= path.len()) {
                shortest = Some(path.len());
                candidates.push(path);
            }
        }
        let Some(length) = shortest else {
            continue;
        };
        for cycle in candidates.iter().filter(|path| path.len() == length) {
            for (index, member) in cycle.iter().enumerate() {
                let circular_child = if index == 0 {
                    cycle[cycle.len() - 1]
                } else {
                    cycle[index - 1]
                };
                recorded
                    .entry(node_of(*member))
                    .or_default()
                    .insert(node_of(circular_child));
            }
        }
    }
    recorded
}

/// `digraph.shortest_path(start, end, ignore_priority)` (util/digraph.py:
/// 374-385) over `digraph.bfs` (:362-372): the first path that reaches
/// `end`. `bfs` enqueues `new = set(self.child_nodes_iter(n,
/// ignore_priority)) - enqueued` in that set's iteration order, which
/// [`crate::pyset::PySet`] replays from each Package's `hash(_hash_key)`
/// (`hashes`, by node id, see `GraphBuilder::package_hashes`).
fn bfs_shortest_path(
    start: usize,
    end: usize,
    children_of: &dyn Fn(usize) -> Vec<usize>,
    hashes: &[i64],
) -> Option<Vec<usize>> {
    let mut paths: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut queue: std::collections::VecDeque<(Option<usize>, usize)> =
        std::collections::VecDeque::from([(None, start)]);
    let mut enqueued: HashSet<usize> = HashSet::from([start]);
    while let Some((parent, node)) = queue.pop_front() {
        // `paths[child] = paths[parent] + [child]`
        let mut path = parent
            .and_then(|parent| paths.get(&parent).cloned())
            .unwrap_or_default();
        path.push(node);
        if node == end {
            return Some(path);
        }
        paths.insert(node, path);
        let mut children = crate::pyset::PySet::new();
        for child in children_of(node) {
            children.add(hashes[child], child);
        }
        let new = children.difference_order(enqueued.len(), |child| enqueued.contains(child));
        enqueued.extend(new.iter().copied());
        queue.extend(new.into_iter().map(|child| (Some(node), child)));
    }
    None
}

/// `find_smallest_cycle` (depgraph.py:9841-9909): over `sorted(nodes)` (the
/// asap nodes while they are preferred, else the mergeable nodes; Package
/// `__lt__` compares cp, then the version), at each level of
/// `local_range` from MEDIUM_POST to MEDIUM_SOFT, every node with a parent
/// whose closure through the edges that level keeps stays among the
/// mergeable nodes (`_gather_deps_closures`, depgraph.py:137-260); the
/// smallest closure, the first on ties, at the lowest level that has one.
fn find_smallest_cycle(
    graph: &OrderGraph,
    mergeable: &[bool],
    mut starts: Vec<usize>,
    local_range: PriorityRange,
    ranks: &NodeRanks,
) -> (Option<BTreeSet<usize>>, IgnoreLevel) {
    starts.sort_by(|left, right| {
        let (left_cp, left_version) = crate::version::split_cpv(&graph.names[*left].cpv);
        let (right_cp, right_version) = crate::version::split_cpv(&graph.names[*right].cpv);
        left_cp
            .cmp(&right_cp)
            .then_with(|| match (left_version, right_version) {
                (Some(left), Some(right)) => crate::version::vercmp(&left, &right),
                _ => std::cmp::Ordering::Equal,
            })
            .then_with(|| ranks.rank[*left].cmp(&ranks.rank[*right]))
    });
    // `visited[node] == stamp` marks the closure being gathered.
    let mut visited = vec![0usize; graph.names.len()];
    let mut stamp = 0;
    for index in local_range.medium_post()..=local_range.medium_soft() {
        let ignore = local_range.level(index);
        let bit = ignore_level_bit(ignore);
        // The closure of `start`, or None when it leaves the mergeable
        // nodes or reaches `limit` members (it could not be smaller than
        // the smallest one so far).
        let mut closure = |start: usize, limit: usize| {
            stamp += 1;
            let mut group = Vec::new();
            let mut stack = vec![start];
            while let Some(node) = stack.pop() {
                if !mergeable[node] {
                    return None;
                }
                if visited[node] != stamp {
                    visited[node] = stamp;
                    group.push(node);
                    if group.len() >= limit {
                        return None;
                    }
                    stack.extend(
                        graph.children[node]
                            .iter()
                            .filter(|(child, mask)| mask >> bit & 1 == 1 && graph.remaining[*child])
                            .map(|(child, _)| *child),
                    );
                }
            }
            Some(group)
        };
        let mut smallest: Option<Vec<usize>> = None;
        for &start in &starts {
            if !graph.has_parent(start, None) {
                continue;
            }
            let limit = smallest.as_ref().map_or(usize::MAX, Vec::len);
            if let Some(group) = closure(start, limit) {
                smallest = Some(group);
            }
        }
        if let Some(group) = smallest {
            return (Some(group.into_iter().collect()), ignore);
        }
    }
    (None, None)
}

/// `medium_post` of depgraph.py:9967-9981: the children that
/// DepPrioritySatisfiedRange.ignore_medium_post drops
/// (`children.difference(child_nodes(node, ignore_medium_post))`) less
/// those ignore_medium_post_satisifed drops too, in the order Python
/// iterates that set (Package `__hash__`, children added in digraph order).
fn medium_post_children(
    graph: &OrderGraph,
    node: usize,
    inputs: &SerializeInputs<'_>,
    ranks: &NodeRanks,
) -> Vec<usize> {
    let medium_post_satisfied = PriorityRange::Satisfied.level(2);
    let medium_post = PriorityRange::Satisfied.level(PriorityRange::Satisfied.medium_post());
    let mut children = graph.children(node, None, |child| graph.remaining[child]);
    ranks.sort(&mut children);
    let mut set = crate::pyset::PySet::new();
    for child in &children {
        set.add(
            inputs
                .hashes
                .get(graph.names[*child])
                .copied()
                .unwrap_or_default(),
            *child,
        );
    }
    let kept: Vec<usize> = children
        .iter()
        .copied()
        .filter(|child| graph.kept(node, *child, medium_post))
        .collect();
    set.difference_order(kept.len(), |child| kept.contains(child))
        .into_iter()
        .filter(|child| graph.kept(node, *child, medium_post_satisfied))
        .collect()
}

/// The merge order of a gathered runtime cycle with more than one member
/// (depgraph.py:9990-10026): "Sort nodes to account for direct circular
/// relationships": repeatedly the first leaf of the remaining cycle subgraph
/// at the lowest of DepPriorityNormalRange's then
/// DepPrioritySatisfiedRange's ignore levels, else the last node in digraph
/// order; installed leaves first (bug 917259).
fn order_runtime_cycle(
    graph: &OrderGraph,
    group: &BTreeSet<usize>,
    ranks: &NodeRanks,
) -> Vec<usize> {
    let levels: Vec<IgnoreLevel> = (1..=PriorityRange::Normal.medium())
        .map(|index| PriorityRange::Normal.level(index))
        .chain(
            (1..=PriorityRange::Satisfied.medium())
                .map(|index| PriorityRange::Satisfied.level(index)),
        )
        .collect();
    let mut order: Vec<usize> = group.iter().copied().collect();
    ranks.sort(&mut order);
    let mut pending = group.clone();
    let mut ordered = Vec::new();
    while !pending.is_empty() {
        let members: Vec<usize> = order
            .iter()
            .copied()
            .filter(|id| pending.contains(id))
            .collect();
        let mut leaves: Vec<usize> = levels
            .iter()
            .map(|ignore| {
                members
                    .iter()
                    .copied()
                    .filter(|id| {
                        graph
                            .children(*id, *ignore, |child| pending.contains(&child))
                            .is_empty()
                    })
                    .collect::<Vec<_>>()
            })
            .find(|leaves| !leaves.is_empty())
            .unwrap_or_else(|| members.last().copied().into_iter().collect());
        let installed: Vec<usize> = leaves
            .iter()
            .copied()
            .filter(|id| graph.names[*id].installed)
            .collect();
        if !installed.is_empty() {
            leaves = installed;
        }
        let next = leaves[0];
        pending.remove(&next);
        ordered.push(next);
    }
    ordered
}

/// A cycle of virtual packages through their RDEPEND edges. emerge fails
/// such a graph with "virtual cycle detected" while it expands new-style
/// virtuals, before _serialize_tasks runs. Measured with local_check: the
/// check sees only the virtuals' RDEPEND (an installed member included), so
/// a cycle of virtuals closed by a DEPEND, BDEPEND or PDEPEND edge is not a
/// virtual cycle and _serialize_tasks orders it through its
/// DepPrioritySatisfiedRange levels like any other cycle (a satisfied
/// build-time edge is soft).
fn virtual_runtime_cycle(
    nodes: &BTreeSet<GraphNode>,
    edges: &DependencyEdges,
) -> Option<Vec<GraphNode>> {
    let is_virtual = |node: &GraphNode| {
        crate::version::split_cpv(&node.cpv)
            .0
            .starts_with("virtual/")
    };
    let virtuals: BTreeSet<GraphNode> = nodes
        .iter()
        .filter(|node| is_virtual(node))
        .cloned()
        .collect();
    if virtuals.is_empty() {
        return None;
    }
    let runtime: DependencyEdges = edges
        .iter()
        .filter(|(owner, _)| virtuals.contains(*owner))
        .map(|(owner, dependencies)| {
            let kept = dependencies
                .iter()
                .filter(|(dependency, priorities)| {
                    virtuals.contains(*dependency)
                        && priorities
                            .iter()
                            .any(|priority| priority.kind == DependencyKind::Rdepend)
                })
                .map(|(dependency, priorities)| (dependency.clone(), priorities.clone()))
                .collect();
            (owner.clone(), kept)
        })
        .collect();
    shortest_cycle(&virtuals, &runtime)
}

/// A cycle's packages as the circular-dependency failure names them.
fn cycle_cpvs(cycle: Vec<GraphNode>) -> Vec<String> {
    cycle.into_iter().map(|node| node.cpv).collect()
}

fn shortest_cycle(
    remaining: &BTreeSet<GraphNode>,
    edges: &DependencyEdges,
) -> Option<Vec<GraphNode>> {
    // ponytail: bounded BFS keeps cycle traces exact and deterministic; use an
    // SCC pass first if very large resolver graphs make this scan measurable.
    let mut best: Option<Vec<GraphNode>> = None;
    for owner in remaining {
        for dependency in edges
            .get(owner)
            .into_iter()
            .flat_map(|dependencies| dependencies.keys())
            .filter(|dependency| remaining.contains(*dependency))
        {
            let cycle = if dependency == owner {
                Some(vec![owner.clone(), owner.clone()])
            } else {
                shortest_dependency_path(dependency, owner, remaining, edges).map(|path| {
                    let mut cycle = Vec::with_capacity(path.len() + 1);
                    cycle.push(owner.clone());
                    cycle.extend(path);
                    cycle
                })
            };
            if let Some(cycle) = cycle
                && best.as_ref().is_none_or(|current| {
                    cycle.len() < current.len()
                        || (cycle.len() == current.len() && cycle < *current)
                })
            {
                best = Some(cycle);
            }
        }
    }
    best
}

fn shortest_dependency_path(
    start: &GraphNode,
    end: &GraphNode,
    remaining: &BTreeSet<GraphNode>,
    edges: &DependencyEdges,
) -> Option<Vec<GraphNode>> {
    let mut queue = VecDeque::from([(start.clone(), vec![start.clone()])]);
    let mut seen = BTreeSet::from([start.clone()]);
    while let Some((node, path)) = queue.pop_front() {
        for dependency in edges
            .get(&node)
            .into_iter()
            .flat_map(|dependencies| dependencies.keys())
            .filter(|dependency| remaining.contains(*dependency))
        {
            let mut next_path = path.clone();
            next_path.push(dependency.clone());
            if dependency == end {
                return Some(next_path);
            }
            if seen.insert(dependency.clone()) {
                queue.push_back((dependency.clone(), next_path));
            }
        }
    }
    None
}

/// Flattens every non-blocker atom in a reduced dependency structure,
/// including all branches of `|| ( ... )` groups. Used by depclean, where any
/// installed package satisfying any branch must be protected.
fn collect_all_atoms(nodes: &[Dep], out: &mut Vec<Atom>) {
    for node in nodes {
        match node {
            Dep::Token(token) if token == "||" => {}
            Dep::Token(token) => {
                if let Ok((atom, blocker)) = parse_dep_token(token)
                    && blocker.is_none()
                {
                    out.push(atom);
                }
            }
            Dep::Group(inner) => collect_all_atoms(inner, out),
        }
    }
}

/// Parses a dependency token into an atom plus an optional blocker strength
/// (`Some(true)` for `!!`, `Some(false)` for `!`, `None` for a plain dep).
fn parse_dep_token(token: &str) -> Result<(Atom, Option<bool>), ResolveFailure> {
    let atom = Atom::parse_with_options(token, DEPENDENCY_ATOM_OPTIONS)
        .map_err(|err| ResolveFailure::InvalidDependency(format!("{token}: {err}")))?;
    let blocker = match atom.blocker {
        Some(Blocker::Strong) => Some(true),
        Some(Blocker::Weak) => Some(false),
        None => None,
    };
    Ok((atom, blocker))
}

/// True when `cpv` (looked up in `db`) matches `atom`, ignoring the atom's
/// blocker prefix.
fn package_matches_atom(db: &PackageDb, cpv: &str, atom: &Atom) -> bool {
    let mut bare = atom.clone();
    bare.blocker = None;
    db.cpv_matches_atom(cpv, &bare)
}

/// Renders an atom back to its request string (for error messages), stripping
/// any blocker prefix.
fn atom_to_request(atom: &Atom) -> String {
    let mut bare = atom.clone();
    bare.blocker = None;
    bare.to_string()
}

#[cfg(test)]
mod conditional_use_dep_tests {
    use super::*;

    fn bind(dep: &str, parent_use: &[&str]) -> Option<String> {
        let atom = Atom::parse_with_options(dep, DEPENDENCY_ATOM_OPTIONS).unwrap();
        let mut atoms = vec![(atom, None)];
        let parent: BTreeSet<String> = parent_use.iter().map(|flag| flag.to_string()).collect();
        bind_parent_use_deps(&mut atoms, &parent).unwrap();
        atoms.remove(0).0.use_deps
    }

    // Portage portage/dep/__init__.py _use_dep.evaluate_conditionals and
    // tests/dep/test_use_reduce / testAtom: `!foo?` means `-foo` when the
    // parent has foo disabled, `foo?` means `foo` when it is enabled.
    #[test]
    fn conditional_use_deps_bind_like_portage() {
        assert_eq!(
            bind("app-misc/child[flag?]", &["flag"]).as_deref(),
            Some("[flag]")
        );
        assert_eq!(bind("app-misc/child[flag?]", &[]), None);
        assert_eq!(
            bind("app-misc/child[!flag?]", &[]).as_deref(),
            Some("[-flag]")
        );
        assert_eq!(bind("app-misc/child[!flag?]", &["flag"]), None);
        assert_eq!(
            bind("app-misc/child[!flag(+)?]", &[]).as_deref(),
            Some("[-flag(+)]")
        );
        assert_eq!(
            bind("app-misc/child[flag=]", &[]).as_deref(),
            Some("[-flag]")
        );
        assert_eq!(
            bind("app-misc/child[!flag=]", &[]).as_deref(),
            Some("[flag]")
        );
        assert_eq!(
            bind("app-misc/child[!flag=]", &["flag"]).as_deref(),
            Some("[-flag]")
        );
    }

    fn invalid(eapi: &str, iuse: &[&str], key: &str, deps: &str) -> bool {
        let metadata = PackageMetadata {
            eapi: Some(eapi.to_string()),
            iuse: iuse.iter().map(|flag| flag.to_string()).collect(),
            deps: BTreeMap::from([(key.to_string(), deps.to_string())]),
            ..PackageMetadata::default()
        };
        !ResolveParams::default()
            .invalid_metadata(&metadata)
            .is_empty()
    }

    // Portage Package._validate_deps reduces every dependency key with
    // is_valid_flag=self.iuse.is_valid_flag: Atom(..., is_valid_flag) raises
    // InvalidAtom for a conditional USE dependency outside IUSE and use_reduce
    // raises InvalidDependString for a `flag? ( )` group, masking the package.
    #[test]
    fn conditional_flags_outside_iuse_invalidate_package() {
        assert!(invalid("4", &[], "RDEPEND", "app-misc/child[flag?]"));
        assert!(invalid("4", &[], "DEPEND", "app-misc/child[flag=]"));
        assert!(invalid("4", &[], "PDEPEND", "app-misc/child[!flag(+)?]"));
        assert!(invalid("4", &[], "RDEPEND", "flag? ( app-misc/child )"));
        assert!(invalid("4", &[], "RDEPEND", "!flag? ( app-misc/child )"));
        assert!(!invalid(
            "4",
            &["flag"],
            "RDEPEND",
            "app-misc/child[flag?,!flag=]"
        ));
        assert!(!invalid(
            "4",
            &["flag", "other"],
            "RDEPEND",
            "app-misc/child[flag?,!other=]"
        ));
        assert!(!invalid(
            "4",
            &["flag"],
            "RDEPEND",
            "flag? ( app-misc/child[flag] )"
        ));
        // Unconditional USE deps name the child's flags, not the parent's.
        assert!(!invalid(
            "4",
            &[],
            "RDEPEND",
            "app-misc/child[other,-flag(+)]"
        ));
        // config._get_implicit_iuse: ARCH is implicit before IUSE_EFFECTIVE.
        assert!(!invalid("4", &[], "RDEPEND", "x86? ( app-misc/child )"));
        assert!(invalid("5", &[], "RDEPEND", "x86? ( app-misc/child )"));
        // config._get_implicit_iuse (config.py:2356-2387) adds build and
        // bootstrap, but not test: FEATURES=test only puts it in USE
        // (config.py:2080-2084), so `test?` needs test in IUSE in any EAPI.
        assert!(!invalid("4", &[], "RDEPEND", "build? ( app-misc/child )"));
        assert!(!invalid(
            "4",
            &[],
            "RDEPEND",
            "bootstrap? ( app-misc/child )"
        ));
        assert!(invalid("4", &[], "RDEPEND", "test? ( app-misc/child )"));
        assert!(invalid("0", &[], "DEPEND", "test? ( app-misc/child )"));
        assert!(!invalid(
            "4",
            &["test"],
            "RDEPEND",
            "test? ( app-misc/child )"
        ));
    }

    fn invalid_reason(iuse: &[&str], deps: &str) -> Option<String> {
        let metadata = PackageMetadata {
            eapi: Some("5".to_string()),
            iuse: iuse.iter().map(|flag| flag.to_string()).collect(),
            deps: BTreeMap::from([("DEPEND".to_string(), deps.to_string())]),
            ..PackageMetadata::default()
        };
        ResolveParams::default()
            .invalid_metadata(&metadata)
            .first()
            .map(|entry| format!("{}: {}", entry.category, entry.message))
    }

    // Portage Package._validate_deps runs use_reduce(token_class=Atom,
    // matchall=True, is_valid_flag=...) on each key: every non-operator token
    // becomes an Atom (a bare word is an invalid atom), bracket errors are
    // raised at the token that shows them, and a `flag?` conditional is
    // checked by is_active only when its group closes, after the atoms
    // inside it (tests/dep/test_use_reduce.py error cases).
    #[test]
    fn use_reduce_errors_invalidate_package_in_token_order() {
        let syntax = |message: &str| Some(format!("dependency.syntax: DEPEND: {message}"));
        assert_eq!(
            invalid_reason(&[], "bogus"),
            syntax("Invalid atom (bogus), token 1")
        );
        assert_eq!(
            invalid_reason(&[], "( app-misc/a"),
            syntax("Missing ')' at end of string")
        );
        assert_eq!(
            invalid_reason(&[], "app-misc/a )"),
            syntax("no matching '(' for ')', token 2")
        );
        assert_eq!(
            invalid_reason(&["flag"], "flag? app-misc/a"),
            syntax("expected: '(', got: 'app-misc/a', token 2")
        );
        assert_eq!(
            invalid_reason(&["flag"], "app-misc/a flag?"),
            syntax("Missing '(' at end of string")
        );
        assert_eq!(
            invalid_reason(&[], "|| ||"),
            syntax("expected: '(', got: '||', token 2")
        );
        assert_eq!(
            invalid_reason(&[], "|| ( )"),
            syntax("expected: dependency string, got: ')', token 2")
        );
        assert_eq!(
            invalid_reason(&[], "app-misc/a -> b"),
            syntax("SRC_URI arrow are only allowed in SRC_URI: token 2")
        );
        // The atom inside the group fails before the group's conditional.
        assert_eq!(
            invalid_reason(&[], "flag? ( bogus )"),
            syntax("Invalid atom (bogus), token 3")
        );
        assert_eq!(
            invalid_reason(&[], "flag? ( app-misc/a )"),
            Some(
                "IUSE.missing: DEPEND: USE flag 'flag' referenced in conditional 'flag?' is not in IUSE"
                    .to_string()
            )
        );
        assert_eq!(
            invalid_reason(&["flag"], "|| ( app-misc/a flag? ( app-misc/b ) )"),
            None
        );
        // Atom.__init__ -> _use_dep: an item failing _get_usedep_re raises
        // InvalidAtom("Invalid use dep: '<item>'"), which use_reduce wraps.
        assert_eq!(
            invalid_reason(&[], "app-misc/c app-misc/d[ok,bad=(+)]"),
            syntax("Invalid atom (Invalid use dep: 'bad=(+)'), token 2")
        );
        assert_eq!(
            invalid_reason(&[], "app-misc/d[!bad]"),
            syntax("Invalid atom (Invalid use dep: '!bad'), token 1")
        );
        // _use_dep.__init__: a default conflicting with an earlier item for
        // the same flag names that item.
        assert_eq!(
            invalid_reason(&[], "app-misc/d[dup(+),ok,dup(-)?]"),
            syntax("Invalid atom (Invalid use dep: 'dup(-)?'), token 1")
        );
        assert_eq!(invalid_reason(&["dup"], "app-misc/d[dup,-dup,dup=]"), None);
    }

    // Portage Package._validate_deps (_emerge/Package.py:377-386) reduces
    // LICENSE, PROPERTIES and RESTRICT (_use_conditional_misc_keys) with
    // use_reduce(v, eapi=dep_eapi, matchall=True, is_valid_flag=dep_valid_flag)
    // after the dependency keys, and _metadata_exception (:549-572) files a
    // categorized error (IUSE.missing) under its category and an
    // uncategorized one under "KEY.syntax". An installed package gets
    // dep_valid_flag=None, so a conditional outside IUSE is accepted there,
    // and Package.__init__ (:168-173) only marks EAPI 0 IUSE defaults of a
    // package that is not installed.
    #[test]
    fn misc_use_conditional_keys_are_validated_like_package_validate_deps() {
        let metadata = PackageMetadata {
            eapi: Some("7".to_string()),
            iuse: vec!["x".to_string()],
            deps: BTreeMap::from([
                ("DEPEND".to_string(), "y? ( app-misc/e )".to_string()),
                ("LICENSE".to_string(), "GPL-2 ( BSD".to_string()),
                ("PROPERTIES".to_string(), "w? ( interactive )".to_string()),
                ("RESTRICT".to_string(), "x? ( test )".to_string()),
                ("RDEPEND".to_string(), "q? ( app-misc/e )".to_string()),
            ]),
            ..PackageMetadata::default()
        };
        let params = ResolveParams::default();
        let reasons = |entries: Vec<InvalidMetadata>| {
            entries
                .into_iter()
                .map(|entry| format!("{}: {}", entry.category, entry.message))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            reasons(params.invalid_metadata(&metadata)),
            vec![
                "IUSE.missing: DEPEND: USE flag 'y' referenced in conditional 'y?' is not in IUSE"
                    .to_string(),
                "IUSE.missing: RDEPEND: USE flag 'q' referenced in conditional 'q?' is not in IUSE"
                    .to_string(),
                "IUSE.missing: PROPERTIES: USE flag 'w' referenced in conditional 'w?' is not in IUSE"
                    .to_string(),
                "LICENSE.syntax: LICENSE: Missing ')' at end of string".to_string(),
            ]
        );
        // Installed: only the uncategorized LICENSE syntax error remains.
        assert_eq!(
            reasons(params.installed_invalid_metadata(&metadata)),
            vec!["LICENSE.syntax: LICENSE: Missing ')' at end of string".to_string()]
        );
        let eapi0_defaults = PackageMetadata {
            eapi: Some("0".to_string()),
            deps: BTreeMap::from([("IUSE".to_string(), "+foo".to_string())]),
            ..PackageMetadata::default()
        };
        assert_eq!(
            reasons(params.invalid_metadata(&eapi0_defaults)),
            vec![
                "EAPI.incompatible: IUSE contains defaults, but EAPI doesn't allow them"
                    .to_string()
            ]
        );
        assert!(
            params
                .installed_invalid_metadata(&eapi0_defaults)
                .is_empty()
        );
    }

    // Portage Package._metadata_exception(k, e) files an error with no
    // categorized part under qacat ("dependency.syntax" for every key ending
    // in DEPEND, k + ".syntax" otherwise), and depgraph._get_masking_status lists Package.invalid, a dict
    // keyed by msg_type, group by group in first-insertion order. So the
    // DEPEND and RDEPEND syntax errors come out together, before the
    // categorized PDEPEND error that was recorded between them.
    #[test]
    fn invalid_reasons_group_dependency_syntax_errors_in_insertion_order() {
        let metadata = PackageMetadata {
            eapi: Some("5".to_string()),
            deps: BTreeMap::from([
                ("DEPEND".to_string(), "bogus".to_string()),
                ("PDEPEND".to_string(), "flag? ( app-misc/c )".to_string()),
                ("RDEPEND".to_string(), "app-misc/c other".to_string()),
            ]),
            ..PackageMetadata::default()
        };
        assert_eq!(
            ResolveParams::default()
                .invalid_metadata(&metadata)
                .into_iter()
                .map(|entry| format!("invalid: {}", entry.message))
                .collect::<Vec<_>>(),
            vec![
                "invalid: DEPEND: Invalid atom (bogus), token 1".to_string(),
                "invalid: RDEPEND: Invalid atom (other), token 2".to_string(),
                "invalid: PDEPEND: USE flag 'flag' referenced in conditional 'flag?' is not in IUSE"
                    .to_string(),
            ]
        );
        let built = PackageMetadata {
            eapi: Some("5".to_string()),
            deps: BTreeMap::from([("RDEPEND".to_string(), "app-misc/c:0/1=".to_string())]),
            ..PackageMetadata::default()
        };
        assert_eq!(
            ResolveParams::default()
                .invalid_metadata_for(&built, false)
                .first()
                .map(|entry| format!("{}: {}", entry.category, entry.message))
                .as_deref(),
            Some(
                "dependency.syntax: RDEPEND: Improper context for slot-operator \"built\" atom syntax: app-misc/c:0/1="
            )
        );
    }

    // Portage dep Atom.__init__ with eapi (tests/dep/testAtom eapi cases):
    // Portage eapi.py iuse_defaults: EAPI 0 has no `+flag`/`-flag` IUSE
    // defaults, so such an ebuild is invalid and masked.
    #[test]
    fn iuse_defaults_invalidate_eapi_0_package() {
        assert!(invalid("0", &[], "IUSE", "+enabled"));
        assert!(invalid("0", &[], "IUSE", "plain -disabled"));
        assert!(!invalid("0", &[], "IUSE", "plain"));
        assert!(!invalid("1", &[], "IUSE", "+enabled -disabled"));
    }

    // atom syntax newer than the package's EAPI raises InvalidAtom.
    #[test]
    fn atom_syntax_newer_than_eapi_invalidates_package() {
        assert!(invalid("2", &[], "DEPEND", "app-misc/child[flag(+)]"));
        assert!(invalid("3", &[], "RDEPEND", "app-misc/child[-flag(-)]"));
        assert!(!invalid("4", &[], "DEPEND", "app-misc/child[flag(+)]"));
        assert!(invalid("1", &[], "DEPEND", "app-misc/child[flag]"));
        assert!(!invalid("2", &[], "DEPEND", "app-misc/child[flag]"));
        assert!(invalid("0", &[], "DEPEND", "app-misc/child:1"));
        assert!(!invalid("1", &[], "DEPEND", "app-misc/child:1"));
        assert!(invalid("1", &[], "DEPEND", "!!app-misc/child"));
        assert!(!invalid("2", &[], "DEPEND", "!!app-misc/child"));
        assert!(invalid("4", &[], "DEPEND", "app-misc/child:="));
        assert!(invalid("4", &[], "DEPEND", "app-misc/child:0/1"));
        assert!(!invalid("5", &[], "DEPEND", "app-misc/child:0/1"));
        assert!(invalid("8", &[], "DEPEND", "app-misc/child::gentoo"));
    }

    // Portage Atom.__init__ (dep/__init__.py:1984-1995, 2067-2081): with the
    // package's EAPI, allow_build_id stays None, so an atom whose regex match
    // takes a build id (`=cat/pkg-1-2`) raises InvalidAtom in every EAPI,
    // while the same version without one is fine.
    #[test]
    fn build_id_atom_invalid_in_ebuild_deps() {
        for eapi in ["0", "5", "8"] {
            assert!(invalid(eapi, &[], "RDEPEND", "=app-misc/child-1-2"));
            assert!(invalid(eapi, &[], "DEPEND", "!=app-misc/child-1-r1-3"));
            assert!(!invalid(eapi, &[], "RDEPEND", "=app-misc/child-1-r2"));
        }
    }

    // Portage versions._get_slot_re / Package.__init__ (SLOT.invalid): no
    // sub-slot before EAPI 5, and a slot name never starts with '+', '.' or '-'.
    #[test]
    fn slot_invalid_for_eapi_masks_package() {
        assert!(invalid("4", &[], "SLOT", "0/1"));
        assert!(!invalid("5", &[], "SLOT", "0/1"));
        assert!(invalid("5", &[], "SLOT", "0/1/2"));
        assert!(invalid("5", &[], "SLOT", "+x"));
        assert!(invalid("5", &[], "SLOT", ""));
        assert!(!invalid("5", &[], "SLOT", "x.y-z_w+"));
        // _get_slot_re is compiled with re.ASCII (versions.py:86): a
        // non-ASCII letter or digit is not `\w`, in the slot or the sub-slot.
        assert!(invalid("5", &[], "SLOT", "\u{e9}"));
        assert!(invalid("5", &[], "SLOT", "0/\u{e9}"));
        assert!(invalid("0", &[], "SLOT", "x\u{0661}"));
    }

    // Portage Package._validate_deps: an ebuild's slot-operator "built" atom
    // is an improper context; built packages are not checked.
    #[test]
    fn slot_operator_built_atom_invalidates_ebuild() {
        assert!(invalid("5", &[], "DEPEND", "app-misc/child:0/1="));
        // A slot without a sub-slot (`:0=`) is not the built form.
        assert!(!invalid("5", &[], "RDEPEND", "app-misc/child:0="));
        assert!(!invalid("5", &[], "DEPEND", "app-misc/child:="));
        let metadata = PackageMetadata {
            eapi: Some("5".to_string()),
            deps: BTreeMap::from([("RDEPEND".to_string(), "app-misc/child:0/1=".to_string())]),
            ..PackageMetadata::default()
        };
        assert!(
            ResolveParams::default()
                .invalid_metadata_for(&metadata, true)
                .is_empty()
        );
        // Package._validate_deps loops `for atom in atoms: ... if
        // atom.slot_operator_built: self._metadata_exception(k, ...)` with no
        // break, so each built atom of each key adds its own message (blockers
        // and atoms inside || and conditionals included, matchall), all under
        // _metadata_exception's "dependency.syntax" qacat; _get_masking_status
        // prints them in insertion order (keys in _dep_keys order).
        let metadata = PackageMetadata {
            eapi: Some("5".to_string()),
            iuse: vec!["opt".to_string()],
            deps: BTreeMap::from([
                (
                    "RDEPEND".to_string(),
                    "alpha/one:0/1= || ( alpha/two:2/3= alpha/one ) opt? ( alpha/three:0/1= ) !alpha/four:1/2= alpha/five:0="
                        .to_string(),
                ),
                ("DEPEND".to_string(), "alpha/six:4/5=".to_string()),
            ]),
            ..PackageMetadata::default()
        };
        let reasons: Vec<String> = ResolveParams::default()
            .invalid_metadata_for(&metadata, false)
            .into_iter()
            .map(|entry| format!("{}: {}", entry.category, entry.message))
            .collect();
        let built = |key: &str, atom: &str| {
            format!(
                "dependency.syntax: {key}: Improper context for slot-operator \"built\" atom syntax: {atom}"
            )
        };
        assert_eq!(
            reasons,
            vec![
                built("DEPEND", "alpha/six:4/5="),
                built("RDEPEND", "alpha/one:0/1="),
                built("RDEPEND", "alpha/two:2/3="),
                built("RDEPEND", "alpha/three:0/1="),
                built("RDEPEND", "!alpha/four:1/2="),
            ]
        );
    }

    // Portage Package._validate_deps: REQUIRED_USE needs EAPI 4 and must pass
    // check_required_use against the package's IUSE.
    #[test]
    fn required_use_validated_against_eapi_and_iuse() {
        assert!(invalid("3", &["foo"], "REQUIRED_USE", "foo"));
        assert!(!invalid("4", &["foo"], "REQUIRED_USE", "foo"));
        assert!(invalid("4", &["foo"], "REQUIRED_USE", "|| ( foo bar )"));
        assert!(invalid(
            "4",
            &["foo", "bar"],
            "REQUIRED_USE",
            "?? ( foo bar )"
        ));
        assert!(!invalid(
            "5",
            &["foo", "bar"],
            "REQUIRED_USE",
            "?? ( foo bar )"
        ));
    }
}

#[cfg(test)]
mod circular_feedback_tests {
    use super::*;

    /// util/digraph.py:362-385: `bfs` enqueues `set(child_nodes) -
    /// enqueued` in the set's iteration order, so `shortest_path` returns the
    /// path through the child the set yields first, whatever the names or
    /// the order the children were added in. An 8-slot table yields the
    /// lower `hash & 7` first.
    #[test]
    fn shortest_path_ties_follow_python_set_order() {
        // s -> p -> e and s -> q -> e: two shortest paths of one length.
        // Nodes by id: s = 0, p = 1, q = 2, e = 3.
        let (s, p, q, e) = (0, 1, 2, 3);
        let tie_children = |node: usize| match node {
            0 => vec![p, q],
            1 | 2 => vec![e],
            _ => Vec::new(),
        };
        let hashes = |p_hash: i64, q_hash: i64| [0, p_hash, q_hash, 3];
        assert_eq!(
            bfs_shortest_path(s, e, &tie_children, &hashes(5, 2)),
            Some(vec![s, q, e])
        );
        assert_eq!(
            bfs_shortest_path(s, e, &tie_children, &hashes(2, 5)),
            Some(vec![s, p, e])
        );
        // shortest_path(n, n) is [n] (a self edge's cycle), and an
        // unreachable end gives None.
        assert_eq!(
            bfs_shortest_path(s, s, &tie_children, &hashes(5, 2)),
            Some(vec![s])
        );
        assert_eq!(bfs_shortest_path(e, s, &tie_children, &hashes(5, 2)), None);
    }
}

#[cfg(test)]
mod autounmask_digraph_tests {
    use super::*;

    fn merge(cpv: &str, already_installed: bool, binary: bool) -> ResolverPlanItem {
        ResolverPlanItem::Merge(MergeItem {
            cpv: cpv.to_string(),
            already_installed,
            onlydeps_argument: false,
            source: if binary {
                ResolvedPackageSource::Binary {
                    build_id: None,
                    build_time: None,
                    remote: false,
                }
            } else {
                ResolvedPackageSource::Source
            },
        })
    }

    /// `_have_autounmask_changes` (depgraph.py:11897-11900) counts a
    /// `_needed_use_config_changes` entry only when that ebuild Package is in
    /// `digraph_nodes`; its hash key holds type, cpv and repo
    /// (Package.py:299-318). Only a merge of the same ebuild counts: not a
    /// binary or a kept installed instance of the cpv, another version, or
    /// the cpv's ebuild from another repository.
    #[test]
    fn a_use_change_counts_only_for_the_ebuild_node_itself() {
        const CHANGED: &str = "app-misc/lib-3";
        const OTHER_VERSION: &str = "app-misc/lib-4";
        let mut available = PackageDb::new();
        for cpv in [CHANGED, OTHER_VERSION] {
            let metadata = PackageMetadata {
                repo: Some("main_repo".to_string()),
                ..PackageMetadata::default()
            };
            available.insert(cpv, metadata);
        }
        let changed = [ebuild_identity(&available, CHANGED)];
        let counts = |plan: &[ResolverPlanItem]| {
            use_changes_in_digraph(&changed, &digraph_ebuilds(&available, plan))
        };
        // The changed ebuild is merged.
        assert!(counts(&[merge(CHANGED, false, false)]));
        // A binary of the cpv (bug 619626), or the installed instance kept
        // as a nomerge node.
        assert!(!counts(&[merge(CHANGED, false, true)]));
        assert!(!counts(&[merge(CHANGED, true, false)]));
        // Another version, or nothing of the cp.
        assert!(!counts(&[merge(OTHER_VERSION, false, false)]));
        assert!(!counts(&[]));
        // The same cpv's ebuild from another repository is another Package.
        let other_repo = [EbuildIdentity {
            cpv: CHANGED.to_string(),
            repo: Some("other_repo".to_string()),
        }];
        assert!(!use_changes_in_digraph(
            &other_repo,
            &digraph_ebuilds(&available, &[merge(CHANGED, false, false)])
        ));
    }
}

#[cfg(test)]
mod promotion_tests {
    use super::*;

    fn facts(cp_map: &[(&str, &str)], all_in_graph: bool) -> ChoiceFacts {
        ChoiceFacts {
            cp_map: cp_map
                .iter()
                .map(|(cp, cpv)| (cp.to_string(), cpv.to_string()))
                .collect(),
            all_installed_slots: false,
            all_in_graph,
            want_update: false,
        }
    }

    // dep_check.py:795-805: a choice whose packages are all in the graph
    // moves in front of one that is not, in any bin, unless that only
    // downgrades a package they share.
    #[test]
    fn all_in_graph_choice_is_promoted_unless_it_only_downgrades() {
        let choices = vec![
            (0, ("cat/a", "cat/a-1", false)),
            (1, ("cat/b", "cat/b-1", true)),
        ];
        let order = promote_preferred_choices(choices, |(cp, cpv, in_graph)| {
            facts(&[(cp, cpv)], *in_graph)
        });
        assert_eq!(
            order.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
            [1, 0]
        );

        let choices = vec![
            (0, ("cat/a", "cat/a-2", false)),
            (1, ("cat/a", "cat/a-1", true)),
        ];
        let order = promote_preferred_choices(choices, |(cp, cpv, in_graph)| {
            facts(&[(cp, cpv)], *in_graph)
        });
        assert_eq!(
            order.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
            [0, 1]
        );
    }
}
