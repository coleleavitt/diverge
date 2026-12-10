//! The circular dependency report emerge prints when `_serialize_tasks`
//! finds no node to select (`depgraph._show_circular_deps`,
//! research/portage/lib/_emerge/depgraph.py:10455-10576), computed as
//! `circular_dependency_handler` does
//! (research/portage/lib/_emerge/resolver/circular_dependency.py).
//!
//! The resolver hands over the graph `_serialize_tasks` gave up on
//! ([`CycleGraph`]) and what the handler reads about each package
//! ([`CyclePackage`]); [`CircularDepsReport::new`] runs the handler's
//! computations and the session renders the result.

use std::collections::BTreeSet;

use crate::atom::Atom;
use crate::dep::{Dep, UseReduceOptions};
use crate::pyset::{PySet, str_hash, tuple_hash};
use crate::slot_conflict::PackageInstance;

/// `DepPrioritySatisfiedRange.ignore_priority` up to and including
/// `ignore_medium_soft` (_emerge/DepPrioritySatisfiedRange.py:111-129):
/// `_find_cycles` and `debug_print` read no level above it.
pub(crate) const SATISFIED_LEVELS: usize = 7;

/// `DepPrioritySatisfiedRange.ignore_medium_soft`'s index.
const IGNORE_MEDIUM_SOFT: usize = SATISFIED_LEVELS - 1;

/// `circular_dependency_handler.MAX_AFFECTING_USE`
/// (circular_dependency.py:23-26).
const MAX_AFFECTING_USE: usize = 10;

/// The DepPriority attributes the handler reads of an edge's
/// `priorities[-1]`, the hardest of its relationships
/// (`bisect.insort` by `DepPriority.__int__`, util/digraph.py:46-47).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CyclePriority {
    pub buildtime: bool,
    pub buildtime_slot_op: bool,
    pub runtime: bool,
    pub runtime_post: bool,
    pub runtime_slot_op: bool,
    pub optional: bool,
}

impl CyclePriority {
    /// `DepPriority.__int__` (_emerge/DepPriority.py:10-41).
    pub fn hardness(self) -> i8 {
        if self.optional {
            -5
        } else if self.buildtime_slot_op {
            0
        } else if self.buildtime {
            -1
        } else if self.runtime_slot_op {
            -2
        } else if self.runtime {
            -3
        } else if self.runtime_post {
            -4
        } else {
            -6
        }
    }

    /// `DepPriority.__str__` (_emerge/DepPriority.py:43-58). diverge
    /// records no `ignored` relationship in the graph it orders.
    fn name(self) -> &'static str {
        if self.optional {
            "optional"
        } else if self.buildtime_slot_op {
            "buildtime_slot_op"
        } else if self.buildtime {
            "buildtime"
        } else if self.runtime_slot_op {
            "runtime_slot_op"
        } else if self.runtime {
            "runtime"
        } else if self.runtime_post {
            "runtime_post"
        } else {
            "soft"
        }
    }
}

/// One edge of the graph: `parent -> child` with `priorities[-1]` and the
/// DepPrioritySatisfiedRange levels up to ignore_medium_soft that keep it
/// (`digraph.child_nodes(node, ignore_priority)` keeps an edge when one of
/// its priorities is not ignored).
#[derive(Debug, Clone)]
pub(crate) struct CycleEdge {
    pub child: usize,
    pub priority: CyclePriority,
    pub kept: [bool; SATISFIED_LEVELS],
}

/// One node of the graph `_serialize_tasks` gave up on.
#[derive(Debug, Clone)]
pub(crate) struct CycleNode {
    pub package: PackageInstance,
    /// `hash(Package)` (`hash(_hash_key)`), for the sets `digraph.bfs`
    /// iterates.
    pub hash: i64,
    /// The node's edges in `child_nodes` order.
    pub children: Vec<CycleEdge>,
}

/// The `mygraph` `_serialize_tasks` stores in `_circular_deps_for_display`
/// (depgraph.py:10293-10294): the nodes in `digraph.nodes` (dict) order,
/// which `get_cycles` and `debug_print` walk, and `order`, the
/// `digraph.order` list `_merge_order_bias` sorted (depgraph.py:9549),
/// which `leaf_nodes` and `root_nodes` walk.
#[derive(Debug, Clone)]
pub(crate) struct CycleGraph {
    pub nodes: Vec<CycleNode>,
    pub order: Vec<usize>,
}

/// One `(parent, atom)` entry of `_parent_atoms[pkg]`.
#[derive(Debug, Clone)]
pub(crate) struct CycleParentAtom {
    /// The Package parent, None for an argument.
    pub parent: Option<PackageInstance>,
    /// `atom.unevaluated_atom`.
    pub unevaluated: Atom,
}

/// What the handler reads of one cycle node's Package.
#[derive(Debug, Clone, Default)]
pub(crate) struct CyclePackage {
    pub eapi: Option<String>,
    /// `" ".join(parent._metadata[k] for k in Package._buildtime_keys)`:
    /// BDEPEND then DEPEND (Package.py:114).
    pub buildtime_deps: String,
    pub rdepend: String,
    pub pdepend: String,
    pub required_use: String,
    /// `pkg.iuse.is_valid_flag`'s flags.
    pub valid_flags: BTreeSet<String>,
    /// `depgraph._pkg_use_enabled(pkg)`.
    pub use_enabled: BTreeSet<String>,
    /// `pkg.use.mask`, `pkg.use.force` and the flags of
    /// `_needed_use_config_changes[pkg]` (circular_dependency.py:330-339).
    pub untouchable: BTreeSet<String>,
    /// `_parent_atoms.get(pkg)`, in the set's iteration order.
    pub parent_atoms: Vec<CycleParentAtom>,
}

/// The report `_show_circular_deps` prints, from
/// `circular_dependency_handler`'s attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircularDepsReport {
    /// `merge_list` (`_prepare_reduced_merge_list`), which `display`
    /// shows under --tree --verbose.
    pub merge_list: Vec<PackageInstance>,
    /// `circular_dep_message`: the shortest cycle, each member with the
    /// description of the edge that leads to it (None for the first, which
    /// "depends on"), the first member again last.
    pub cycle: Option<Vec<(PackageInstance, Option<String>)>>,
    /// The pruned graph `handler.debug_print()` writes, each node with its
    /// children and `str(priorities[-1])`: shown without a cycle, and under
    /// --debug.
    pub debug_graph: Vec<(PackageInstance, Vec<(PackageInstance, String)>)>,
    /// `search_truncated`, sorted by cpv.
    pub search_truncated: Vec<String>,
    /// `max_affecting_use`.
    pub max_affecting_use: usize,
    /// The PORTAGE_CIRCULAR_MAX_USE_FLAGS value `_get_max_affecting_use`
    /// rejected.
    pub invalid_max_use_flags: Option<String>,
    /// `masked_alternatives` as printed: (alternative, cycle member) cpvs.
    pub masked_alternatives: Vec<(String, String)>,
    /// `test_dep_parents`, sorted by cpv.
    pub test_dep_parents: Vec<String>,
    /// `suggestions`, each line as written.
    pub suggestions: Vec<String>,
    /// `large_cycle_count`.
    pub large_cycle_count: bool,
    /// The digraph `display(handler.merge_list)` walks under the --tree
    /// `_show_circular_deps` sets (`_tree_display`).
    pub display_graph: crate::depgraph::DisplayGraph,
    /// What `_show_circular_deps_json` reports
    /// (depgraph.py:10578-10642).
    pub json: CircularDepsJson,
}

/// The fields of `_show_circular_deps_json`'s report that the text form
/// does not carry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CircularDepsJson {
    /// `handler.cycles`, each as its members' cpvs.
    pub cycles: Vec<Vec<String>>,
    /// The shortest cycle's edges: parent cpv, child cpv,
    /// `str(priorities[-1])` and the sorted `_affecting_use`.
    pub shortest_cycle: Vec<(String, String, String, Vec<String>)>,
    /// `handler.parent_solutions` sorted by cpv: each package with its
    /// solutions in set order, each solution's (flag, state) pairs in
    /// frozenset order.
    pub solutions: Vec<(String, Vec<Vec<(String, bool)>>)>,
    /// `handler.masked_alternatives` sorted by cpv, each with its
    /// alternatives' sorted cpvs.
    pub masked_alternatives: Vec<(String, Vec<String>)>,
}

/// `hash(True)` / `hash(False)`.
fn bool_hash(value: bool) -> i64 {
    i64::from(value)
}

/// One USE change of a solution: `(flag, state)`.
type UseChange = (String, bool);

/// A `frozenset` of USE changes: its members in iteration order, compared
/// as a set.
#[derive(Debug, Clone)]
struct Solution {
    order: Vec<UseChange>,
}

impl PartialEq for Solution {
    fn eq(&self, other: &Self) -> bool {
        self.order.len() == other.order.len()
            && self.order.iter().all(|change| other.order.contains(change))
    }
}

impl Solution {
    /// `frozenset(solution)` of the set built by adding `changes` in order.
    fn new(changes: &[UseChange]) -> Self {
        let mut set = PySet::new();
        for change in changes {
            set.add(change_hash(change), change.clone());
        }
        Self {
            order: set.iter().cloned().collect(),
        }
    }

    fn hash(&self) -> i64 {
        let hashes: Vec<i64> = self.order.iter().map(change_hash).collect();
        crate::pyset::frozenset_hash(&hashes)
    }

    fn is_superset(&self, other: &Self) -> bool {
        other.order.iter().all(|change| self.order.contains(change))
    }
}

fn change_hash((flag, state): &UseChange) -> i64 {
    tuple_hash(&[str_hash(flag), bool_hash(*state)])
}

/// `circular_dependency_handler` over one graph.
struct Handler<'a> {
    graph: &'a CycleGraph,
    packages: &'a [CyclePackage],
    remaining: Vec<bool>,
}

impl Handler<'_> {
    fn children(&self, node: usize, level: Option<usize>) -> impl Iterator<Item = &CycleEdge> {
        self.graph.nodes[node].children.iter().filter(move |edge| {
            self.remaining[edge.child] && level.is_none_or(|level| edge.kept[level])
        })
    }

    fn edge(&self, parent: usize, child: usize) -> Option<&CycleEdge> {
        self.graph.nodes[parent]
            .children
            .iter()
            .find(|edge| edge.child == child)
    }

    /// `digraph.shortest_path(start, end, ignore_priority)` over `bfs`
    /// (util/digraph.py:362-385): `bfs` enqueues `set(child_nodes_iter(n))
    /// - enqueued` in that set's iteration order.
    fn shortest_path(&self, start: usize, end: usize, level: usize) -> Option<Vec<usize>> {
        let mut paths: std::collections::HashMap<usize, Vec<usize>> =
            std::collections::HashMap::new();
        let mut queue = std::collections::VecDeque::from([(None::<usize>, start)]);
        let mut enqueued: BTreeSet<usize> = BTreeSet::from([start]);
        while let Some((parent, node)) = queue.pop_front() {
            let mut path = parent
                .and_then(|parent| paths.get(&parent).cloned())
                .unwrap_or_default();
            path.push(node);
            if node == end {
                return Some(path);
            }
            paths.insert(node, path);
            let mut children = PySet::new();
            for edge in self.children(node, Some(level)) {
                children.add(self.graph.nodes[edge.child].hash, edge.child);
            }
            let new = children.difference_order(enqueued.len(), |child| enqueued.contains(child));
            enqueued.extend(new.iter().copied());
            queue.extend(new.into_iter().map(|child| (Some(node), child)));
        }
        None
    }

    /// `digraph.get_cycles(ignore_priority)` (util/digraph.py:444-467).
    fn get_cycles(&self, level: usize) -> Vec<Vec<usize>> {
        let mut all_cycles = Vec::new();
        for node in (0..self.graph.nodes.len()).filter(|node| self.remaining[*node]) {
            let mut shortest: Option<usize> = None;
            let mut candidates: Vec<Vec<usize>> = Vec::new();
            let children: Vec<usize> = self
                .children(node, Some(level))
                .map(|edge| edge.child)
                .collect();
            for child in children {
                let Some(path) = self.shortest_path(child, node, level) else {
                    continue;
                };
                if shortest.is_none_or(|length| length >= path.len()) {
                    shortest = Some(path.len());
                    candidates.push(path);
                }
            }
            if let Some(length) = shortest {
                all_cycles.extend(candidates.into_iter().filter(|path| path.len() == length));
            }
        }
        all_cycles
    }

    /// `_find_cycles` (circular_dependency.py:63-79): the ignore levels
    /// from ignore_medium_soft down until one has a cycle; the cycles of
    /// the last level tried and the first shortest one.
    fn find_cycles(&self) -> (Vec<Vec<usize>>, Option<Vec<usize>>) {
        let mut cycles = Vec::new();
        let mut shortest: Option<Vec<usize>> = None;
        for level in (0..SATISFIED_LEVELS).rev() {
            cycles = self.get_cycles(level);
            for cycle in &cycles {
                if shortest
                    .as_ref()
                    .is_none_or(|best| cycle.len() < best.len())
                {
                    shortest = Some(cycle.clone());
                }
            }
            if shortest.is_some() {
                break;
            }
        }
        (cycles, shortest)
    }

    /// `_prepare_reduced_merge_list` (circular_dependency.py:81-96): the
    /// first leaf (`leaf_nodes()`, no priority ignored) of what is left,
    /// else the first node of `order`, until the graph is empty.
    fn reduced_merge_list(&self) -> Vec<usize> {
        let mut left = self.remaining.clone();
        let mut display_order = Vec::new();
        loop {
            let order: Vec<usize> = self
                .graph
                .order
                .iter()
                .copied()
                .filter(|node| left[*node])
                .collect();
            let Some(&first) = order.first() else {
                break;
            };
            let node = order
                .iter()
                .copied()
                .find(|node| {
                    !self.graph.nodes[*node]
                        .children
                        .iter()
                        .any(|edge| left[edge.child])
                })
                .unwrap_or(first);
            display_order.push(node);
            left[node] = false;
        }
        display_order
    }

    /// `_dep_string` (circular_dependency.py:98-112).
    fn dep_string(&self, parent: usize, priority: CyclePriority) -> Option<&str> {
        let package = &self.packages[parent];
        if priority.buildtime {
            Some(&package.buildtime_deps)
        } else if priority.runtime {
            Some(&package.rdepend)
        } else if priority.runtime_post {
            Some(&package.pdepend)
        } else {
            None
        }
    }

    /// `_parent_atom` (circular_dependency.py:114-121): the first entry of
    /// the `_parent_atoms[pkg]` set (`parent_atoms` is in the set's order)
    /// whose parent is `parent`.
    fn parent_atom(&self, parent: usize, pkg: usize) -> Option<&Atom> {
        let parent = &self.graph.nodes[parent].package;
        self.packages[pkg]
            .parent_atoms
            .iter()
            .find(|entry| entry.parent.as_ref() == Some(parent))
            .map(|entry| &entry.unevaluated)
    }

    /// `_depends_on` (circular_dependency.py:167-188): whether `dep` still
    /// holds `unevaluated` with `use`; an invalid string counts as yes.
    fn depends_on(
        &self,
        parent: usize,
        dep: &str,
        use_enabled: &BTreeSet<String>,
        unevaluated: &str,
    ) -> bool {
        let package = &self.packages[parent];
        let uselist: Vec<&str> = use_enabled.iter().map(String::as_str).collect();
        let is_valid_flag = |flag: &str| package.valid_flags.contains(flag);
        let options = UseReduceOptions {
            uselist: &uselist,
            is_valid_flag: Some(&is_valid_flag),
            eapi: package.eapi.as_deref(),
            ..UseReduceOptions::default()
        };
        match crate::dep::use_reduce(dep, &options) {
            Ok(reduced) => crate::dep::flatten(&reduced)
                .iter()
                .any(|token| token == unevaluated),
            Err(_) => true,
        }
    }

    /// `_affecting_use` (circular_dependency.py:123-165): the flags of
    /// `parent` the dependency on `pkg` goes away without.
    fn affecting_use(
        &self,
        parent: usize,
        pkg: usize,
        priority: CyclePriority,
    ) -> BTreeSet<String> {
        let Some(dep) = self
            .dep_string(parent, priority)
            .filter(|dep| !dep.is_empty())
        else {
            return BTreeSet::new();
        };
        let Some(parent_atom) = self.parent_atom(parent, pkg) else {
            return BTreeSet::new();
        };
        let unevaluated = parent_atom.to_string();
        let package = &self.packages[parent];
        let Ok(affecting) =
            crate::dep::extract_affecting_use(dep, &unevaluated, package.eapi.as_deref())
        else {
            return BTreeSet::new();
        };
        let use_enabled = &package.use_enabled;
        let flipped: BTreeSet<String> = use_enabled
            .symmetric_difference(&affecting)
            .cloned()
            .collect();
        let toggled = |base: &BTreeSet<String>, flag: &String| {
            let mut toggled = base.clone();
            if !toggled.remove(flag) {
                toggled.insert(flag.clone());
            }
            toggled
        };
        let mut responsible: BTreeSet<String> = affecting
            .iter()
            .filter(|flag| !self.depends_on(parent, dep, &toggled(use_enabled, flag), &unevaluated))
            .cloned()
            .collect();
        if !self.depends_on(parent, dep, &flipped, &unevaluated) {
            responsible.extend(
                affecting
                    .iter()
                    .filter(|flag| {
                        self.depends_on(parent, dep, &toggled(&flipped, flag), &unevaluated)
                    })
                    .cloned(),
            );
        }
        responsible
    }

    /// `_edge_description` (circular_dependency.py:190-201), uncolored.
    fn edge_description(&self, parent: usize, pkg: usize) -> String {
        let Some(edge) = self.edge(parent, pkg) else {
            return String::new();
        };
        let mut description = edge.priority.name().to_string();
        let affecting = self.affecting_use(parent, pkg, edge.priority);
        if !affecting.is_empty() {
            let use_enabled = &self.packages[parent].use_enabled;
            let flags: Vec<String> = affecting
                .iter()
                .map(|flag| {
                    if use_enabled.contains(flag) {
                        flag.clone()
                    } else {
                        format!("-{flag}")
                    }
                })
                .collect();
            description.push_str(&format!(", USE={}", flags.join(" ")));
        }
        description
    }

    /// The (parent, pkg) edges of the cycle: `parent =
    /// shortest_cycle[pos - 1]` for each position.
    fn cycle_edges(cycle: &[usize]) -> impl Iterator<Item = (usize, usize)> + '_ {
        cycle
            .iter()
            .enumerate()
            .map(|(pos, &pkg)| (cycle[(pos + cycle.len() - 1) % cycle.len()], pkg))
    }

    /// `_find_test_dep_parents` (circular_dependency.py:203-221).
    fn test_dep_parents(&self, cycle: &[usize]) -> Vec<String> {
        let mut parents: BTreeSet<String> = BTreeSet::new();
        for (parent, pkg) in Self::cycle_edges(cycle) {
            let Some(edge) = self.edge(parent, pkg) else {
                continue;
            };
            if self
                .affecting_use(parent, pkg, edge.priority)
                .contains("test")
            {
                parents.insert(self.graph.nodes[parent].package.cpv.clone());
            }
        }
        sort_cpvs(parents.into_iter().collect())
    }

    /// `_find_masked_alternatives` (circular_dependency.py:261-308), sorted
    /// as `_show_circular_deps` prints it, with
    /// `best_maskable(atom)` standing for `_iter_match_pkgs_any` and
    /// `_maskable_by_config`: the highest candidate whose every mask a
    /// configuration change lifts, or None when an installed or visible one
    /// exists.
    fn masked_alternatives(
        &self,
        cycle: &[usize],
        best_maskable: &dyn Fn(&Atom) -> Option<String>,
    ) -> Vec<(usize, Vec<String>)> {
        let mut alternatives: Vec<(usize, Vec<String>)> = Vec::new();
        for (parent, pkg) in Self::cycle_edges(cycle) {
            let Some(edge) = self.edge(parent, pkg) else {
                continue;
            };
            let Some(dep) = self
                .dep_string(parent, edge.priority)
                .filter(|dep| !dep.is_empty())
            else {
                continue;
            };
            let Some(parent_atom) = self.parent_atom(parent, pkg) else {
                continue;
            };
            let package = &self.packages[parent];
            let uselist: Vec<&str> = package.use_enabled.iter().map(String::as_str).collect();
            let is_valid_flag = |flag: &str| package.valid_flags.contains(flag);
            let options = UseReduceOptions {
                uselist: &uselist,
                is_valid_flag: Some(&is_valid_flag),
                eapi: package.eapi.as_deref(),
                ..UseReduceOptions::default()
            };
            let Ok(reduced) = crate::dep::use_reduce_opconvert(dep, &options) else {
                continue;
            };
            let unevaluated = parent_atom.to_string();
            for token in any_of_alternatives(&reduced, &unevaluated) {
                let Ok(atom) = Atom::parse(&token) else {
                    continue;
                };
                if atom.blocker.is_some() {
                    continue;
                }
                let Some(atom) =
                    crate::depgraph::evaluate_use_conditionals(&atom, &package.use_enabled)
                else {
                    continue;
                };
                if let Some(best) = best_maskable(&atom) {
                    match alternatives.iter_mut().find(|(member, _)| *member == pkg) {
                        Some((_, found)) => {
                            if !found.contains(&best) {
                                found.push(best);
                            }
                        }
                        None => alternatives.push((pkg, vec![best])),
                    }
                }
            }
        }
        // `sorted(handler.masked_alternatives.items(), key=lambda x:
        // x[0].cpv)`, each `sorted(alternatives, key=lambda x: x.cpv)`.
        alternatives.sort_by(|left, right| {
            self.graph.nodes[left.0]
                .package
                .cpv
                .cmp(&self.graph.nodes[right.0].package.cpv)
        });
        alternatives
            .into_iter()
            .map(|(member, found)| (member, sort_cpvs(found)))
            .collect()
    }

    /// `_prepare_circular_dep_message` (circular_dependency.py:316-337).
    fn cycle_message(&self, cycle: &[usize]) -> Vec<(PackageInstance, Option<String>)> {
        let mut lines = Vec::new();
        for (pos, (parent, pkg)) in Self::cycle_edges(cycle).enumerate() {
            let description = (pos > 0).then(|| self.edge_description(parent, pkg));
            lines.push((self.graph.nodes[pkg].package.clone(), description));
        }
        let (first, last) = (cycle[0], cycle[cycle.len() - 1]);
        lines.push((
            self.graph.nodes[first].package.clone(),
            Some(self.edge_description(last, first)),
        ));
        lines
    }

    /// `_find_suggestions` (circular_dependency.py:385-570), uncolored:
    /// the suggestion lines, with `parent_solutions` (each changed parent's
    /// set of solutions, in dict order) filled in.
    fn suggestions(
        &self,
        cycle: &[usize],
        max_affecting_use: usize,
        truncated: &mut BTreeSet<String>,
        parent_solutions: &mut Vec<(usize, PySet<Solution>)>,
    ) -> Vec<String> {
        let mut suggestions = Vec::new();
        for (parent, pkg) in Self::cycle_edges(cycle) {
            let Some(edge) = self.edge(parent, pkg) else {
                continue;
            };
            if !edge.priority.buildtime && !edge.priority.runtime {
                continue;
            }
            let Some(dep) = self.dep_string(parent, edge.priority) else {
                continue;
            };
            let Some(parent_atom) = self.parent_atom(parent, pkg) else {
                continue;
            };
            let parent_atom = parent_atom.to_string();
            let package = &self.packages[parent];
            // An invalid string raises for an ebuild; an installed package
            // has no affecting flags (:419-426).
            let affecting =
                crate::dep::extract_affecting_use_ordered(dep, &parent_atom).unwrap_or_default();
            let mut affecting: Vec<String> = crate::pyset::str_set_order(&affecting)
                .into_iter()
                .filter(|flag| !package.untouchable.contains(flag))
                .collect();
            let required_use_flags: Vec<String> =
                crate::matching::get_required_use_flags(&package.required_use)
                    .map(|flags| flags.into_iter().collect())
                    .unwrap_or_default();
            if affecting
                .iter()
                .any(|flag| required_use_flags.contains(flag))
            {
                let mut total: Vec<String> = affecting.clone();
                total.extend(required_use_flags.iter().cloned());
                let total: Vec<String> = crate::pyset::str_set_order(&total)
                    .into_iter()
                    .filter(|flag| !package.untouchable.contains(flag))
                    .collect();
                if total.len() <= max_affecting_use {
                    affecting = total;
                }
            }
            if affecting.is_empty() {
                continue;
            }
            if affecting.len() > max_affecting_use {
                affecting.retain(|flag| package.use_enabled.contains(flag));
                if affecting.len() > max_affecting_use {
                    truncated.insert(self.graph.nodes[parent].package.cpv.clone());
                    continue;
                }
            }
            let solutions = self.solutions(parent, dep, &parent_atom, &affecting);
            for (index, solution) in solutions.iter().enumerate() {
                if solutions
                    .iter()
                    .enumerate()
                    .any(|(other_index, other)| other_index != index && solution.is_superset(other))
                {
                    continue;
                }
                let (ignore, followup) = self.parent_requirements(parent, solution);
                if ignore {
                    continue;
                }
                let changes: Vec<String> = solution
                    .order
                    .iter()
                    .map(|(flag, state)| {
                        if *state {
                            format!("+{flag}")
                        } else {
                            format!("-{flag}")
                        }
                    })
                    .collect();
                let mut msg = format!(
                    "- {} (Change USE: {})\n",
                    self.graph.nodes[parent].package.cpv,
                    changes.join(" ")
                );
                if followup {
                    msg.push_str(" (This change might require USE changes on parent packages.)");
                }
                suggestions.push(msg);
                let index = match parent_solutions
                    .iter()
                    .position(|(node, _)| *node == parent)
                {
                    Some(index) => index,
                    None => {
                        parent_solutions.push((parent, PySet::new()));
                        parent_solutions.len() - 1
                    }
                };
                parent_solutions[index]
                    .1
                    .add(solution.hash(), solution.clone());
            }
        }
        suggestions
    }

    /// The `solutions` set of `_find_suggestions` (:477-515): every
    /// setting of `affecting` (`product(("disabled", "enabled"))`) that
    /// drops `parent_atom` from `dep` and satisfies REQUIRED_USE, as the
    /// changes from the current USE, in the set's order.
    fn solutions(
        &self,
        parent: usize,
        dep: &str,
        parent_atom: &str,
        affecting: &[String],
    ) -> Vec<Solution> {
        let package = &self.packages[parent];
        let mut set: PySet<Solution> = PySet::new();
        let combinations = 1usize << affecting.len();
        for combination in 0..combinations {
            // product() varies the last flag fastest; "disabled" first.
            let enabled = |index: usize| combination >> (affecting.len() - 1 - index) & 1 == 1;
            let mut current_use = package.use_enabled.clone();
            for (index, flag) in affecting.iter().enumerate() {
                if enabled(index) {
                    current_use.insert(flag.clone());
                } else {
                    current_use.remove(flag);
                }
            }
            let uselist: Vec<&str> = current_use.iter().map(String::as_str).collect();
            let options = UseReduceOptions {
                uselist: &uselist,
                ..UseReduceOptions::default()
            };
            let Ok(reduced) = crate::dep::use_reduce(dep, &options) else {
                continue;
            };
            if crate::dep::flatten(&reduced)
                .iter()
                .any(|token| token == parent_atom)
            {
                continue;
            }
            let satisfied = crate::dep::check_required_use(
                &package.required_use,
                &uselist,
                |flag| package.valid_flags.contains(flag),
                package.eapi.as_deref(),
            )
            .unwrap_or(false);
            if !satisfied {
                continue;
            }
            let changes: Vec<UseChange> = affecting
                .iter()
                .enumerate()
                .filter_map(|(index, flag)| {
                    let on = package.use_enabled.contains(flag);
                    match (enabled(index), on) {
                        (true, false) => Some((flag.clone(), true)),
                        (false, true) => Some((flag.clone(), false)),
                        _ => None,
                    }
                })
                .collect();
            let solution = Solution::new(&changes);
            set.add(solution.hash(), solution);
        }
        set.iter().cloned().collect()
    }

    /// The parents' USE requirements on `parent` against `solution`
    /// (:527-553): whether one requires a flag the solution changes
    /// (`ignore_solution`), and whether a conditional one names it
    /// (`followup_change`).
    fn parent_requirements(&self, parent: usize, solution: &Solution) -> (bool, bool) {
        let entries = &self.packages[parent].parent_atoms;
        let mut followup = false;
        for entry in entries {
            let Some(use_dep) = entry.unevaluated.use_dep() else {
                continue;
            };
            for (flag, _) in &solution.order {
                if use_dep.enabled.contains(flag) || use_dep.disabled.contains(flag) {
                    return (true, followup);
                }
                if let Some(conditional) = &use_dep.conditional
                    && [
                        &conditional.enabled,
                        &conditional.disabled,
                        &conditional.equal,
                        &conditional.not_equal,
                    ]
                    .iter()
                    .any(|flags| flags.contains(flag))
                {
                    followup = true;
                }
            }
        }
        (false, followup)
    }

    /// `debug_print` (circular_dependency.py:572-591): the graph without
    /// its root nodes at ignore_medium_soft, pruned until none is left or
    /// pruning would empty it, as `digraph.debug_print` writes it.
    fn debug_graph(&self) -> Vec<(PackageInstance, Vec<(PackageInstance, String)>)> {
        let mut left = self.remaining.clone();
        loop {
            let order: Vec<usize> = self
                .graph
                .order
                .iter()
                .copied()
                .filter(|node| left[*node])
                .collect();
            let roots: Vec<usize> = order
                .iter()
                .copied()
                .filter(|node| {
                    !self
                        .graph
                        .nodes
                        .iter()
                        .enumerate()
                        .any(|(parent, candidate)| {
                            left[parent]
                                && candidate.children.iter().any(|edge| {
                                    edge.child == *node && edge.kept[IGNORE_MEDIUM_SOFT]
                                })
                        })
                })
                .collect();
            if roots.is_empty() || roots.len() == order.len() {
                break;
            }
            for root in roots {
                left[root] = false;
            }
        }
        (0..self.graph.nodes.len())
            .filter(|node| left[*node])
            .map(|node| {
                let children = self.graph.nodes[node]
                    .children
                    .iter()
                    .filter(|edge| left[edge.child])
                    .map(|edge| {
                        (
                            self.graph.nodes[edge.child].package.clone(),
                            edge.priority.name().to_string(),
                        )
                    })
                    .collect();
                (self.graph.nodes[node].package.clone(), children)
            })
            .collect()
    }
}

/// `_iter_any_of_alternatives` (circular_dependency.py:223-252): the atoms
/// of every `|| ( )` group of `dep` with a choice holding `parent_atom`,
/// except those of that choice.
fn any_of_alternatives(dep: &[Dep], parent_atom: &str) -> Vec<String> {
    fn flatten(node: &Dep, out: &mut Vec<String>) {
        match node {
            Dep::Token(token) => out.push(token.clone()),
            Dep::Group(children) => children.iter().for_each(|child| flatten(child, out)),
        }
    }
    fn walk(nodes: &[Dep], parent_atom: &str, out: &mut Vec<String>) {
        if matches!(nodes.first(), Some(Dep::Token(token)) if token == "||") {
            let choices: Vec<Vec<String>> = nodes[1..]
                .iter()
                .map(|choice| {
                    let mut atoms = Vec::new();
                    flatten(choice, &mut atoms);
                    atoms
                })
                .collect();
            if choices
                .iter()
                .any(|choice| choice.iter().any(|atom| atom == parent_atom))
            {
                for choice in choices
                    .iter()
                    .filter(|choice| !choice.iter().any(|atom| atom == parent_atom))
                {
                    out.extend(choice.iter().cloned());
                }
            }
        }
        for node in nodes {
            if let Dep::Group(children) = node {
                walk(children, parent_atom, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dep, parent_atom, &mut out);
    out
}

/// `sorted(..., key=lambda x: x.cpv)`: `_pkg_str` compares as a string.
fn sort_cpvs(mut cpvs: Vec<String>) -> Vec<String> {
    cpvs.sort();
    cpvs
}

impl CircularDepsReport {
    /// `circular_dependency_handler(depgraph, graph)`
    /// (circular_dependency.py:28-61). `packages` is indexed like
    /// `graph.nodes`; `max_use_flags` is PORTAGE_CIRCULAR_MAX_USE_FLAGS.
    pub(crate) fn new(
        graph: &CycleGraph,
        packages: &[CyclePackage],
        max_use_flags: Option<&str>,
        best_maskable: &dyn Fn(&Atom) -> Option<String>,
    ) -> Self {
        let handler = Handler {
            graph,
            packages,
            remaining: vec![true; graph.nodes.len()],
        };
        // `_get_max_affecting_use` (circular_dependency.py:355-383).
        let (max_affecting_use, invalid_max_use_flags) =
            match max_use_flags.filter(|value| !value.is_empty()) {
                None => (MAX_AFFECTING_USE, None),
                Some(value) => match value.trim().parse::<i64>() {
                    Ok(limit) if limit >= 1 => (usize::try_from(limit).unwrap_or(usize::MAX), None),
                    _ => (MAX_AFFECTING_USE, Some(value.to_string())),
                },
            };
        let (cycles, shortest) = handler.find_cycles();
        let merge_list = handler
            .reduced_merge_list()
            .into_iter()
            .map(|node| graph.nodes[node].package.clone())
            .collect();
        let mut truncated = BTreeSet::new();
        let mut parent_solutions = Vec::new();
        let mut json = CircularDepsJson {
            cycles: cycles
                .iter()
                .map(|cycle| {
                    cycle
                        .iter()
                        .map(|node| graph.nodes[*node].package.cpv.clone())
                        .collect()
                })
                .collect(),
            ..CircularDepsJson::default()
        };
        let (cycle, suggestions, test_dep_parents, masked_alternatives) = match &shortest {
            Some(cycle) => {
                json.shortest_cycle = Handler::cycle_edges(cycle)
                    .filter_map(|(parent, pkg)| {
                        let edge = handler.edge(parent, pkg)?;
                        Some((
                            graph.nodes[parent].package.cpv.clone(),
                            graph.nodes[pkg].package.cpv.clone(),
                            edge.priority.name().to_string(),
                            handler
                                .affecting_use(parent, pkg, edge.priority)
                                .into_iter()
                                .collect(),
                        ))
                    })
                    .collect();
                (
                    Some(handler.cycle_message(cycle)),
                    handler.suggestions(
                        cycle,
                        max_affecting_use,
                        &mut truncated,
                        &mut parent_solutions,
                    ),
                    handler.test_dep_parents(cycle),
                    handler.masked_alternatives(cycle, best_maskable),
                )
            }
            None => (None, Vec::new(), Vec::new(), Vec::new()),
        };
        // `sorted(handler.parent_solutions.items(), key=lambda x:
        // x[0].cpv)`, each solution as `dict(solution)`.
        parent_solutions.sort_by(|left, right| {
            graph.nodes[left.0]
                .package
                .cpv
                .cmp(&graph.nodes[right.0].package.cpv)
        });
        json.solutions = parent_solutions
            .into_iter()
            .map(|(node, solutions)| {
                (
                    graph.nodes[node].package.cpv.clone(),
                    solutions
                        .iter()
                        .map(|solution| solution.order.clone())
                        .collect(),
                )
            })
            .collect();
        json.masked_alternatives = masked_alternatives
            .iter()
            .map(|(member, found)| (graph.nodes[*member].package.cpv.clone(), found.clone()))
            .collect();
        let masked_alternatives = masked_alternatives
            .into_iter()
            .flat_map(|(member, found)| {
                let member = graph.nodes[member].package.cpv.clone();
                found
                    .into_iter()
                    .map(move |alternative| (alternative, member.clone()))
            })
            .collect();
        Self {
            merge_list,
            cycle,
            debug_graph: handler.debug_graph(),
            search_truncated: sort_cpvs(truncated.into_iter().collect()),
            max_affecting_use,
            invalid_max_use_flags,
            masked_alternatives,
            test_dep_parents,
            suggestions,
            large_cycle_count: cycles.len() > 3,
            display_graph: crate::depgraph::DisplayGraph::default(),
            json,
        }
    }
}

/// A JSON value as `json.dumps(..., indent=2)` writes it: objects keep
/// their key order.
enum Json {
    Str(String),
    Int(usize),
    Bool(bool),
    List(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    fn strings(values: &[String]) -> Self {
        Self::List(values.iter().cloned().map(Self::Str).collect())
    }

    fn write(&self, out: &mut String, depth: usize) {
        let indent = |depth: usize| "  ".repeat(depth);
        match self {
            // ensure_ascii escapes non-ASCII as serde_json does not; the
            // strings here are cpvs and USE flags.
            Self::Str(value) => {
                out.push_str(&serde_json::Value::String(value.clone()).to_string());
            }
            Self::Int(value) => out.push_str(&value.to_string()),
            Self::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Self::List(items) if items.is_empty() => out.push_str("[]"),
            Self::List(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    out.push_str(if index == 0 { "\n" } else { ",\n" });
                    out.push_str(&indent(depth + 1));
                    item.write(out, depth + 1);
                }
                out.push('\n');
                out.push_str(&indent(depth));
                out.push(']');
            }
            Self::Object(entries) if entries.is_empty() => out.push_str("{}"),
            Self::Object(entries) => {
                out.push('{');
                for (index, (key, value)) in entries.iter().enumerate() {
                    out.push_str(if index == 0 { "\n" } else { ",\n" });
                    out.push_str(&indent(depth + 1));
                    out.push_str(&serde_json::Value::String(key.clone()).to_string());
                    out.push_str(": ");
                    value.write(out, depth + 1);
                }
                out.push('\n');
                out.push_str(&indent(depth));
                out.push('}');
            }
        }
    }
}

impl CircularDepsReport {
    /// `_show_circular_deps_json`'s report (depgraph.py:10583-10642), as
    /// `json.dumps(report, indent=2) + "\n"`.
    pub fn json_text(&self) -> String {
        let shortest_cycle = self
            .json
            .shortest_cycle
            .iter()
            .map(|(parent, child, priority, affecting_use)| {
                Json::Object(vec![
                    ("parent".to_string(), Json::Str(parent.clone())),
                    ("child".to_string(), Json::Str(child.clone())),
                    ("priority".to_string(), Json::Str(priority.clone())),
                    ("affecting_use".to_string(), Json::strings(affecting_use)),
                ])
            })
            .collect();
        let solutions = self
            .json
            .solutions
            .iter()
            .map(|(package, solutions)| {
                Json::Object(vec![
                    ("package".to_string(), Json::Str(package.clone())),
                    (
                        "use_changes".to_string(),
                        Json::List(
                            solutions
                                .iter()
                                .map(|solution| {
                                    Json::Object(
                                        solution
                                            .iter()
                                            .map(|(flag, state)| (flag.clone(), Json::Bool(*state)))
                                            .collect(),
                                    )
                                })
                                .collect(),
                        ),
                    ),
                ])
            })
            .collect();
        let masked_alternatives = self
            .json
            .masked_alternatives
            .iter()
            .map(|(package, alternatives)| {
                Json::Object(vec![
                    ("package".to_string(), Json::Str(package.clone())),
                    ("alternatives".to_string(), Json::strings(alternatives)),
                ])
            })
            .collect();
        let report = Json::Object(vec![
            (
                "cycles".to_string(),
                Json::List(
                    self.json
                        .cycles
                        .iter()
                        .map(|cycle| Json::strings(cycle))
                        .collect(),
                ),
            ),
            ("shortest_cycle".to_string(), Json::List(shortest_cycle)),
            ("solutions".to_string(), Json::List(solutions)),
            (
                "test_dep_parents".to_string(),
                Json::strings(&self.test_dep_parents),
            ),
            (
                "masked_alternatives".to_string(),
                Json::List(masked_alternatives),
            ),
            (
                "search_truncated".to_string(),
                Json::strings(&self.search_truncated),
            ),
            (
                "max_affecting_use".to_string(),
                Json::Int(self.max_affecting_use),
            ),
        ]);
        let mut out = String::new();
        report.write(&mut out, 0);
        out.push('\n');
        out
    }
}
