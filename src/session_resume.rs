//! The resume depgraph: `depgraph._loadResumeCommand` and
//! `resume_depgraph` (_emerge/depgraph.py) over the saved
//! mtimedb["resume"] list, and action_build's reports of what it dropped or
//! could not satisfy.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::atom::Atom;
use crate::cli::EmergeRequest;
use crate::dep::{Dep, UseReduceOptions, use_reduce};
use crate::depgraph::ResolveParams;
use crate::session::{
    DEPCLEAN_DEP_KEYS,
    DroppedResumeTask,
    SESSION_DEPENDENCY_ATOM_OPTIONS,
    Session,
    SessionError,
    package_repr,
    wrap_words,
};

/// What the resume depgraph selects for one dependency atom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResumeSelection {
    /// A package of the resume list (`_select_pkg_from_graph`).
    Graph(String),
    /// An installed package (`_select_pkg_from_installed`).
    Installed(String),
    /// Nothing: an UnsatisfiedResumeDep.
    Missing,
}

/// A node of the resume depgraph: a mergelist task (operation "merge") or
/// an installed package (operation "nomerge").
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ResumeNode {
    pub(crate) cpv: String,
    pub(crate) installed: bool,
}

/// One entry of `_unsatisfied_deps` (the UnsatisfiedResumeDep's value).
#[derive(Debug, Clone)]
pub(crate) struct UnsatisfiedResumeDep {
    pub(crate) parent: ResumeNode,
    pub(crate) atom: Atom,
}

/// The dependency edges of a resume depgraph (see `Session::resume_graph`).
#[derive(Debug, Default)]
pub(crate) struct ResumeGraph {
    /// The unsatisfied deps in `_unsatisfied_deps` order.
    unsatisfied: Vec<UnsatisfiedResumeDep>,
    /// (parent, child, atom) as `_parent_atoms` records them.
    parent_atoms: Vec<(ResumeNode, ResumeNode, Atom)>,
}

/// What `resume_depgraph` ends with.
#[derive(Debug)]
pub(crate) enum ResumePlan {
    /// The list loaded: the tasks left and the ones dropped on the way.
    Loaded {
        mergelist: Vec<String>,
        dropped: Vec<DroppedResumeTask>,
    },
    /// Pruning could not shrink the list, so the UnsatisfiedResumeDep
    /// reached action_build.
    Unsatisfied(Vec<UnsatisfiedResumeDep>),
}

impl Session {
    /// action_build's resume branch: --skipfirst deletes the first "merge"
    /// task of mtimedb["resume"]["mergelist"], then `resume_depgraph`
    /// (_emerge/depgraph.py) loads the rest with skip_unsatisfied=True. Each
    /// time `_loadResumeCommand` raises UnsatisfiedResumeDep it walks from
    /// every unsatisfied (parent, atom) up through `_parent_atoms` (a parent
    /// whose atom an installed package satisfies is skipped), prunes those
    /// parents from the mergelist, adds them to dropped_tasks and loads again.
    /// When pruning does not shrink the list ("This happens if a package
    /// can't be dropped because it's already installed, but it has
    /// unsatisfied PDEPEND."), resume_depgraph re-raises the
    /// UnsatisfiedResumeDep for action_build to report.
    pub(crate) fn resume_plan(&self, request: &EmergeRequest) -> Result<ResumePlan, SessionError> {
        let mut mergelist = self.load_resume_state()?;
        if request.options.skipfirst && !mergelist.is_empty() {
            mergelist.remove(0);
        }
        let params = self.resolve_params(request);
        // action_build restores the saved resume options into myopts before
        // create_depgraph_params, so a run started with --deep resumes deep.
        let deep = params.deep || self.resume_option_enabled("deep")?;
        let update = params.update || self.resume_option_enabled("update")?;
        Ok(
            match self.prune_resume_mergelist(&params, deep, update, mergelist) {
                Ok((mergelist, dropped)) => ResumePlan::Loaded { mergelist, dropped },
                Err(unsatisfied) => ResumePlan::Unsatisfied(unsatisfied),
            },
        )
    }

    /// resume_depgraph's loop over `_loadResumeCommand` with
    /// skip_unsatisfied=True: the list left and the tasks dropped, or the
    /// UnsatisfiedResumeDep it re-raises when pruning cannot shrink the list.
    pub(crate) fn prune_resume_mergelist(
        &self,
        params: &ResolveParams,
        deep: bool,
        update: bool,
        mut mergelist: Vec<String>,
    ) -> Result<(Vec<String>, Vec<DroppedResumeTask>), Vec<UnsatisfiedResumeDep>> {
        let mut dropped: Vec<DroppedResumeTask> = Vec::new();
        loop {
            let graph = self.resume_graph(params, deep, update && deep, &mergelist);
            if graph.unsatisfied.is_empty() {
                break;
            }
            // unsatisfied_stack = [(dep.parent, dep.atom) for dep in e.value],
            // popped from the end.
            let mut stack: Vec<(ResumeNode, Atom)> = graph
                .unsatisfied
                .iter()
                .map(|dep| (dep.parent.clone(), dep.atom.clone()))
                .collect();
            let mut unsatisfied_parents: Vec<(ResumeNode, Vec<String>)> = Vec::new();
            let mut traversed: HashSet<ResumeNode> = HashSet::new();
            while let Some((pkg, atom)) = stack.pop() {
                // mydepgraph._select_pkg_from_installed(pkg.root, atom)
                if !self.installed.match_atom(&atom).is_empty() {
                    continue;
                }
                let index = match unsatisfied_parents
                    .iter()
                    .position(|(node, _)| *node == pkg)
                {
                    Some(index) => index,
                    None => {
                        unsatisfied_parents.push((pkg.clone(), Vec::new()));
                        unsatisfied_parents.len() - 1
                    }
                };
                unsatisfied_parents[index].1.push(atom.to_string());
                if !traversed.insert(pkg.clone()) {
                    continue;
                }
                // "If this package was pulled in by a parent package
                // scheduled for merge, removing this package may cause the
                // parent package's dependency to become unsatisfied": only
                // merge and nomerge Package parents are pushed.
                stack.extend(
                    graph
                        .parent_atoms
                        .iter()
                        .filter(|(_, child, _)| *child == pkg)
                        .map(|(parent, _, atom)| (parent.clone(), atom.clone())),
                );
            }
            // pruned_mergelist keeps the tasks whose tuple is not among the
            // unsatisfied parents; an installed (nomerge) parent has no task.
            let before = mergelist.len();
            mergelist.retain(|cpv| {
                !unsatisfied_parents
                    .iter()
                    .any(|(node, _)| !node.installed && node.cpv == *cpv)
            });
            if mergelist.len() == before {
                return Err(graph.unsatisfied);
            }
            // dropped_tasks.update(... if pkg.operation != "nomerge")
            dropped.extend(
                unsatisfied_parents
                    .into_iter()
                    .filter(|(node, _)| !node.installed)
                    .map(|(node, atoms)| DroppedResumeTask {
                        cpv: node.cpv,
                        atoms,
                    }),
            );
        }
        Ok((mergelist, dropped))
    }

    /// The resume depgraph `_loadResumeCommand` builds: every task of the
    /// mergelist goes on `_dep_stack` (popped last first) and its
    /// dependencies, in `_add_pkg_deps` order, are selected with
    /// `_select_pkg_from_graph` (the highest mergelist package matching the
    /// atom, else `_select_pkg_from_installed`). An installed package it
    /// selects joins the graph as a nomerge node; `_add_pkg` puts it on
    /// `_dep_stack` only with the "deep" param ("elif pkg.installed and
    /// 'deep' not in self._dynamic_config.myparams: dep_stack =
    /// self._dynamic_config._ignored_deps"), so only then are its own
    /// dependencies added. A built package's DEPEND/BDEPEND get an optional
    /// priority, and `_add_dep` drops an optional dep nothing satisfies, so
    /// only its runtime deps can be unsatisfied.
    ///
    /// `_loadResumeCommand` then keeps an unsatisfied dep of a merge parent,
    /// and of an installed parent only when it is "in the subgraph of
    /// dependencies of a package which is scheduled to be installed". Every
    /// installed node here is reached from a mergelist task, so all of them
    /// are.
    ///
    /// Returns the unsatisfied deps in `_unsatisfied_deps` order and the
    /// (parent, child, atom) edges `_parent_atoms` records.
    fn resume_graph(
        &self,
        params: &ResolveParams,
        deep: bool,
        want_update: bool,
        mergelist: &[String],
    ) -> ResumeGraph {
        let candidates: Vec<crate::matching::Candidate> = mergelist
            .iter()
            .filter_map(|cpv| {
                let metadata = self.available.metadata(cpv)?;
                let built = metadata.is_binary();
                Some(crate::matching::Candidate {
                    cpv: cpv.clone(),
                    slot: metadata.slot.clone(),
                    sub_slot: metadata.sub_slot.clone(),
                    repo: metadata.repo.clone(),
                    use_enabled: params.effective_use_for(cpv, metadata),
                    iuse: metadata
                        .valid_iuse(built)
                        .into_iter()
                        .map(str::to_string)
                        .collect(),
                })
            })
            .collect();
        // dep_check's vartree here is graph_tree: the installed packages and
        // the mergelist.
        let tree_slots: BTreeSet<crate::depgraph::SlotKey> = self
            .installed
            .cpv_all()
            .iter()
            .map(|cpv| crate::depgraph::package_slot_key(&self.installed, cpv))
            .chain(candidates.iter().map(|candidate| {
                crate::depgraph::package_slot_key(&self.available, &candidate.cpv)
            }))
            .collect();
        let mut graph = ResumeGraph::default();
        let mut stack: Vec<ResumeNode> = mergelist
            .iter()
            .map(|cpv| ResumeNode {
                cpv: cpv.clone(),
                installed: false,
            })
            .collect();
        let mut added: HashSet<ResumeNode> = stack.iter().cloned().collect();
        while let Some(node) = stack.pop() {
            let (metadata, effective_use) = if node.installed {
                let Some(metadata) = self.installed.metadata(&node.cpv) else {
                    continue;
                };
                // A built package's dependencies are evaluated with its
                // built USE.
                let built_use: BTreeSet<String> = metadata.use_enabled.iter().cloned().collect();
                (metadata, built_use)
            } else {
                let Some(metadata) = self.available.metadata(&node.cpv) else {
                    continue;
                };
                (metadata, params.effective_use_for(&node.cpv, metadata))
            };
            let use_list: Vec<&str> = effective_use.iter().map(String::as_str).collect();
            let options = UseReduceOptions {
                uselist: &use_list,
                ..UseReduceOptions::default()
            };
            // _add_pkg_deps' order (DEPCLEAN_DEP_KEYS), limited to the keys
            // the params follow.
            for key in DEPCLEAN_DEP_KEYS
                .iter()
                .filter(|key| params.dep_keys.iter().any(|wanted| wanted == *key))
            {
                let Some(value) = metadata.deps.get(*key) else {
                    continue;
                };
                let Ok(nodes) = use_reduce(value, &options) else {
                    continue;
                };
                let optional = node.installed && matches!(*key, "DEPEND" | "BDEPEND");
                let mut atoms = Vec::new();
                self.resume_dep_atoms(
                    &nodes,
                    &effective_use,
                    &candidates,
                    &tree_slots,
                    want_update,
                    &mut atoms,
                );
                for (atom, selected) in atoms {
                    let child = match selected {
                        ResumeSelection::Graph(child) => ResumeNode {
                            cpv: child,
                            installed: false,
                        },
                        ResumeSelection::Installed(child) => ResumeNode {
                            cpv: child,
                            installed: true,
                        },
                        ResumeSelection::Missing => {
                            if !optional {
                                graph.unsatisfied.push(UnsatisfiedResumeDep {
                                    parent: node.clone(),
                                    atom,
                                });
                            }
                            continue;
                        }
                    };
                    if child.installed && deep && added.insert(child.clone()) {
                        stack.push(child.clone());
                    }
                    graph.parent_atoms.push((node.clone(), child, atom));
                }
            }
        }
        graph
    }

    /// The atoms of a USE-reduced dependency list with what the resume
    /// depgraph selects for each.
    ///
    /// An `|| ( )` group goes through `_select_atoms_from_graph`, i.e.
    /// dep_check/dep_zapdeps over `_graph_trees`, whose "porttree",
    /// "vartree" and "graph_db" are all graph_tree: the package tracker,
    /// preloaded with the installed packages, plus the mergelist. So a
    /// choice is all_available when each atom selects a mergelist or
    /// installed package, and every such choice lands in the one
    /// preferred_in_graph/preferred_installed bin, in ebuild order. The
    /// promotion loop the resolver uses (depgraph::promote_preferred_choices)
    /// then reorders it: a choice whose packages are all mergelist tasks
    /// (all_in_graph: in the digraph, which an installed package the tracker
    /// matches is not) moves in front of an earlier installed one, and an
    /// upgrade of a shared package in front of the older one. Its
    /// all_installed_slots rule is judged against the same graph_tree, which
    /// holds every package an available choice selects. With no
    /// all_available choice, the
    /// first choice of the first non-empty other_installed_some /
    /// other_installed_any_slot / other bin wins
    /// (depgraph::unavailable_choice_bin, against the same tree).
    ///
    /// `want_update` is `_want_update_pkg`'s answer for the resume list's
    /// dependencies: "--update" in myopts and not `_too_deep(depth)`, which
    /// every dependency (depth >= 1) is without the "deep" param.
    fn resume_dep_atoms(
        &self,
        nodes: &[Dep],
        parent_use: &BTreeSet<String>,
        candidates: &[crate::matching::Candidate],
        tree_slots: &BTreeSet<crate::depgraph::SlotKey>,
        want_update: bool,
        out: &mut Vec<(Atom, ResumeSelection)>,
    ) {
        let mut iter = nodes.iter();
        while let Some(node) = iter.next() {
            match node {
                Dep::Token(token) if token == "||" => {
                    let Some(Dep::Group(choices)) = iter.next() else {
                        continue;
                    };
                    let resolved: Vec<Vec<(Atom, ResumeSelection)>> = choices
                        .iter()
                        .map(|choice| {
                            let mut atoms = Vec::new();
                            self.resume_dep_atoms(
                                std::slice::from_ref(choice),
                                parent_use,
                                candidates,
                                tree_slots,
                                want_update,
                                &mut atoms,
                            );
                            atoms
                        })
                        .collect();
                    let available: Vec<(usize, &Vec<(Atom, ResumeSelection)>)> = resolved
                        .iter()
                        .enumerate()
                        .filter(|(_, atoms)| {
                            atoms
                                .iter()
                                .all(|(_, selected)| *selected != ResumeSelection::Missing)
                        })
                        .collect();
                    let promoted = crate::depgraph::promote_preferred_choices(available, |atoms| {
                        let mut facts = crate::depgraph::ChoiceFacts {
                            cp_map: BTreeMap::new(),
                            all_installed_slots: true,
                            all_in_graph: true,
                            want_update,
                        };
                        for (atom, selected) in atoms.iter() {
                            let (cpv, db) = match selected {
                                ResumeSelection::Graph(cpv) => (cpv, &self.available),
                                ResumeSelection::Installed(cpv) => {
                                    facts.all_in_graph = false;
                                    (cpv, &self.installed)
                                }
                                ResumeSelection::Missing => continue,
                            };
                            // all_installed: "not version or slot
                            // specific" (vardb.match(Atom(atom.cp))), and
                            // the selected package's slot in the vardb.
                            let cp = atom.cp();
                            let cp_installed = tree_slots.iter().any(|(slot_cp, _)| *slot_cp == cp);
                            if !cp_installed
                                || !tree_slots.contains(&crate::depgraph::package_slot_key(db, cpv))
                            {
                                facts.all_installed_slots = false;
                            }
                            let higher = facts.cp_map.get(&cp).is_none_or(|current| {
                                crate::version::cpv_cmp(cpv, current) == std::cmp::Ordering::Greater
                            });
                            if higher {
                                facts.cp_map.insert(cp, cpv.clone());
                            }
                        }
                        facts
                    });
                    let chosen = match promoted.first() {
                        Some((index, _)) => Some(*index),
                        None => resolved
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, atoms)| {
                                crate::depgraph::unavailable_choice_bin(
                                    |atom| {
                                        !crate::matching::match_from_list(atom, candidates)
                                            .is_empty()
                                            || !self.installed.match_atom(atom).is_empty()
                                    },
                                    atoms.iter().map(|(atom, _)| atom),
                                )
                            })
                            .map(|(index, _)| index),
                    };
                    if let Some(index) = chosen {
                        out.extend(resolved[index].iter().cloned());
                    }
                }
                Dep::Token(token) => {
                    let Ok(atom) = Atom::parse_with_options(token, SESSION_DEPENDENCY_ATOM_OPTIONS)
                    else {
                        continue;
                    };
                    if atom.blocker.is_some() {
                        continue;
                    }
                    let mut bound = [(atom, None)];
                    if crate::depgraph::bind_parent_use_deps(&mut bound, parent_use).is_err() {
                        continue;
                    }
                    let [(atom, _)] = bound;
                    let selected = crate::matching::match_from_list(&atom, candidates)
                        .into_iter()
                        .max_by(|left, right| crate::version::cpv_cmp(&left.cpv, &right.cpv))
                        .map(|candidate| ResumeSelection::Graph(candidate.cpv.clone()))
                        .unwrap_or_else(|| {
                            // _select_pkg_from_installed: the best match.
                            self.installed
                                .match_atom(&atom)
                                .pop()
                                .map_or(ResumeSelection::Missing, ResumeSelection::Installed)
                        });
                    out.push((atom, selected));
                }
                Dep::Group(inner) => {
                    self.resume_dep_atoms(
                        inner,
                        parent_use,
                        candidates,
                        tree_slots,
                        want_update,
                        out,
                    );
                }
            }
        }
    }
}

/// action_build's report of the tasks resume_depgraph dropped, written to
/// stderr: each `Package.__str__` with the atoms it requires. (Its "is
/// masked or unavailable" line belongs to skip_masked, which is not ported:
/// every task dropped here has an unsatisfied atom.)
pub(crate) fn render_dropped_resume_tasks(
    session: &Session,
    dropped: &[DroppedResumeTask],
) -> String {
    if dropped.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "!!! One or more packages have been dropped due to\n\
         !!! masking or unsatisfied dependencies:\n\n",
    );
    for task in dropped {
        // The port's resume_depgraph rebuilds ebuild tasks only.
        let package = package_repr(session, &session.available, &task.cpv, false, true);
        out.push_str(&format!("  {package} requires {}\n", task.atoms.join(", ")));
    }
    out.push('\n');
    out
}

/// action_build's `except depgraph.UnsatisfiedResumeDep` report (EOutput
/// eerror lines on stderr): each parent once, with the first atom it is
/// missing, then the textwrap.wrap(msg, 72) advice.
pub(crate) fn render_unsatisfied_resume(
    session: &Session,
    deps: &[UnsatisfiedResumeDep],
) -> String {
    let mut out = String::from(
        " * One or more packages are either masked or have missing dependencies:\n * \n",
    );
    let mut shown: HashSet<&ResumeNode> = HashSet::new();
    for dep in deps {
        if !shown.insert(&dep.parent) {
            continue;
        }
        let package = package_repr(
            session,
            &session.available,
            &dep.parent.cpv,
            dep.parent.installed,
            !dep.parent.installed,
        );
        out.push_str(&format!(
            " *   {} pulled in by:\n *     {package}\n * \n",
            dep.atom
        ));
    }
    let advice = wrap_words(
        "The resume list contains packages that are either masked or have \
         unsatisfied dependencies. Please restart/continue the operation \
         manually, or use --skipfirst to skip the first package in the list \
         and any other packages that may be masked or have missing \
         dependencies.",
        72,
    );
    for line in advice.lines() {
        out.push_str(&format!(" * {line}\n"));
    }
    out
}
