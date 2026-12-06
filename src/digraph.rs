//! Deterministic directed graphs with Portage-compatible edge orientation.
//!
//! Like `portage.util.digraph`, [`Digraph::add`] accepts `(child, parent)`:
//! traversal therefore proceeds from the parent to the child. Nodes and
//! adjacency lists retain first-insertion order.

use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::fmt::Write as _;
use std::hash::Hash;

/// Selects priorities that should be ignored while traversing a graph.
pub enum IgnorePriority<'a, P> {
    /// Ignore every priority less than or equal to this threshold.
    Threshold(&'a P),
    /// Ignore priorities for which this predicate returns `true`.
    Predicate(&'a dyn Fn(&P) -> bool),
}

/// A failed graph operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigraphError<N> {
    NodeNotFound(N),
    EdgeNotFound { child: N, parent: N },
}

impl<N: fmt::Debug> fmt::Display for DigraphError<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NodeNotFound(node) => write!(f, "graph node not found: {node:?}"),
            Self::EdgeNotFound { child, parent } => {
                write!(f, "graph edge not found: {parent:?} -> {child:?}")
            }
        }
    }
}

impl<N: fmt::Debug> Error for DigraphError<N> {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Edge<N, P> {
    node: N,
    priorities: Vec<P>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Adjacency<N, P> {
    children: Vec<Edge<N, P>>,
    parents: Vec<Edge<N, P>>,
}

impl<N, P> Default for Adjacency<N, P> {
    fn default() -> Self {
        Self {
            children: Vec::new(),
            parents: Vec::new(),
        }
    }
}

/// A directed graph that preserves node and edge insertion order.
#[derive(Debug, Clone)]
pub struct Digraph<N, P = i32> {
    nodes: HashMap<N, Adjacency<N, P>>,
    order: Vec<N>,
}

impl<N, P> Default for Digraph<N, P>
where
    N: Clone + Eq + Hash,
    P: Clone + Ord,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<N, P> Digraph<N, P>
where
    N: Clone + Eq + Hash,
    P: Clone + Ord,
{
    pub fn new() -> Self {
        Self {
            nodes: HashMap::new(),
            order: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub fn empty(&self) -> bool {
        self.is_empty()
    }

    pub fn contains(&self, node: &N) -> bool {
        self.nodes.contains_key(node)
    }

    pub fn hasnode(&self, node: &N) -> bool {
        self.contains(node)
    }

    pub fn get(&self, node: &N) -> Option<&N> {
        self.nodes.get_key_value(node).map(|(stored, _)| stored)
    }

    pub fn iter(&self) -> std::slice::Iter<'_, N> {
        self.order.iter()
    }

    pub fn all_nodes(&self) -> Vec<N> {
        self.order.clone()
    }

    pub fn allnodes(&self) -> Vec<N> {
        self.all_nodes()
    }

    /// Adds an isolated node without changing an existing node's position.
    pub fn add_node(&mut self, node: N) {
        if self.nodes.contains_key(&node) {
            return;
        }
        self.order.push(node.clone());
        self.nodes.insert(node, Adjacency::default());
    }

    /// Compatibility form of Portage's `addnode(node, parent)`.
    pub fn addnode(&mut self, node: N, parent: Option<N>)
    where
        P: Default,
    {
        match parent {
            Some(parent) => self.add(node, Some(parent), P::default()),
            None => self.add_node(node),
        }
    }

    /// Adds `node` as a child of `parent`, or only adds `node` when parent is absent.
    pub fn add(&mut self, node: N, parent: Option<N>, priority: P) {
        self.add_node(node.clone());
        let Some(parent) = parent else {
            return;
        };
        self.add_node(parent.clone());

        let node_data = self
            .nodes
            .get_mut(&node)
            .expect("newly inserted child must exist");
        Self::insert_priority(&mut node_data.parents, parent.clone(), priority.clone());

        let parent_data = self
            .nodes
            .get_mut(&parent)
            .expect("newly inserted parent must exist");
        Self::insert_priority(&mut parent_data.children, node, priority);
    }

    pub fn has_edge(&self, child: &N, parent: &N) -> bool {
        self.nodes
            .get(parent)
            .is_some_and(|data| data.children.iter().any(|edge| &edge.node == child))
    }

    pub fn edge_priorities(&self, child: &N, parent: &N) -> Result<&[P], DigraphError<N>> {
        self.require_node(parent)?;
        self.require_node(child)?;
        self.nodes[parent]
            .children
            .iter()
            .find(|edge| &edge.node == child)
            .map(|edge| edge.priorities.as_slice())
            .ok_or_else(|| DigraphError::EdgeNotFound {
                child: child.clone(),
                parent: parent.clone(),
            })
    }

    pub fn remove_edge(&mut self, child: &N, parent: &N) -> Result<(), DigraphError<N>> {
        self.require_node(parent)?;
        self.require_node(child)?;
        if !self.has_edge(child, parent) {
            return Err(DigraphError::EdgeNotFound {
                child: child.clone(),
                parent: parent.clone(),
            });
        }

        Self::remove_connection(&mut self.nodes.get_mut(child).unwrap().parents, parent);
        Self::remove_connection(&mut self.nodes.get_mut(parent).unwrap().children, child);
        Ok(())
    }

    pub fn remove(&mut self, node: &N) -> Result<(), DigraphError<N>> {
        let data = self
            .nodes
            .remove(node)
            .ok_or_else(|| DigraphError::NodeNotFound(node.clone()))?;

        for edge in data.parents {
            if let Some(parent) = self.nodes.get_mut(&edge.node) {
                Self::remove_connection(&mut parent.children, node);
            }
        }
        for edge in data.children {
            if let Some(child) = self.nodes.get_mut(&edge.node) {
                Self::remove_connection(&mut child.parents, node);
            }
        }
        self.order.retain(|candidate| candidate != node);
        Ok(())
    }

    pub fn discard(&mut self, node: &N) {
        let _ = self.remove(node);
    }

    pub fn delnode(&mut self, node: &N) {
        self.discard(node);
    }

    pub fn clear(&mut self) {
        self.nodes.clear();
        self.order.clear();
    }

    pub fn difference_update<I>(&mut self, nodes: I)
    where
        I: IntoIterator<Item = N>,
    {
        let removed: HashSet<N> = nodes.into_iter().collect();
        if removed.is_empty() {
            return;
        }
        self.nodes.retain(|node, _| !removed.contains(node));
        self.order.retain(|node| !removed.contains(node));
        for data in self.nodes.values_mut() {
            data.children.retain(|edge| !removed.contains(&edge.node));
            data.parents.retain(|edge| !removed.contains(&edge.node));
        }
    }

    pub fn update(&mut self, other: &Self) {
        for node in &other.order {
            let data = &other.nodes[node];
            if data.parents.is_empty() {
                self.add_node(node.clone());
                continue;
            }
            for edge in &data.parents {
                for priority in &edge.priorities {
                    self.add(node.clone(), Some(edge.node.clone()), priority.clone());
                }
            }
        }
    }

    pub fn copy(&self) -> Self {
        self.clone()
    }

    pub fn child_nodes(&self, node: &N) -> Result<Vec<N>, DigraphError<N>> {
        self.child_nodes_impl(node, None)
    }

    pub fn child_nodes_filtered(
        &self,
        node: &N,
        ignore_priority: IgnorePriority<'_, P>,
    ) -> Result<Vec<N>, DigraphError<N>> {
        self.child_nodes_impl(node, Some(&ignore_priority))
    }

    pub fn parent_nodes(&self, node: &N) -> Result<Vec<N>, DigraphError<N>> {
        self.parent_nodes_impl(node, None)
    }

    pub fn parent_nodes_filtered(
        &self,
        node: &N,
        ignore_priority: IgnorePriority<'_, P>,
    ) -> Result<Vec<N>, DigraphError<N>> {
        self.parent_nodes_impl(node, Some(&ignore_priority))
    }

    pub fn leaf_nodes(&self) -> Vec<N> {
        self.leaf_nodes_impl(None)
    }

    pub fn leaf_nodes_filtered(&self, ignore_priority: IgnorePriority<'_, P>) -> Vec<N> {
        self.leaf_nodes_impl(Some(&ignore_priority))
    }

    pub fn allzeros(&self) -> Vec<N> {
        self.leaf_nodes()
    }

    pub fn root_nodes(&self) -> Vec<N> {
        self.root_nodes_impl(None)
    }

    pub fn root_nodes_filtered(&self, ignore_priority: IgnorePriority<'_, P>) -> Vec<N> {
        self.root_nodes_impl(Some(&ignore_priority))
    }

    pub fn first_zero(&self) -> Option<N> {
        self.leaf_nodes().into_iter().next()
    }

    pub fn firstzero(&self) -> Option<N> {
        self.first_zero()
    }

    pub fn has_all_zeros(&self) -> bool {
        self.leaf_nodes().len() == self.len()
    }

    pub fn has_all_zeros_filtered(&self, ignore_priority: IgnorePriority<'_, P>) -> bool {
        self.leaf_nodes_filtered(ignore_priority).len() == self.len()
    }

    pub fn hasallzeros(&self) -> bool {
        self.has_all_zeros()
    }

    pub fn bfs(&self, start: &N) -> Result<Vec<(Option<N>, N)>, DigraphError<N>> {
        self.bfs_impl(start, None)
    }

    pub fn bfs_filtered(
        &self,
        start: &N,
        ignore_priority: IgnorePriority<'_, P>,
    ) -> Result<Vec<(Option<N>, N)>, DigraphError<N>> {
        self.bfs_impl(start, Some(&ignore_priority))
    }

    pub fn shortest_path(&self, start: &N, end: &N) -> Result<Option<Vec<N>>, DigraphError<N>> {
        self.shortest_path_impl(start, end, None)
    }

    pub fn shortest_path_filtered(
        &self,
        start: &N,
        end: &N,
        ignore_priority: IgnorePriority<'_, P>,
    ) -> Result<Option<Vec<N>>, DigraphError<N>> {
        self.shortest_path_impl(start, end, Some(&ignore_priority))
    }

    pub fn get_cycles(&self) -> Vec<Vec<N>> {
        self.get_cycles_impl(None, None)
    }

    pub fn get_cycles_filtered(
        &self,
        ignore_priority: IgnorePriority<'_, P>,
        max_length: Option<usize>,
    ) -> Vec<Vec<N>> {
        self.get_cycles_impl(Some(&ignore_priority), max_length)
    }

    pub fn get_cycles_bounded(&self, max_length: usize) -> Vec<Vec<N>> {
        self.get_cycles_impl(None, Some(max_length))
    }

    pub fn debug_string(&self) -> String
    where
        N: fmt::Display,
        P: fmt::Display,
    {
        let mut output = String::new();
        for node in &self.order {
            let data = &self.nodes[node];
            let relation = if data.children.is_empty() {
                "(no children)\n"
            } else {
                "depends on\n"
            };
            let _ = write!(output, "{node} {relation}");
            for edge in &data.children {
                let priority = edge
                    .priorities
                    .last()
                    .expect("every stored edge has a priority");
                let _ = writeln!(output, "  {} ({priority})", edge.node);
            }
        }
        output
    }

    fn require_node(&self, node: &N) -> Result<(), DigraphError<N>> {
        if self.contains(node) {
            Ok(())
        } else {
            Err(DigraphError::NodeNotFound(node.clone()))
        }
    }

    fn insert_priority(edges: &mut Vec<Edge<N, P>>, node: N, priority: P) {
        if let Some(edge) = edges.iter_mut().find(|edge| edge.node == node) {
            if edge.priorities.last() != Some(&priority) {
                let index = edge
                    .priorities
                    .partition_point(|current| current <= &priority);
                edge.priorities.insert(index, priority);
            }
        } else {
            edges.push(Edge {
                node,
                priorities: vec![priority],
            });
        }
    }

    fn remove_connection(edges: &mut Vec<Edge<N, P>>, node: &N) {
        edges.retain(|edge| &edge.node != node);
    }

    fn edge_visible(edge: &Edge<N, P>, filter: Option<&IgnorePriority<'_, P>>) -> bool {
        match filter {
            None => true,
            Some(IgnorePriority::Threshold(threshold)) => edge
                .priorities
                .last()
                .is_some_and(|priority| threshold < &priority),
            Some(IgnorePriority::Predicate(predicate)) => edge
                .priorities
                .iter()
                .rev()
                .any(|priority| !predicate(priority)),
        }
    }

    fn child_nodes_impl(
        &self,
        node: &N,
        filter: Option<&IgnorePriority<'_, P>>,
    ) -> Result<Vec<N>, DigraphError<N>> {
        let data = self
            .nodes
            .get(node)
            .ok_or_else(|| DigraphError::NodeNotFound(node.clone()))?;
        Ok(data
            .children
            .iter()
            .filter(|edge| Self::edge_visible(edge, filter))
            .map(|edge| edge.node.clone())
            .collect())
    }

    fn parent_nodes_impl(
        &self,
        node: &N,
        filter: Option<&IgnorePriority<'_, P>>,
    ) -> Result<Vec<N>, DigraphError<N>> {
        let data = self
            .nodes
            .get(node)
            .ok_or_else(|| DigraphError::NodeNotFound(node.clone()))?;
        Ok(data
            .parents
            .iter()
            .filter(|edge| Self::edge_visible(edge, filter))
            .map(|edge| edge.node.clone())
            .collect())
    }

    fn leaf_nodes_impl(&self, filter: Option<&IgnorePriority<'_, P>>) -> Vec<N> {
        self.order
            .iter()
            .filter(|node| {
                !self.nodes[*node]
                    .children
                    .iter()
                    .any(|edge| Self::edge_visible(edge, filter))
            })
            .cloned()
            .collect()
    }

    fn root_nodes_impl(&self, filter: Option<&IgnorePriority<'_, P>>) -> Vec<N> {
        self.order
            .iter()
            .filter(|node| {
                !self.nodes[*node]
                    .parents
                    .iter()
                    .any(|edge| Self::edge_visible(edge, filter))
            })
            .cloned()
            .collect()
    }

    fn bfs_impl(
        &self,
        start: &N,
        filter: Option<&IgnorePriority<'_, P>>,
    ) -> Result<Vec<(Option<N>, N)>, DigraphError<N>> {
        self.require_node(start)?;
        let mut queue = VecDeque::from([(None, start.clone())]);
        let mut enqueued = HashSet::from([start.clone()]);
        let mut result = Vec::with_capacity(self.len());

        while let Some((parent, node)) = queue.pop_front() {
            result.push((parent, node.clone()));
            for edge in &self.nodes[&node].children {
                if Self::edge_visible(edge, filter) && enqueued.insert(edge.node.clone()) {
                    queue.push_back((Some(node.clone()), edge.node.clone()));
                }
            }
        }
        Ok(result)
    }

    fn shortest_path_impl(
        &self,
        start: &N,
        end: &N,
        filter: Option<&IgnorePriority<'_, P>>,
    ) -> Result<Option<Vec<N>>, DigraphError<N>> {
        self.require_node(start)?;
        self.require_node(end)?;
        if start == end {
            return Ok(Some(vec![start.clone()]));
        }

        let mut queue = VecDeque::from([start.clone()]);
        let mut visited = HashSet::from([start.clone()]);
        let mut previous = HashMap::new();
        while let Some(node) = queue.pop_front() {
            for edge in &self.nodes[&node].children {
                if !Self::edge_visible(edge, filter) || !visited.insert(edge.node.clone()) {
                    continue;
                }
                previous.insert(edge.node.clone(), node.clone());
                if &edge.node == end {
                    let mut path = vec![end.clone()];
                    let mut cursor = end;
                    while cursor != start {
                        cursor = &previous[cursor];
                        path.push(cursor.clone());
                    }
                    path.reverse();
                    return Ok(Some(path));
                }
                queue.push_back(edge.node.clone());
            }
        }
        Ok(None)
    }

    fn get_cycles_impl(
        &self,
        filter: Option<&IgnorePriority<'_, P>>,
        max_length: Option<usize>,
    ) -> Vec<Vec<N>> {
        let mut cycles = Vec::new();
        for node in &self.order {
            let mut candidates = Vec::new();
            let mut shortest = None;
            for edge in &self.nodes[node].children {
                if !Self::edge_visible(edge, filter) {
                    continue;
                }
                let Ok(Some(path)) = self.shortest_path_impl(&edge.node, node, filter) else {
                    continue;
                };
                shortest =
                    Some(shortest.map_or(path.len(), |length: usize| length.min(path.len())));
                candidates.push(path);
            }
            let Some(shortest) = shortest else {
                continue;
            };
            if max_length.is_some_and(|limit| limit != 0 && shortest > limit) {
                continue;
            }
            cycles.extend(
                candidates
                    .into_iter()
                    .filter(|candidate| candidate.len() == shortest),
            );
        }
        cycles
    }
}

impl<'a, N, P> IntoIterator for &'a Digraph<N, P> {
    type Item = &'a N;
    type IntoIter = std::slice::Iter<'a, N>;

    fn into_iter(self) -> Self::IntoIter {
        self.order.iter()
    }
}
