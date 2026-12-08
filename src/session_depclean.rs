//! `action_depclean` under --pretend and `_calc_depclean`
//! (`_emerge/actions.py`): the remove-mode graph, the clean list and its
//! report.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::atom::Atom;
use crate::cli::{EmergeAction, EmergeRequest};
use crate::dep::{UseReduceOptions, use_reduce};
use crate::depgraph::{Resolver, select_depclean_choice_atoms};
use crate::session::*;

impl Session {
    /// Computes the depclean removal list from the world+system protected set
    /// and renders it (preview only — does not unmerge).
    pub fn depclean_report(&self, request: &EmergeRequest) -> String {
        let cleanlist = match self.depclean_list(request) {
            Ok(cleanlist) => cleanlist,
            Err(error) => return format!("!!! {error}\n"),
        };

        let mut out = String::from("\nThese are the packages that would be unmerged:\n\n");
        for cpv in &cleanlist {
            out.push_str(&format!(" {cpv}\n"));
        }
        out.push_str(&format!("\nTotal: {} package(s)\n", cleanlist.len()));
        out
    }

    /// Port of `action_depclean` (_emerge/actions.py) under --pretend,
    /// returning stdout, stderr and the exit status: the warning banner (a
    /// bare depclean without --quiet), `_calc_depclean` (the set checks, the
    /// remove-mode graph, the unresolved-dependency report, the clean list and
    /// its removal order), the `unmerge` preview of what it selected
    /// (_emerge/unmerge.py `_unmerge_display`) and the package counts.
    ///
    /// --prune takes the same path (action_depclean with action "prune"):
    /// no banner, the action name in its messages, the prune protections in
    /// the graph (`depclean_graph`), the clean list built from the argument
    /// matches, the extra --nodeps hint when nothing is selected, and no
    /// package counts after the preview (`if action == "prune": return rval`).
    ///
    /// `arguments` are action_uninstall's valid_atoms
    /// ([`Self::uninstall_arguments`]).
    pub(crate) fn depclean_pretend_streams(
        &self,
        request: &EmergeRequest,
        arguments: &[String],
    ) -> (String, String, i32) {
        let mut out = String::new();
        let mut err = String::new();
        let options = &request.options;
        // A real depclean refuses the host root and aborts, before removing
        // anything, on installed dependency metadata it cannot parse.
        if !options.pretend && request.action == EmergeAction::Depclean {
            if !self.mutation_allowed() {
                return (
                    out,
                    "!!! refusing to depclean ROOT=/ (set DIVERGE_ALLOW_ROOT to override)\n"
                        .to_string(),
                    1,
                );
            }
            if let Err(error) = self.depclean_list(request) {
                return (out, format!("!!! {error}\n"), 1);
            }
        }
        let quiet = options.quiet.is_yes();
        let prune = request.action == EmergeAction::Prune;
        let action = if prune { "prune" } else { "depclean" };
        let has_args = !arguments.is_empty() || !request.sets.is_empty();
        if !quiet && !has_args && !prune {
            out.push('\n');
            let prog = crate::cli::program_name();
            for line in DEPCLEAN_BANNER {
                out.push_str(" * ");
                out.push_str(&line.replace("{prog}", &prog));
                out.push('\n');
            }
        }

        // action_depclean: each atom of args_set (iterated as a set) that no
        // installed package matches is reported as
        // `x.replace("null/", "")`, and with no match at all nothing is
        // selected.
        let arg_atoms = self.removal_argument_atoms_in_set_order(arguments);
        if !arguments.is_empty() && request.sets.is_empty() {
            let mut matched = false;
            for atom in &arg_atoms {
                if !self.installed.match_atom(atom).is_empty() {
                    matched = true;
                } else {
                    let target = atom.to_string().replace("null/", "");
                    err.push_str(&format!("--- Couldn't find '{target}' to {action}.\n"));
                }
            }
            if !matched {
                if !quiet {
                    out.push_str(&format!(
                        ">>> No packages selected for removal by {action}\n"
                    ));
                }
                return (out, err, 1);
            }
        }

        // _calc_depclean: the set checks before any dependency work.
        let (system_atoms, profile_atoms) = self.profile.as_ref().map_or((0, 0), |profile| {
            (profile.system_set.len(), profile.profile_set.len())
        });
        let selected_atoms = self.world_atoms();
        let selected_sets = std::fs::read_to_string(self.world_sets_path()).unwrap_or_default();
        let selected_empty =
            selected_atoms.is_empty() && selected_sets.lines().all(|line| line.trim().is_empty());
        if system_atoms == 0 && profile_atoms == 0 {
            err.push_str("!!! You have no system list.\n");
        }
        if selected_empty {
            err.push_str("!!! You have no world file.\n");
        }
        // @world is @selected plus @system (and @profile).
        if selected_empty && system_atoms == 0 && profile_atoms == 0 {
            err.push_str("!!! Your @world set is empty.\n");
            err.push_str("!!! Aborting due to set configuration errors displayed above.\n");
            return (out, err, 1);
        }

        if !quiet {
            out.push_str("\nCalculating dependencies ...");
        }
        // _calc_depclean: `resolver = depgraph(...)` with the "remove" params
        // and a frozen config of its own, then `resolver._load_vdb()`.
        let cache = self.frozen_config(request);
        err.push_str(&self.available.depend_phase_log().take_output());
        let (params, _) = self.cached_resolve_params(request, &cache);
        let resolver = Resolver::new(&self.available, &self.installed, params);
        let graph = self.depclean_graph(request, &resolver, &arg_atoms);
        if !quiet {
            out.push_str(" done!\n");
        }

        // unresolved_deps(): missing runtime dependencies abort a global
        // depclean (allow_missing_deps is bool(args_set)).
        if !graph.unresolved.is_empty() && !has_args {
            let mut set = crate::pyset::PySet::new();
            for (atom, parent) in &graph.unresolved {
                let hash = crate::pyset::tuple_hash(&[
                    crate::pyset::str_hash(atom),
                    crate::pyset::str_hash(parent),
                ]);
                set.add(hash, (atom.clone(), parent.clone()));
            }
            let prog = crate::cli::program_name();
            let mut msg = vec![
                "Dependencies could not be completely resolved due to".to_string(),
                "the following required packages not being installed:".to_string(),
                String::new(),
            ];
            for (atom, parent) in set.iter() {
                msg.push(format!("  {atom} pulled in by:"));
                msg.push(format!("    {parent}"));
                msg.push(String::new());
            }
            msg.extend(python_textwrap(
                "Have you forgotten to do a complete update prior to depclean? The most comprehensive command for this purpose is as follows:",
                65,
            ));
            msg.push(String::new());
            msg.push(format!(
                "  {prog} --update --newuse --deep --with-bdeps=y @world"
            ));
            msg.push(String::new());
            msg.extend(python_textwrap(
                &format!(
                    "Note that the --with-bdeps=y option is not required in many situations. Refer to the {prog} manual page (run `man {prog}`) for more information about --with-bdeps."
                ),
                65,
            ));
            msg.push(String::new());
            msg.extend(python_textwrap(
                "Also, note that it may be necessary to manually uninstall packages that no longer exist in the repository, since it may not be possible to satisfy their dependencies.",
                65,
            ));
            if prune {
                msg.push(String::new());
                msg.extend(python_textwrap(
                    "If you would like to ignore dependencies then use --nodeps.",
                    65,
                ));
            }
            for line in msg {
                err.push_str(" * ");
                err.push_str(&line);
                err.push('\n');
            }
            return (out, err, 1);
        }

        // create_cleanlist(): installed packages (the FakeVartree's) sorted by
        // cpv string, the ones the graph did not pull in (with arguments,
        // only those an argument matches).
        let installed_count = self.installed.cpv_all().len();
        let installed = self.depclean_fake_vardb();
        let arg_matches: HashSet<String> = arg_atoms
            .iter()
            .flat_map(|atom| self.installed.match_atom(atom))
            .collect();
        //
        // For prune with arguments, create_cleanlist walks args_set (a set of
        // atoms, in its iteration order) and each atom's vardb.match_pkgs
        // (ascending); a package two atoms match is seen twice but
        // clean_set = set(cleanlist) keeps it once.
        let candidates: Vec<String> = if prune && has_args {
            let mut matches = Vec::new();
            for atom in &arg_atoms {
                let mut pkgs: Vec<String> = self
                    .installed
                    .match_atom(atom)
                    .into_iter()
                    .filter(|cpv| installed.contains(cpv))
                    .collect();
                pkgs.sort_by(|left, right| crate::version::cpv_cmp(left, right));
                matches.extend(pkgs);
            }
            matches
        } else {
            installed
                .iter()
                .filter(|cpv| !has_args || arg_matches.contains(*cpv))
                .cloned()
                .collect()
        };
        let mut cleanlist: Vec<String> = Vec::new();
        for cpv in &candidates {
            if !graph.required.contains(cpv) {
                if !cleanlist.contains(cpv) {
                    cleanlist.push(cpv.clone());
                }
            } else if options.verbose {
                out.push_str(&graph.show_parents(cpv));
            }
        }
        if !cleanlist.is_empty()
            && options.depclean_lib_check != crate::cli::YesNo::No
            && let Ok(providers) = self.depclean_required_lib_providers(&cleanlist)
            && !providers.is_empty()
        {
            cleanlist.retain(|cpv| !providers.contains(cpv));
        }
        if cleanlist.is_empty() {
            if !quiet {
                out.push_str(&format!(
                    ">>> No packages selected for removal by {action}\n"
                ));
                if !options.verbose {
                    out.push_str(">>> To see reverse dependencies, use --verbose\n");
                }
                if prune {
                    out.push_str(">>> To ignore dependencies, use --nodeps\n");
                }
            }
        } else {
            if !quiet {
                out.push_str(">>> Calculating removal order...\n");
            }
            let (order, ordered) = self.depclean_removal_order(&cleanlist, &resolver);
            let entries: Vec<Vec<String>> = order.iter().map(|cpv| vec![cpv.clone()]).collect();
            let (preview, problems) =
                self.unmerge_preview_with_header(&entries, ordered, quiet, options.pretend);
            out.push_str(&preview);
            err.push_str(&problems);
            cleanlist = order;
            // action_depclean without --pretend: unmerge(..., "unmerge",
            // cleanlist, ordered=ordered), the CLEAN_DELAY countdown first.
            if !options.pretend {
                let delay = self
                    .variables
                    .get("CLEAN_DELAY")
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                if delay > 0 {
                    use std::io::Write as _;
                    print!(
                        "{out}>>> Waiting {delay} seconds before starting...\n>>> (Control-C to abort)...\n>>> Unmerging in:"
                    );
                    out.clear();
                    for second in (1..=delay).rev() {
                        print!(" {second}");
                        let _ = std::io::stdout().flush();
                        crate::runtime::sleep(std::time::Duration::from_secs(1));
                    }
                    println!();
                }
                let total = cleanlist.len();
                for (index, cpv) in cleanlist.iter().enumerate() {
                    out.push_str(&format!(
                        ">>> Unmerging ({} of {total}) {cpv}...\n",
                        index + 1
                    ));
                    if let Err(error) =
                        self.unmerge_action_with_deselect(&[format!("={cpv}")], false)
                    {
                        err.push_str(&format!("!!! {error}\n"));
                        return (out, err, 1);
                    }
                }
            }
        }
        if prune || (cleanlist.is_empty() && quiet) {
            return (out, err, 0);
        }
        // action_depclean counts vardb.cpv_all() after the unmerge.
        let installed_count = if options.pretend {
            installed_count
        } else {
            installed_count.saturating_sub(cleanlist.len())
        };
        out.push_str(&format!("Packages installed:   {installed_count}\n"));
        out.push_str(&format!("Packages in world:    {}\n", selected_atoms.len()));
        out.push_str(&format!(
            "Packages in system:   {}\n",
            system_atoms + profile_atoms
        ));
        out.push_str(&format!("Required packages:    {}\n", graph.required.len()));
        if options.pretend {
            out.push_str(&format!("Number to remove:     {}\n", cleanlist.len()));
        } else {
            out.push_str(&format!("Number removed:       {}\n", cleanlist.len()));
            out.push_str(&self.post_emerge_report(request, !cleanlist.is_empty()));
        }
        (out, err, 0)
    }

    /// The remove-mode graph `_calc_depclean` completes
    /// (`resolver._complete_graph(required_sets=...)`): the installed packages
    /// the world, system and protected sets pull in through their
    /// dependencies (dynamic deps, the installed USE), and the runtime
    /// dependencies nothing installed satisfies (`_initially_unsatisfied_deps`
    /// with a priority above `UnmergeDepPriority.SOFT`, i.e. not DEPEND or
    /// BDEPEND).
    fn depclean_graph(
        &self,
        request: &EmergeRequest,
        resolver: &Resolver<'_>,
        arg_atoms: &[Atom],
    ) -> DepcleanGraph {
        // (atom, parent set name; None for the internal protected set).
        let mut roots: Vec<(String, Option<&str>)> = Vec::new();
        let has_args = !arg_atoms.is_empty() || !request.sets.is_empty();
        let deselect = request.options.deselect != crate::cli::YesNo::No;
        let prune = request.action == EmergeAction::Prune;
        let sorted = |mut atoms: Vec<String>| {
            atoms.sort();
            atoms.dedup();
            atoms
        };
        // With --deselect (the default) depclean with arguments, and prune
        // with or without them, start from an empty selected set.
        if !((has_args || prune) && deselect) {
            roots.extend(
                sorted(self.world_atoms())
                    .into_iter()
                    .map(|atom| (atom, Some("@selected"))),
            );
        }
        if let Some(profile) = &self.profile {
            roots.extend(
                sorted(profile.system_set.clone())
                    .into_iter()
                    .map(|atom| (atom, Some("@system"))),
            );
            roots.extend(
                sorted(profile.profile_set.clone())
                    .into_iter()
                    .map(|atom| (atom, Some("@profile"))),
            );
        }
        let fake = self.depclean_fake_vardb();
        // prune keeps the highest installed version of each cat/pn
        // (`vardb.match_pkgs(Atom(pkg.cp))[-1]`), whatever its slot.
        let mut highest: HashMap<String, String> = HashMap::new();
        if prune {
            for cpv in &fake {
                let cp = crate::version::split_cpv(cpv).0;
                let entry = highest.entry(cp).or_insert_with(|| cpv.clone());
                if crate::version::cpv_cmp(cpv, entry).is_gt() {
                    *entry = cpv.clone();
                }
            }
        }
        if has_args || prune {
            // Everything installed that no argument matches is protected, and
            // for prune also the highest version of each cat/pn.
            for cpv in &fake {
                let unmatched = has_args
                    && !arg_atoms
                        .iter()
                        .any(|atom| self.installed.match_atom(atom).contains(cpv));
                let kept = prune && highest.get(&crate::version::split_cpv(cpv).0) == Some(cpv);
                if unmatched || kept {
                    roots.push((format!("={cpv}"), None));
                }
            }
        }
        for cpv in &fake {
            if self.package_matches_option_atoms(cpv, &request.options.exclude) {
                roots.push((format!("={cpv}"), Some("@__excluded__")));
            }
        }
        let best_match = |atom: &Atom| -> Option<String> {
            self.installed
                .match_atom(atom)
                .into_iter()
                .filter(|cpv| fake.contains(cpv))
                .max_by(|left, right| crate::version::cpv_cmp(left, right))
        };
        let with_bdeps = request.options.with_bdeps != crate::cli::YesNo::No;
        let mut graph = DepcleanGraph::default();
        // _complete_graph pushes every set argument's atoms (sorted) onto
        // _dep_stack and _create_graph pops it last in, first out. A selected
        // package joins the graph at once and is pushed to be expanded later,
        // so its dependencies are added depth first.
        enum Pending<'a> {
            Root(&'a str, Option<&'a str>),
            Package(String),
        }
        let mut stack: Vec<Pending<'_>> = roots
            .iter()
            .map(|(atom, set)| Pending::Root(atom.as_str(), *set))
            .collect();
        while let Some(pending) = stack.pop() {
            let cpv = match pending {
                Pending::Root(root, set) => {
                    let Ok(atom) = Atom::parse_with_options(root, SESSION_DEPENDENCY_ATOM_OPTIONS)
                    else {
                        continue;
                    };
                    let selected = self
                        .best_retainable_installed(&atom)
                        .filter(|cpv| fake.contains(cpv))
                        .or_else(|| best_match(&atom));
                    if let Some(cpv) = selected {
                        if let Some(set) = set {
                            graph.add_parent_atom(&cpv, set, root);
                        }
                        if graph.required.insert(cpv.clone()) {
                            stack.push(Pending::Package(cpv));
                        }
                    }
                    continue;
                }
                Pending::Package(cpv) => cpv,
            };
            let Some(metadata) = resolver.installed_dependency_metadata(&cpv) else {
                continue;
            };
            let use_list: Vec<&str> = metadata.use_enabled.iter().map(String::as_str).collect();
            let reduce_options = UseReduceOptions {
                uselist: &use_list,
                ..UseReduceOptions::default()
            };
            for key in DEPCLEAN_DEP_KEYS {
                let buildtime = matches!(key, "DEPEND" | "BDEPEND");
                if buildtime && !with_bdeps {
                    continue;
                }
                let Some(value) = metadata.raw(key) else {
                    continue;
                };
                let Ok(nodes) = use_reduce(value, &reduce_options) else {
                    continue;
                };
                // dep_zapdeps, for each || ( ) group as it is reached: a
                // choice whose packages are all in the graph (the parent
                // itself included), then one whose packages are all
                // installed, else the first.
                let mut tokens = Vec::new();
                select_depclean_choice_atoms(&nodes, &mut tokens, &|token, in_graph| {
                    match Atom::parse_with_options(token, SESSION_DEPENDENCY_ATOM_OPTIONS) {
                        Ok(atom) if atom.blocker.is_none() => best_match(&atom)
                            .is_some_and(|child| !in_graph || graph.required.contains(&child)),
                        _ => true,
                    }
                });
                for token in tokens {
                    let Ok(atom) =
                        Atom::parse_with_options(&token, SESSION_DEPENDENCY_ATOM_OPTIONS)
                    else {
                        continue;
                    };
                    if atom.blocker.is_some() {
                        continue;
                    }
                    match best_match(&atom) {
                        // A package satisfying its own dependency records no
                        // parent.
                        Some(child) if child == cpv => {}
                        Some(child) => {
                            graph.add_parent_atom(&child, &cpv, &token);
                            if graph.required.insert(child.clone()) {
                                stack.push(Pending::Package(child));
                            }
                        }
                        None if !buildtime => graph.unresolved.push((token, cpv.clone())),
                        None => {}
                    }
                }
            }
        }
        graph
    }

    /// The installed packages depclean's FakeVartree holds: one per slot,
    /// a later cpv replacing an earlier one in the same slot
    /// (`PackageVirtualDbapi.cpv_inject`).
    pub(crate) fn depclean_fake_vardb(&self) -> Vec<String> {
        let mut installed = self.installed.cpv_all();
        installed.sort();
        let mut by_slot: BTreeMap<(String, String), String> = BTreeMap::new();
        for cpv in &installed {
            let slot = self
                .installed
                .metadata(cpv)
                .and_then(|metadata| metadata.slot.as_deref())
                .unwrap_or("0");
            let slot = slot.split('/').next().unwrap_or(slot).to_string();
            by_slot.insert((crate::version::split_cpv(cpv).0, slot), cpv.clone());
        }
        let kept: HashSet<String> = by_slot.into_values().collect();
        installed.retain(|cpv| kept.contains(cpv));
        installed
    }

    /// `_calc_depclean`'s removal order: a digraph of the dependencies
    /// between the packages being removed. With no edge, `unmerge` groups
    /// them by cat/pn (`ordered = False`); otherwise nodes are sorted by
    /// their parent count and popped as root nodes over the ignore levels
    /// `[None] + range(UnmergeDepPriority.MIN, MAX + 1)`, one node at a
    /// time once a level was ignored.
    ///
    /// The order the graph starts from (Portage iterates `clean_set`) and
    /// how ties between root nodes are broken are not ported here: they
    /// belong to the removal-order thread (T58). This walks the clean list
    /// in the order `create_cleanlist` built it.
    pub(crate) fn depclean_removal_order(
        &self,
        cleanlist: &[String],
        resolver: &Resolver<'_>,
    ) -> (Vec<String>, bool) {
        let clean: HashSet<&str> = cleanlist.iter().map(String::as_str).collect();
        let mut order: Vec<String> = Vec::new();
        // child -> parent -> highest priority of the edges between them.
        let mut parents: HashMap<String, BTreeMap<String, Vec<i32>>> = HashMap::new();
        for node in cleanlist {
            if !order.contains(node) {
                order.push(node.clone());
            }
            let Some(metadata) = resolver.installed_dependency_metadata(node) else {
                continue;
            };
            let use_list: Vec<&str> = metadata.use_enabled.iter().map(String::as_str).collect();
            let reduce_options = UseReduceOptions {
                uselist: &use_list,
                ..UseReduceOptions::default()
            };
            for key in ["BDEPEND", "DEPEND", "IDEPEND", "PDEPEND", "RDEPEND"] {
                let Some(value) = metadata.raw(key) else {
                    continue;
                };
                let Ok(nodes) = use_reduce(value, &reduce_options) else {
                    continue;
                };
                let mut tokens = Vec::new();
                select_depclean_choice_atoms(&nodes, &mut tokens, &|token, _| {
                    dependency_token_satisfied(token, &self.installed)
                });
                for token in tokens {
                    let Ok(atom) =
                        Atom::parse_with_options(&token, SESSION_DEPENDENCY_ATOM_OPTIONS)
                    else {
                        continue;
                    };
                    if atom.blocker.is_some() {
                        continue;
                    }
                    let built = atom.slot_operator() == Some("=") && atom.sub_slot().is_some();
                    // UnmergeDepPriority.__int__.
                    let priority = match key {
                        "IDEPEND" => 0,
                        "RDEPEND" if built => 0,
                        "RDEPEND" => -1,
                        "PDEPEND" => -2,
                        _ => -3,
                    };
                    for child in self.installed.match_atom(&atom) {
                        // A package's dependency on itself adds no edge.
                        if !clean.contains(child.as_str()) || child == *node {
                            continue;
                        }
                        if !order.contains(&child) {
                            order.push(child.clone());
                        }
                        parents
                            .entry(child)
                            .or_default()
                            .entry(node.clone())
                            .or_default()
                            .push(priority);
                    }
                }
            }
        }
        if parents.values().all(BTreeMap::is_empty) {
            return (order, false);
        }
        let refcount = |node: &String| parents.get(node).map_or(0, BTreeMap::len);
        order.sort_by_key(|node| refcount(node));
        let mut remaining = order;
        let mut result = Vec::new();
        while !remaining.is_empty() {
            let mut picked = Vec::new();
            let mut ignored = false;
            for level in [None, Some(-3), Some(-2), Some(-1), Some(0)] {
                picked = remaining
                    .iter()
                    .filter(|node| {
                        !parents.get(*node).is_some_and(|edges| {
                            edges.iter().any(|(parent, priorities)| {
                                remaining.contains(parent)
                                    && priorities.iter().any(|priority| {
                                        level.is_none_or(|ignore| *priority > ignore)
                                    })
                            })
                        })
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                if !picked.is_empty() {
                    ignored = level.is_some();
                    break;
                }
            }
            // calc_depclean raises AssertionError("no root nodes") when every
            // level leaves none, which cannot happen: at the last level (MAX,
            // 0) every UnmergeDepPriority, all of them <= 0, is ignored.
            if picked.is_empty() {
                unreachable!("no root nodes at UnmergeDepPriority.MAX");
            }
            if ignored {
                picked.truncate(1);
            }
            remaining.retain(|node| !picked.contains(node));
            result.extend(picked);
        }
        (result, true)
    }

    pub(crate) fn depclean_required_lib_providers(
        &self,
        cleanlist: &[String],
    ) -> Result<BTreeSet<String>, SessionError> {
        if cleanlist.is_empty() {
            return Ok(BTreeSet::new());
        }
        let preserve_libs = self.preserve_libs_enabled();
        let removed: BTreeSet<String> = cleanlist.iter().cloned().collect();
        let index = self.installed_dynlib_index(&self.installed, None, &[], &[])?;
        let mut keep = BTreeSet::new();
        for library in index.library_objects() {
            let Some(owner) = index
                .owner_of(library)
                .map_err(|error| SessionError::Vardb(error.to_string()))?
            else {
                continue;
            };
            if !removed.contains(owner)
                || (preserve_libs
                    && !self
                        .installed
                        .metadata(owner)
                        .and_then(|metadata| metadata.raw("RESTRICT"))
                        .is_some_and(|restrict| {
                            restrict
                                .split_whitespace()
                                .any(|token| token == "preserve-libs")
                        }))
            {
                continue;
            }
            if !index
                .consumers_requiring(library, &removed)
                .map_err(|error| SessionError::Vardb(error.to_string()))?
                .is_empty()
            {
                keep.insert(owner.to_string());
            }
        }
        Ok(keep)
    }
}

/// What `_calc_depclean`'s graph leaves behind: the installed packages it
/// pulled in and the runtime dependencies nothing installed satisfies, as
/// (atom, parent cpv) in the order they were met.
#[derive(Debug, Default)]
struct DepcleanGraph {
    required: BTreeSet<String>,
    unresolved: Vec<(String, String)>,
    /// `_parent_atoms`: for each package, the (parent, atom) pairs that
    /// pulled it in, a parent being a cpv or a set argument ("@selected").
    /// The internal protected set is never recorded.
    parent_atoms: HashMap<String, Vec<(String, String)>>,
}

impl DepcleanGraph {
    fn add_parent_atom(&mut self, child: &str, parent: &str, atom: &str) {
        let entry = self.parent_atoms.entry(child.to_string()).or_default();
        let pair = (parent.to_string(), atom.to_string());
        if !entry.contains(&pair) {
            entry.push(pair);
        }
    }

    /// `_calc_depclean`'s `show_parents` (--verbose): "<parent> requires
    /// <atoms>" per parent, sorted.
    fn show_parents(&self, child: &str) -> String {
        let Some(parent_atoms) = self
            .parent_atoms
            .get(child)
            .filter(|atoms| !atoms.is_empty())
        else {
            return String::new();
        };
        let mut by_parent: Vec<(&str, Vec<&str>)> = Vec::new();
        for (parent, atom) in parent_atoms {
            match by_parent.iter_mut().find(|(name, _)| name == parent) {
                Some((_, atoms)) => atoms.push(atom),
                None => by_parent.push((parent, vec![atom])),
            }
        }
        let mut lines: Vec<String> = by_parent
            .into_iter()
            .map(|(parent, atoms)| format!("{parent} requires {}", atoms.join(", ")))
            .collect();
        lines.sort();
        let mut out = format!("  {child} pulled in by:\n");
        for line in lines {
            out.push_str(&format!("    {line}\n"));
        }
        out.push('\n');
        out
    }
}
