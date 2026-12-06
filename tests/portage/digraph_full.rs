//! Complete behavioral port of
//! `research/portage/lib/portage/tests/util/test_digraph.py`.

use std::collections::BTreeSet;

use diverge::digraph::{Digraph, DigraphError, IgnorePriority};

fn cycle_graph() -> Digraph<&'static str> {
    let mut graph = Digraph::new();
    graph.add("A", Some("B"), -1);
    graph.add("B", Some("C"), 0);
    graph.add("C", Some("D"), 1);
    graph.add("D", Some("A"), 2);
    graph
}

fn tree_graph() -> Digraph<&'static str> {
    let mut graph = Digraph::new();
    graph.add("B", Some("A"), -1);
    graph.add("C", Some("A"), 0);
    graph.add("D", Some("C"), 1);
    graph.add("E", Some("C"), 2);
    graph
}

fn complete_graph() -> Digraph<&'static str> {
    let mut graph = Digraph::new();
    graph.add("A", Some("B"), -1);
    graph.add("B", Some("A"), 1);
    graph.add("A", Some("C"), 1);
    graph.add("C", Some("A"), -1);
    graph.add("C", Some("B"), 1);
    graph.add("B", Some("C"), 1);
    graph
}

fn set(values: Vec<&str>) -> BTreeSet<&str> {
    values.into_iter().collect()
}

#[test]
fn empty_graph_and_compatibility_methods_match_portage() {
    let graph = Digraph::<&str>::new();
    let mut clone = graph.copy();

    assert!(graph.is_empty());
    assert!(graph.empty());
    assert!(!graph.contains(&"A"));
    assert_eq!(graph.firstzero(), None);
    assert_eq!(
        graph.iter().copied().collect::<Vec<_>>(),
        Vec::<&str>::new()
    );
    assert_eq!(graph.get(&"A"), None);
    assert_eq!(graph.get(&"A").copied().unwrap_or("default"), "default");
    assert_eq!(graph.all_nodes(), Vec::<&str>::new());
    assert_eq!(graph.leaf_nodes(), Vec::<&str>::new());
    assert_eq!(graph.root_nodes(), Vec::<&str>::new());
    assert!(graph.hasallzeros());
    assert_eq!(
        graph.child_nodes(&"A"),
        Err(DigraphError::NodeNotFound("A"))
    );
    assert_eq!(
        graph.parent_nodes(&"A"),
        Err(DigraphError::NodeNotFound("A"))
    );
    assert_eq!(graph.bfs(&"A"), Err(DigraphError::NodeNotFound("A")));
    assert_eq!(
        graph.shortest_path(&"A", &"B"),
        Err(DigraphError::NodeNotFound("A"))
    );
    assert!(graph.get_cycles().is_empty());
    assert!(graph.debug_string().is_empty());

    assert_eq!(clone.remove(&"A"), Err(DigraphError::NodeNotFound("A")));
    clone.delnode(&"A");
    clone.difference_update(["A"]);
    assert_eq!(
        clone.remove_edge(&"A", &"B"),
        Err(DigraphError::NodeNotFound("B"))
    );
    assert!(clone.is_empty());

    clone.addnode("A", None);
    assert!(clone.hasnode(&"A"));
    assert_eq!(clone.allnodes(), vec!["A"]);
    assert_eq!(clone.allzeros(), vec!["A"]);
    assert_eq!(clone.get(&"A"), Some(&"A"));
    assert!(!clone.is_empty());
}

#[test]
fn circular_graph_preserves_orientation_filters_paths_and_cycles() {
    let graph = cycle_graph();
    let clone = graph.clone();
    let mut updated = Digraph::new();
    updated.update(&clone);

    for mut graph in [graph, clone, updated] {
        assert_eq!(graph.all_nodes(), vec!["A", "B", "C", "D"]);
        assert_eq!(graph.first_zero(), None);
        assert_eq!(graph.child_nodes(&"A").unwrap(), vec!["D"]);
        assert!(
            graph
                .child_nodes_filtered(&"A", IgnorePriority::Threshold(&2))
                .unwrap()
                .is_empty()
        );
        assert_eq!(graph.parent_nodes(&"A").unwrap(), vec!["B"]);
        assert_eq!(
            graph
                .parent_nodes_filtered(&"A", IgnorePriority::Threshold(&-2))
                .unwrap(),
            vec!["B"]
        );
        assert!(
            graph
                .parent_nodes_filtered(&"A", IgnorePriority::Threshold(&-1))
                .unwrap()
                .is_empty()
        );
        assert!(!graph.has_all_zeros());
        assert_eq!(
            graph.bfs(&"A").unwrap(),
            vec![
                (None, "A"),
                (Some("A"), "D"),
                (Some("D"), "C"),
                (Some("C"), "B"),
            ]
        );
        assert_eq!(
            graph.shortest_path(&"A", &"D").unwrap(),
            Some(vec!["A", "D"])
        );
        assert_eq!(
            graph.shortest_path(&"D", &"A").unwrap(),
            Some(vec!["D", "C", "B", "A"])
        );
        assert_eq!(
            graph
                .shortest_path_filtered(&"A", &"D", IgnorePriority::Threshold(&2))
                .unwrap(),
            None
        );
        assert_eq!(
            graph
                .shortest_path_filtered(&"D", &"A", IgnorePriority::Threshold(&-2))
                .unwrap(),
            Some(vec!["D", "C", "B", "A"])
        );

        let cycles: BTreeSet<Vec<_>> = graph.get_cycles().into_iter().collect();
        assert_eq!(
            cycles,
            BTreeSet::from([
                vec!["A", "D", "C", "B"],
                vec!["B", "A", "D", "C"],
                vec!["C", "B", "A", "D"],
                vec!["D", "C", "B", "A"],
            ])
        );
        assert!(graph.get_cycles_bounded(3).is_empty());
        assert_eq!(graph.get_cycles_bounded(0).len(), 4);

        graph.remove_edge(&"A", &"B").unwrap();
        assert!(graph.get_cycles().is_empty());
        graph.difference_update(["D"]);
        assert_eq!(graph.all_nodes(), vec!["A", "B", "C"]);
    }
}

#[test]
fn tree_roots_leaves_and_bfs_follow_stable_insertion_order() {
    for mut graph in [tree_graph(), tree_graph().clone()] {
        assert!(graph.has_edge(&"B", &"A"));
        assert!(!graph.has_edge(&"A", &"B"));
        assert_eq!(graph.firstzero(), Some("B"));
        assert_eq!(set(graph.leaf_nodes()), BTreeSet::from(["B", "D", "E"]));
        assert_eq!(
            set(graph.leaf_nodes_filtered(IgnorePriority::Threshold(&0))),
            BTreeSet::from(["A", "B", "D", "E"])
        );
        assert_eq!(graph.root_nodes(), vec!["A"]);
        assert_eq!(
            set(graph.root_nodes_filtered(IgnorePriority::Threshold(&0))),
            BTreeSet::from(["A", "B", "C"])
        );
        assert_eq!(graph.child_nodes(&"A").unwrap(), vec!["B", "C"]);
        assert!(
            graph
                .child_nodes_filtered(&"A", IgnorePriority::Threshold(&2))
                .unwrap()
                .is_empty()
        );
        assert_eq!(graph.parent_nodes(&"B").unwrap(), vec!["A"]);
        assert_eq!(
            graph
                .parent_nodes_filtered(&"B", IgnorePriority::Threshold(&-2))
                .unwrap(),
            vec!["A"]
        );
        assert!(
            graph
                .parent_nodes_filtered(&"B", IgnorePriority::Threshold(&-1))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            graph.bfs(&"A").unwrap(),
            vec![
                (None, "A"),
                (Some("A"), "B"),
                (Some("A"), "C"),
                (Some("C"), "D"),
                (Some("C"), "E"),
            ]
        );
        assert_eq!(
            graph.shortest_path(&"A", &"D").unwrap(),
            Some(vec!["A", "C", "D"])
        );
        assert_eq!(graph.shortest_path(&"D", &"A").unwrap(), None);
        assert_eq!(
            graph
                .shortest_path_filtered(&"A", &"D", IgnorePriority::Threshold(&2))
                .unwrap(),
            None
        );
        assert!(graph.get_cycles().is_empty());

        graph.remove(&"D").unwrap();
        assert_eq!(set(graph.all_nodes()), BTreeSet::from(["A", "B", "C", "E"]));
        graph.remove(&"C").unwrap();
        assert_eq!(set(graph.all_nodes()), BTreeSet::from(["A", "B", "E"]));
        assert_eq!(
            graph.remove_edge(&"A", &"E"),
            Err(DigraphError::EdgeNotFound {
                child: "A",
                parent: "E",
            })
        );
    }
}

#[test]
fn complete_graph_returns_all_shortest_cycles_and_filtered_paths() {
    for mut graph in [complete_graph(), complete_graph().copy()] {
        assert_eq!(graph.all_nodes(), vec!["A", "B", "C"]);
        assert!(graph.leaf_nodes().is_empty());
        assert!(graph.root_nodes().is_empty());
        assert_eq!(
            set(graph.child_nodes(&"A").unwrap()),
            BTreeSet::from(["B", "C"])
        );
        assert_eq!(
            graph
                .child_nodes_filtered(&"A", IgnorePriority::Threshold(&0))
                .unwrap(),
            vec!["B"]
        );
        assert_eq!(
            set(graph.parent_nodes(&"A").unwrap()),
            BTreeSet::from(["B", "C"])
        );
        assert_eq!(
            graph
                .parent_nodes_filtered(&"A", IgnorePriority::Threshold(&0))
                .unwrap(),
            vec!["C"]
        );
        assert!(
            graph
                .parent_nodes_filtered(&"A", IgnorePriority::Threshold(&1))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            graph.bfs(&"A").unwrap(),
            vec![(None, "A"), (Some("A"), "B"), (Some("A"), "C")]
        );
        assert_eq!(
            graph.shortest_path(&"A", &"C").unwrap(),
            Some(vec!["A", "C"])
        );
        assert_eq!(
            graph.shortest_path(&"C", &"A").unwrap(),
            Some(vec!["C", "A"])
        );
        assert_eq!(
            graph
                .shortest_path_filtered(&"A", &"C", IgnorePriority::Threshold(&0))
                .unwrap(),
            Some(vec!["A", "B", "C"])
        );
        assert_eq!(
            graph
                .shortest_path_filtered(&"C", &"A", IgnorePriority::Threshold(&0))
                .unwrap(),
            Some(vec!["C", "A"])
        );

        let cycle_sets: BTreeSet<BTreeSet<_>> = graph
            .get_cycles()
            .into_iter()
            .map(|cycle| cycle.into_iter().collect())
            .collect();
        assert_eq!(
            cycle_sets,
            BTreeSet::from([
                BTreeSet::from(["A", "B"]),
                BTreeSet::from(["A", "C"]),
                BTreeSet::from(["B", "C"]),
            ])
        );

        graph.remove_edge(&"A", &"B").unwrap();
        let remaining: BTreeSet<BTreeSet<_>> = graph
            .get_cycles()
            .into_iter()
            .map(|cycle| cycle.into_iter().collect())
            .collect();
        assert_eq!(
            remaining,
            BTreeSet::from([BTreeSet::from(["A", "C"]), BTreeSet::from(["B", "C"]),])
        );
        graph.difference_update(["C"]);
        assert_eq!(graph.all_nodes(), vec!["A", "B"]);
    }
}

#[test]
fn callable_priority_filters_ignore_exactly_the_selected_edges() {
    let mut graph = Digraph::new();
    graph.add("A", Some("B"), 0);
    let always = |_: &i32| true;
    let never = |_: &i32| false;

    assert_eq!(graph.parent_nodes(&"A").unwrap(), vec!["B"]);
    assert_eq!(
        graph
            .parent_nodes_filtered(&"A", IgnorePriority::Predicate(&never))
            .unwrap(),
        vec!["B"]
    );
    assert!(
        graph
            .parent_nodes_filtered(&"A", IgnorePriority::Predicate(&always))
            .unwrap()
            .is_empty()
    );
    assert_eq!(graph.child_nodes(&"B").unwrap(), vec!["A"]);
    assert_eq!(
        graph
            .child_nodes_filtered(&"B", IgnorePriority::Predicate(&never))
            .unwrap(),
        vec!["A"]
    );
    assert!(
        graph
            .child_nodes_filtered(&"B", IgnorePriority::Predicate(&always))
            .unwrap()
            .is_empty()
    );
    assert_eq!(graph.leaf_nodes(), vec!["A"]);
    assert_eq!(
        graph.leaf_nodes_filtered(IgnorePriority::Predicate(&never)),
        vec!["A"]
    );
    assert_eq!(
        graph.leaf_nodes_filtered(IgnorePriority::Predicate(&always)),
        vec!["A", "B"]
    );
    assert_eq!(graph.root_nodes(), vec!["B"]);
    assert_eq!(
        graph.root_nodes_filtered(IgnorePriority::Predicate(&never)),
        vec!["B"]
    );
    assert_eq!(
        graph.root_nodes_filtered(IgnorePriority::Predicate(&always)),
        vec!["A", "B"]
    );
}

#[test]
fn priorities_clone_update_removal_and_clear_are_independent() {
    let mut graph = Digraph::new();
    graph.add("child", Some("parent"), 4);
    graph.add("child", Some("parent"), -2);
    graph.add("child", Some("parent"), 1);
    graph.add("child", Some("parent"), 4);
    assert_eq!(
        graph.edge_priorities(&"child", &"parent").unwrap(),
        &[-2, 1, 4]
    );

    let mut clone = graph.clone();
    let mut updated = Digraph::new();
    updated.add_node("existing");
    updated.update(&graph);
    assert_eq!(updated.all_nodes(), vec!["existing", "child", "parent"]);
    assert_eq!(
        updated.edge_priorities(&"child", &"parent").unwrap(),
        &[-2, 1, 4]
    );

    clone.remove_edge(&"child", &"parent").unwrap();
    assert!(graph.has_edge(&"child", &"parent"));
    assert!(!clone.has_edge(&"child", &"parent"));
    clone.clear();
    assert!(clone.is_empty());
    assert_eq!(graph.all_nodes(), vec!["child", "parent"]);
}
