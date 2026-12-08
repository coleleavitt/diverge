//! The unmerge action's pretend path: `_emerge/actions.py`
//! `expand_set_arguments` and `action_uninstall`, and `_emerge/unmerge.py`
//! `_unmerge_display`.

use std::collections::BTreeMap;
use std::path::Path;

use crate::cli::EmergeRequest;
use crate::session::*;

impl Session {
    /// The pretend unmerge action, following the path `run_action` takes for
    /// "unmerge" (`_emerge/actions.py`):
    ///
    /// 1. `expand_set_arguments`: the bare words "system" and "world" become
    ///    `@system`/`@world`; each `@set` argument is checked in argument
    ///    order (`s == "installed"` first ewarns, textwrap 57, about bug
    ///    #387059), and a set whose `supportsOperation("unmerge")` is false
    ///    writes "<prog>: the given set 's' does not support unmerge
    ///    operations" on stderr and makes the run return 1 after the loop.
    ///    Sets diverge cannot evaluate return `None` (the caller keeps the
    ///    general path).
    /// 2. `action_uninstall` checks every argument before calling unmerge:
    ///    `is_valid_package_atom(x, allow_repo=True)`, or (`ignore_missing_eq`
    ///    for "unmerge") `is_valid_package_atom("=" + x)`, which `dep_expand`
    ///    turns into "=x" ("Missing '=' prefix is allowed for backward
    ///    compatibility"); `AmbiguousPackageName` aborts with the list of
    ///    names, a USE conditional aborts with "contains a conditional which
    ///    is not allowed", anything else aborts with "'x' is not a valid
    ///    package atom." (each status 1, nothing on stdout). A `cat/pkg`
    ///    wildcard argument stands for the installed cps it matches, in vardb
    ///    directory order (`vardbapi.cp_all` over `listdir`, unsorted), with
    ///    the rest of the atom kept; one matching nothing drops out. When
    ///    arguments were given but none is left (`files and not
    ///    valid_atoms`), it returns 1 silently.
    /// 3. The "This action can remove important packages!" ewarn (textwrap
    ///    72, skipped under --quiet), then unmerge.py `unmerge(...,
    ///    ordered=True)`, whose `_unmerge_display` prints the report and
    ///    returns 1 when nothing is selected, while `unmerge` stops after the
    ///    display under --pretend.
    ///
    /// `_unmerge_display` for "unmerge":
    /// - no arguments: "<prog> unmerge can only be used with specific package
    ///   names", status 1;
    /// - the ">>> These are the packages that would be unmerged:" header
    ///   (--pretend, not --quiet);
    /// - one pkgmap entry per argument, in argument order (`ordered`), whose
    ///   `selected` set is every `vartree.dbapi.match(x)`; an argument matching
    ///   nothing prints "--- Couldn't find 'x' to unmerge." on stderr (the
    ///   `null/` of a short name dep_expand could not place is stripped);
    /// - no selected package: ">>> No packages selected for removal by
    ///   unmerge", status 1;
    /// - `all_selected` is the union of every entry's `selected` set; an
    ///   entry's `omitted` holds the other installed versions of its cp
    ///   (`vartree.dep_match(cp)`) that are in no entry's selection;
    /// - each entry prints its cp and the selected/protected/omitted versions
    ///   sorted by version, `(mytype + ": ").rjust(14)` labels, "none " when
    ///   empty (under --quiet: "cp: " and the three lists on one line);
    /// - "All selected packages:" joins `all_selected` in CPython set order
    ///   ([`crate::pyset`]), then the 'Selected'/'Protected' legend unless
    ///   --quiet.
    pub(crate) fn unmerge_pretend_streams(
        &self,
        request: &EmergeRequest,
    ) -> Option<(String, String, bool)> {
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
                let warning = "The @installed set is not recommended when updating packages \
                               because it will often introduce unsolved blocker conflicts. \
                               Please refer to bug #387059 for details.";
                for line in python_textwrap(warning, 57) {
                    stderr.push_str(&format!(" * {line}\n"));
                }
            }
            stderr.push_str(&format!(
                "{program}: the given set '{set}' does not support unmerge operations\n"
            ));
            set_failed = true;
        }
        if set_failed {
            return Some((stdout, stderr, true));
        }

        let valid_atoms = match self.uninstall_arguments(&files, true) {
            UninstallArguments::Atoms(atoms) => atoms,
            UninstallArguments::Abort(problem) => {
                stderr.push_str(&problem);
                return Some((stdout, stderr, true));
            }
            UninstallArguments::Unported => return None,
        };

        if !quiet {
            let warning = format!(
                "This action can remove important packages! In order to be safer, use \
                 `{program} -pv --depclean <atom>` to check for reverse dependencies before \
                 removing packages."
            );
            for line in python_textwrap(&warning, 72) {
                stderr.push_str(&format!(" * {line}\n"));
            }
        }
        if valid_atoms.is_empty() {
            stdout.push_str(&format!(
                "\n{program} unmerge can only be used with specific package names\n\n"
            ));
            return Some((stdout, stderr, true));
        }
        let mut entries: Vec<Vec<String>> = Vec::new();
        let mut selected: Vec<String> = Vec::new();
        for target in &valid_atoms {
            let expanded = self.expand_installed_short_name(target);
            let matched = self.installed.match_str(&expanded).unwrap_or_default();
            if matched.is_empty() {
                stderr.push_str(&format!("\n--- Couldn't find '{expanded}' to unmerge.\n"));
                continue;
            }
            // A package an earlier argument already selected is not selected
            // again (it stays in `all_selected` only once).
            let fresh: Vec<String> = matched
                .into_iter()
                .filter(|cpv| !selected.contains(cpv))
                .collect();
            selected.extend(fresh.iter().cloned());
            entries.push(fresh);
        }
        let (preview, problems) = self.unmerge_preview_with_header(&entries, true, quiet, pretend);
        stdout.push_str(&preview);
        stderr.push_str(&problems);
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
        for (index, cpv) in entries.iter().flatten().enumerate() {
            stdout.push_str(&format!(
                ">>> Unmerging ({} of {total}) {cpv}...\n",
                index + 1
            ));
            match self.unmerge_action_with_deselect(&[format!("={cpv}")], deselect) {
                Ok(removed) => removed_any |= !removed.is_empty(),
                Err(error) => {
                    stderr.push_str(&format!("!!! {error}\n"));
                    return Some((stdout, stderr, true));
                }
            }
        }
        if removed_any {
            stdout.push_str(&self.post_emerge_report(request, true));
        }
        Some((stdout, stderr, false))
    }

    /// The preview `unmerge` prints under --pretend (_emerge/unmerge.py
    /// `_unmerge_display`). `entries` holds one pkgmap entry per argument,
    /// each with the cpvs it selects: one "=cpv" each for depclean, every
    /// vardb match not selected earlier for the unmerge action.
    /// `_unmerge_display`; the "These are the packages that would be
    /// unmerged" header only under --pretend (`header`).
    pub(crate) fn unmerge_preview_with_header(
        &self,
        entries: &[Vec<String>],
        ordered: bool,
        quiet: bool,
        header: bool,
    ) -> (String, String) {
        let mut out = String::new();
        let mut err = String::new();
        if !quiet && header {
            out.push_str("\n>>> These are the packages that would be unmerged:\n");
        }
        let cpvs: Vec<String> = entries.iter().flatten().cloned().collect();
        let mut all_selected = crate::pyset::str_set_order(&cpvs);
        // _unmerge_display: with `unmerge_action != "clean" and
        // root_config.root == "/"` (RootConfig.root is settings["EROOT"], so
        // under PORTAGE_OVERRIDE_EPREFIX=<tree> it is the tree path and
        // nothing is protected; checked against the legacy with an unneeded
        // installed sys-apps/portage, which it selects for removal), a
        // package matching PORTAGE_PACKAGE_ATOM
        // (sys-apps/portage) is moved from "selected" to "protected" (and
        // out of all_selected) after an eerror saying Portage won't unmerge
        // itself. That is the only way protected fills for depclean's
        // "=cpv" arguments. (The same block also protects the package that
        // owns the running Python interpreter, which diverge does not have.)
        let live_root = self.eroot == Path::new("/");
        let protected: Vec<String> = if live_root {
            cpvs.iter()
                .filter(|cpv| {
                    crate::version::split_cpv(cpv).0 == crate::depgraph::PORTAGE_PACKAGE_ATOM
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        for cpv in &protected {
            let message = format!(
                "Not unmerging package {cpv} since there is no valid reason for Portage to unmerge itself."
            );
            for line in python_textwrap(&message, 75) {
                err.push_str(&format!(" * {line}\n"));
            }
        }
        all_selected.retain(|cpv| !protected.contains(cpv));
        if all_selected.is_empty() {
            // unmerge.py _unmerge_display writes this line with
            // portage.writemsg_stdout(...) at the default noiselevel 0. The
            // "Couldn't find" lines use portage.writemsg(..., noiselevel=-1)
            // and stay under --quiet.
            NoiseLimit::from_quiet(quiet).writemsg(
                &mut out,
                "\n>>> No packages selected for removal by unmerge\n",
                0,
            );
            return (out, err);
        }
        // pkgmap: one entry per argument; unordered, merged per cp in sorted
        // order.
        let mut pkgmap: Vec<(String, Vec<String>)> = Vec::new();
        if ordered {
            for entry in entries.iter().filter(|entry| !entry.is_empty()) {
                pkgmap.push((crate::version::split_cpv(&entry[0]).0, entry.clone()));
            }
        } else {
            let mut by_cp: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for cpv in &cpvs {
                by_cp
                    .entry(crate::version::split_cpv(cpv).0)
                    .or_default()
                    .push(cpv.clone());
            }
            pkgmap.extend(by_cp);
        }
        let version_of = |cpv: &str| -> String {
            let version = crate::version::split_cpv(cpv).1.unwrap_or_default();
            version
                .strip_suffix("-r0")
                .map(str::to_string)
                .unwrap_or(version)
        };
        for (cp, selected) in &pkgmap {
            let mut selected = selected.clone();
            selected.retain(|cpv| !protected.contains(cpv));
            if selected.is_empty() {
                continue;
            }
            selected.sort_by(|left, right| crate::version::cpv_cmp(left, right));
            let mut entry_protected: Vec<String> = protected
                .iter()
                .filter(|cpv| crate::version::split_cpv(cpv).0 == *cp)
                .cloned()
                .collect();
            entry_protected.sort_by(|left, right| crate::version::cpv_cmp(left, right));
            let mut omitted: Vec<String> = self
                .installed
                .cpv_all()
                .into_iter()
                .filter(|cpv| crate::version::split_cpv(cpv).0 == *cp)
                .filter(|cpv| {
                    !selected.contains(cpv)
                        && !entry_protected.contains(cpv)
                        && !all_selected.contains(cpv)
                })
                .collect();
            omitted.sort_by(|left, right| crate::version::cpv_cmp(left, right));
            if quiet {
                out.push_str(&format!("{cp}: "));
            } else {
                out.push_str(&format!("\n {cp}\n"));
            }
            for (kind, list) in [
                ("selected", &selected),
                ("protected", &entry_protected),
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
        if !quiet {
            out.push_str("\n>>> 'Selected' packages are slated for removal.\n");
            out.push_str(">>> 'Protected' and 'omitted' packages will not be removed.\n\n");
        }
        (out, err)
    }
}
