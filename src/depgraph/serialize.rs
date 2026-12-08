//! Merge-order serialization: the port of `depgraph._serialize_tasks`
//! (`_emerge/depgraph.py`): the dependency priority ranges, the order
//! graph and its passes, and the cycle searches.

use super::*;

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
    /// Index of `SOFT` in the range's `ignore_priority` tuple.
    fn soft(self) -> usize {
        match self {
            Self::Normal => 1,
            Self::Satisfied => 5,
        }
    }

    /// Index of `MEDIUM_SOFT` (`ignore_medium_soft`).
    fn medium_soft(self) -> usize {
        match self {
            Self::Normal => 2,
            Self::Satisfied => 6,
        }
    }

    /// Index of `MEDIUM` (`ignore_medium`).
    fn medium(self) -> usize {
        match self {
            Self::Normal => 3,
            Self::Satisfied => 7,
        }
    }

    fn level(self, index: usize) -> IgnoreLevel {
        (index > 0).then_some((self, index))
    }

    /// `ignore_priority[level](priority)`. `buildtime` is the priority's
    /// buildtime flag (see `OrderGraph::buildtime`).
    fn ignores(self, level: usize, priority: &DependencyPriority, buildtime: bool) -> bool {
        let runtime_post = priority.kind == DependencyKind::Pdepend;
        match (self, level) {
            // None and _ignore_optional.
            (_, 0) | (_, 1) => false,
            // DepPriorityNormalRange._ignore_runtime_post: optional or
            // runtime_post.
            (Self::Normal, 2) => runtime_post,
            // DepPriorityNormalRange._ignore_runtime: optional or not
            // buildtime.
            (Self::Normal, _) => !buildtime,
            // _ignore_satisfied_runtime_post.
            (Self::Satisfied, 2) => priority.satisfied && runtime_post,
            // _ignore_satisfied_runtime.
            (Self::Satisfied, 3) => priority.satisfied && !buildtime,
            // _ignore_satisfied_buildtime: a satisfied buildtime_slot_op
            // edge is still kept.
            (Self::Satisfied, 4) => priority.satisfied && !(buildtime && priority.slot_operator),
            // _ignore_satisfied_buildtime_slot_op (ignore_soft).
            (Self::Satisfied, 5) => priority.satisfied,
            // _ignore_runtime_post (ignore_medium_soft).
            (Self::Satisfied, 6) => priority.satisfied || runtime_post,
            // _ignore_runtime (ignore_medium).
            (Self::Satisfied, _) => priority.satisfied || !buildtime,
        }
    }
}

/// One entry of the serialized merge list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OrderStep {
    Package(String),
    /// The `UninstallTask` at this index.
    Uninstall(usize),
}

/// The serialized merge list and the uninstall tasks `_serialize_tasks`
/// dropped on the way (`ignored_uninstall_tasks`, by index).
pub(super) struct Serialized {
    pub(super) steps: Vec<OrderStep>,
    pub(super) dropped: Vec<usize>,
}

impl Serialized {
    /// The packages of the merge list, in order.
    pub(super) fn packages(self) -> Vec<String> {
        self.steps
            .into_iter()
            .filter_map(|step| match step {
                OrderStep::Package(cpv) => Some(cpv),
                OrderStep::Uninstall(_) => None,
            })
            .collect()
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

/// The part of the merge graph `_serialize_tasks` still has to pop.
struct OrderGraph<'a> {
    edges: &'a DependencyEdges,
    remaining: BTreeSet<String>,
    uninstalls: &'a [UninstallTask],
    uninstall_state: Vec<UninstallState>,
    /// Unsatisfied RDEPEND edges that close a cycle through an unsatisfied
    /// build-time edge: the dependency has to be installed before the
    /// cycle's build can run, so the edge counts as buildtime and no level
    /// ignores it. Measured with local_check: emerge reports a circular
    /// dependency for "C DEPEND A, A RDEPEND C" (and for a longer runtime
    /// path back to C), but merges A first when an installed A satisfies
    /// C's DEPEND.
    hard_runtime: BTreeSet<(String, String)>,
}

impl OrderGraph<'_> {
    fn buildtime(&self, owner: &str, dependency: &str, priority: &DependencyPriority) -> bool {
        priority.kind.is_build()
            || (priority.kind == DependencyKind::Rdepend
                && !priority.satisfied
                && self
                    .hard_runtime
                    .contains(&(owner.to_string(), dependency.to_string())))
    }

    fn kept(&self, owner: &str, dependency: &str, ignore: IgnoreLevel) -> bool {
        self.edges
            .get(owner)
            .and_then(|dependencies| dependencies.get(dependency))
            .is_some_and(|priorities| {
                priorities.iter().any(|priority| {
                    ignore.is_none_or(|(range, level)| {
                        !range.ignores(level, priority, self.buildtime(owner, dependency, priority))
                    })
                })
            })
    }

    /// `mygraph.child_nodes(node, ignore_priority)` among `within` (a
    /// self edge, as in a virtual's own cycle, included).
    fn children(&self, cpv: &str, ignore: IgnoreLevel, within: &BTreeSet<String>) -> Vec<String> {
        self.edges
            .get(cpv)
            .into_iter()
            .flatten()
            .map(|(dependency, _)| dependency)
            .filter(|dependency| within.contains(*dependency) && self.kept(cpv, dependency, ignore))
            .cloned()
            .collect()
    }

    /// `mygraph.parent_nodes(node, ignore_priority)`. A scheduled uninstall
    /// is the parent of its owners (its BlockerDepPriority edges are never
    /// ignored).
    fn has_parent(&self, cpv: &str, ignore: IgnoreLevel) -> bool {
        self.remaining
            .iter()
            .any(|owner| self.kept(owner, cpv, ignore))
            || self
                .uninstalls
                .iter()
                .zip(&self.uninstall_state)
                .any(|(task, state)| {
                    *state == UninstallState::Scheduled && task.owners.iter().any(|o| o == cpv)
                })
    }

    /// The package still has a pending uninstall task as a child. Its
    /// BlockerDepPriority edge is no plain DepPriority, so no level of
    /// DepPriorityNormalRange or DepPrioritySatisfiedRange ignores it.
    fn waits_for_uninstall(&self, cpv: &str) -> bool {
        self.uninstalls
            .iter()
            .zip(&self.uninstall_state)
            .any(|(task, state)| {
                *state == UninstallState::Pending && task.owners.iter().any(|o| o == cpv)
            })
    }

    /// The scheduled uninstall tasks whose owners are all merged.
    fn ready_uninstalls(&self) -> Vec<usize> {
        self.uninstalls
            .iter()
            .zip(&self.uninstall_state)
            .enumerate()
            .filter(|(_, (task, state))| {
                **state == UninstallState::Scheduled
                    && !task
                        .owners
                        .iter()
                        .any(|owner| self.remaining.contains(owner))
            })
            .map(|(index, _)| index)
            .collect()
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
            if *state != UninstallState::Pending || task.item.is_none() {
                continue;
            }
            let mut parent_deps: BTreeSet<String> = BTreeSet::new();
            let mut mergeable_parent = false;
            let mut no_better = false;
            for owner in task
                .owners
                .iter()
                .filter(|owner| self.remaining.contains(*owner))
            {
                parent_deps.extend(self.children(owner, medium_soft, &self.remaining));
                if best.is_some_and(|(_, min)| 1 + parent_deps.len() >= min) {
                    no_better = true;
                    break;
                }
                if self.children(owner, medium, &self.remaining).is_empty() {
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

    /// Recomputes `hard_runtime`: an unsatisfied RDEPEND edge owner -> dep
    /// is hard when dep reaches owner (through edges that are not PDEPEND
    /// only) along a path with an unsatisfied build-time edge.
    fn mark_hard_runtime(&mut self) {
        let edge_on_path = |owner: &String, dependency: &String| {
            self.edges[owner][dependency]
                .iter()
                .any(|priority| priority.kind != DependencyKind::Pdepend)
        };
        let hard_build = |owner: &String, dependency: &String| {
            self.edges[owner][dependency]
                .iter()
                .any(|priority| priority.kind.is_build() && !priority.satisfied)
        };
        let mut hard = BTreeSet::new();
        for owner in &self.remaining {
            for (dependency, priorities) in self.edges.get(owner).into_iter().flatten() {
                if !self.remaining.contains(dependency)
                    || !priorities.iter().any(|priority| {
                        priority.kind == DependencyKind::Rdepend && !priority.satisfied
                    })
                {
                    continue;
                }
                // Search (node, met an unsatisfied build edge) from the
                // dependency back to the owner.
                let mut seen = BTreeSet::new();
                let mut stack = vec![(dependency.clone(), false)];
                let mut found = false;
                while let Some((node, built)) = stack.pop() {
                    if node == *owner && built {
                        found = true;
                        break;
                    }
                    if !seen.insert((node.clone(), built)) {
                        continue;
                    }
                    for next in self
                        .edges
                        .get(&node)
                        .into_iter()
                        .flatten()
                        .map(|(next, _)| next)
                    {
                        if self.remaining.contains(next) && edge_on_path(&node, next) {
                            stack.push((next.clone(), built || hard_build(&node, next)));
                        }
                    }
                }
                if found {
                    hard.insert((owner.clone(), dependency.clone()));
                }
            }
        }
        self.hard_runtime = hard;
    }
}

/// Orders the merge graph the way `depgraph._serialize_tasks` pops it.
/// `insertion` is the order `leaf_nodes` lists nodes in (see
/// `serialization_order`). `deferred` nodes (owners of strong blockers
/// resolved by an uninstall) wait while any other node is ready. Each of
/// `uninstalls` keeps its owners from merging until no other node is
/// selectable and it is scheduled (or dropped); it is listed once they are
/// merged. Returns a circular-dependency error when no priority level frees
/// a node.
///
/// The selection follows _serialize_tasks: while asap nodes are pending
/// (prefer_asap), one of them that is a leaf at DepPrioritySatisfiedRange
/// SOFT..MEDIUM_SOFT; otherwise the leaves at DepPriorityNormalRange's
/// levels NONE through MEDIUM_SOFT, then the runtime cycle search at
/// ignore_medium, then the uninstall selection. When that finds nothing it
/// sets drop_satisfied and retries with DepPrioritySatisfiedRange (runtime
/// cycle search first, then the leaf levels; see the comments below for
/// what was measured with local_check), then drops an uninstall task,
/// before reporting a circular dependency.
pub(super) fn topological_order(
    nodes: &BTreeSet<String>,
    edges: &DependencyEdges,
    deferred: &BTreeSet<String>,
    uninstalls: &[UninstallTask],
    insertion: &BTreeMap<String, usize>,
    tree_mode: bool,
) -> Result<Serialized, ResolveFailure> {
    let rank = |cpv: &String| insertion.get(cpv).copied().unwrap_or(usize::MAX);
    let sort_by_rank = |nodes: &mut Vec<String>| {
        nodes.sort_by(|left, right| rank(left).cmp(&rank(right)).then_with(|| left.cmp(right)));
    };
    let mut graph = OrderGraph {
        edges,
        remaining: nodes.clone(),
        uninstalls,
        uninstall_state: vec![UninstallState::Pending; uninstalls.len()],
        hard_runtime: BTreeSet::new(),
    };
    // get_nodes: mygraph.leaf_nodes(ignore_priority) in digraph order. A
    // package with a pending uninstall task as a child is no leaf. The
    // owners of the `deferred` (strong) uninstalls wait while another node
    // is ready.
    let get_nodes = |graph: &OrderGraph, ignore: IgnoreLevel| {
        let mut leaves: Vec<String> = graph
            .remaining
            .iter()
            .filter(|cpv| {
                graph.children(cpv, ignore, &graph.remaining).is_empty()
                    && !graph.waits_for_uninstall(cpv)
            })
            .cloned()
            .collect();
        if leaves.iter().any(|cpv| !deferred.contains(cpv)) {
            leaves.retain(|cpv| !deferred.contains(cpv));
        }
        sort_by_rank(&mut leaves);
        leaves
    };
    if let Some(cycle) = virtual_runtime_cycle(nodes, edges) {
        return Err(ResolveFailure::CircularDependency(cycle));
    }
    let soft = PriorityRange::Satisfied.level(PriorityRange::Satisfied.soft());

    let mut emitted = Vec::new();
    let mut dropped = Vec::new();
    // asap_nodes is a list; prefer_asap and drop_satisfied are reset after
    // every successful selection.
    let mut asap_nodes: Vec<String> = Vec::new();
    let mut prefer_asap = true;
    let mut drop_satisfied = false;

    while !graph.remaining.is_empty() || graph.uninstall_state.contains(&UninstallState::Scheduled)
    {
        asap_nodes.retain(|cpv| graph.remaining.contains(cpv));
        let asap_pending = prefer_asap && !asap_nodes.is_empty();
        let range = if drop_satisfied || asap_pending {
            PriorityRange::Satisfied
        } else {
            PriorityRange::Normal
        };
        let mut selected: Vec<String> = Vec::new();
        let mut ignore_priority: IgnoreLevel = None;

        // A scheduled uninstall whose owners are merged is a leaf; "If
        // there is a mixture of merges and uninstalls, do the uninstalls
        // first", and they are popped together.
        let ready = graph.ready_uninstalls();
        if !asap_pending && !ready.is_empty() {
            for index in ready {
                graph.uninstall_state[index] = UninstallState::Gone;
                emitted.push(OrderStep::Uninstall(index));
            }
            prefer_asap = true;
            drop_satisfied = false;
            continue;
        }

        let strict = get_nodes(&graph, None);
        if strict.is_empty() {
            graph.mark_hard_runtime();
        }

        // "if prefer_asap and asap_nodes": the first asap node with no
        // child_nodes at ignore levels SOFT..MEDIUM_SOFT.
        if asap_pending {
            'levels: for index in range.soft()..=range.medium_soft() {
                for (position, cpv) in asap_nodes.iter().enumerate() {
                    if graph
                        .children(cpv, range.level(index), &graph.remaining)
                        .is_empty()
                        && !graph.waits_for_uninstall(cpv)
                    {
                        selected = vec![asap_nodes.remove(position)];
                        ignore_priority = range.level(index);
                        break 'levels;
                    }
                }
            }
        }

        // The leaf levels NONE..MEDIUM_SOFT of `range`, in digraph order
        // (`by_name` false) or in cpv order.
        let leaf_levels =
            |graph: &OrderGraph, by_name: bool| -> Option<(Vec<String>, IgnoreLevel)> {
                for index in 0..=range.medium_soft() {
                    let mut nodes = if index == 0 {
                        strict.clone()
                    } else {
                        get_nodes(graph, range.level(index))
                    };
                    if nodes.is_empty() {
                        continue;
                    }
                    if by_name {
                        nodes.sort();
                    }
                    // "Greedily pop all of these nodes since no relationship has
                    // been ignored" (not in --tree mode, and, as measured with
                    // local_check, not while asap nodes are pending: with one
                    // asap node pending at ignore_priority None emerge pops a
                    // single node).
                    if index == 0 && asap_nodes.is_empty() && !tree_mode {
                        return Some((nodes, None));
                    }
                    // "For optimal merge order: Only pop one node. Removing a
                    // root node (node without a parent) will not produce a leaf
                    // node, so avoid it": first a node with an asap parent
                    // (parent_nodes ignoring DepPrioritySatisfiedRange.ignore_soft,
                    // i.e. through an unsatisfied edge), then one with any
                    // parent (mygraph.parent_nodes(node)), else nodes[0].
                    // Measured with local_check: under drop_satisfied a level
                    // whose nodes all lack a parent selects nothing (emerge
                    // leaves an argument whose satisfied runtime dependency is
                    // in a build cycle for last), and the next level is tried.
                    let chosen = nodes
                        .iter()
                        .find(|cpv| {
                            graph.remaining.iter().any(|owner| {
                                asap_nodes.contains(owner) && graph.kept(owner, cpv, soft)
                            })
                        })
                        .or_else(|| nodes.iter().find(|cpv| graph.has_parent(cpv, None)))
                        .or_else(|| (range == PriorityRange::Normal).then(|| &nodes[0]));
                    if let Some(chosen) = chosen {
                        return Some((vec![chosen.clone()], range.level(index)));
                    }
                }
                None
            };

        // DepPriorityNormalRange: the leaf levels come before the runtime
        // cycle search.
        if selected.is_empty()
            && !asap_pending
            && range == PriorityRange::Normal
            && let Some((nodes, ignore)) = leaf_levels(&graph, false)
        {
            selected = nodes;
            ignore_priority = ignore;
        }

        if selected.is_empty() {
            // The runtime cycle search: among the nodes that are leaves at
            // ignore_medium, gather_deps collects a group that depends on
            // one another, and the smallest group (first found on ties) is
            // selected; only nodes with a parent start a search. Measured
            // with local_check: the search follows every edge but
            // DepPriorityNormalRange.ignore_medium_soft's (so a cycle of
            // satisfied build-time dependencies stays one group), and when
            // that finds no group it is repeated at ignore_medium.
            let nodes = get_nodes(&graph, range.level(range.medium()));
            if !nodes.is_empty() {
                let mergeable: BTreeSet<String> = nodes.iter().cloned().collect();
                let starts = if asap_pending {
                    asap_nodes.clone()
                } else {
                    nodes
                };
                let gather = |start: &String, ignore: IgnoreLevel| {
                    let mut group = BTreeSet::new();
                    let mut stack = vec![start.clone()];
                    while let Some(node) = stack.pop() {
                        if group.contains(&node) {
                            continue;
                        }
                        if !mergeable.contains(&node) {
                            return None;
                        }
                        stack.extend(graph.children(&node, ignore, &graph.remaining));
                        group.insert(node);
                    }
                    Some(group)
                };
                let mut smallest: Option<BTreeSet<String>> = None;
                for index in [
                    PriorityRange::Normal.medium_soft(),
                    PriorityRange::Normal.medium(),
                ] {
                    let gather_ignore = PriorityRange::Normal.level(index);
                    ignore_priority = gather_ignore;
                    for start in &starts {
                        if !graph.has_parent(start, None) {
                            continue;
                        }
                        if let Some(group) = gather(start, gather_ignore)
                            && smallest
                                .as_ref()
                                .is_none_or(|best| group.len() < best.len())
                        {
                            smallest = Some(group);
                        }
                    }
                    if smallest.is_some() {
                        break;
                    }
                }
                if let Some(group) = smallest {
                    selected = order_runtime_cycle(&graph, group, sort_by_rank);
                }
                if asap_pending && selected.is_empty() {
                    // "We failed to find any asap nodes to merge, so ignore
                    // them for the next iteration."
                    prefer_asap = false;
                    continue;
                }
            }
        }

        // drop_satisfied (DepPrioritySatisfiedRange): measured with
        // local_check, emerge looks for a runtime cycle first and only then
        // pops a single leaf, taking the ready nodes in cpv order (renaming
        // the packages of one cycle changes which one emerge merges first).
        if selected.is_empty()
            && !asap_pending
            && range == PriorityRange::Satisfied
            && let Some((nodes, ignore)) = leaf_levels(&graph, true)
        {
            selected = nodes;
            ignore_priority = ignore;
        }

        // "Try to merge ignored medium_soft deps as soon as possible if
        // they're not satisfied by installed packages" (Merge PDEPEND asap
        // for bug #180045): children dropped by
        // DepPrioritySatisfiedRange.ignore_medium_soft but kept by its
        // ignore_soft.
        if !selected.is_empty() && ignore_priority.is_some() {
            let medium_soft =
                PriorityRange::Satisfied.level(PriorityRange::Satisfied.medium_soft());
            for node in &selected {
                for child in graph.children(node, None, &graph.remaining) {
                    if graph.kept(node, &child, soft)
                        && !graph.kept(node, &child, medium_soft)
                        && !selected.contains(&child)
                        && !asap_nodes.contains(&child)
                    {
                        asap_nodes.push(child);
                    }
                }
            }
        }

        // "if not selected_nodes and myblocker_uninstalls: An Uninstall task
        // needs to be executed in order to avoid conflict if possible",
        // after the leaf levels and the runtime cycle search, with
        // DepPrioritySatisfiedRange once drop_satisfied is set.
        if selected.is_empty() {
            let uninstall_range = if drop_satisfied {
                PriorityRange::Satisfied
            } else {
                PriorityRange::Normal
            };
            if let Some(index) = graph.select_uninstall(uninstall_range) {
                // "Reverse the parent -> uninstall edges since we want to do
                // the uninstall after blocking packages have been merged on
                // top of it." Then "Reset the state variables for leaf node
                // selection and continue trying to select leaf nodes."
                graph.uninstall_state[index] = UninstallState::Scheduled;
                prefer_asap = true;
                drop_satisfied = false;
                continue;
            }
        }

        if selected.is_empty() {
            if !drop_satisfied {
                drop_satisfied = true;
                continue;
            }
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
            let cycle = shortest_cycle(&graph.remaining, edges)
                .expect("a finite dependency graph without leaves contains a cycle");
            return Err(ResolveFailure::CircularDependency(cycle));
        }

        prefer_asap = true;
        drop_satisfied = false;
        for cpv in selected {
            graph.remaining.remove(&cpv);
            emitted.push(OrderStep::Package(cpv));
        }
    }

    Ok(Serialized {
        steps: emitted,
        dropped,
    })
}

/// The nodes of a gathered runtime cycle, in merge order. A leaf of the
/// cycle's own subgraph is merged alone ("runtime cycle leaf"). Otherwise
/// the whole group is merged; measured with local_check, emerge lists it by
/// repeatedly taking, in digraph order, the first member that is a leaf of
/// the remaining group at the lowest DepPriorityNormalRange level, then
/// DepPrioritySatisfiedRange level.
fn order_runtime_cycle(
    graph: &OrderGraph,
    group: BTreeSet<String>,
    sort_by_rank: impl Fn(&mut Vec<String>),
) -> Vec<String> {
    let mut members: Vec<String> = group.iter().cloned().collect();
    sort_by_rank(&mut members);
    if let Some(leaf) = members
        .iter()
        .find(|cpv| graph.children(cpv, None, &group).is_empty())
    {
        return vec![leaf.clone()];
    }
    let levels: Vec<IgnoreLevel> = (0..=PriorityRange::Normal.medium())
        .map(|index| PriorityRange::Normal.level(index))
        .chain(
            (1..=PriorityRange::Satisfied.medium())
                .map(|index| PriorityRange::Satisfied.level(index)),
        )
        .collect();
    let mut pending = group;
    let mut ordered = Vec::new();
    while !pending.is_empty() {
        let next = levels
            .iter()
            .find_map(|ignore| {
                members.iter().find(|cpv| {
                    pending.contains(*cpv) && graph.children(cpv, *ignore, &pending).is_empty()
                })
            })
            .or_else(|| members.iter().find(|cpv| pending.contains(*cpv)))
            .cloned()
            .expect("the group has pending members");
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
fn virtual_runtime_cycle(nodes: &BTreeSet<String>, edges: &DependencyEdges) -> Option<Vec<String>> {
    let is_virtual = |cpv: &String| crate::version::split_cpv(cpv).0.starts_with("virtual/");
    let virtuals: BTreeSet<String> = nodes
        .iter()
        .filter(|cpv| is_virtual(cpv))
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

fn shortest_cycle(remaining: &BTreeSet<String>, edges: &DependencyEdges) -> Option<Vec<String>> {
    // ponytail: bounded BFS keeps cycle traces exact and deterministic; use an
    // SCC pass first if very large resolver graphs make this scan measurable.
    let mut best: Option<Vec<String>> = None;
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
    start: &str,
    end: &str,
    remaining: &BTreeSet<String>,
    edges: &DependencyEdges,
) -> Option<Vec<String>> {
    let mut queue = VecDeque::from([(start.to_string(), vec![start.to_string()])]);
    let mut seen = BTreeSet::from([start.to_string()]);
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
