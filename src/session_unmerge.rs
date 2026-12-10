//! The unmerge action's pretend path: `_emerge/actions.py`
//! `expand_set_arguments` and `action_uninstall`, and `_emerge/unmerge.py`
//! `_unmerge_display`.

use std::collections::BTreeMap;
use std::path::Path;

use crate::cli::{EmergeAction, EmergeRequest};
use crate::pyset::{PySet, str_hash};
use crate::session::*;

/// One `pkgmap` entry of `_unmerge_display` (unmerge.py:238): the packages
/// it selects, in the iteration order of its `selected` set, and the ones
/// it protects.
#[derive(Debug, Clone, Default)]
pub(crate) struct UnmergePkgMapEntry {
    pub(crate) selected: Vec<String>,
    pub(crate) protected: Vec<String>,
}

/// What `_unmerge_display` decided.
pub(crate) struct UnmergeDisplay {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    /// The packages `unmerge` goes on to remove, in its loop order
    /// (unmerge.py:648-649: each displayed entry's `selected`); empty when
    /// the display returned 1.
    pub(crate) selected: Vec<String>,
}

/// The order Python iterates a `set` of `str` after `set.update(values)`
/// on a set already holding `set`'s keys.
fn py_str_set_update(set: &mut PySet<String>, values: &[String]) {
    for value in values {
        set.add(str_hash(value), value.clone());
    }
}

impl Session {
    /// The unmerge action, and `--prune --nodeps`, following the path
    /// `run_action` takes for them (`_emerge/actions.py`):
    ///
    /// 1. `expand_set_arguments`: the bare words "system" and "world" become
    ///    `@system`/`@world`; each `@set` argument is checked in argument
    ///    order (`s == "installed"` first ewarns, textwrap 57, about bug
    ///    #387059), and a set whose `supportsOperation(action)` is false
    ///    writes "<prog>: the given set 's' does not support unmerge
    ///    operations" on stderr and makes the run return 1 after the loop
    ///    (`unmerge_actions` holds both "unmerge" and "prune",
    ///    actions.py:3783). Sets diverge cannot evaluate return `None` (the
    ///    caller keeps the general path).
    /// 2. `action_uninstall` checks every argument before calling unmerge:
    ///    `is_valid_package_atom(x, allow_repo=True)`, or (`ignore_missing_eq`,
    ///    only for "unmerge", actions.py:2775) `is_valid_package_atom("=" +
    ///    x)`, which `dep_expand` turns into "=x" ("Missing '=' prefix is
    ///    allowed for backward compatibility"); `AmbiguousPackageName` aborts
    ///    with the list of names, a USE conditional aborts with "contains a
    ///    conditional which is not allowed", anything else aborts with "'x'
    ///    is not a valid package atom." (each status 1, nothing on stdout). A
    ///    `cat/pkg` wildcard argument stands for the installed cps it
    ///    matches, with the rest of the atom kept; one matching nothing drops
    ///    out. When arguments were given but none is left (`files and not
    ///    valid_atoms`), it returns 1 silently.
    /// 3. For "unmerge" only (actions.py:2918-2931), the "This action can
    ///    remove important packages!" ewarn (textwrap 72, skipped under
    ///    --quiet). Then (actions.py:2956-2969) unmerge.py `unmerge(...,
    ///    ordered=action == "unmerge")` (--prune --nodeps is unordered),
    ///    whose `_unmerge_display` prints the report and returns 1 when
    ///    nothing is selected, while `unmerge` stops after the display under
    ///    --pretend.
    ///
    /// `_unmerge_display` (see [`Self::unmerge_display`] for the report):
    /// - no arguments: for "unmerge", "<prog> unmerge can only be used with
    ///   specific package names", status 1 (unmerge.py:103-111); for
    ///   "prune" a global unmerge over every installed cp (`cp_all`,
    ///   unmerge.py:113-119);
    /// - one pkgmap entry per candidate; one matching nothing prints
    ///   "--- Couldn't find 'x' to <action>." on stderr (the `null/` of a
    ///   short name dep_expand could not place is stripped, :229-236);
    /// - "unmerge" selects every `vartree.dbapi.match(x)` not selected by an
    ///   earlier entry (:240-244); "prune" ([`Self::prune_pkgmap_entry`]).
    pub(crate) fn unmerge_pretend_streams(
        &self,
        request: &EmergeRequest,
    ) -> Option<(String, String, bool)> {
        let prune = request.action == EmergeAction::Prune;
        let action = if prune { "prune" } else { "unmerge" };
        let quiet = request.options.quiet.is_yes();
        let pretend = request.options.pretend;
        let mut stdout = String::new();
        let mut stderr = String::new();
        let program = crate::cli::program_name();

        // expand_set_arguments.
        let mut set_failed = false;
        let mut files: Vec<String> = Vec::new();
        for argument in &request.raw_args {
            let argument = match argument.as_str() {
                "system" | "world" => format!("@{argument}"),
                _ => argument.clone(),
            };
            let Some(set) = argument.strip_prefix('@') else {
                files.push(argument);
                continue;
            };
            // expand_set_arguments refuses a set whose class does not
            // support "unmerge"; the classes come from the default sets.conf
            // (no sets.conf reader yet), and other sets keep the general path.
            if !crate::sets::default_set_class(set).is_some_and(|class| !class.supports_unmerge()) {
                return None;
            }
            if set == "installed" {
                stderr.push_str(&installed_set_warning());
            }
            stderr.push_str(&format!(
                "{program}: the given set '{set}' does not support unmerge operations\n"
            ));
            set_failed = true;
        }
        if set_failed {
            return Some((stdout, stderr, true));
        }

        let valid_atoms = match self.uninstall_arguments(&files, !prune) {
            UninstallArguments::Atoms(atoms) => atoms,
            UninstallArguments::Abort(problem) => {
                stderr.push_str(&problem);
                return Some((stdout, stderr, true));
            }
            UninstallArguments::Unported => return None,
        };

        if !quiet && !prune {
            let warning = format!(
                "This action can remove important packages! In order to be safer, use \
                 `{program} -pv --depclean <atom>` to check for reverse dependencies before \
                 removing packages."
            );
            for line in python_textwrap(&warning, 72) {
                stderr.push_str(&format!(" * {line}\n"));
            }
        }
        let global_unmerge = valid_atoms.is_empty();
        if global_unmerge && !prune {
            stdout.push_str(&format!(
                "\n{program} unmerge can only be used with specific package names\n\n"
            ));
            return Some((stdout, stderr, true));
        }
        // Global unmerge: every installed cp (unmerge.py:117-119).
        // (`x_str[0] not in [".", "/"]` at :128 holds for every valid atom
        // and every cp, and none ends in ".ebuild", a dot PN being no valid
        // atom, so the individual-ebuild branches at :131-182 never run.)
        let candidates = if global_unmerge {
            self.installed.cp_all()
        } else {
            valid_atoms
        };
        let mut pkgmap: Vec<UnmergePkgMapEntry> = Vec::new();
        let mut all_selected: PySet<String> = PySet::new();
        for target in &candidates {
            let expanded = self.expand_installed_short_name(target);
            // vartree.dbapi.match, falling back to dep_match (the same
            // answer for the vardb); ascending order (vardbapi.cp_list's
            // _cpv_sort_ascending).
            let matched = self.installed.match_str(&expanded).unwrap_or_default();
            if matched.is_empty() {
                stderr.push_str(&format!(
                    "\n--- Couldn't find '{}' to {action}.\n",
                    expanded.replace("null/", "")
                ));
                continue;
            }
            if prune {
                // `all_selected.update(pkgmap[mykey]["selected"])`, in that
                // set's order.
                let entry = self.prune_pkgmap_entry(&matched, &all_selected);
                py_str_set_update(&mut all_selected, &entry.selected);
                pkgmap.push(entry);
            } else {
                // `pkgmap[mykey]["selected"].add(y)` and `all_selected.add(y)`
                // for each match not in all_selected, in match order.
                let fresh: Vec<String> = matched
                    .into_iter()
                    .filter(|cpv| !all_selected.iter().any(|selected| selected == cpv))
                    .collect();
                py_str_set_update(&mut all_selected, &fresh);
                pkgmap.push(UnmergePkgMapEntry {
                    selected: crate::pyset::str_set_order(&fresh),
                    protected: Vec::new(),
                });
            }
        }
        let all_selected: Vec<String> = all_selected.iter().cloned().collect();
        let display = self.unmerge_display(
            action,
            pkgmap,
            &all_selected,
            !prune,
            quiet,
            pretend,
            global_unmerge,
        );
        stdout.push_str(&display.stdout);
        stderr.push_str(&display.stderr);
        let selected = display.selected;
        if pretend || selected.is_empty() {
            return Some((stdout, stderr, selected.is_empty()));
        }
        // unmerge.py `unmerge`: the CLEAN_DELAY countdown, then each selected
        // package in pkgmap order, "(i of n)", removed from the world file as
        // it goes (--deselect defaults to y for unmerge).
        let delay = self
            .variables
            .get("CLEAN_DELAY")
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(0);
        if delay > 0 {
            use std::io::Write as _;
            print!(
                "{stdout}>>> Waiting {delay} seconds before starting...\n>>> (Control-C to abort)...\n>>> Unmerging in:"
            );
            stdout.clear();
            for second in (1..=delay).rev() {
                print!(" {second}");
                let _ = std::io::stdout().flush();
                crate::runtime::sleep(std::time::Duration::from_secs(1));
            }
            println!();
        }
        let deselect = request.options.deselect != crate::cli::YesNo::No;
        let total = selected.len();
        let mut removed_any = false;
        let mut elog = Vec::new();
        for (index, cpv) in selected.iter().enumerate() {
            stdout.push_str(&format!(
                ">>> Unmerging ({} of {total}) {cpv}...\n",
                index + 1
            ));
            match self.unmerge_action_with_deselect(&[format!("={cpv}")], deselect, &mut elog) {
                Ok(removed) => removed_any |= !removed.is_empty(),
                Err(error) => {
                    stderr.push_str(&format!("!!! {error}\n"));
                    return Some((stdout, stderr, true));
                }
            }
        }
        // post_emerge flushes mod_echo first (_flush_elog_mod_echo).
        stdout.push_str(&crate::session::render_elog_summary(&elog));
        if removed_any {
            stdout.push_str(&self.post_emerge_report(request, true));
        }
        Some((stdout, stderr, false))
    }

    /// `_unmerge_display`'s "prune" branch (unmerge.py:245-272) for one
    /// candidate's matches (`matched`, ascending): a single match makes an
    /// empty entry. Otherwise the best version starts at the lowest match;
    /// each later match replaces it when it is in the same slot with a
    /// higher COUNTER, or when `portage.best([mypkg, best_version])` returns
    /// it (its version is not lower: `best` keeps the first of equal
    /// versions, versions.py:599-618), except that a match in the same slot
    /// with a lower COUNTER never does ("On slot collision, keep the one
    /// with the highest counter"). The best version is protected; every
    /// other match not already in `all_selected` is selected. Slots are
    /// compared but not kept apart: a lower version in another slot is
    /// selected too.
    fn prune_pkgmap_entry(
        &self,
        matched: &[String],
        all_selected: &PySet<String>,
    ) -> UnmergePkgMapEntry {
        if matched.len() == 1 {
            return UnmergePkgMapEntry::default();
        }
        // vartree.getslot: `_pkg_str(cpv).slot`, without the sub-slot.
        let slot = |cpv: &str| -> String {
            let slot = self
                .installed
                .metadata(cpv)
                .and_then(|metadata| metadata.slot.clone())
                .unwrap_or_default();
            slot.split('/').next().unwrap_or_default().to_string()
        };
        // vardbapi.cpv_counter: the COUNTER as an int.
        let counter = |cpv: &str| -> i64 {
            self.installed
                .metadata(cpv)
                .and_then(|metadata| metadata.raw("COUNTER"))
                .and_then(|value| value.trim().parse::<i64>().ok())
                .unwrap_or(0)
        };
        let mut best_version = matched[0].clone();
        let mut best_slot = slot(&best_version);
        let mut best_counter = counter(&best_version);
        for mypkg in &matched[1..] {
            let myslot = slot(mypkg);
            let mycounter = counter(mypkg);
            let best_is_mypkg =
                crate::version::cpv_cmp(&best_version, mypkg) != std::cmp::Ordering::Greater;
            if (myslot == best_slot && mycounter > best_counter) || best_is_mypkg {
                if myslot == best_slot && mycounter < best_counter {
                    continue;
                }
                best_version = mypkg.clone();
                best_slot = myslot;
                best_counter = mycounter;
            }
        }
        let selected: Vec<String> = matched
            .iter()
            .filter(|cpv| **cpv != best_version && !all_selected.iter().any(|s| s == *cpv))
            .cloned()
            .collect();
        UnmergePkgMapEntry {
            selected: crate::pyset::str_set_order(&selected),
            protected: vec![best_version],
        }
    }

    /// `_unmerge_display`'s `syslist` and `sys_virt_map` (unmerge.py:75-101):
    /// for each atom of `sets["system"].getAtoms()` (a set of Atom, a str
    /// subclass, iterated in str-hash set order), every non-blocker atom
    /// `expand_new_virt(vartree.dbapi, x)` yields goes to realsyslist, and
    /// one whose cp differs from x's maps to x's cp (a later atom's entry
    /// replaces an earlier one, dict assignment). Then each realsyslist cp
    /// joins syslist, except an old-style virtual (`virtual/` and a key of
    /// settings.getvirtuals()), which contributes its providers only when
    /// exactly one of them is installed (`vartree.dbapi.match(provider)`).
    pub(crate) fn unmerge_syslist(&self) -> (Vec<String>, BTreeMap<String, String>) {
        let mut syslist = Vec::new();
        let mut sys_virt_map = BTreeMap::new();
        let Some(profile) = self.profile.as_ref() else {
            return (syslist, sys_virt_map);
        };
        let mut realsyslist = Vec::new();
        for text in crate::pyset::str_set_order(&profile.system_set) {
            let Ok(x) = crate::atom::Atom::parse(&text) else {
                continue;
            };
            for atom in crate::depgraph::expand_new_virt(&self.installed, &text) {
                if atom.blocker.is_some() {
                    continue;
                }
                if atom.cp() != x.cp() {
                    sys_virt_map.insert(atom.cp(), x.cp());
                }
                realsyslist.push(atom);
            }
        }
        let virtuals = if realsyslist.iter().any(|atom| atom.category == "virtual") {
            self.profile_dir_virtuals()
        } else {
            Vec::new()
        };
        for atom in realsyslist {
            let mycp = atom.cp();
            let providers = mycp
                .starts_with("virtual/")
                .then(|| virtuals.iter().find(|(key, _)| *key == mycp))
                .flatten();
            match providers {
                Some((_, providers)) => {
                    let installed: Vec<&String> = providers
                        .iter()
                        .filter(|provider| {
                            self.installed
                                .match_str(provider)
                                .is_ok_and(|matched| !matched.is_empty())
                        })
                        .collect();
                    if let [provider] = installed.as_slice() {
                        syslist.push((*provider).clone());
                    }
                }
                None => syslist.push(mycp),
            }
        }
        (syslist, sys_virt_map)
    }

    /// The preview `unmerge` prints for depclean's ordered cleanlist
    /// (`unmerge(root_config, myopts, "unmerge", cleanlist, ...)`):
    /// `entries` holds one pkgmap entry per argument, each with the cpvs it
    /// selects. The "These are the packages that would be unmerged" header
    /// only under --pretend (`header`).
    pub(crate) fn unmerge_preview_with_header(
        &self,
        entries: &[Vec<String>],
        ordered: bool,
        quiet: bool,
        header: bool,
    ) -> (String, String) {
        let cpvs: Vec<String> = entries.iter().flatten().cloned().collect();
        let pkgmap = entries
            .iter()
            .map(|entry| UnmergePkgMapEntry {
                selected: crate::pyset::str_set_order(entry),
                protected: Vec::new(),
            })
            .collect();
        let all_selected = crate::pyset::str_set_order(&cpvs);
        let display = self.unmerge_display(
            "unmerge",
            pkgmap,
            &all_selected,
            ordered,
            quiet,
            header,
            false,
        );
        (display.stdout, display.stderr)
    }

    /// The report half of `_unmerge_display` (unmerge.py:184-571), given
    /// the pkgmap and `all_selected` (in set iteration order) its candidate
    /// loop built:
    /// - the ">>> These are the packages that would be unmerged:" header
    ///   (--pretend, not --quiet, :195-200);
    /// - nothing selected: ">>> No outdated packages were found on your
    ///   system." for a global unmerge, else ">>> No packages selected for
    ///   removal by <action>" (:315-326), status 1;
    /// - with `root_config.root == "/"` (RootConfig.root is
    ///   settings["EROOT"], RootConfig.py:20, so under
    ///   PORTAGE_OVERRIDE_EPREFIX=<tree> it is the tree path and nothing is
    ///   protected), a package matching PORTAGE_PACKAGE_ATOM is moved from
    ///   "selected" to "protected" after an eerror saying Portage won't
    ///   <action> itself (:368-391; the same block also protects the
    ///   package that owns the running Python interpreter, which diverge
    ///   does not have); nothing selected after that prints the "No
    ///   packages selected" line again (:451-456);
    /// - unordered, the entries with a selection are merged per cp (the cp
    ///   of the first selected package) in sorted cp order (:459-474);
    ///   ordered, each entry's selection is sorted by version (:477-479);
    /// - each entry with a selection drops all_selected from its other
    ///   lists, gains every other installed version of its cp as omitted,
    ///   and prints its cp and the selected/protected/omitted versions
    ///   sorted by version, `(mytype + ": ").rjust(14)` labels, "none " when
    ///   empty (under --quiet: "cp: " and the three lists on one line);
    /// - "All selected packages:" joins `all_selected`, then the
    ///   'Selected'/'Protected' legend.
    ///
    /// - an entry whose cp is in [`Self::unmerge_syslist`] and that has
    ///   nothing protected or omitted gets the "!!! '<cp>' is part of your
    ///   system profile." warning on stderr before its cp line
    ///   (writemsg_level at level WARNING, noiselevel -1, so under --quiet
    ///   too; :501-521), with " (<virtual>)" when a new-style virtual of
    ///   the @system set expanded to that cp.
    ///
    /// Not ported here: the "still listed in the following package sets"
    /// note (:331-447), which only checks sets nested in the world_sets
    /// file.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn unmerge_display(
        &self,
        action: &str,
        mut pkgmap: Vec<UnmergePkgMapEntry>,
        all_selected: &[String],
        ordered: bool,
        quiet: bool,
        header: bool,
        global_unmerge: bool,
    ) -> UnmergeDisplay {
        let mut out = String::new();
        let mut err = String::new();
        let nothing = |out: String, err: String| UnmergeDisplay {
            stdout: out,
            stderr: err,
            selected: Vec::new(),
        };
        if !quiet && header {
            out.push_str("\n>>> These are the packages that would be unmerged:\n");
        }
        // portage.writemsg_stdout(...) at the default noiselevel 0: dropped
        // under --quiet. The "Couldn't find" lines use writemsg(...,
        // noiselevel=-1) and stay.
        let noise = NoiseLimit::from_quiet(quiet);
        if all_selected.is_empty() {
            let line = if global_unmerge {
                "\n>>> No outdated packages were found on your system.\n".to_string()
            } else {
                format!("\n>>> No packages selected for removal by {action}\n")
            };
            noise.writemsg(&mut out, &line, 0);
            return nothing(out, err);
        }
        let mut all_selected = all_selected.to_vec();
        let live_root = self.eroot == Path::new("/");
        if live_root {
            for entry in &mut pkgmap {
                for cpv in entry.selected.clone() {
                    if crate::version::split_cpv(&cpv).0 != crate::depgraph::PORTAGE_PACKAGE_ATOM {
                        continue;
                    }
                    let message = format!(
                        "Not unmerging package {cpv} since there is no valid reason for Portage to {action} itself."
                    );
                    for line in python_textwrap(&message, 75) {
                        err.push_str(&format!(" * {line}\n"));
                    }
                    entry.selected.retain(|selected| *selected != cpv);
                    all_selected.retain(|selected| *selected != cpv);
                    entry.protected.push(cpv);
                }
            }
        }
        if all_selected.is_empty() {
            noise.writemsg(
                &mut out,
                &format!("\n>>> No packages selected for removal by {action}\n"),
                0,
            );
            return nothing(out, err);
        }
        if ordered {
            for entry in &mut pkgmap {
                entry
                    .selected
                    .sort_by(|left, right| crate::version::cpv_cmp(left, right));
            }
        } else {
            // `cp_dict[k].update(v)` into fresh sets, then sorted(unordered).
            let mut unordered: BTreeMap<String, (PySet<String>, PySet<String>)> = BTreeMap::new();
            for entry in &pkgmap {
                let Some(first) = entry.selected.first() else {
                    continue;
                };
                let (selected, protected) = unordered
                    .entry(crate::version::split_cpv(first).0)
                    .or_default();
                py_str_set_update(selected, &entry.selected);
                py_str_set_update(protected, &entry.protected);
            }
            pkgmap = unordered
                .into_values()
                .map(|(selected, protected)| UnmergePkgMapEntry {
                    selected: selected.iter().cloned().collect(),
                    protected: protected.iter().cloned().collect(),
                })
                .collect();
        }
        let version_of = |cpv: &str| -> String {
            let version = crate::version::split_cpv(cpv).1.unwrap_or_default();
            version
                .strip_suffix("-r0")
                .map(str::to_string)
                .unwrap_or(version)
        };
        let (syslist, sys_virt_map) = self.unmerge_syslist();
        let mut unmerge_order: Vec<String> = Vec::new();
        for entry in &pkgmap {
            if entry.selected.is_empty() {
                continue;
            }
            unmerge_order.extend(entry.selected.iter().cloned());
            let cp = crate::version::split_cpv(&entry.selected[0]).0;
            let mut selected = entry.selected.clone();
            selected.sort_by(|left, right| crate::version::cpv_cmp(left, right));
            let mut protected: Vec<String> = entry
                .protected
                .iter()
                .filter(|cpv| !all_selected.contains(cpv))
                .cloned()
                .collect();
            protected.sort_by(|left, right| crate::version::cpv_cmp(left, right));
            protected.dedup();
            let mut omitted: Vec<String> = self
                .installed
                .cpv_all()
                .into_iter()
                .filter(|cpv| crate::version::split_cpv(cpv).0 == cp)
                .filter(|cpv| {
                    !selected.contains(cpv)
                        && !protected.contains(cpv)
                        && !all_selected.contains(cpv)
                })
                .collect();
            omitted.sort_by(|left, right| crate::version::cpv_cmp(left, right));
            // unmerge.py:501-521.
            if protected.is_empty() && omitted.is_empty() && syslist.contains(&cp) {
                let cp_info = match sys_virt_map.get(&cp) {
                    Some(virt_cp) => format!("'{cp}' ({virt_cp})"),
                    None => format!("'{cp}'"),
                };
                err.push_str(&format!(
                    "\n\n!!! {cp_info} is part of your system profile.\n"
                ));
                err.push_str("!!! Unmerging it may be damaging to your system.\n\n");
            }
            if quiet {
                out.push_str(&format!("{cp}: "));
            } else {
                out.push_str(&format!("\n {cp}\n"));
            }
            for (kind, list) in [
                ("selected", &selected),
                ("protected", &protected),
                ("omitted", &omitted),
            ] {
                if !quiet {
                    out.push_str(&format!("{:>14}", format!("{kind}: ")));
                }
                if list.is_empty() {
                    out.push_str("none ");
                } else {
                    for cpv in list {
                        out.push_str(&version_of(cpv));
                        out.push(' ');
                    }
                }
                if !quiet {
                    out.push('\n');
                }
            }
            if quiet {
                out.push('\n');
            }
        }
        out.push_str(&format!(
            "\nAll selected packages: {}\n",
            all_selected
                .iter()
                .map(|cpv| format!("={cpv}"))
                .collect::<Vec<_>>()
                .join(" ")
        ));
        // writemsg_level at the default level and noiselevel 0 (:558-569).
        noise.writemsg(
            &mut out,
            "\n>>> 'Selected' packages are slated for removal.\n",
            0,
        );
        noise.writemsg(
            &mut out,
            ">>> 'Protected' and 'omitted' packages will not be removed.\n\n",
            0,
        );
        UnmergeDisplay {
            stdout: out,
            stderr: err,
            selected: unmerge_order,
        }
    }
}
