use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::atom::{Atom, DEPENDENCY_ATOM_OPTIONS};
use crate::cli::{EmergeRequest, RootDeps};
use crate::dbapi::{DbKind, PackageDb, PackageIdentity, PackageMetadata, RootRole};
use crate::dep::{Dep, UseReduceOptions, use_reduce};
use crate::depgraph::{ResolveOutcome, ResolveParams};
use crate::session::Session;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TargetOrigin {
    Argument,
    Set(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExpandedTarget {
    pub atom: String,
    pub origins: BTreeSet<TargetOrigin>,
    /// What Portage's `_show_unsatisfied_dep` names as the root of a failed
    /// dependency chain through this target, innermost first: the argument as
    /// typed (`"A" [argument]`), or the nested sets it came from
    /// (`"@selected" [set]`, `"@world" [argument]`).
    pub roots: Vec<String>,
    /// Every `(arg, atom)` pair of `depgraph._resolve`'s argument walk that
    /// names this target, in walk order.
    pub arguments: Vec<ArgumentRef>,
}

/// One `(arg, atom)` pair `depgraph._resolve` walks (depgraph.py:5509-5516):
/// the arguments in order, each SetArg (nested sets included, see
/// `_expand_set_args`, :3286-3341) with its atoms sorted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArgumentRef {
    /// The pair's position in that walk.
    pub seq: usize,
    /// What display_problems' package.provided warning shows for the
    /// argument (depgraph.py:11351-11356): `arg.arg` as typed for an
    /// atom argument, the atom itself for a SetArg.
    pub shown: String,
    /// The warning's parent name: `"args"` for an atom argument, else the
    /// name of the (innermost) SetArg whose set lists the atom.
    pub parent: String,
}

impl ExpandedTarget {
    pub fn new(atom: String, origin: TargetOrigin) -> Self {
        Self {
            atom,
            origins: BTreeSet::from([origin]),
            roots: Vec::new(),
            arguments: Vec::new(),
        }
    }

    pub fn with_roots(mut self, roots: Vec<String>) -> Self {
        self.roots = roots;
        self
    }

    pub fn add_argument(&mut self, argument: ArgumentRef) {
        self.arguments.push(argument);
    }

    pub fn add_origin(&mut self, origin: TargetOrigin) {
        self.origins.insert(origin);
    }

    pub fn allows_missing_ebuild(&self) -> bool {
        !self.origins.is_empty()
            && self.origins.iter().all(|origin| {
                matches!(
                    origin,
                    TargetOrigin::Set(name) if name == "selected" || name == "world"
                )
            })
    }

    /// Whether an atom argument (`AtomArg`) named this target.
    pub fn named_by_argument(&self) -> bool {
        self.origins.contains(&TargetOrigin::Argument)
    }

    /// Whether an `@set` argument (`SetArg`) named this target.
    pub fn named_by_any_set(&self) -> bool {
        self.origins
            .iter()
            .any(|origin| matches!(origin, TargetOrigin::Set(_)))
    }

    /// Whether `depgraph._resolve` keeps the installed package for this
    /// target when no ebuild is visible: it comes only from @selected,
    /// @system or @world (depgraph.py:5648-5652).
    pub fn kept_installed_without_ebuild(&self) -> bool {
        !self.origins.is_empty()
            && self.origins.iter().all(|origin| {
                matches!(
                    origin,
                    TargetOrigin::Set(name)
                        if name == "selected" || name == "system" || name == "world"
                )
            })
    }

    pub fn comes_from_set(&self, name: &str) -> bool {
        self.origins
            .iter()
            .any(|origin| matches!(origin, TargetOrigin::Set(set) if set == name))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissingSetTarget {
    pub atom: String,
    pub world_file_entry: bool,
}

/// An argument atom listed in package.provided: one entry of
/// `depgraph._dynamic_config._pprovided_args` (depgraph.py:5518-5522).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProvidedArgument {
    pub atom: String,
    pub argument: ArgumentRef,
}

/// The argument problems display_problems reports: `_missing_args`
/// (depgraph.py:11306-11346), then `_pprovided_args` (:11348-11391).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ArgumentProblems {
    /// The missing @selected/@world atoms in `_missing_args` order.
    pub missing: Vec<MissingSetTarget>,
    /// `_pprovided_args`, in `_resolve`'s walk order.
    pub provided: Vec<ProvidedArgument>,
}

impl ArgumentProblems {
    /// `_resolve` returns as soon as an argument fails (depgraph.py:5609-5616,
    /// :5648-5653), so the arguments after it are never checked against
    /// package.provided: keep only the entries walked before `stop_seq`.
    pub fn stop_at(&mut self, stop_seq: usize) {
        self.provided
            .retain(|provided| provided.argument.seq < stop_seq);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ResolutionTargets {
    pub targets: Vec<ExpandedTarget>,
    /// The missing @selected/@world atoms in `_missing_args` order.
    pub missing: Vec<MissingSetTarget>,
    /// The argument atoms a package.provided entry satisfies
    /// (`_pprovided_args`), in walk order.
    pub provided: Vec<ProvidedArgument>,
    /// Every expanded target atom in `depgraph._resolve` order (arguments in
    /// order, each set's atoms sorted, see `SetRegistry::resolve_order`).
    pub resolve_order: Vec<String>,
}

impl ResolutionTargets {
    /// Records a missing @selected/@world atom. `_resolve` appends to
    /// `_missing_args` as it walks the arguments in order, and each SetArg's
    /// atoms in `sorted(arg.pset.getAtoms())` order (depgraph.py:5559-5618),
    /// so the atom is placed by its position in [`Self::resolve_order`],
    /// wherever the port finds it missing.
    pub fn push_missing(&mut self, target: &ExpandedTarget, world_file_entry: bool) {
        if self
            .missing
            .iter()
            .any(|missing| missing.atom == target.atom)
        {
            return;
        }
        let position = |atom: &str| self.resolve_order.iter().position(|known| known == atom);
        let at = position(&target.atom);
        let index = self
            .missing
            .iter()
            .position(|missing| position(&missing.atom) > at)
            .unwrap_or(self.missing.len());
        self.missing.insert(
            index,
            MissingSetTarget {
                atom: target.atom.clone(),
                world_file_entry,
            },
        );
    }

    /// Records each `(arg, atom)` pair of `target` in `_pprovided_args`
    /// (depgraph.py:5518-5522), keeping the list in walk order.
    pub fn push_provided(&mut self, target: &ExpandedTarget) {
        self.provided
            .extend(target.arguments.iter().map(|argument| ProvidedArgument {
                atom: target.atom.clone(),
                argument: argument.clone(),
            }));
        self.provided.sort_by_key(|provided| provided.argument.seq);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum PlanReason {
    Requested,
    Dependency {
        requested_by: PackageIdentity,
        parent: PackageIdentity,
        key: String,
    },
}

/// Drops the `--onlydeps` argument packages from the merge list. Portage's
/// `depgraph.select_files` gives every argument the `onlydeps` flag,
/// including the atoms of `@set` arguments (SetArg), so `set_atoms` (the
/// expanded atoms of the set targets) count as requested too.
pub(crate) fn remove_requested_targets(
    request: &EmergeRequest,
    set_atoms: &[String],
    available: &PackageDb,
    params: &ResolveParams,
    outcome: &mut ResolveOutcome,
) {
    let reasons = plan_reasons(request, set_atoms, available, params, &outcome.mergelist);
    outcome.mergelist.retain(|cpv| {
        reasons
            .get(&package_identity(available, cpv, RootRole::Running))
            .is_some_and(|reasons| {
                reasons
                    .iter()
                    .any(|reason| matches!(reason, PlanReason::Dependency { .. }))
            })
            || !reasons
                .get(&package_identity(available, cpv, RootRole::Running))
                .is_some_and(|reasons| reasons.contains(&PlanReason::Requested))
    });
}

fn requested_cpvs(
    request: &EmergeRequest,
    set_atoms: &[String],
    available: &PackageDb,
    mergelist: &[String],
) -> BTreeSet<String> {
    let mut cpvs = BTreeSet::new();
    for atom in set_atoms {
        if let Ok(matches) = available.match_str(atom) {
            cpvs.extend(matches);
        }
    }
    for target in &request.raw_targets {
        if target.contains('/') {
            if let Ok(matches) = available.match_str(target) {
                cpvs.extend(matches);
            }
        } else {
            cpvs.extend(unqualified_matches(target, mergelist));
        }
    }
    cpvs
}

fn plan_reasons(
    request: &EmergeRequest,
    set_atoms: &[String],
    available: &PackageDb,
    params: &ResolveParams,
    mergelist: &[String],
) -> BTreeMap<PackageIdentity, BTreeSet<PlanReason>> {
    let requested = requested_cpvs(request, set_atoms, available, mergelist);
    let planned: HashSet<&str> = mergelist.iter().map(String::as_str).collect();
    let mut reasons = BTreeMap::<PackageIdentity, BTreeSet<PlanReason>>::new();

    for cpv in &requested {
        reasons
            .entry(package_identity(available, cpv, RootRole::Running))
            .or_default()
            .insert(PlanReason::Requested);
    }

    // Only the version the resolver selected for an argument pulls in its
    // dependencies: an unselected (e.g. keyword-masked) match adds none, and
    // for an argument satisfied by its installed package depgraph._add_pkg
    // routes the installed package's deps to `_ignored_deps` when "deep" is
    // not set. Neither gives a co-argument a dependency reason to stay merged.
    for root in requested {
        if !planned.contains(root.as_str()) {
            continue;
        }
        let requested_by = package_identity(available, &root, RootRole::Running);
        let mut stack = vec![root.clone()];
        let mut visited = HashSet::new();
        while let Some(parent) = stack.pop() {
            if !visited.insert(parent.clone()) {
                continue;
            }
            let parent_identity = package_identity(available, &parent, RootRole::Running);
            for (key, child) in package_dependencies(available, params, &parent, &planned) {
                // A dependency selects the merge node even of a requested
                // package (`_select_package(..., onlydeps=dep.onlydeps)`,
                // False for a dependency, depgraph.py:3396-3398); only the
                // requested package itself is no reason for its own merge.
                if child != parent {
                    reasons
                        .entry(package_identity(available, &child, RootRole::Running))
                        .or_default()
                        .insert(PlanReason::Dependency {
                            requested_by: requested_by.clone(),
                            parent: parent_identity.clone(),
                            key,
                        });
                }
                stack.push(child);
            }
        }
    }
    reasons
}

pub(crate) fn package_identities(
    session: &Session,
    request: &EmergeRequest,
    available: &PackageDb,
    params: &ResolveParams,
    set_atoms: &[String],
    outcome: &ResolveOutcome,
) -> Vec<PackageIdentity> {
    if !session.has_target_root() {
        return outcome
            .mergelist
            .iter()
            .map(|cpv| package_identity(available, cpv, RootRole::Running))
            .collect();
    }

    let planned: HashSet<&str> = outcome.mergelist.iter().map(String::as_str).collect();
    let requested = requested_cpvs(request, set_atoms, available, &outcome.mergelist);
    let mut roles = BTreeMap::<String, BTreeSet<RootRole>>::new();
    let mut stack = Vec::new();
    for cpv in requested {
        roles
            .entry(cpv.clone())
            .or_default()
            .insert(RootRole::Target);
        stack.push((cpv, RootRole::Target));
    }

    let mut visited = HashSet::new();
    while let Some((parent, parent_root)) = stack.pop() {
        if !visited.insert((parent.clone(), parent_root)) {
            continue;
        }
        let eapi = available
            .metadata(&parent)
            .and_then(|metadata| metadata.eapi.as_deref())
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or_default();
        for (key, child) in package_dependencies(available, params, &parent, &planned) {
            for child_root in dependency_roots(parent_root, &key, eapi, request.options.root_deps) {
                if !installed_in_root(session, &child, child_root) {
                    roles.entry(child.clone()).or_default().insert(child_root);
                }
                stack.push((child.clone(), child_root));
            }
        }
    }

    for cpv in &outcome.mergelist {
        roles
            .entry(cpv.clone())
            .or_insert_with(|| BTreeSet::from([RootRole::Target]));
    }
    let mut identities = Vec::new();
    for cpv in &outcome.mergelist {
        let Some(cpv_roles) = roles.get(cpv) else {
            continue;
        };
        for root in [RootRole::Running, RootRole::Target] {
            if cpv_roles.contains(&root) && !installed_in_root(session, cpv, root) {
                identities.push(package_identity(available, cpv, root));
            }
        }
    }
    identities
}

fn dependency_roots(
    parent: RootRole,
    key: &str,
    eapi: u32,
    root_deps: Option<RootDeps>,
) -> Vec<RootRole> {
    if parent == RootRole::Running {
        return vec![RootRole::Running];
    }
    let build_root = match key {
        "RDEPEND" | "PDEPEND" => RootRole::Target,
        "DEPEND" if eapi >= 7 => RootRole::Target,
        "DEPEND" | "BDEPEND" | "IDEPEND" => RootRole::Running,
        _ => RootRole::Target,
    };
    match root_deps {
        Some(RootDeps::All) if build_root == RootRole::Running => {
            vec![RootRole::Running, RootRole::Target]
        }
        Some(RootDeps::Runtime) if key == "DEPEND" && eapi < 7 => Vec::new(),
        _ => vec![build_root],
    }
}

fn installed_in_root(session: &Session, cpv: &str, root: RootRole) -> bool {
    session
        .installed
        .candidates_for_cpv(cpv)
        .iter()
        .any(|candidate| candidate.identity.root == root)
}

fn package_dependencies(
    available: &PackageDb,
    params: &ResolveParams,
    cpv: &str,
    planned: &HashSet<&str>,
) -> Vec<(String, String)> {
    let Some(metadata) = available.metadata(cpv) else {
        return Vec::new();
    };
    let enabled = params.effective_use(metadata);
    let use_list: Vec<&str> = enabled.iter().map(String::as_str).collect();
    let options = UseReduceOptions {
        uselist: &use_list,
        ..UseReduceOptions::default()
    };
    let mut dependencies = Vec::new();
    for key in &params.dep_keys {
        if key == "IDEPEND" && !supports_idepend(metadata) {
            continue;
        }
        let Some(value) = metadata.raw(key) else {
            continue;
        };
        let Ok(nodes) = use_reduce(value, &options) else {
            continue;
        };
        collect_planned_dependencies(&nodes, available, planned, key, &mut dependencies);
    }
    dependencies
}

fn collect_planned_dependencies(
    nodes: &[Dep],
    available: &PackageDb,
    planned: &HashSet<&str>,
    key: &str,
    dependencies: &mut Vec<(String, String)>,
) {
    for node in nodes {
        match node {
            Dep::Token(token) => {
                let Ok(atom) = Atom::parse_with_options(token, DEPENDENCY_ATOM_OPTIONS) else {
                    continue;
                };
                if atom.blocker.is_some() {
                    continue;
                }
                if let Some(cpv) = available
                    .match_atom(&atom)
                    .into_iter()
                    .rev()
                    .find(|cpv| planned.contains(cpv.as_str()))
                    && !dependencies.iter().any(|(_, existing)| existing == &cpv)
                {
                    dependencies.push((key.to_string(), cpv));
                }
            }
            Dep::Group(inner) => {
                collect_planned_dependencies(inner, available, planned, key, dependencies);
            }
        }
    }
}

fn supports_idepend(metadata: &PackageMetadata) -> bool {
    metadata
        .eapi
        .as_deref()
        .and_then(|value| value.parse::<u32>().ok())
        .is_some_and(|eapi| eapi >= 8)
}

fn package_identity(available: &PackageDb, cpv: &str, root: RootRole) -> PackageIdentity {
    let mut identity = available
        .candidates_for_cpv(cpv)
        .last()
        .map(|candidate| candidate.identity.clone())
        .unwrap_or_else(|| PackageIdentity {
            cpv: cpv.to_string(),
            repository: None,
            root,
            source: DbKind::Ebuild,
            build_id: None,
        });
    identity.root = root;
    if identity.source == DbKind::Legacy {
        identity.source = DbKind::Ebuild;
    }
    identity
}

fn unqualified_matches(target: &str, mergelist: &[String]) -> Vec<String> {
    let (requested_name, requested_version) = crate::version::split_cpv(target);
    mergelist
        .iter()
        .filter(|cpv| {
            let (cp, version) = crate::version::split_cpv(cpv);
            let package = cp.rsplit('/').next().unwrap_or(&cp);
            if package != requested_name {
                return false;
            }
            match (&requested_version, version) {
                (Some(requested), Some(actual)) => requested == &actual,
                (Some(_), None) => false,
                (None, _) => true,
            }
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // depgraph._resolve appends to _missing_args in argument order, each
    // SetArg's atoms sorted (depgraph.py:5559-5618), whichever check found
    // the atom missing first.
    #[test]
    fn missing_atoms_keep_resolve_order_not_discovery_order() {
        let mut targets = ResolutionTargets {
            resolve_order: vec!["z-cat/first".into(), "a-cat/second".into()],
            ..Default::default()
        };
        let set = || TargetOrigin::Set("selected".into());
        targets.push_missing(&ExpandedTarget::new("a-cat/second".into(), set()), true);
        targets.push_missing(&ExpandedTarget::new("z-cat/first".into(), set()), true);
        targets.push_missing(&ExpandedTarget::new("z-cat/first".into(), set()), true);
        let atoms: Vec<&str> = targets.missing.iter().map(|m| m.atom.as_str()).collect();
        assert_eq!(atoms, ["z-cat/first", "a-cat/second"]);
    }
}
