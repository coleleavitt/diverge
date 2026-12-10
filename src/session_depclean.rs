//! `action_depclean` under --pretend and `_calc_depclean`
//! (`_emerge/actions.py`): the remove-mode graph, the clean list and its
//! report.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::atom::Atom;
use crate::cli::{EmergeAction, EmergeRequest};
use crate::dep::{Dep, UseReduceOptions, use_reduce};
use crate::depgraph::{ChoiceBin, ChoiceFacts, Resolver, promote_preferred_choices};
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
        let db = self.remove_mode_db(request, &resolver);
        let graph = self.depclean_graph(request, &db, &arg_atoms);
        if !quiet {
            out.push_str(" done!\n");
        }

        // unresolved_deps(): missing runtime dependencies abort a global
        // depclean (allow_missing_deps is bool(args_set)).
        if !graph.unresolved.is_empty() && !has_args {
            // `unresolvable.add((dep.atom, dep.parent.cpv))` over
            // _initially_unsatisfied_deps; Atom.__hash__ is the hash of its
            // evaluated string.
            let mut set = crate::pyset::PySet::new();
            for unresolved in &graph.unresolved {
                let atom = &unresolved.dep.atom;
                let text = atom.to_string();
                let hash = crate::pyset::tuple_hash(&[
                    crate::pyset::str_hash(&text),
                    crate::pyset::str_hash(&unresolved.parent),
                ]);
                // actions.py:1435-1438: the unevaluated atom is shown too
                // when it differs and the vardb matches the evaluated one.
                let shown = if text != unresolved.dep.unevaluated
                    && !db.match_pkgs(&unresolved.dep).is_empty()
                {
                    format!("{} ({text})", unresolved.dep.unevaluated)
                } else {
                    text.clone()
                };
                set.add(hash, (shown, unresolved.parent.clone()));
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
        let mut elog = Vec::new();
        for cpv in &candidates {
            if !graph.required.contains(cpv) {
                if !cleanlist.contains(cpv) {
                    cleanlist.push(cpv.clone());
                }
            } else {
                if options.verbose {
                    out.push_str(&graph.show_parents(cpv));
                }
                // create_cleanlist (actions.py:1606-1612): with arguments a
                // depclean also runs show_cycle_suggestion for each argument
                // package the graph keeps.
                if has_args && !prune {
                    out.push_str(&graph.cycle_suggestion(cpv));
                }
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
            let (order, ordered) = self.depclean_removal_order(&cleanlist, &db, &graph.required);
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
                        self.unmerge_action_with_deselect(&[format!("={cpv}")], false, &mut elog)
                    {
                        err.push_str(&format!("!!! {error}\n"));
                        return (out, err, 1);
                    }
                }
            }
        }
        // post_emerge flushes mod_echo (_flush_elog_mod_echo) after the
        // action's own report.
        let elog = crate::session::render_elog_summary(&elog);
        if prune || (cleanlist.is_empty() && quiet) {
            out.push_str(&elog);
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
            out.push_str(&elog);
            out.push_str(&self.post_emerge_report(request, !cleanlist.is_empty()));
        }
        (out, err, 0)
    }

    /// The remove-mode graph `_calc_depclean` completes
    /// (`resolver._complete_graph(required_sets={eroot: required_sets})`,
    /// actions.py:1364), walked in Portage's order:
    ///
    /// - The set arguments (depgraph.py:8737-8789): `required_sets` replaces
    ///   the depgraph's sets and every set but world is nested under the
    ///   world set (`world_atoms.extend(SETPREFIX + s for s in
    ///   required_sets[root] if s != "world")`), so `_expand_set_args` yields
    ///   @world, then pops its sorted nested sets last in, first out: @system,
    ///   @selected, @profile, @__excluded__ and the protected set. Each set's
    ///   atoms go through `_add_dep` in `sorted(arg.pset.getAtoms(), key=str)`
    ///   order, which only adds the selected packages to `_dep_stack`.
    /// - `_create_graph` (depgraph.py:3269-3284) then pops `_dep_stack` last
    ///   in, first out, expanding each package with `_add_pkg_deps`, and pops
    ///   one `_dep_disjunctive_stack` entry whenever `_dep_stack` is empty.
    ///
    /// Installed packages are read through the FakeVartree (one package per
    /// slot) with dynamic deps and the installed USE.
    fn depclean_graph(
        &self,
        request: &EmergeRequest,
        db: &RemoveModeDb<'_, '_>,
        arg_atoms: &[Atom],
    ) -> DepcleanGraph {
        let fake = self.depclean_fake_vardb();
        let options = &request.options;
        // create_depgraph_params(myopts, "remove") sets bdeps to "auto"
        // unless --with-bdeps is given, and _add_pkg_deps discards DEPEND
        // and BDEPEND only when `removal_action and
        // self._dynamic_config.myparams.get("bdeps", "y") == "n"`
        // (depgraph.py:4223-4228).
        let with_bdeps = options.with_bdeps != crate::cli::YesNo::No;
        let mut walk = RemoveModeWalk {
            db,
            with_bdeps,
            graph: DepcleanGraph::default(),
            dep_stack: Vec::new(),
            disjunctive_stack: Vec::new(),
            unsatisfied: Vec::new(),
        };
        for (set, atoms) in self.depclean_set_arguments(request, arg_atoms, &fake) {
            for text in atoms {
                let Ok(atom) = Atom::parse_with_options(&text, SESSION_DEPENDENCY_ATOM_OPTIONS)
                else {
                    continue;
                };
                walk.add_set_atom(set, &DepAtom::new(atom, &BTreeSet::new()));
            }
        }
        walk.create_graph();
        // _complete_graph (depgraph.py:8803-8809): `while
        // self._dynamic_config._unsatisfied_deps: dep = ....pop()`, and a dep
        // the FakeVartree does not match goes to _initially_unsatisfied_deps.
        // `_select_pkg_from_installed` found nothing in that same vardb for
        // these atoms, so none matches and the installed-instance branch
        // after it (:8810-8837) is not reached.
        let mut graph = walk.graph;
        graph.unresolved = walk.unsatisfied.into_iter().rev().collect();
        graph
    }

    /// `_calc_depclean`'s `required_sets` (actions.py:1186-1362) in the
    /// order `_complete_graph` traverses them, each with its atoms sorted as
    /// `sorted(arg.pset.getAtoms(), key=str)` (depgraph.py:8779) and
    /// deduplicated (a package set holds each atom once).
    fn depclean_set_arguments(
        &self,
        request: &EmergeRequest,
        arg_atoms: &[Atom],
        fake: &[String],
    ) -> Vec<(DepcleanSet, Vec<String>)> {
        let has_args = !arg_atoms.is_empty() || !request.sets.is_empty();
        let deselect = request.options.deselect != crate::cli::YesNo::No;
        let prune = request.action == EmergeAction::Prune;
        let sorted = |mut atoms: Vec<String>| {
            atoms.sort();
            atoms.dedup();
            atoms
        };
        // actions.py:1274-1304: depclean with arguments and prune start
        // from an empty selected set under --deselect (the default).
        let selected = if (has_args || prune) && deselect {
            Vec::new()
        } else {
            self.world_atoms()
        };
        let (system, profile) = self
            .profile
            .as_ref()
            .map_or_else(Default::default, |profile| {
                (profile.system_set.clone(), profile.profile_set.clone())
            });
        let mut protected: Vec<String> = Vec::new();
        if prune {
            // actions.py:1306-1349: every installed cat/pn, the highest
            // installed version of each (`vardb.match_pkgs(Atom(pkg.cp))[-1]`,
            // any slot) and every other version no argument matches. Without
            // arguments args_set holds each cat/pn with more than one
            // installed version (`len(vardb.cp_list(cp)) > 1`, :1310-1314).
            let cp_of = |cpv: &String| crate::version::split_cpv(cpv).0;
            protected.extend(fake.iter().map(cp_of));
            for cpv in fake {
                let cp = cp_of(cpv);
                let versions: Vec<&String> =
                    fake.iter().filter(|other| cp_of(other) == cp).collect();
                let highest = versions
                    .iter()
                    .copied()
                    .max_by(|left, right| crate::version::cpv_cmp(left, right));
                let unmatched = if arg_atoms.is_empty() {
                    versions.len() < 2
                } else {
                    !arg_atoms
                        .iter()
                        .any(|atom| self.installed.cpv_matches_atom(cpv, atom))
                };
                if highest == Some(cpv) || unmatched {
                    protected.push(format!("={cpv}"));
                }
            }
        } else if has_args {
            // actions.py:1283-1296: everything installed that no argument
            // matches.
            for cpv in fake {
                if !arg_atoms
                    .iter()
                    .any(|atom| self.installed.cpv_matches_atom(cpv, atom))
                {
                    protected.push(format!("={cpv}"));
                }
            }
        }
        // actions.py:1351-1362: `required_sets["__excluded__"]` only when
        // --exclude names packages.
        let excluded: Vec<String> = fake
            .iter()
            .filter(|cpv| self.package_matches_option_atoms(cpv, &request.options.exclude))
            .map(|cpv| format!("={cpv}"))
            .collect();
        let mut sets = vec![
            (DepcleanSet::System, sorted(system)),
            (DepcleanSet::Selected, sorted(selected)),
            (DepcleanSet::Profile, sorted(profile)),
        ];
        if !request.options.exclude.is_empty() {
            sets.push((DepcleanSet::Excluded, sorted(excluded)));
        }
        sets.push((DepcleanSet::Protected, sorted(protected)));
        sets
    }

    /// The installed-package views `_calc_depclean`'s remove-mode depgraph
    /// reads (see [`RemoveModeDb`]).
    fn remove_mode_db<'s, 'r>(
        &'s self,
        request: &EmergeRequest,
        resolver: &'r Resolver<'s>,
    ) -> RemoveModeDb<'s, 'r> {
        let options = &request.options;
        RemoveModeDb {
            session: self,
            resolver,
            fake: self.depclean_fake_vardb().into_iter().collect(),
            // _dep_check_composite_db._visible: `if not use_ebuild_visibility
            // and usepkgonly: return False` (depgraph.py:12062-12070).
            usepkgonly_without_ebuild_visibility: options.usepkgonly
                && options.use_ebuild_visibility == crate::cli::YesNo::No,
        }
    }

    /// The installed packages depclean's FakeVartree holds: one per slot,
    /// the highest COUNTER (`FakeVartree._sync`, see `fake_vartree_view`),
    /// in cpv order.
    pub(crate) fn depclean_fake_vardb(&self) -> Vec<String> {
        let kept: HashSet<String> = fake_vartree_view(self.installed.candidates())
            .into_iter()
            .map(|candidate| candidate.identity.cpv.clone())
            .collect();
        let mut installed = self.installed.cpv_all();
        installed.sort();
        installed.retain(|cpv| kept.contains(cpv));
        installed
    }

    /// `_calc_depclean`'s removal order (actions.py:1879-2018): a digraph of
    /// the dependencies between the packages being removed, each package's
    /// dependency strings selected by `resolver._select_atoms` (the
    /// remove-mode chooser over the final graph) and every `vardb.match_pkgs`
    /// match in the clean set an edge, a package's own dependency on itself
    /// dropped (bug 916135). With no edge, `unmerge` groups the packages by
    /// cat/pn (`ordered = False`); otherwise the nodes are sorted by their
    /// parent count and popped as root nodes over the ignore levels
    /// `[None] + list(range(UnmergeDepPriority.MIN, UnmergeDepPriority.MAX +
    /// 1))`, `nodes.sort(reverse=True)` (Package.__lt__: cp, then version)
    /// "for deterministic results", and only the first once a level was
    /// ignored.
    pub(crate) fn depclean_removal_order(
        &self,
        cleanlist: &[String],
        db: &RemoveModeDb<'_, '_>,
        required: &BTreeSet<String>,
    ) -> (Vec<String>, bool) {
        let clean: HashSet<&str> = cleanlist.iter().map(String::as_str).collect();
        let in_graph = |cpv: &str| required.contains(cpv);
        let mut order: Vec<String> = Vec::new();
        // child -> parent -> the priorities of the edges between them.
        let mut parents: HashMap<String, BTreeMap<String, Vec<i32>>> = HashMap::new();
        for node in cleanlist {
            if !order.contains(node) {
                order.push(node.clone());
            }
            let Some(metadata) = db.resolver.installed_dependency_metadata(node) else {
                continue;
            };
            let use_enabled: BTreeSet<String> = metadata.use_enabled.iter().cloned().collect();
            let use_list: Vec<&str> = metadata.use_enabled.iter().map(String::as_str).collect();
            let reduce_options = UseReduceOptions {
                uselist: &use_list,
                ..UseReduceOptions::default()
            };
            // `for dep_type in Package._dep_keys` (BDEPEND, DEPEND, IDEPEND,
            // PDEPEND, RDEPEND).
            for key in ["BDEPEND", "DEPEND", "IDEPEND", "PDEPEND", "RDEPEND"] {
                let Some(value) = metadata.raw(key) else {
                    continue;
                };
                let Ok(reduced) = use_reduce(value, &reduce_options) else {
                    continue;
                };
                let nodes = DepNode::from_reduced(&reduced, &use_enabled);
                for dep in db.dep_check(&nodes, &in_graph) {
                    let atom = &dep.atom;
                    if atom.blocker.is_some() {
                        continue;
                    }
                    let built = atom.slot_operator() == Some("=") && atom.sub_slot().is_some();
                    // UnmergeDepPriority.__int__ (_emerge/UnmergeDepPriority.py):
                    // installtime 0, runtime_slot_op -1, runtime -2,
                    // runtime_post -3, buildtime -4.
                    let priority = match key {
                        "IDEPEND" => 0,
                        "RDEPEND" if built => -1,
                        "RDEPEND" => -2,
                        "PDEPEND" => -3,
                        _ => -4,
                    };
                    for child in db.match_pkgs(&dep) {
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
            for level in [None, Some(-4), Some(-3), Some(-2), Some(-1), Some(0)] {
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
            picked.sort_by(|left, right| package_order(right, left));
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
    unresolved: Vec<UnresolvedDep>,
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

    /// `_calc_depclean`'s `show_cycle_suggestion` (actions.py:1534-1578): a
    /// package in a dependency cycle (`graph.strongly_connected_components()`)
    /// whose members nothing outside the cycle requires, except the
    /// protected set, gets the hint to depclean every member at once.
    fn cycle_suggestion(&self, cpv: &str) -> String {
        let members = self.cycle_members(cpv);
        if members.len() < 2 {
            return String::new();
        }
        let needed_outside = members.iter().any(|member| {
            self.parent_atoms
                .get(member)
                .is_some_and(|parents| parents.iter().any(|(parent, _)| !members.contains(parent)))
        });
        if needed_outside {
            return String::new();
        }
        let prog = crate::cli::program_name();
        let arguments: Vec<String> = members.iter().map(|member| format!("={member}")).collect();
        format!(
            "  {cpv} is only required by packages that it requires\n  itself. Pass all of them at once in order to remove them:\n    {prog} --depclean {}\n\n",
            arguments.join(" ")
        )
    }

    /// The packages in a dependency cycle with `cpv`, `cpv` included: its
    /// strongly connected component over the parent edges between packages
    /// (the packages that reach `cpv` and that `cpv` reaches).
    fn cycle_members(&self, cpv: &str) -> BTreeSet<String> {
        let reach = |start: &str, forward: bool| -> BTreeSet<String> {
            let mut seen = BTreeSet::from([start.to_string()]);
            let mut stack = vec![start.to_string()];
            while let Some(node) = stack.pop() {
                let next: Vec<String> = if forward {
                    // node's parents.
                    self.parent_atoms
                        .get(&node)
                        .map(|parents| parents.iter().map(|(parent, _)| parent.clone()).collect())
                        .unwrap_or_default()
                } else {
                    // node's children.
                    self.parent_atoms
                        .iter()
                        .filter(|(_, parents)| parents.iter().any(|(parent, _)| *parent == node))
                        .map(|(child, _)| child.clone())
                        .collect()
                };
                for other in next {
                    if self.required.contains(&other) && seen.insert(other.clone()) {
                        stack.push(other);
                    }
                }
            }
            seen
        };
        let up = reach(cpv, true);
        reach(cpv, false).intersection(&up).cloned().collect()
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

/// A set argument of `_calc_depclean`'s `required_sets`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DepcleanSet {
    System,
    Selected,
    Profile,
    Excluded,
    /// `____depclean_protected_set____`, which `show_parents` never
    /// displays (actions.py:1498-1506).
    Protected,
}

impl DepcleanSet {
    /// `str(SetArg)`, as `show_parents` prints a set parent; `None` for the
    /// protected set, which it filters out.
    fn shown_name(self) -> Option<&'static str> {
        match self {
            Self::System => Some("@system"),
            Self::Selected => Some("@selected"),
            Self::Profile => Some("@profile"),
            Self::Excluded => Some("@__excluded__"),
            Self::Protected => None,
        }
    }
}

/// The parent of a dependency in the remove-mode graph.
enum RemoveParent<'a> {
    Set(DepcleanSet),
    Package(&'a str),
}

/// One atom of a reduced dependency string: the atom with its USE
/// conditionals evaluated against the parent's USE, and the atom as the
/// string wrote it (Portage's `Atom.unevaluated_atom`).
#[derive(Debug, Clone)]
pub(crate) struct DepAtom {
    pub(crate) atom: Atom,
    pub(crate) unevaluated: String,
    /// `atom.unevaluated_atom.use.required`, which `match_from_list`
    /// requires to be valid IUSE of a matching package
    /// (portage/dep/__init__.py:3204-3218).
    required_iuse: BTreeSet<String>,
}

impl DepAtom {
    fn new(unevaluated: Atom, use_enabled: &BTreeSet<String>) -> Self {
        Self {
            atom: crate::depgraph::evaluate_use_conditionals(&unevaluated, use_enabled)
                .unwrap_or_else(|| unevaluated.clone()),
            required_iuse: crate::depgraph::atom_required_iuse(&unevaluated),
            unevaluated: unevaluated.to_string(),
        }
    }

    /// `Atom.without_use`: a new atom, its own unevaluated form.
    fn without_use(&self) -> Self {
        let atom = self.atom.without_use();
        Self {
            unevaluated: atom.to_string(),
            atom,
            required_iuse: BTreeSet::new(),
        }
    }
}

/// A reduced dependency string (`use_reduce(..., opconvert=True,
/// token_class=Atom)`): atoms, `|| ( )` groups with their choices, and
/// all-of groups.
#[derive(Debug, Clone)]
enum DepNode {
    Atom(Box<DepAtom>),
    AnyOf(Vec<Vec<DepNode>>),
    All(Vec<DepNode>),
}

impl DepNode {
    /// The reduced string `nodes` as [`DepNode`]s, each atom evaluated
    /// against `use_enabled` (`Atom.evaluate_conditionals`, which
    /// use_reduce applies to every atom it keeps).
    fn from_reduced(nodes: &[Dep], use_enabled: &BTreeSet<String>) -> Vec<DepNode> {
        let mut out = Vec::new();
        let mut index = 0;
        while index < nodes.len() {
            match (&nodes[index], nodes.get(index + 1)) {
                (Dep::Token(token), Some(Dep::Group(choices))) if token == "||" => {
                    let choices = choices
                        .iter()
                        .map(|choice| match choice {
                            Dep::Group(inner) => Self::from_reduced(inner, use_enabled),
                            single => Self::from_reduced(std::slice::from_ref(single), use_enabled),
                        })
                        .collect();
                    out.push(DepNode::AnyOf(choices));
                    index += 2;
                }
                (Dep::Token(token), _) => {
                    if let Ok(atom) =
                        Atom::parse_with_options(token, SESSION_DEPENDENCY_ATOM_OPTIONS)
                    {
                        out.push(DepNode::Atom(Box::new(DepAtom::new(atom, use_enabled))));
                    }
                    index += 1;
                }
                (Dep::Group(inner), _) => {
                    out.push(DepNode::All(Self::from_reduced(inner, use_enabled)));
                    index += 1;
                }
            }
        }
        out
    }
}

/// The installed-package views of `_calc_depclean`'s remove-mode depgraph:
/// the FakeVartree (one package per slot) and the package selection that
/// mode installs (`self._select_package = self._select_pkg_from_installed`,
/// depgraph.py:8706-8707).
pub(crate) struct RemoveModeDb<'s, 'r> {
    session: &'s Session,
    resolver: &'r Resolver<'s>,
    fake: BTreeSet<String>,
    usepkgonly_without_ebuild_visibility: bool,
}

impl RemoveModeDb<'_, '_> {
    /// `vardb.match_pkgs(atom)` over the FakeVartree, ascending.
    fn match_pkgs(&self, dep: &DepAtom) -> Vec<String> {
        self.session
            .installed
            .match_atom(&dep.atom)
            .into_iter()
            .filter(|cpv| self.fake.contains(cpv) && self.has_required_iuse(cpv, dep))
            .collect()
    }

    /// `match_from_list(atom, [pkg])` for one installed package.
    fn matches(&self, cpv: &str, dep: &DepAtom) -> bool {
        self.session.installed.cpv_matches_atom(cpv, &dep.atom) && self.has_required_iuse(cpv, dep)
    }

    /// match_from_list's `if mydep.unevaluated_atom.use and not
    /// x.iuse.is_valid_flag(mydep.unevaluated_atom.use.required): continue`
    /// (portage/dep/__init__.py:3204-3218): a flag the unevaluated atom
    /// names must be valid IUSE even when its conditional evaluated away.
    fn has_required_iuse(&self, cpv: &str, dep: &DepAtom) -> bool {
        self.metadata(cpv).is_some_and(|metadata| {
            crate::depgraph::metadata_has_required_iuse(metadata, &dep.required_iuse, true)
        })
    }

    fn metadata(&self, cpv: &str) -> Option<&crate::dbapi::PackageMetadata> {
        self.session.installed.metadata(cpv)
    }

    /// `depgraph._select_pkg_from_installed` (depgraph.py:8561-8603): the
    /// highest match, after narrowing several matches to the visible ones
    /// (when more than one is visible, to those without masks, then to
    /// those whose ebuild is visible, `_equiv_ebuild_visible`).
    fn select(&self, dep: &DepAtom) -> Option<String> {
        let mut matches = self.match_pkgs(dep);
        if matches.len() > 1 {
            let visible: Vec<String> = matches
                .iter()
                .filter(|cpv| {
                    self.metadata(cpv)
                        .is_some_and(|metadata| self.resolver.installed_visible(cpv, metadata))
                })
                .cloned()
                .collect();
            if visible.len() == 1 {
                matches = visible;
            } else if !visible.is_empty() {
                let unmasked: Vec<String> = matches
                    .iter()
                    .filter(|cpv| {
                        self.metadata(cpv).is_some_and(|metadata| {
                            !self.resolver.installed_has_masks(cpv, metadata)
                        })
                    })
                    .cloned()
                    .collect();
                if !unmasked.is_empty() {
                    matches = unmasked;
                    if matches.len() > 1 {
                        let ebuild_visible: Vec<String> = matches
                            .iter()
                            .filter(|cpv| self.resolver.equiv_ebuild_visible(cpv))
                            .cloned()
                            .collect();
                        if !ebuild_visible.is_empty() {
                            matches = ebuild_visible;
                        }
                    }
                }
            }
        }
        matches.pop()
    }

    /// `_dep_check_composite_db.match_pkgs(atom)` (depgraph.py:11964-12049),
    /// the availability dep_zapdeps asks for in remove mode, where the
    /// graph trees' "porttree" is that db (depgraph.py:806-811): the package
    /// `_select_package` picks, if `_visible` keeps it.
    ///
    /// `_visible` (depgraph.py:12051-12132) for an installed package:
    /// `_want_installed_pkg` holds ("selective" is in the remove params,
    /// create_depgraph_params.py, so it returns True); a package with masks
    /// or failing the visibility check is kept only if its ebuild is
    /// visible (`avoid_update` is False in remove mode) and not under
    /// --usepkgonly without --use-ebuild-visibility. The slot-conflict part
    /// keeps it: `_package_tracker.match(root, pkg.slot_atom,
    /// installed=False)` finds nothing (remove mode adds only installed
    /// packages), and `_select_package(root, pkg.slot_atom)` returns the
    /// FakeVartree's only package of that slot, `pkg` itself, which is not
    /// `< highest_visible`.
    ///
    /// Not ported: the new-style virtual lookahead over other slots
    /// (:11979-12044) and `_virt_deps_visible` / `_have_virt_update` for a
    /// `virtual/` package (:12074-12081); virtual packages are taken as
    /// they are selected.
    fn composite_match(&self, dep: &DepAtom) -> Option<String> {
        let cpv = self.select(dep)?;
        let metadata = self.metadata(&cpv)?;
        let masked = self.resolver.installed_has_masks(&cpv, metadata)
            || !self.resolver.installed_visible(&cpv, metadata);
        if masked
            && (self.usepkgonly_without_ebuild_visibility
                || !self.resolver.equiv_ebuild_visible(&cpv))
        {
            return None;
        }
        Some(cpv)
    }

    /// dep_zapdeps' `avail_slot` of an installed package: its cp and slot
    /// (`Atom(f"{atom.cp}:{avail_pkg.slot}")`, dep_check.py:474).
    fn slot_atom(&self, cpv: &str) -> (String, String) {
        let cp = crate::version::split_cpv(cpv).0;
        let slot = self
            .metadata(cpv)
            .and_then(|metadata| metadata.slot.as_deref())
            .unwrap_or("0")
            .split('/')
            .next()
            .unwrap_or("0")
            .to_string();
        (cp, slot)
    }

    /// dep_zapdeps (portage/dep/dep_check.py:339-818) over one `|| ( )`
    /// group, with the trees remove mode passes (`_select_atoms_from_graph`
    /// uses `_graph_trees`, depgraph.py:6009-6016): availability through
    /// [`Self::composite_match`], and "vartree" and "graph_db" both the
    /// package tracker, which holds every FakeVartree package (`_load_vdb`
    /// adds them with `add_installed_pkg`, :923-924), so a choice that is
    /// all_available is also all_installed and all_installed_slots.
    /// `in_graph` tells whether a package was added to the digraph.
    ///
    /// The downgrade checks never fire here: `graph_db.match_pkgs(
    /// avail_slot)` holds one package per slot, and `highest_in_slot` is
    /// `avail_pkg` itself (:480-541). `circular_dependency` and
    /// `parent.onlydeps` are unset in remove mode, and `want_update` is
    /// False and `new_slot_count` is `len(slot_map)` because
    /// `graph_interface.removal_action` holds (:574-587).
    fn zap_choice(
        &self,
        choices: &[Vec<DepNode>],
        in_graph: &dyn Fn(&str) -> bool,
        minimize_slots: bool,
    ) -> Vec<DepAtom> {
        struct Choice {
            atoms: Vec<DepAtom>,
            facts: ChoiceFacts,
            all_available: bool,
            new_slot_count: usize,
        }
        // choice_bins (dep_check.py:392-402); preferred_in_graph,
        // preferred_installed and preferred_any_slot are one list.
        let mut preferred: Vec<Choice> = Vec::new();
        let mut unsat_use_in_graph: Vec<Choice> = Vec::new();
        let mut unsat_use_installed: Vec<Choice> = Vec::new();
        let mut other_installed: Vec<Choice> = Vec::new();
        let mut other_installed_some: Vec<Choice> = Vec::new();
        let mut other_installed_any_slot: Vec<Choice> = Vec::new();
        let mut other: Vec<Choice> = Vec::new();
        for choice in choices {
            let atoms = self.select_atoms(choice, in_graph, minimize_slots);
            let mut all_available = true;
            let mut all_use_satisfied = true;
            let mut all_use_unmasked = true;
            let mut slot_atoms: BTreeMap<(String, String), Vec<&DepAtom>> = BTreeMap::new();
            let mut slot_map: BTreeSet<(String, String)> = BTreeSet::new();
            let mut cp_map: BTreeMap<String, String> = BTreeMap::new();
            for dep in atoms.iter().filter(|dep| dep.atom.blocker.is_none()) {
                let atom = &dep.atom;
                let Some(mut avail_pkg) = self.composite_match(&dep.without_use()) else {
                    all_available = false;
                    all_use_satisfied = false;
                    break;
                };
                if atom.use_deps.is_some() {
                    match self.composite_match(dep) {
                        Some(with_use) => avail_pkg = with_use,
                        None => {
                            all_use_satisfied = false;
                            if self.use_change_masked(&avail_pkg, atom) {
                                all_use_unmasked = false;
                            }
                        }
                    }
                }
                let avail_slot = self.slot_atom(&avail_pkg);
                slot_map.insert(avail_slot.clone());
                slot_atoms.entry(avail_slot.clone()).or_default().push(dep);
                let cp = avail_slot.0.clone();
                let highest = cp_map.get(&cp).cloned();
                let mut all_match_current = false;
                let mut all_match_previous = false;
                if let Some(highest) = &highest
                    && self.slot_atom(highest).1 == avail_slot.1
                {
                    let same_slot = &slot_atoms[&avail_slot];
                    let matches = |cpv: &str| same_slot.iter().all(|dep| self.matches(cpv, dep));
                    all_match_current = matches(&avail_pkg);
                    all_match_previous = matches(highest);
                    if all_match_previous && !all_match_current {
                        continue;
                    }
                }
                let current_higher = highest
                    .as_ref()
                    .is_none_or(|highest| crate::version::cpv_cmp(&avail_pkg, highest).is_gt());
                if current_higher || (all_match_current && !all_match_previous) {
                    cp_map.insert(cp, avail_pkg);
                }
            }
            let mut this_choice = Choice {
                facts: ChoiceFacts {
                    cp_map,
                    all_installed_slots: false,
                    all_in_graph: false,
                    want_update: false,
                },
                all_available,
                new_slot_count: slot_map.len(),
                atoms,
            };
            let non_blockers = || {
                this_choice
                    .atoms
                    .iter()
                    .filter(|dep| dep.atom.blocker.is_none())
            };
            if all_available {
                // Every available package is installed: all_installed and
                // all_installed_slots hold.
                this_choice.facts.all_installed_slots = true;
                let all_in_graph = non_blockers()
                    .filter(|dep| dep.atom.category != "virtual")
                    .all(|dep| self.match_pkgs(dep).iter().any(|cpv| in_graph(cpv)));
                this_choice.facts.all_in_graph = all_in_graph;
                if all_use_satisfied {
                    preferred.push(this_choice);
                } else if !all_use_unmasked {
                    other.push(this_choice);
                } else if all_in_graph {
                    unsat_use_in_graph.push(this_choice);
                } else {
                    unsat_use_installed.push(this_choice);
                }
            } else {
                // vardb.match(atom), and vardb.match(Atom(atom.cp)) for
                // other_installed_any_slot, which has no USE dependency.
                let bin = crate::depgraph::unavailable_choice_bin(
                    |atom| {
                        let dep = non_blockers()
                            .find(|dep| dep.atom == *atom)
                            .cloned()
                            .unwrap_or_else(|| DepAtom::new(atom.clone(), &BTreeSet::new()));
                        !self.match_pkgs(&dep).is_empty()
                    },
                    non_blockers().map(|dep| &dep.atom),
                );
                if bin == ChoiceBin::OtherInstalled {
                    this_choice.facts.all_installed_slots = true;
                }
                match bin {
                    ChoiceBin::OtherInstalled => other_installed.push(this_choice),
                    ChoiceBin::OtherInstalledSome => other_installed_some.push(this_choice),
                    ChoiceBin::OtherInstalledAnySlot => other_installed_any_slot.push(this_choice),
                    _ => other.push(this_choice),
                }
            }
        }
        // preferred_non_installed and unsat_use_non_installed stay empty:
        // every available package is installed.
        let bins = [
            preferred,
            unsat_use_in_graph,
            unsat_use_installed,
            other_installed,
            other_installed_some,
            other_installed_any_slot,
            other,
        ]
        .map(|mut bin| {
            if bin.len() < 2 {
                return bin;
            }
            if minimize_slots {
                bin.sort_by_key(|choice| choice.new_slot_count);
            }
            promote_preferred_choices(bin.into_iter().enumerate().collect(), |choice| {
                ChoiceFacts {
                    cp_map: choice.facts.cp_map.clone(),
                    all_installed_slots: choice.facts.all_installed_slots,
                    all_in_graph: choice.facts.all_in_graph,
                    want_update: false,
                }
            })
            .into_iter()
            .map(|(_, choice)| choice)
            .collect()
        });
        // `for allow_masked in (False, True)` (dep_check.py:812-816).
        let first = bins
            .iter()
            .flatten()
            .find(|choice| choice.all_available)
            .or_else(|| bins.iter().flatten().next());
        first.map(|choice| choice.atoms.clone()).unwrap_or_default()
    }

    /// dep_check's selection for a reduced dependency string: `dep_zapdeps`
    /// returns every atom (`dep_wordreduce` with mydbapi None assumes
    /// nothing is satisfied, dep_check.py:1056-1060), with each `|| ( )`
    /// group replaced by its chosen atoms, after `_overlap_dnf`
    /// (dep_check.py:914-935).
    fn select_atoms(
        &self,
        nodes: &[DepNode],
        in_graph: &dyn Fn(&str) -> bool,
        minimize_slots: bool,
    ) -> Vec<DepAtom> {
        let mut out = Vec::new();
        for node in nodes {
            match node {
                DepNode::Atom(dep) => out.push((**dep).clone()),
                DepNode::All(inner) => {
                    out.extend(self.select_atoms(inner, in_graph, minimize_slots))
                }
                DepNode::AnyOf(choices) => {
                    out.extend(self.zap_choice(choices, in_graph, minimize_slots));
                }
            }
        }
        out
    }

    /// dep_check (dep_check.py:914-935) over the top level of a dependency
    /// string: `_overlap_dnf` combines `|| ( )` groups that share a cp,
    /// and `minimize_slots` is whether it did.
    fn dep_check(&self, nodes: &[DepNode], in_graph: &dyn Fn(&str) -> bool) -> Vec<DepAtom> {
        let groups: Vec<Vec<Vec<DepNode>>> = nodes
            .iter()
            .filter_map(|node| match node {
                DepNode::AnyOf(choices) => Some(choices.clone()),
                _ => None,
            })
            .collect();
        let (combined, minimize_slots) =
            crate::depgraph::overlap_dnf(&groups, |node: &DepNode| node_cps(node), node_repr);
        if !minimize_slots {
            return self.select_atoms(nodes, in_graph, false);
        }
        // _overlap_dnf keeps the other nodes first, then the groups in its
        // order (dep_check.py:1001-1031).
        let mut out = Vec::new();
        for node in nodes {
            if !matches!(node, DepNode::AnyOf(_)) {
                out.extend(self.select_atoms(std::slice::from_ref(node), in_graph, true));
            }
        }
        for (_, choices) in combined {
            out.extend(self.zap_choice(&choices, in_graph, true));
        }
        out
    }

    /// dep_zapdeps' `all_use_unmasked` test (dep_check.py:500-523).
    fn use_change_masked(&self, cpv: &str, atom: &Atom) -> bool {
        let Some(metadata) = self.metadata(cpv) else {
            return false;
        };
        // pkg_use_enabled(avail_pkg): an installed package's built USE.
        let current: BTreeSet<String> = metadata.use_enabled.iter().cloned().collect();
        self.resolver
            .use_change_masked_for(cpv, metadata, &current, atom)
    }
}

/// The non-blocker cps of a dependency node, as `_overlap_dnf` collects
/// them.
fn node_cps(node: &DepNode) -> Vec<String> {
    match node {
        DepNode::Atom(dep) if dep.atom.blocker.is_none() => vec![dep.atom.cp()],
        DepNode::Atom(_) => Vec::new(),
        DepNode::All(inner) => inner.iter().flat_map(node_cps).collect(),
        DepNode::AnyOf(choices) => choices.iter().flatten().flat_map(node_cps).collect(),
    }
}

/// A dependency node as `paren_enclose` prints it, for `_overlap_dnf`'s
/// deduplication.
fn node_repr(node: &DepNode) -> String {
    match node {
        DepNode::Atom(dep) => dep.atom.to_string(),
        DepNode::All(inner) => format!(
            "( {} )",
            inner.iter().map(node_repr).collect::<Vec<_>>().join(" ")
        ),
        DepNode::AnyOf(choices) => format!(
            "|| ( {} )",
            choices
                .iter()
                .map(|choice| choice.iter().map(node_repr).collect::<Vec<_>>().join(" "))
                .collect::<Vec<_>>()
                .join(" ")
        ),
    }
}

/// One `_dep_disjunctive_stack` entry (`_queue_disjunction`,
/// depgraph.py:4907-4910): a parent's `|| ( )` groups and `virtual/` atoms
/// of one dependency key.
struct Disjunction {
    parent: String,
    key: &'static str,
    nodes: Vec<DepNode>,
}

/// An unsatisfied dependency of an installed package (`_unsatisfied_deps`).
#[derive(Debug, Clone)]
pub(crate) struct UnresolvedDep {
    pub(crate) dep: DepAtom,
    pub(crate) parent: String,
}

/// `depgraph._create_graph` in remove mode, over [`RemoveModeDb`].
struct RemoveModeWalk<'a, 's, 'r> {
    db: &'a RemoveModeDb<'s, 'r>,
    with_bdeps: bool,
    graph: DepcleanGraph,
    dep_stack: Vec<String>,
    disjunctive_stack: Vec<Disjunction>,
    unsatisfied: Vec<UnresolvedDep>,
}

/// `_add_pkg_deps`' dependency keys in the order it walks them
/// (depgraph.py:4268-4306: RDEPEND, IDEPEND, PDEPEND, DEPEND, BDEPEND).
const ADD_PKG_DEPS_KEYS: [&str; 5] = ["RDEPEND", "IDEPEND", "PDEPEND", "DEPEND", "BDEPEND"];

impl RemoveModeWalk<'_, '_, '_> {
    /// `_create_graph` (depgraph.py:3269-3284): drain `_dep_stack` last in,
    /// first out, then pop one `_dep_disjunctive_stack` entry, until both
    /// are empty. Remove mode only pushes packages to `_dep_stack`: every
    /// child is installed, so `_ignore_dependency` (`not
    /// dep.child.installed`, :4466-4478) never defers a dependency.
    fn create_graph(&mut self) {
        loop {
            while let Some(cpv) = self.dep_stack.pop() {
                self.add_pkg_deps(&cpv);
            }
            let Some(disjunction) = self.disjunctive_stack.pop() else {
                break;
            };
            self.add_pkg_dep_string(&disjunction.parent, disjunction.key, &disjunction.nodes);
        }
    }

    /// `_add_pkg_deps` (depgraph.py:4166-4421) for an installed package:
    /// each key reduced with the installed USE (retried without
    /// `is_valid_flag`, and skipped when that fails too), its `|| ( )`
    /// groups and `virtual/` atoms queued as one disjunction
    /// (`_queue_disjunctive_deps`, :4872-4905), the rest added at once.
    fn add_pkg_deps(&mut self, cpv: &str) {
        let Some(metadata) = self.db.resolver.installed_dependency_metadata(cpv) else {
            return;
        };
        let use_enabled: BTreeSet<String> = metadata.use_enabled.iter().cloned().collect();
        let use_list: Vec<&str> = metadata.use_enabled.iter().map(String::as_str).collect();
        let reduce_options = UseReduceOptions {
            uselist: &use_list,
            ..UseReduceOptions::default()
        };
        for key in ADD_PKG_DEPS_KEYS {
            if matches!(key, "DEPEND" | "BDEPEND") && !self.with_bdeps {
                continue;
            }
            let Some(value) = metadata.raw(key) else {
                continue;
            };
            let Ok(reduced) = use_reduce(value, &reduce_options) else {
                continue;
            };
            let nodes = DepNode::from_reduced(&reduced, &use_enabled);
            let mut plain = Vec::new();
            let mut disjunctions = Vec::new();
            queue_disjunctive_deps(nodes, &mut plain, &mut disjunctions);
            if !disjunctions.is_empty() {
                self.disjunctive_stack.push(Disjunction {
                    parent: cpv.to_string(),
                    key,
                    nodes: disjunctions,
                });
            }
            if !plain.is_empty() {
                self.add_pkg_dep_string(cpv, key, &plain);
            }
        }
    }

    /// `_wrapped_add_pkg_dep_string` (depgraph.py:4480-4764): the atoms
    /// dep_check selects, each `_add_dep`ed in `_minimize_children` order.
    fn add_pkg_dep_string(&mut self, parent: &str, key: &'static str, nodes: &[DepNode]) {
        let graph = &self.graph;
        let in_graph = |cpv: &str| graph.required.contains(cpv);
        let selected = self.db.dep_check(nodes, &in_graph);
        for (dep, child) in self.minimize_children(&selected) {
            match child {
                Some(child) => self.add_child(&RemoveParent::Package(parent), &dep, &child),
                None => self.unsatisfied_dep(parent, key, dep),
            }
        }
    }

    /// `_minimize_children` (depgraph.py:4766-4870): an atom nothing
    /// satisfies (or a blocker) is yielded at once; the rest after every
    /// atom was selected, in `atom_pkg_map` order when fewer than two were
    /// selected, otherwise per cp (`cp_pkg_map`, in first-selection order):
    /// a cp with one package yields its atoms in `pkg_atom_map[pkg]` set
    /// order, and a cp with several drops the packages every one of whose
    /// atoms another package also satisfies (installed ones first, sorted),
    /// then yields its "built" slot-operator atoms and the others, in
    /// `cp_atoms` set order, each with its highest remaining package. In
    /// remove mode `_check_slot_conflict` finds the FakeVartree's own
    /// package of the slot, so no atom is a conflict atom. Blockers are left
    /// out: depclean reads nothing from them.
    fn minimize_children(&self, atoms: &[DepAtom]) -> Vec<(DepAtom, Option<String>)> {
        let mut out = Vec::new();
        // atom_pkg_map: a dict keyed by the atom (Atom.__eq__ compares the
        // evaluated string), in insertion order.
        let mut atom_pkg_map: Vec<(DepAtom, String)> = Vec::new();
        for dep in atoms {
            if dep.atom.blocker.is_some() {
                continue;
            }
            match self.db.select(dep) {
                None => out.push((dep.clone(), None)),
                Some(cpv) => {
                    let text = dep.atom.to_string();
                    if let Some(entry) = atom_pkg_map
                        .iter_mut()
                        .find(|(existing, _)| existing.atom.to_string() == text)
                    {
                        entry.1 = cpv;
                    } else {
                        atom_pkg_map.push((dep.clone(), cpv));
                    }
                }
            }
        }
        if atom_pkg_map.len() < 2 {
            out.extend(atom_pkg_map.into_iter().map(|(dep, cpv)| (dep, Some(cpv))));
            return out;
        }
        let mut cps: Vec<String> = Vec::new();
        for (_, cpv) in &atom_pkg_map {
            let cp = crate::version::split_cpv(cpv).0;
            if !cps.contains(&cp) {
                cps.push(cp);
            }
        }
        let atom_set_order = |deps: Vec<&DepAtom>| -> Vec<DepAtom> {
            let texts: Vec<String> = deps.iter().map(|dep| dep.atom.to_string()).collect();
            crate::pyset::str_set_order(&texts)
                .into_iter()
                .filter_map(|text| {
                    deps.iter()
                        .find(|dep| dep.atom.to_string() == text)
                        .map(|dep| (*dep).clone())
                })
                .collect()
        };
        for cp in cps {
            let mut pkgs: Vec<&String> = Vec::new();
            for (_, cpv) in &atom_pkg_map {
                if crate::version::split_cpv(cpv).0 == cp && !pkgs.contains(&cpv) {
                    pkgs.push(cpv);
                }
            }
            if pkgs.len() < 2 {
                let pkg = pkgs[0];
                let deps: Vec<&DepAtom> = atom_pkg_map
                    .iter()
                    .filter(|(_, cpv)| cpv == pkg)
                    .map(|(dep, _)| dep)
                    .collect();
                for dep in atom_set_order(deps) {
                    out.push((dep, Some(pkg.clone())));
                }
                continue;
            }
            // atom_pkg_graph: each atom of the cp -> the packages it matches.
            let cp_deps: Vec<&DepAtom> = atom_pkg_map
                .iter()
                .filter(|(_, cpv)| pkgs.contains(&cpv))
                .map(|(dep, _)| dep)
                .collect();
            let mut children: Vec<(String, Vec<String>)> = cp_deps
                .iter()
                .map(|dep| {
                    let matched = pkgs
                        .iter()
                        .filter(|cpv| self.db.matches(cpv, dep))
                        .map(|cpv| (*cpv).clone())
                        .collect();
                    (dep.atom.to_string(), matched)
                })
                .collect();
            let mut sorted_pkgs: Vec<String> = pkgs.iter().map(|cpv| (*cpv).clone()).collect();
            sorted_pkgs.sort_by(|left, right| crate::version::cpv_cmp(left, right));
            for pkg in sorted_pkgs {
                let eliminate = children
                    .iter()
                    .filter(|(_, matched)| matched.contains(&pkg))
                    .all(|(_, matched)| matched.len() >= 2);
                if eliminate {
                    for (_, matched) in &mut children {
                        matched.retain(|cpv| *cpv != pkg);
                    }
                }
            }
            let (built, normal): (Vec<DepAtom>, Vec<DepAtom>) =
                atom_set_order(cp_deps).into_iter().partition(|dep| {
                    dep.atom.slot_operator() == Some("=") && dep.atom.sub_slot().is_some()
                });
            for dep in built.into_iter().chain(normal) {
                let text = dep.atom.to_string();
                let highest =
                    children
                        .iter()
                        .find(|(atom, _)| *atom == text)
                        .and_then(|(_, matched)| {
                            matched
                                .iter()
                                .max_by(|left, right| crate::version::cpv_cmp(left, right))
                                .cloned()
                        });
                if let Some(child) = highest {
                    out.push((dep, Some(child)));
                }
            }
        }
        out
    }

    /// `_add_dep` (depgraph.py:3364-3530) for an atom `_select_package`
    /// selects nothing for. A DEPEND/BDEPEND priority is optional
    /// (`UnmergeDepPriority.__init__`: `if self.buildtime: self.optional =
    /// True`), so `_add_dep` returns at once (:3410-3413); any other goes to
    /// `_unsatisfied_deps` (allow_unsatisfied is True in remove mode,
    /// :3415-3421).
    fn unsatisfied_dep(&mut self, parent: &str, key: &str, dep: DepAtom) {
        if matches!(key, "DEPEND" | "BDEPEND") {
            return;
        }
        self.unsatisfied.push(UnresolvedDep {
            dep,
            parent: parent.to_string(),
        });
    }

    /// `_add_dep` for a set atom (`_select_package`, depgraph.py:
    /// 3395-3398). A set atom nothing satisfies is not reported:
    /// unresolved_deps() only counts Package parents (actions.py:1379-1386).
    fn add_set_atom(&mut self, set: DepcleanSet, dep: &DepAtom) {
        if let Some(child) = self.db.select(dep) {
            self.add_child(&RemoveParent::Set(set), dep, &child);
        }
    }

    /// `_add_pkg` (depgraph.py:3570-3843) for an installed package: the
    /// parent atom is recorded unless the package is its own parent (a
    /// direct circular dependency, satisfied by the installed package
    /// itself, :3784-3787), and a package new to the graph is pushed onto
    /// `_dep_stack`.
    fn add_child(&mut self, parent: &RemoveParent<'_>, dep: &DepAtom, child: &str) {
        match parent {
            RemoveParent::Set(set) => {
                if let Some(name) = set.shown_name() {
                    self.graph.add_parent_atom(child, name, &dep.unevaluated);
                }
            }
            RemoveParent::Package(parent) => {
                if *parent != child {
                    self.graph
                        .add_parent_atom(child, parent, &dep.atom.to_string());
                }
            }
        }
        if self.graph.required.insert(child.to_string()) {
            self.dep_stack.push(child.to_string());
        }
    }
}

/// `_queue_disjunctive_deps` (depgraph.py:4872-4905): the atoms of a
/// reduced string that are neither in a `|| ( )` group nor `virtual/`, in
/// order, and the disjunctions (`|| ( )` groups and `virtual/` atoms),
/// nested all-of groups flattened.
fn queue_disjunctive_deps(
    nodes: Vec<DepNode>,
    plain: &mut Vec<DepNode>,
    disjunctions: &mut Vec<DepNode>,
) {
    for node in nodes {
        match node {
            DepNode::AnyOf(_) => disjunctions.push(node),
            DepNode::All(inner) => queue_disjunctive_deps(inner, plain, disjunctions),
            DepNode::Atom(ref dep) if dep.atom.category == "virtual" => disjunctions.push(node),
            DepNode::Atom(_) => plain.push(node),
        }
    }
}

/// `Package.__lt__` (_emerge/Package.py:846-854) between two installed
/// packages: by cp, then by version.
fn package_order(left: &str, right: &str) -> std::cmp::Ordering {
    let (left_cp, right_cp) = (
        crate::version::split_cpv(left).0,
        crate::version::split_cpv(right).0,
    );
    left_cp
        .cmp(&right_cp)
        .then_with(|| crate::version::cpv_cmp(left, right))
}
