//! Portage's slot conflict handling for display: the package tracker's slot
//! conflicts (`_emerge/resolver/package_tracker.py`), the `_parent_atoms`
//! that `depgraph._add_pkg` records for each package, and
//! `_emerge/resolver/slot_collision.py`'s `slot_conflict_handler`, which
//! explains each conflict and looks for USE changes that would solve it.
//!
//! Python iterates the sets the handler builds in hash order; the legacy
//! runs with `PYTHONHASHSEED=0`, so every set is replayed with
//! [`crate::pyset::PySet`] from the `_hash_key`s Portage hashes.

use std::collections::{BTreeMap, BTreeSet};

use crate::atom::{Atom, Operator, UseDep};
use crate::matching::{Candidate, candidate_matches};
use crate::pyset::{PySet, str_hash, str_set_order, tuple_hash};

/// A Package instance in the graph: the ebuild or the installed package of
/// `cpv` (Portage's Package objects differ by type_name).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PackageInstance {
    pub cpv: String,
    pub installed: bool,
}

impl PackageInstance {
    /// The package of `cpv` selected from the available db (an ebuild, or a
    /// binary package).
    pub fn available(cpv: impl Into<String>) -> Self {
        Self {
            cpv: cpv.into(),
            installed: false,
        }
    }

    /// The installed package of `cpv`.
    pub fn installed(cpv: impl Into<String>) -> Self {
        Self {
            cpv: cpv.into(),
            installed: true,
        }
    }
}

/// A `DependencyArg` parent: an `AtomArg` for a command-line atom, or the
/// `SetArg` of the package set an atom came from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArgumentParent {
    /// `AtomArg(arg=...)`: the argument as typed.
    Atom(String),
    /// `SetArg`: the set's name, without the `@`.
    Set(String),
}

impl ArgumentParent {
    /// `DependencyArg.arg`, which `__str__` prints and `__hash__` hashes.
    pub fn arg(&self) -> String {
        match self {
            Self::Atom(arg) => arg.clone(),
            Self::Set(name) => format!("@{name}"),
        }
    }
}

/// The parent of a (parent, atom) pair in `_parent_atoms`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConflictParent {
    /// An argument (AtomArg / SetArg): never in `runtime_pkg_mask`.
    Argument(ArgumentParent),
    /// A package whose dependency the atom is.
    Package(PackageInstance),
}

/// One `(parent, atom)` entry of `_parent_atoms`: the dependency atom with
/// its USE conditionals evaluated, and as written (`atom.unevaluated_atom`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentAtom {
    pub parent: ConflictParent,
    pub atom: Atom,
    pub unevaluated: Atom,
}

/// One package of a slot conflict's backtrack data
/// (`_slot_confict_backtrack`'s `(to_be_masked, conflict_atoms)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotConflictMask {
    /// The conflicting package instance the backtracker may mask.
    pub package: PackageInstance,
    /// The conflict's (parent, atom) pairs whose atom this package does not
    /// match (`conflict_atoms`, the mask's "slot conflict" info):
    /// `Backtracker._check_runtime_pkg_mask` keeps the mask only while one
    /// of their parents is not masked itself.
    pub conflict_atoms: Vec<(ConflictParent, String)>,
    /// The mask as `_get_missed_updates` reports it when the run that
    /// masked the package succeeds ("slot conflict" mask type).
    pub missed_update: ConflictMissedUpdate,
}

/// One choice of a slot conflict's backtrack data: the packages one
/// backtrack node masks together (`similar_pkgs`, the conflicting package
/// last).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotConflictChoice {
    pub masks: Vec<SlotConflictMask>,
}

/// A slot conflict (`PackageConflict` with description "slot conflict").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotConflict {
    /// `pkg.slot_atom`: `cp:slot`.
    pub slot_atom: String,
    /// The packages in the slot, in the order the tracker added them.
    pub packages: Vec<PackageInstance>,
}

/// Portage's `PackageTracker` as far as slot conflicts go: the packages
/// `add_pkg` added per cp, the cps that got a second package
/// (`_multi_pkgs`), and each package's `_parent_atoms`.
#[derive(Debug, Clone, Default)]
pub struct PackageTracker {
    /// `_cp_pkg_map`: per cp, each package with its slot, in add order.
    cp_pkgs: BTreeMap<String, Vec<(PackageInstance, String)>>,
    /// `_multi_pkgs`.
    multi: Vec<String>,
    /// `_parent_atoms`, each package's pairs in the order they were added.
    parent_atoms: BTreeMap<PackageInstance, Vec<ParentAtom>>,
}

impl PackageTracker {
    /// Whether `package` was added (`pkg in self._dynamic_config.digraph`
    /// for a package `_add_pkg` put in the tracker).
    pub fn contains(&self, package: &PackageInstance) -> bool {
        let cp = crate::version::split_cpv(&package.cpv).0;
        self.cp_pkgs
            .get(&cp)
            .is_some_and(|packages| packages.iter().any(|(other, _)| other == package))
    }

    /// `next(self._package_tracker.match(root, pkg.slot_atom,
    /// installed=False))`: the lowest version in the slot (`match` sorts
    /// with a stable `vercmp` sort).
    pub fn lowest_in_slot(&self, cp: &str, slot: &str) -> Option<&PackageInstance> {
        let mut in_slot: Vec<&PackageInstance> = self
            .cp_pkgs
            .get(cp)?
            .iter()
            .filter(|(_, other_slot)| other_slot == slot)
            .map(|(package, _)| package)
            .collect();
        in_slot.sort_by(|left, right| crate::version::cpv_cmp(&left.cpv, &right.cpv));
        in_slot.first().copied()
    }

    /// `next(reversed(list(self._package_tracker.match(root, slot_atom,
    /// installed=False))), None)`: the highest version in the slot.
    pub fn highest_in_slot(&self, cp: &str, slot: &str) -> Option<&PackageInstance> {
        self.cp_pkgs
            .get(cp)?
            .iter()
            .filter(|(_, other_slot)| other_slot == slot)
            .map(|(package, _)| package)
            .max_by(|left, right| crate::version::cpv_cmp(&left.cpv, &right.cpv))
    }

    /// Every package added (the package nodes of the digraph), by cp.
    pub fn packages(&self) -> impl Iterator<Item = &PackageInstance> {
        self.cp_pkgs.values().flatten().map(|(package, _)| package)
    }

    /// The packages added for `cp`, in add order (what
    /// `PackageTracker.match` filters).
    pub fn packages_of(&self, cp: &str) -> impl Iterator<Item = &PackageInstance> {
        self.cp_pkgs
            .get(cp)
            .into_iter()
            .flatten()
            .map(|(package, _)| package)
    }

    /// The packages added for `cp`, each with its slot, in add order.
    pub fn packages_with_slots_of(
        &self,
        cp: &str,
    ) -> impl Iterator<Item = (&PackageInstance, &str)> {
        self.cp_pkgs
            .get(cp)
            .into_iter()
            .flatten()
            .map(|(package, slot)| (package, slot.as_str()))
    }

    /// `PackageTracker.add_pkg`.
    pub fn add(&mut self, package: PackageInstance, slot: String) {
        let cp = crate::version::split_cpv(&package.cpv).0;
        let packages = self.cp_pkgs.entry(cp.clone()).or_default();
        if packages.iter().any(|(other, _)| *other == package) {
            return;
        }
        packages.push((package, slot));
        if packages.len() == 2 {
            self.multi.push(cp);
        }
    }

    /// `PackageTracker.discard_pkg` (_emerge/resolver/package_tracker.py:
    /// 176-228): drops `package` from its cp's packages, and the cp from
    /// `_multi_pkgs` once one package is left (`elif
    /// len(self._cp_pkg_map[cp_key]) == 1`). With `depgraph._remove_pkg`'s
    /// `_parent_atoms` bookkeeping (depgraph.py:4096-4107): the package's
    /// own pairs go (`_parent_atoms.pop(pkg, None)`), and so do the pairs
    /// it is the parent of (`if parent is not pkg`).
    pub fn discard_pkg(&mut self, package: &PackageInstance) {
        let cp = crate::version::split_cpv(&package.cpv).0;
        if let Some(packages) = self.cp_pkgs.get_mut(&cp) {
            packages.retain(|(other, _)| other != package);
            if packages.is_empty() {
                self.cp_pkgs.remove(&cp);
            } else if packages.len() == 1 {
                self.multi.retain(|other| *other != cp);
            }
        }
        self.parent_atoms.remove(package);
        let parent = ConflictParent::Package(package.clone());
        for entries in self.parent_atoms.values_mut() {
            entries.retain(|entry| entry.parent != parent);
        }
    }

    /// `depgraph._add_parent_atom`: `_parent_atoms` is a set of
    /// `(parent, atom)`, so a pair is kept once.
    pub fn add_parent_atom(&mut self, package: &PackageInstance, entry: ParentAtom) {
        let entries = self.parent_atoms.entry(package.clone()).or_default();
        if !entries
            .iter()
            .any(|other| other.parent == entry.parent && other.atom == entry.atom)
        {
            entries.push(entry);
        }
    }

    /// `_parent_atoms.get(pkg)`.
    pub fn parent_atoms(&self, package: &PackageInstance) -> &[ParentAtom] {
        self.parent_atoms
            .get(package)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Every package with `_parent_atoms` entries, with its pairs.
    pub fn all_parent_atoms(&self) -> impl Iterator<Item = (&PackageInstance, &[ParentAtom])> {
        self.parent_atoms
            .iter()
            .map(|(package, entries)| (package, entries.as_slice()))
    }

    /// `PackageTracker.slot_conflicts()`: for each cp of `_multi_pkgs`, its
    /// packages grouped by slot (a dict, so in first-seen order), each slot
    /// with more than one package.
    pub fn slot_conflicts(&self) -> Vec<SlotConflict> {
        let mut conflicts = Vec::new();
        for cp in &self.multi {
            let mut slots: Vec<(&str, Vec<PackageInstance>)> = Vec::new();
            for (package, slot) in &self.cp_pkgs[cp] {
                match slots.iter_mut().find(|(other, _)| *other == slot.as_str()) {
                    Some((_, packages)) => packages.push(package.clone()),
                    None => slots.push((slot, vec![package.clone()])),
                }
            }
            for (slot, packages) in slots {
                if packages.len() > 1 {
                    conflicts.push(SlotConflict {
                        slot_atom: format!("{cp}:{slot}"),
                        packages,
                    });
                }
            }
        }
        conflicts
    }
}

/// What the handler reads of one package: its match candidate with
/// `_pkg_use_enabled` as USE and `iuse.is_valid_flag`'s flags as IUSE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictPackage {
    pub candidate: Candidate,
    /// `pkg.iuse.all`: the declared flags, defaults stripped.
    pub iuse_all: BTreeSet<String>,
    /// `pkg.repo`, part of an ebuild's `_hash_key`.
    pub repo: String,
    pub binary: bool,
    pub required_use: Option<String>,
    pub eapi: Option<String>,
    /// `depgraph._equiv_ebuild_visible(pkg)`.
    pub equiv_ebuild_visible: bool,
    /// Matched by an `--exclude` atom (`excluded_pkgs`).
    pub excluded: bool,
    /// Matched by an `--useoldpkg-atoms` atom.
    pub useoldpkg: bool,
}

impl ConflictPackage {
    fn use_enabled(&self) -> &BTreeSet<String> {
        &self.candidate.use_enabled
    }

    /// `pkg.iuse.get_flag(flag) is not None`.
    fn is_valid_flag(&self, flag: &str) -> bool {
        self.candidate.iuse.contains(flag)
    }
}

/// The graph state the handler explains: the slot conflicts in tracker
/// order, each package's `_parent_atoms`, and the packages involved
/// (conflicting ones and their package parents).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConflictGraph {
    pub conflicts: Vec<SlotConflict>,
    pub parent_atoms: BTreeMap<PackageInstance, Vec<ParentAtom>>,
    pub packages: BTreeMap<PackageInstance, ConflictPackage>,
    /// `root_config.root`, part of every `_hash_key`.
    pub eroot: String,
    /// `_dynamic_config._allow_backtracking` of the run that holds the
    /// conflicts.
    pub allow_backtracking: bool,
}

/// The options the handler reads (`depgraph._frozen_config.myopts`).
#[derive(Debug, Clone, Copy, Default)]
pub struct HandlerOptions {
    pub verbose_conflicts: bool,
    pub usepkgonly: bool,
    pub newuse: bool,
    pub update: bool,
}

/// One line under "pulled in by".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParentLine {
    /// `f"{atom} (Argument)"` for an AtomArg parent.
    AtomArg { atom: String },
    /// `f"{atom_str} required by {parent} {use_display}"` with the marker
    /// line under it: the atom as written, split into the pieces
    /// `highlight_violations` leaves plain (`false`) or colors BAD (`true`).
    Atom {
        segments: Vec<(String, bool)>,
        parent: ConflictParent,
    },
}

/// What follows a conflicting package's line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PulledInBy {
    /// `" (no parents)"`.
    NoParents,
    /// `" pulled in by"` and its lines; no lines is "(no parents that aren't
    /// satisfied by other packages in this slot)". `omitted` parents are
    /// counted in "(and N more with the same problem[s])", worded by
    /// `selected` (more than one: "problems").
    Parents {
        lines: Vec<ParentLine>,
        omitted: usize,
        selected: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageSection {
    pub package: PackageInstance,
    pub pulled_in_by: PulledInBy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictSection {
    pub slot_atom: String,
    pub packages: Vec<PackageSection>,
}

/// One suggested change: per package, the USE flags to set
/// (`slot_conflict_handler.changes` entry), in insertion order.
pub type UseChangeSet = Vec<(PackageInstance, Vec<(String, bool)>)>;

/// `get_explanation()`'s answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Explanation {
    /// "Enabling --newuse and --update might solve this conflict."
    Unspecific,
    /// "It might be possible to solve this slot collision / these slot
    /// collisions by applying all of the following changes / one of the
    /// following solutions".
    Solutions {
        several_conflicts: bool,
        one_solution: bool,
        changes: Vec<UseChangeSet>,
    },
}

/// The handler's results: `get_conflict()`'s parts and the explanation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictReport {
    pub sections: Vec<ConflictSection>,
    pub any_omitted_parents: bool,
    /// `need_rebuild`, in insertion order: the installed parent and why it
    /// cannot be rebuilt.
    pub need_rebuild: Vec<(PackageInstance, &'static str)>,
    pub explanation: Option<Explanation>,
    /// `slot_conflict_handler.changes` (need_config_change reads them).
    pub changes: Vec<UseChangeSet>,
}

/// A key of `collision_reasons`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reason {
    Version(Option<&'static str>),
    Slot(Option<String>, Option<String>, Option<String>),
    Use(String),
    AtomArg,
}

/// An entry of a `collision_reasons` set: `(ppkg, atom, other_pkg)`, or
/// `(ppkg, atom)` under the AtomArg key.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReasonEntry {
    pair: usize,
    other: Option<usize>,
}

/// The `(parent, atom)` pairs and packages the handler hashes, interned.
struct Interner<'g> {
    graph: &'g ConflictGraph,
    pairs: Vec<(ConflictParent, Atom, Atom)>,
}

impl<'g> Interner<'g> {
    fn pair(&mut self, entry: &ParentAtom) -> usize {
        if let Some(index) = self
            .pairs
            .iter()
            .position(|(parent, atom, _)| *parent == entry.parent && *atom == entry.atom)
        {
            return index;
        }
        self.pairs.push((
            entry.parent.clone(),
            entry.atom.clone(),
            entry.unevaluated.clone(),
        ));
        self.pairs.len() - 1
    }

    /// `hash(pkg)`: `hash(Package._gen_hash_key(...))`, `(type_name, root,
    /// cpv, operation, repo_key)` where repo_key is the repository for an
    /// ebuild and the type name otherwise.
    fn package_hash(&self, package: &PackageInstance) -> i64 {
        let info = self.graph.packages.get(package);
        package_hash(
            &self.graph.eroot,
            package,
            info.is_some_and(|info| info.binary),
            info.map(|info| info.repo.as_str()).unwrap_or_default(),
        )
    }

    fn parent_hash(&self, parent: &ConflictParent) -> i64 {
        parent_hash(&self.graph.eroot, parent, &|package| {
            self.package_hash(package)
        })
    }

    fn pair_hash(&self, pair: usize) -> i64 {
        let (parent, atom, _) = &self.pairs[pair];
        tuple_hash(&[self.parent_hash(parent), str_hash(&atom.to_string())])
    }

    fn triple_hash(&self, pair: usize, other: &PackageInstance) -> i64 {
        let (parent, atom, _) = &self.pairs[pair];
        tuple_hash(&[
            self.parent_hash(parent),
            str_hash(&atom.to_string()),
            self.package_hash(other),
        ])
    }

    /// `self.all_parents.get(pkg)` as the set Python iterates.
    fn parent_set(&mut self, package: &PackageInstance) -> Option<PySet<usize>> {
        let entries = self.graph.parent_atoms.get(package)?;
        let mut set = PySet::new();
        for entry in entries {
            let pair = self.pair(entry);
            set.add(self.pair_hash(pair), pair);
        }
        Some(set)
    }
}

/// `hash(pkg)`: `hash(Package._gen_hash_key(...))`, `(type_name, root, cpv,
/// operation, repo_key)` where repo_key is the repository for an ebuild and
/// the type name otherwise.
pub fn package_hash(eroot: &str, package: &PackageInstance, binary: bool, repo: &str) -> i64 {
    let (type_name, operation) = match (package.installed, binary) {
        (true, _) => ("installed", "nomerge"),
        (false, true) => ("binary", "merge"),
        (false, false) => ("ebuild", "merge"),
    };
    let repo_key = if type_name == "ebuild" {
        repo
    } else {
        type_name
    };
    tuple_hash(&[
        str_hash(type_name),
        str_hash(eroot),
        str_hash(&package.cpv),
        str_hash(operation),
        str_hash(repo_key),
    ])
}

/// `hash(parent)`: a Package's (`package_hash` of it), or
/// `DependencyArg.__hash__`'s `hash((self.arg, self.root_config.root))`.
pub fn parent_hash(
    eroot: &str,
    parent: &ConflictParent,
    package_hash: &dyn Fn(&PackageInstance) -> i64,
) -> i64 {
    match parent {
        ConflictParent::Package(package) => package_hash(package),
        ConflictParent::Argument(argument) => {
            tuple_hash(&[str_hash(&argument.arg()), str_hash(eroot)])
        }
    }
}

/// The order Python iterates a set of the strings in `values`.
fn str_order(values: &BTreeSet<String>) -> Vec<String> {
    let values: Vec<&String> = values.iter().collect();
    str_set_order(&values)
}

/// `findAtomForPackage(pkg, modified_use=_pkg_use_enabled(pkg))`.
fn matches(atom: &Atom, package: &ConflictPackage) -> bool {
    candidate_matches(atom, &package.candidate)
}

/// [`matches`] for an atom whose unevaluated form is `unevaluated`:
/// `match_from_list` also skips a package missing a flag of
/// `atom.unevaluated_atom.use.required` from its IUSE.
fn matches_evaluated(atom: &Atom, unevaluated: &Atom, package: &ConflictPackage) -> bool {
    let required = unevaluated
        .use_dep()
        .map(|use_dep| use_dep.required)
        .unwrap_or_default();
    required.iter().all(|flag| package.is_valid_flag(flag)) && matches(atom, package)
}

/// `package` with `use_enabled` in place of its USE.
fn with_use(package: &ConflictPackage, use_enabled: &BTreeSet<String>) -> ConflictPackage {
    let mut package = package.clone();
    package.candidate.use_enabled = use_enabled.clone();
    package
}

/// One entry of `_dynamic_config._conflict_missed_update`, which
/// `_solve_non_slot_operator_slot_conflicts` records for a conflict package
/// it removed from the graph (depgraph.py:2102-2121).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictMissedUpdate {
    /// The removed package (`pkg in non_forced`).
    pub package: PackageInstance,
    /// `_conflict_missed_update[pkg]["slot conflict"]`: the `(parent, atom)`
    /// pairs of the other packages of its conflict whose atom does not match
    /// it, in the order the set iterates.
    pub parent_atoms: Vec<ParentAtom>,
    /// What `pkg_use_display` and `format_unmatched_atom` read of the
    /// package and of its package parents.
    pub packages: BTreeMap<PackageInstance, ConflictPackage>,
}

/// `_solve_non_slot_operator_slot_conflicts`' "Record missed updates" for
/// `removed`, a package of one of `graph`'s conflicts that the solution
/// removes:
///
/// ```text
/// for other in conflict:
///     if other is pkg:
///         continue
///     for parent, atom in self._dynamic_config._parent_atoms.get(other, []):
///         if not atom.match(pkg.with_use(self._pkg_use_enabled(pkg))):
///             self._dynamic_config._conflict_missed_update[pkg].setdefault(
///                 "slot conflict", set()).add((parent, atom))
/// ```
///
/// None when `removed` is in no conflict of `graph`.
pub fn conflict_missed_update(
    graph: &ConflictGraph,
    removed: &PackageInstance,
) -> Option<ConflictMissedUpdate> {
    let conflict = graph
        .conflicts
        .iter()
        .find(|conflict| conflict.packages.contains(removed))?;
    let removed_info = graph.packages.get(removed)?;
    let mut interner = Interner {
        graph,
        pairs: Vec::new(),
    };
    let mut missed: PySet<usize> = PySet::new();
    for other in &conflict.packages {
        if other == removed {
            continue;
        }
        let Some(parents) = interner.parent_set(other) else {
            continue;
        };
        for pair in parents.iter().copied() {
            let (_, atom, unevaluated) = &interner.pairs[pair];
            if !matches_evaluated(atom, unevaluated, removed_info) {
                missed.add(interner.pair_hash(pair), pair);
            }
        }
    }
    let parent_atoms: Vec<ParentAtom> = missed
        .iter()
        .map(|pair| {
            let (parent, atom, unevaluated) = &interner.pairs[*pair];
            ParentAtom {
                parent: parent.clone(),
                atom: atom.clone(),
                unevaluated: unevaluated.clone(),
            }
        })
        .collect();
    let mut packages = BTreeMap::new();
    packages.insert(removed.clone(), removed_info.clone());
    for entry in &parent_atoms {
        if let ConflictParent::Package(parent) = &entry.parent
            && let Some(info) = graph.packages.get(parent)
        {
            packages.insert(parent.clone(), info.clone());
        }
    }
    Some(ConflictMissedUpdate {
        package: removed.clone(),
        parent_atoms,
        packages,
    })
}

/// `format_unmatched_atom(pkg, atom, pkg_use_enabled)`
/// (`_emerge/resolver/output.py:892-994`): `atom` as text, and a line as long
/// as it with `^` under each character of the parts `package` does not
/// match (cp; else operator and version, slot/sub-slot, and the USE
/// tokens). Soname atoms (`if atom.soname: return f"{atom}", ""`) are not
/// dependency atoms here.
pub fn format_unmatched_atom(
    package: &ConflictPackage,
    atom: &Atom,
    unevaluated: &Atom,
) -> (String, String) {
    let atom_str = atom.to_string();
    let mut highlight: BTreeSet<usize> = BTreeSet::new();
    let perform_coloring = |highlight: &BTreeSet<usize>| {
        let marker: String = (0..atom_str.chars().count())
            .map(|index| if highlight.contains(&index) { '^' } else { ' ' })
            .collect();
        (atom_str.clone(), marker)
    };
    let atom_cp = atom.cp();
    if atom_cp != crate::version::split_cpv(&package.candidate.cpv).0 {
        // Highlight the cp part only.
        if let Some(start) = atom_str.find(&atom_cp) {
            highlight.extend(start..start + atom_cp.len());
        }
        return perform_coloring(&highlight);
    }

    // `version_atom = atom.without_repo.without_slot.without_use`
    let mut version_atom = atom.without_slot().without_use();
    version_atom.repo = None;
    let highlight_version = !matches(&version_atom, package);

    let package_slot = package.candidate.slot.as_deref().unwrap_or("0");
    let package_sub_slot = package
        .candidate
        .sub_slot
        .as_deref()
        .unwrap_or(package_slot);
    let highlight_slot = atom.slot().is_some_and(|slot| slot != package_slot)
        || atom
            .sub_slot()
            .is_some_and(|sub_slot| sub_slot != package_sub_slot);

    if highlight_version {
        // `if op == "=*": op = "="; ver += "*"`
        let (op, ver) = match atom.operator {
            Some(Operator::EqualGlob) => (
                Some("="),
                atom.version.as_deref().map(|version| format!("{version}*")),
            ),
            operator => (operator.map(Operator::as_portage_str), atom.version.clone()),
        };
        if let Some(op) = op {
            highlight.extend(0..op.len());
        }
        if let Some(ver) = ver
            && let Some(start) = atom_str.rfind(&ver)
        {
            highlight.extend(start..start + ver.len());
        }
    }

    if highlight_slot && let Some(slot) = atom.slot() {
        let mut slot_str = format!(":{slot}");
        if let Some(sub_slot) = atom.sub_slot() {
            slot_str.push_str(&format!("/{sub_slot}"));
        }
        if let Some(operator) = atom.slot_operator() {
            slot_str.push_str(operator);
        }
        if let Some(start) = atom_str.find(&slot_str) {
            highlight.extend(start..start + slot_str.len());
        }
    }

    let mut highlight_use: Vec<String> = Vec::new();
    if let Some(use_dep) = atom.use_dep() {
        // `use_atom = f"{atom.cp}[{atom.use!s}]"`
        let use_atom = {
            let mut use_atom = version_atom.clone();
            use_atom.operator = None;
            use_atom.version = None;
            use_atom.with_use_dep(&use_dep)
        };
        if !matches(&use_atom, package) {
            let required = unevaluated
                .use_dep()
                .map(|use_dep| use_dep.required)
                .unwrap_or_default();
            let missing_iuse: Vec<String> = str_order(&required)
                .into_iter()
                .filter(|flag| !package.is_valid_flag(flag))
                .collect();
            if !missing_iuse.is_empty() {
                highlight_use = missing_iuse;
            } else {
                // Use conditionals not met.
                let violated = use_dep.violated_conditionals(
                    package.use_enabled(),
                    |flag| package.is_valid_flag(flag),
                    None,
                );
                highlight_use = union_order(&violated);
            }
        }
        if !highlight_use.is_empty()
            && let Some(open) = atom_str.find('[')
        {
            let mut index = open + 1;
            for token in &use_dep.tokens {
                let name = token
                    .text
                    .trim_start_matches(['-', '!'])
                    .trim_end_matches(['=', '?']);
                if highlight_use.iter().any(|flag| flag == name) {
                    highlight.extend(index..index + token.text.len());
                }
                index += token.text.len() + 1;
            }
        }
    }

    perform_coloring(&highlight)
}

/// `slot_conflict_handler(depgraph)`, then `get_conflict()` and
/// `get_explanation()`.
pub fn explain(graph: &ConflictGraph, options: HandlerOptions) -> ConflictReport {
    let mut interner = Interner {
        graph,
        pairs: Vec::new(),
    };
    let mut state = MessageState::default();
    let sections = prepare_conflict_msg(&mut interner, &mut state, options);
    // `all_conflict_atoms_by_slotatom`: per conflict, the set of the
    // `(ppkg, atom)` pairs of every package in it.
    let mut atoms_by_slot: Vec<PySet<usize>> = Vec::new();
    let mut conflict_nodes: BTreeSet<PackageInstance> = BTreeSet::new();
    for conflict in &graph.conflicts {
        let mut set = PySet::new();
        for package in &conflict.packages {
            conflict_nodes.insert(package.clone());
            if let Some(parents) = interner.parent_set(package) {
                for pair in parents.iter() {
                    set.add(interner.pair_hash(*pair), *pair);
                }
            }
        }
        atoms_by_slot.push(set);
    }
    let mut solutions: Vec<BTreeMapInOrder> = Vec::new();
    let mut configurations = ConfigurationGenerator::new(graph);
    let mut first_config = true;
    while let Some(config) = configurations.next() {
        let new_solutions =
            check_configuration(&interner, &config, &atoms_by_slot, &conflict_nodes);
        if !new_solutions.is_empty() {
            solutions.extend(new_solutions);
            if first_config {
                break;
            }
        }
        first_config = false;
        if graph.conflicts.len() > 4 {
            break;
        }
    }
    let mut changes: Vec<UseChangeSet> = Vec::new();
    for solution in &solutions {
        add_change(&mut changes, get_change(graph, solution));
    }
    let explanation = if state.is_a_version_conflict {
        None
    } else if state.conflict_is_unspecific && !(options.newuse && options.update) {
        Some(Explanation::Unspecific)
    } else if solutions.is_empty() {
        None
    } else {
        Some(Explanation::Solutions {
            several_conflicts: graph.conflicts.len() != 1,
            one_solution: solutions.len() == 1,
            changes: changes.clone(),
        })
    };
    ConflictReport {
        sections,
        any_omitted_parents: state.any_omitted_parents,
        need_rebuild: state.need_rebuild,
        explanation,
        changes,
    }
}

#[derive(Default)]
struct MessageState {
    need_rebuild: Vec<(PackageInstance, &'static str)>,
    any_omitted_parents: bool,
    conflict_is_unspecific: bool,
    is_a_version_conflict: bool,
}

/// `_prepare_conflict_msg_and_check_for_specificity`.
fn prepare_conflict_msg(
    interner: &mut Interner<'_>,
    state: &mut MessageState,
    options: HandlerOptions,
) -> Vec<ConflictSection> {
    let graph = interner.graph;
    let mut sections = Vec::new();
    for conflict in &graph.conflicts {
        let mut packages = Vec::new();
        for package in &conflict.packages {
            let pulled_in_by = match interner.parent_set(package) {
                Some(parents) if !parents.is_empty() => {
                    package_parents(interner, state, options, conflict, package, &parents)
                }
                _ => PulledInBy::NoParents,
            };
            packages.push(PackageSection {
                package: package.clone(),
                pulled_in_by,
            });
        }
        sections.push(ConflictSection {
            slot_atom: conflict.slot_atom.clone(),
            packages,
        });
    }
    sections
}

/// The "pulled in by" part of one conflicting package.
fn package_parents(
    interner: &Interner<'_>,
    state: &mut MessageState,
    options: HandlerOptions,
    conflict: &SlotConflict,
    package: &PackageInstance,
    parents: &PySet<usize>,
) -> PulledInBy {
    let graph = interner.graph;
    let verbose = options.verbose_conflicts;
    let info = |package: &PackageInstance| graph.packages.get(package);
    let mut collision_reasons: Vec<(Reason, PySet<ReasonEntry>)> = Vec::new();
    let add_reason =
        |reasons: &mut Vec<(Reason, PySet<ReasonEntry>)>, key: Reason, hash: i64, entry| {
            match reasons.iter_mut().find(|(other, _)| *other == key) {
                Some((_, set)) => set.add(hash, entry),
                None => {
                    let mut set = PySet::new();
                    set.add(hash, entry);
                    reasons.push((key, set));
                }
            }
        };
    let mut num_all_specific_atoms: usize = 0;
    let other_index = |other: &PackageInstance| {
        conflict
            .packages
            .iter()
            .position(|candidate| candidate == other)
    };
    for pair in parents.iter().copied() {
        let (parent, atom, unevaluated) = &interner.pairs[pair];
        let without_use = atom.without_use();
        let without_use_and_slot = without_use.without_slot();
        for other in &conflict.packages {
            if other == package {
                continue;
            }
            let Some(other_info) = info(other) else {
                continue;
            };
            let entry = ReasonEntry {
                pair,
                other: other_index(other),
            };
            let hash = interner.triple_hash(pair, other);
            if !matches(&without_use_and_slot, other_info) {
                if let Some(operator) = atom.operator {
                    let sub_type = match operator {
                        Operator::GreaterEqual | Operator::Greater => Some("ge"),
                        Operator::Equal | Operator::EqualGlob | Operator::Tilde => Some("eq"),
                        Operator::LessEqual | Operator::Less => Some("le"),
                    };
                    add_reason(
                        &mut collision_reasons,
                        Reason::Version(sub_type),
                        hash,
                        entry,
                    );
                    num_all_specific_atoms += 1;
                }
            } else if !matches(&without_use, other_info) {
                let slot = atom.slot.as_ref();
                let key = Reason::Slot(
                    slot.and_then(|slot| slot.slot.clone()),
                    slot.and_then(|slot| slot.sub_slot.clone()),
                    slot.and_then(|slot| slot.operator.clone()),
                );
                add_reason(&mut collision_reasons, key, hash, entry);
                num_all_specific_atoms += 1;
            } else if !matches_evaluated(atom, unevaluated, other_info) {
                let required = unevaluated
                    .use_dep()
                    .map(|use_dep| use_dep.required)
                    .unwrap_or_default();
                let missing_iuse: Vec<String> = str_order(&required)
                    .into_iter()
                    .filter(|flag| !other_info.is_valid_flag(flag))
                    .collect();
                if !missing_iuse.is_empty() {
                    for flag in missing_iuse {
                        add_reason(
                            &mut collision_reasons,
                            Reason::Use(flag),
                            hash,
                            entry.clone(),
                        );
                    }
                    num_all_specific_atoms += 1;
                } else {
                    // Use conditionals not met.
                    let violated = atom.use_dep().map(|use_dep| {
                        use_dep.violated_conditionals(
                            other_info.use_enabled(),
                            |flag| other_info.is_valid_flag(flag),
                            None,
                        )
                    });
                    if let Some(violated) = violated {
                        for flag in union_order(&violated) {
                            add_reason(
                                &mut collision_reasons,
                                Reason::Use(flag),
                                hash,
                                entry.clone(),
                            );
                        }
                    }
                    num_all_specific_atoms += 1;
                }
            } else if matches!(parent, ConflictParent::Argument(ArgumentParent::Atom(_)))
                && other.installed
            {
                add_reason(
                    &mut collision_reasons,
                    Reason::AtomArg,
                    interner.pair_hash(pair),
                    ReasonEntry { pair, other: None },
                );
                num_all_specific_atoms += 1;
            }
        }
    }

    let mut selected_for_display: PySet<usize> = PySet::new();
    let mut unconditional_use_deps: PySet<usize> = PySet::new();
    let select = |set: &mut PySet<usize>, pair: usize| set.add(interner.pair_hash(pair), pair);
    for (key, entries) in &collision_reasons {
        match key {
            Reason::Version(sub_type) => {
                // Find the atom with version that is as far away as possible.
                let mut best_matches: Vec<(String, usize)> = Vec::new();
                for entry in entries.iter() {
                    let atom = &interner.pairs[entry.pair].1;
                    let cp = atom.cp();
                    match best_matches.iter_mut().find(|(other, _)| *other == cp) {
                        Some((_, best)) => {
                            let best_atom = &interner.pairs[*best].1;
                            let order = crate::version::vercmp(
                                atom.version.as_deref().unwrap_or_default(),
                                best_atom.version.as_deref().unwrap_or_default(),
                            );
                            if (*sub_type == Some("ge") && order.is_gt())
                                || (*sub_type == Some("le") && order.is_lt())
                                || (*sub_type == Some("eq") && order.is_gt())
                            {
                                *best = entry.pair;
                            }
                        }
                        None => best_matches.push((cp, entry.pair)),
                    }
                    if verbose {
                        select(&mut selected_for_display, entry.pair);
                    }
                }
                if !verbose {
                    for (_, pair) in best_matches {
                        select(&mut selected_for_display, pair);
                    }
                }
            }
            Reason::Slot(..) => {
                // Check for packages that might need to be rebuilt, but
                // cannot be rebuilt for some reason.
                for entry in entries.iter() {
                    let (parent, atom, _) = &interner.pairs[entry.pair];
                    let ConflictParent::Package(parent_package) = parent else {
                        continue;
                    };
                    if !parent_package.installed || !slot_operator_built(atom) {
                        continue;
                    }
                    let Some(parent_info) = info(parent_package) else {
                        continue;
                    };
                    let reason = if parent_info.excluded {
                        Some("matched by --exclude argument")
                    } else if parent_info.useoldpkg {
                        Some("matched by --useoldpkg-atoms argument")
                    } else if options.usepkgonly {
                        // This case is tricky, so keep quiet in order to
                        // avoid false-positives.
                        None
                    } else if !parent_info.equiv_ebuild_visible {
                        Some("ebuild is masked or unavailable")
                    } else {
                        None
                    };
                    if let Some(reason) = reason {
                        select(&mut selected_for_display, entry.pair);
                        match state
                            .need_rebuild
                            .iter_mut()
                            .find(|(other, _)| other == parent_package)
                        {
                            Some((_, existing)) => *existing = reason,
                            None => state.need_rebuild.push((parent_package.clone(), reason)),
                        }
                    }
                }
                for entry in entries.iter() {
                    select(&mut selected_for_display, entry.pair);
                    if !verbose {
                        break;
                    }
                }
            }
            Reason::Use(flag) => {
                // Prefer atoms with unconditional use deps over, because
                // it's not possible to change them on the parent, which means
                // there are fewer possible solutions.
                for entry in entries.iter() {
                    let (parent, _, unevaluated) = &interner.pairs[entry.pair];
                    let Some(other_info) = entry
                        .other
                        .and_then(|index| conflict.packages.get(index))
                        .and_then(info)
                    else {
                        continue;
                    };
                    let unevaluated_use = unevaluated.use_dep();
                    let required = unevaluated_use
                        .as_ref()
                        .map(|use_dep| use_dep.required.clone())
                        .unwrap_or_default();
                    let missing_iuse = required.iter().any(|flag| !other_info.is_valid_flag(flag));
                    if missing_iuse {
                        select(&mut unconditional_use_deps, entry.pair);
                    } else {
                        let parent_use = match parent {
                            ConflictParent::Package(parent_package) => {
                                info(parent_package).map(|parent| parent.use_enabled().clone())
                            }
                            ConflictParent::Argument(_) => None,
                        };
                        // `violated_atom.use is None` only for an atom
                        // without USE deps: autounmask changed parent_use so
                        // the unevaluated atom matches now (bug #374423).
                        let Some(violated) = unevaluated_use.map(|use_dep| {
                            use_dep.violated_conditionals(
                                other_info.use_enabled(),
                                |flag| other_info.is_valid_flag(flag),
                                parent_use.as_ref(),
                            )
                        }) else {
                            continue;
                        };
                        if violated.enabled.contains(flag) || violated.disabled.contains(flag) {
                            select(&mut unconditional_use_deps, entry.pair);
                        }
                    }
                    // When USE flags are removed, it can be essential to see
                    // all broken reverse dependencies here, so don't omit
                    // any.
                    select(&mut selected_for_display, entry.pair);
                }
            }
            Reason::AtomArg => {
                for entry in entries.iter() {
                    select(&mut selected_for_display, entry.pair);
                }
            }
        }
    }

    // Show unconditional use deps first, since those are more problematic
    // than the conditional kind.
    let mut ordered: Vec<usize> = unconditional_use_deps.iter().copied().collect();
    if selected_for_display.len() > unconditional_use_deps.len() {
        for pair in selected_for_display.iter() {
            if !ordered.contains(pair) {
                ordered.push(*pair);
            }
        }
    }
    let mut lines = Vec::new();
    for pair in ordered {
        let (parent, atom, unevaluated) = &interner.pairs[pair];
        if let ConflictParent::Argument(ArgumentParent::Atom(_)) = parent {
            lines.push(ParentLine::AtomArg {
                atom: atom.to_string(),
            });
            continue;
        }
        // Display the specific atom from SetArg or Package types.
        let mut version_violated = false;
        let mut slot_violated = false;
        let mut use_flags: Vec<String> = Vec::new();
        for (key, entries) in &collision_reasons {
            if entries.iter().any(|entry| entry.pair == pair) {
                match key {
                    Reason::Version(_) => version_violated = true,
                    Reason::Slot(..) => slot_violated = true,
                    Reason::Use(flag) => use_flags.push(flag.clone()),
                    Reason::AtomArg => {}
                }
            }
        }
        if version_violated || slot_violated {
            state.is_a_version_conflict = true;
        }
        lines.push(ParentLine::Atom {
            segments: highlight_violations(
                unevaluated,
                version_violated,
                &use_flags,
                slot_violated,
            ),
            parent: parent.clone(),
        });
    }
    let selected = selected_for_display.len();
    if selected == 0 {
        state.conflict_is_unspecific = true;
    }
    let omitted = num_all_specific_atoms.saturating_sub(selected);
    if omitted > 0 {
        state.any_omitted_parents = true;
    }
    PulledInBy::Parents {
        lines,
        omitted,
        selected,
    }
}

/// `violated_atom.use.enabled.union(violated_atom.use.disabled)` in the
/// order Python iterates it.
fn union_order(use_dep: &UseDep) -> Vec<String> {
    let mut set = PySet::new();
    for flag in str_order(&use_dep.enabled)
        .into_iter()
        .chain(str_order(&use_dep.disabled))
    {
        set.add(str_hash(&flag), flag);
    }
    set.iter().cloned().collect()
}

/// `Atom.slot_operator_built`: `slot_operator == "=" and sub_slot is not
/// None`.
fn slot_operator_built(atom: &Atom) -> bool {
    atom.slot_operator() == Some("=") && atom.sub_slot().is_some()
}

/// `highlight_violations(atom, version, use, slot_violated)`: the atom as
/// written, split where `colorize("BAD", ...)` wraps a part.
fn highlight_violations(
    atom: &Atom,
    version: bool,
    use_flags: &[String],
    slot_violated: bool,
) -> Vec<(String, bool)> {
    let atom_str = atom.to_string();
    let mut colored: Vec<(usize, usize)> = Vec::new();
    let slot_str = || {
        let mut slot_str = String::new();
        if let Some(slot) = atom.slot() {
            slot_str = format!(":{slot}");
        }
        if let Some(sub_slot) = atom.sub_slot() {
            slot_str.push_str(&format!("/{sub_slot}"));
        }
        if let Some(operator) = atom.slot_operator() {
            slot_str.push_str(operator);
        }
        slot_str
    };
    if version {
        let op = atom.operator.map(|operator| match operator {
            Operator::EqualGlob => "=",
            other => other.as_portage_str(),
        });
        if let Some(op) = op {
            colored.push((0, op.len()));
        }
        if let Some(ver) = atom.version.as_deref()
            && let Some(start) = atom_str.rfind(ver)
        {
            colored.push((start, start + ver.len()));
        }
        let slot_str = slot_str();
        if !slot_str.is_empty()
            && let Some(start) = atom_str.find(&slot_str)
        {
            colored.push((start, start + slot_str.len()));
        }
    } else if slot_violated {
        let slot_str = slot_str();
        if !slot_str.is_empty()
            && let Some(start) = atom_str.find(&slot_str)
        {
            colored.push((start, start + slot_str.len()));
        }
    }
    if !use_flags.is_empty()
        && let Some(use_dep) = atom.use_dep()
        && let Some(open) = atom_str.find('[')
    {
        let mut index = open + 1;
        for token in &use_dep.tokens {
            let name = token
                .text
                .trim_start_matches(['-', '!'])
                .trim_end_matches(['=', '?']);
            if use_flags.iter().any(|flag| flag == name) {
                colored.push((index, index + token.text.len()));
            }
            index += 1 + token.text.len();
        }
    }
    colored.sort_unstable();
    let mut segments = Vec::new();
    let mut position = 0;
    for (start, end) in colored {
        if start < position {
            continue;
        }
        if start > position {
            segments.push((atom_str[position..start].to_string(), false));
        }
        segments.push((atom_str[start..end].to_string(), true));
        position = end;
    }
    if position < atom_str.len() {
        segments.push((atom_str[position..].to_string(), false));
    }
    segments
}

/// A dict that keeps insertion order: package -> flag -> state.
type BTreeMapInOrder = Vec<(PackageInstance, Vec<(String, FlagState)>)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlagState {
    /// `""`.
    Unset,
    Cond,
    Enabled,
    Disabled,
    Contradiction,
}

/// `_configuration_generator`: one package per conflict, installed packages
/// tried last, the last conflict's choice changing fastest.
struct ConfigurationGenerator {
    conflict_pkgs: Vec<Vec<PackageInstance>>,
    ids: Vec<usize>,
    first: bool,
}

impl ConfigurationGenerator {
    fn new(graph: &ConflictGraph) -> Self {
        let conflict_pkgs: Vec<Vec<PackageInstance>> = graph
            .conflicts
            .iter()
            .map(|conflict| {
                let mut packages: Vec<PackageInstance> = conflict
                    .packages
                    .iter()
                    .filter(|package| !package.installed)
                    .cloned()
                    .collect();
                packages.extend(
                    conflict
                        .packages
                        .iter()
                        .filter(|package| package.installed)
                        .cloned(),
                );
                packages
            })
            .collect();
        Self {
            ids: vec![0; conflict_pkgs.len()],
            conflict_pkgs,
            first: true,
        }
    }

    fn next(&mut self) -> Option<Vec<PackageInstance>> {
        if self.conflict_pkgs.is_empty() {
            return None;
        }
        if self.first {
            self.first = false;
        } else if !self.advance(self.ids.len() - 1) {
            return None;
        }
        Some(
            self.ids
                .iter()
                .zip(&self.conflict_pkgs)
                .map(|(id, packages)| packages[*id].clone())
                .collect(),
        )
    }

    fn advance(&mut self, id: usize) -> bool {
        if self.ids[id] == self.conflict_pkgs[id].len() - 1 {
            return id > 0 && self.advance(id - 1);
        }
        self.ids[id] += 1;
        for other in &mut self.ids[id + 1..] {
            *other = 0;
        }
        true
    }
}

/// `_check_configuration`: the solutions for one configuration (empty when
/// it is rejected).
fn check_configuration(
    interner: &Interner<'_>,
    config: &[PackageInstance],
    atoms_by_slot: &[PySet<usize>],
    conflict_nodes: &BTreeSet<PackageInstance>,
) -> Vec<BTreeMapInOrder> {
    const CHECK_CONFIGURATION_MAX: usize = 1024;
    let graph = interner.graph;
    let info = |package: &PackageInstance| graph.packages.get(package);
    // An installed package can only be part of a valid configuration if it
    // has no pending use changes. Otherwise the ebuild will be pulled in
    // again.
    for package in config.iter().filter(|package| package.installed) {
        let Some(package_info) = info(package) else {
            return Vec::new();
        };
        for conflict in &graph.conflicts {
            if !conflict.packages.contains(package) {
                continue;
            }
            for other in conflict.packages.iter().filter(|other| *other != package) {
                let Some(other_info) = info(other) else {
                    continue;
                };
                if package_info.iuse_all != other_info.iuse_all
                    || package_info.use_enabled() != other_info.use_enabled()
                {
                    return Vec::new();
                }
            }
        }
    }

    let mut all_involved_flags: Vec<Vec<(String, FlagState)>> = Vec::new();
    for (index, package) in config.iter().enumerate() {
        let Some(package_info) = info(package) else {
            return Vec::new();
        };
        let mut involved: Vec<(String, FlagState)> = Vec::new();
        for pair in atoms_by_slot[index].iter().copied() {
            let (parent, atom, unevaluated) = &interner.pairs[pair];
            if let ConflictParent::Package(parent_package) = parent
                && conflict_nodes.contains(parent_package)
                && !config.contains(parent_package)
            {
                // The parent is part of a slot conflict itself and is not
                // part of the current config.
                continue;
            }
            if matches_evaluated(atom, unevaluated, package_info) {
                continue;
            }
            if !matches(&atom.without_use(), package_info) {
                // Version range does not match.
                return Vec::new();
            }
            let unevaluated_use = unevaluated.use_dep();
            let required = unevaluated_use
                .as_ref()
                .map(|use_dep| use_dep.required.clone())
                .unwrap_or_default();
            if required
                .iter()
                .any(|flag| !package_info.is_valid_flag(flag))
            {
                // Missing IUSE.
                return Vec::new();
            }
            let parent_info = match parent {
                ConflictParent::Package(parent_package) if !parent_package.installed => {
                    info(parent_package)
                }
                _ => None,
            };
            let violated = match parent_info {
                // We cannot assume that it's possible to reinstall the
                // package. Do not check if some of its atom has
                // use.conditional.
                None => atom.use_dep().map(|use_dep| {
                    use_dep.violated_conditionals(
                        package_info.use_enabled(),
                        |flag| package_info.is_valid_flag(flag),
                        None,
                    )
                }),
                Some(parent_info) => {
                    let Some(violated) = unevaluated_use.map(|use_dep| {
                        use_dep.violated_conditionals(
                            package_info.use_enabled(),
                            |flag| package_info.is_valid_flag(flag),
                            Some(parent_info.use_enabled()),
                        )
                    }) else {
                        continue;
                    };
                    Some(violated)
                }
            };
            let Some(violated) = violated else {
                continue;
            };
            if package.installed && !(violated.enabled.is_empty() && violated.disabled.is_empty()) {
                // We can't change USE of an installed package.
                return Vec::new();
            }
            for flag in str_order(&violated.required) {
                let state = involved
                    .iter()
                    .find(|(other, _)| *other == flag)
                    .map_or(FlagState::Unset, |(_, state)| *state);
                let new_state = if violated.enabled.contains(&flag) {
                    if matches!(
                        state,
                        FlagState::Unset | FlagState::Cond | FlagState::Enabled
                    ) {
                        FlagState::Enabled
                    } else {
                        FlagState::Contradiction
                    }
                } else if violated.disabled.contains(&flag) {
                    if matches!(
                        state,
                        FlagState::Unset | FlagState::Cond | FlagState::Disabled
                    ) {
                        FlagState::Disabled
                    } else {
                        FlagState::Contradiction
                    }
                } else if state == FlagState::Unset {
                    FlagState::Cond
                } else {
                    state
                };
                set_state(&mut involved, &flag, new_state);
            }
        }
        if package.installed {
            // We don't change the installed pkg's USE. Force all involved
            // flags to the same value as the installed package has it.
            for (flag, state) in &mut involved {
                let enabled = package_info.use_enabled().contains(flag.as_str());
                *state = match *state {
                    FlagState::Enabled if !enabled => FlagState::Contradiction,
                    FlagState::Disabled if enabled => FlagState::Contradiction,
                    FlagState::Cond if enabled => FlagState::Enabled,
                    FlagState::Cond => FlagState::Disabled,
                    other => other,
                };
            }
        }
        if involved
            .iter()
            .any(|(_, state)| *state == FlagState::Contradiction)
        {
            return Vec::new();
        }
        all_involved_flags.push(involved);
    }

    let mut solutions = Vec::new();
    let mut candidates = SolutionCandidates::new(&all_involved_flags);
    let mut checked = 0;
    while let Some(candidate) = candidates.next() {
        if let Some(solution) = check_solution(interner, config, &candidate, atoms_by_slot) {
            solutions.push(solution);
        }
        checked += 1;
        if checked >= CHECK_CONFIGURATION_MAX {
            break;
        }
    }
    solutions
}

fn set_state(flags: &mut Vec<(String, FlagState)>, flag: &str, state: FlagState) {
    match flags.iter_mut().find(|(other, _)| other == flag) {
        Some((_, existing)) => *existing = state,
        None => flags.push((flag.to_string(), state)),
    }
}

/// `_solution_candidate_generator`: every "cond" flag tried disabled, then
/// enabled, the last one changing fastest.
struct SolutionCandidates {
    flags: Vec<Vec<(String, FlagState)>>,
    conditional: Vec<(usize, usize)>,
    first: bool,
}

impl SolutionCandidates {
    fn new(all_involved_flags: &[Vec<(String, FlagState)>]) -> Self {
        let mut flags = all_involved_flags.to_vec();
        let mut conditional = Vec::new();
        for (index, involved) in flags.iter_mut().enumerate() {
            for (position, (_, state)) in involved.iter_mut().enumerate() {
                if !matches!(*state, FlagState::Enabled | FlagState::Disabled) {
                    *state = FlagState::Disabled;
                    conditional.push((index, position));
                }
            }
        }
        Self {
            flags,
            conditional,
            first: true,
        }
    }

    fn next(&mut self) -> Option<Vec<Vec<(String, FlagState)>>> {
        if self.first {
            self.first = false;
        } else if self.conditional.is_empty() || !self.advance(self.conditional.len() - 1) {
            return None;
        }
        Some(self.flags.clone())
    }

    fn advance(&mut self, id: usize) -> bool {
        let (index, position) = self.conditional[id];
        if self.flags[index][position].1 == FlagState::Enabled {
            return id > 0 && self.advance(id - 1);
        }
        self.flags[index][position].1 = FlagState::Enabled;
        for &(index, position) in &self.conditional[id + 1..] {
            self.flags[index][position].1 = FlagState::Disabled;
        }
        true
    }
}

/// `_force_flag_for_package`.
fn force_flag(
    required_changes: &mut BTreeMapInOrder,
    use_enabled: &BTreeSet<String>,
    package: &PackageInstance,
    flag: &str,
    state: FlagState,
) {
    if !matches!(state, FlagState::Enabled | FlagState::Disabled) {
        return;
    }
    let position = match required_changes
        .iter()
        .position(|(other, _)| other == package)
    {
        Some(position) => position,
        None => {
            required_changes.push((package.clone(), Vec::new()));
            required_changes.len() - 1
        }
    };
    let changes = &mut required_changes[position].1;
    let current = changes
        .iter()
        .find(|(other, _)| other == flag)
        .map_or(FlagState::Unset, |(_, state)| *state);
    let new_state = if state == FlagState::Disabled {
        if current == FlagState::Enabled {
            FlagState::Contradiction
        } else if use_enabled.contains(flag) {
            FlagState::Disabled
        } else {
            current
        }
    } else if current == FlagState::Disabled {
        FlagState::Contradiction
    } else {
        FlagState::Enabled
    };
    set_state(changes, flag, new_state);
}

/// `_check_solution`.
fn check_solution(
    interner: &Interner<'_>,
    config: &[PackageInstance],
    all_involved_flags: &[Vec<(String, FlagState)>],
    atoms_by_slot: &[PySet<usize>],
) -> Option<BTreeMapInOrder> {
    let graph = interner.graph;
    let info = |package: &PackageInstance| graph.packages.get(package);
    let mut required_changes: BTreeMapInOrder = Vec::new();
    for (index, package) in config.iter().enumerate() {
        let package_info = info(package)?;
        if !package.installed {
            // We can't change the USE of installed packages.
            for (flag, state) in &all_involved_flags[index] {
                if !package_info.is_valid_flag(flag) {
                    continue;
                }
                force_flag(
                    &mut required_changes,
                    package_info.use_enabled(),
                    package,
                    flag,
                    *state,
                );
            }
        }
        // Go through all (parent, atom) pairs for the current slot conflict.
        for pair in atoms_by_slot[index].iter().copied() {
            let (parent, _, unevaluated) = &interner.pairs[pair];
            let Some(use_dep) = unevaluated.use_dep() else {
                // No need to force something for an atom without USE
                // conditionals. These atoms are already satisfied.
                continue;
            };
            let Some(conditional) = use_dep.conditional.as_ref() else {
                continue;
            };
            let ConflictParent::Package(parent_package) = parent else {
                continue;
            };
            let parent_use = info(parent_package)
                .map(|parent| parent.use_enabled().clone())
                .unwrap_or_default();
            for (flag, state) in &all_involved_flags[index] {
                if !use_dep.required.contains(flag) {
                    continue;
                }
                let forced = if conditional.enabled.contains(flag) {
                    // [flag?]
                    (*state == FlagState::Disabled).then_some(FlagState::Disabled)
                } else if conditional.disabled.contains(flag) {
                    // [!flag?]
                    (*state == FlagState::Enabled).then_some(FlagState::Disabled)
                } else if conditional.equal.contains(flag) {
                    // [flag=]
                    match state {
                        FlagState::Enabled => Some(FlagState::Enabled),
                        FlagState::Disabled => Some(FlagState::Disabled),
                        _ => None,
                    }
                } else if conditional.not_equal.contains(flag) {
                    // [!flag=]
                    match state {
                        FlagState::Enabled => Some(FlagState::Disabled),
                        FlagState::Disabled => Some(FlagState::Enabled),
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(forced) = forced {
                    force_flag(
                        &mut required_changes,
                        &parent_use,
                        parent_package,
                        flag,
                        forced,
                    );
                }
            }
        }
    }

    if required_changes.iter().any(|(_, changes)| {
        changes
            .iter()
            .any(|(_, state)| !matches!(state, FlagState::Enabled | FlagState::Disabled))
    }) {
        return None;
    }

    let new_use = |package: &PackageInstance| -> Option<BTreeSet<String>> {
        let mut use_enabled = info(package)?.use_enabled().clone();
        if let Some((_, changes)) = required_changes.iter().find(|(other, _)| other == package) {
            for (flag, state) in changes {
                if *state == FlagState::Enabled {
                    use_enabled.insert(flag.clone());
                } else {
                    use_enabled.remove(flag);
                }
            }
        }
        Some(use_enabled)
    };
    // Check if all atoms are satisfied after the changes are applied.
    for (index, package) in config.iter().enumerate() {
        let package_info = with_use(info(package)?, &new_use(package)?);
        for pair in atoms_by_slot[index].iter().copied() {
            let (parent, _, unevaluated) = &interner.pairs[pair];
            let ConflictParent::Package(parent_package) = parent else {
                // It's a SetArg or something like that.
                continue;
            };
            let parent_use = new_use(parent_package).unwrap_or_default();
            let new_atom = match unevaluated.use_dep() {
                Some(use_dep) => {
                    unevaluated.with_use_dep(&use_dep.evaluate_conditionals(&parent_use))
                }
                None => unevaluated.clone(),
            };
            if !matches_evaluated(&new_atom, unevaluated, &package_info) {
                // We managed to create a new problem with our changes.
                return None;
            }
        }
    }

    // Make sure the changes don't violate REQUIRED_USE.
    for (package, _) in &required_changes {
        let Some(package_info) = info(package) else {
            continue;
        };
        let Some(required_use) = package_info.required_use.as_deref() else {
            continue;
        };
        let use_enabled = new_use(package)?;
        let flags: Vec<&str> = use_enabled.iter().map(String::as_str).collect();
        let satisfied = crate::dep::check_required_use(
            required_use,
            &flags,
            |flag| package_info.is_valid_flag(flag),
            package_info.eapi.as_deref(),
        )
        .unwrap_or(false);
        if !satisfied {
            return None;
        }
    }
    (!required_changes.is_empty()).then_some(required_changes)
}

/// `_get_change(solution)`.
fn get_change(graph: &ConflictGraph, solution: &BTreeMapInOrder) -> UseChangeSet {
    let mut change: UseChangeSet = Vec::new();
    for (package, flags) in solution {
        let Some(info) = graph.packages.get(package) else {
            continue;
        };
        for (flag, state) in flags {
            // Triggered by use-dep defaults.
            if !info.is_valid_flag(flag) {
                continue;
            }
            let enabled = info.use_enabled().contains(flag);
            let value = match state {
                FlagState::Enabled if !enabled => true,
                FlagState::Disabled if enabled => false,
                _ => continue,
            };
            match change.iter_mut().find(|(other, _)| other == package) {
                Some((_, flags)) => flags.push((flag.clone(), value)),
                None => change.push((package.clone(), vec![(flag.clone(), value)])),
            }
        }
    }
    change
}

/// `_is_subset(change1, change2)`.
fn is_subset(change1: &UseChangeSet, change2: &UseChangeSet) -> bool {
    change1.iter().all(|(package, flags)| {
        change2
            .iter()
            .find(|(other, _)| other == package)
            .is_some_and(|(_, other_flags)| {
                flags
                    .iter()
                    .all(|flag| other_flags.iter().any(|other| other == flag))
            })
    })
}

/// `_add_change`: keep only minimal changes.
fn add_change(changes: &mut Vec<UseChangeSet>, new_change: UseChangeSet) {
    if changes.iter().any(|change| is_subset(change, &new_change)) {
        return;
    }
    changes.retain(|change| !is_subset(&new_change, change));
    changes.push(new_change);
}
