//! `depgraph._show_slot_collision_notice` (`_emerge/depgraph.py:1727-1787`):
//! the slot conflict report `display_problems` writes first, from the
//! [`crate::slot_conflict`] handler's typed results.

use std::collections::BTreeSet;

use crate::cli::EmergeRequest;
use crate::dbapi::PackageDb;
use crate::depgraph::ResolveParams;
use crate::session::{Session, package_repr, pkg_use_display_with};
use crate::slot_conflict::{
    ArgumentParent,
    ConflictGraph,
    ConflictParent,
    ConflictReport,
    Explanation,
    HandlerOptions,
    PackageInstance,
    ParentLine,
    PulledInBy,
};

/// The handler's results for `graph`, with the `--exclude` and
/// `--useoldpkg-atoms` matches its need_rebuild check reads
/// (`excluded_pkgs` / `useoldpkg_atoms.findAtomForPackage`).
pub(crate) fn conflict_report(
    session: &Session,
    request: &EmergeRequest,
    graph: &ConflictGraph,
) -> ConflictReport {
    let mut graph = graph.clone();
    for (package, info) in &mut graph.packages {
        info.excluded =
            session.package_matches_option_atoms(&package.cpv, &request.options.exclude);
        info.useoldpkg =
            session.package_matches_option_atoms(&package.cpv, &request.options.useoldpkg_atoms);
    }
    let options = &request.options;
    crate::slot_conflict::explain(
        &graph,
        HandlerOptions {
            verbose_conflicts: options.verbose_conflicts,
            usepkgonly: options.usepkgonly,
            newuse: options.newuse,
            update: options.update,
        },
    )
}

/// `_show_slot_collision_notice`'s stderr: `handler.get_conflict()`, then
/// the explanation, or (unless --quiet) the package.mask advice with the
/// --backtrack hint for a run that could not backtrack. The merge list it
/// shows first (`_show_merge_list`) is the caller's.
pub(crate) fn render_slot_collision_notice(
    session: &Session,
    request: &EmergeRequest,
    params: &ResolveParams,
    graph: &ConflictGraph,
) -> String {
    let report = conflict_report(session, request, graph);
    // The packages the depgraph chose from, binary packages included.
    let available = session.resolver_available(request);
    let mut out = render_conflict(session, &available, request, params, graph, &report);
    if let Some(explanation) = &report.explanation {
        out.push_str(&render_explanation(explanation));
        return out;
    }
    if request.options.quiet.is_yes() {
        return out;
    }
    let mut msg = String::from(
        "It may be possible to solve this problem by using package.mask to prevent one of \
         those packages from being selected. However, it is also possible that conflicting \
         dependencies exist such that they are impossible to satisfy simultaneously.  If such \
         a conflict exists in the dependencies of two different packages, then those packages \
         can not be installed simultaneously.",
    );
    // `if not self._dynamic_config._allow_backtracking and (backtrack_opt is
    // None or (backtrack_opt > 0 and backtrack_opt < 30))`.
    let backtrack = request.options.backtrack;
    let allow_backtracking = graph.allow_backtracking && backtrack != Some(0);
    if !allow_backtracking && backtrack.is_none_or(|limit| limit > 0 && limit < 30) {
        msg.push_str(
            " You may want to try a larger value of the --backtrack option, such as \
             --backtrack=30, in order to see if that will solve this conflict automatically.",
        );
    }
    for line in textwrap(&msg, 70) {
        out.push_str(&line);
        out.push('\n');
    }
    out.push('\n');
    let msg = "For more information, see MASKED PACKAGES section in the emerge man page or \
               refer to the Gentoo Handbook.";
    for line in textwrap(msg, 70) {
        out.push_str(&line);
        out.push('\n');
    }
    out.push('\n');
    out
}

/// `str(pkg)` with `pkg_use_display(pkg, myopts, modified_use=...)`.
fn package_with_use(
    session: &Session,
    available: &PackageDb,
    request: &EmergeRequest,
    params: &ResolveParams,
    graph: &ConflictGraph,
    package: &PackageInstance,
) -> String {
    let repr = package_repr(
        session,
        available,
        &package.cpv,
        package.installed,
        !package.installed,
    );
    let metadata = if package.installed {
        session.installed.metadata(&package.cpv)
    } else {
        available.metadata(&package.cpv)
    };
    let use_display = match (metadata, graph.packages.get(package)) {
        (Some(metadata), Some(info)) => pkg_use_display_with(
            session,
            params,
            &package.cpv,
            metadata,
            &info.candidate.use_enabled,
            request.options.alphabetical,
        ),
        _ => String::new(),
    };
    format!("{repr} {use_display}")
}

/// `get_conflict()`: the text `_prepare_conflict_msg_and_check_for_specificity`
/// builds (`_emerge/resolver/slot_collision.py:241-726`).
fn render_conflict(
    session: &Session,
    available: &PackageDb,
    request: &EmergeRequest,
    params: &ResolveParams,
    graph: &ConflictGraph,
    report: &ConflictReport,
) -> String {
    let indent = "  ";
    let mut msg = String::from(
        "\n!!! Multiple package instances within a single package slot have been pulled\n\
         !!! into the dependency graph, resulting in a slot conflict:\n\n",
    );
    for section in &report.sections {
        msg.push_str(&section.slot_atom);
        msg.push_str("\n\n");
        for package in &section.packages {
            msg.push_str(indent);
            msg.push_str(&package_with_use(
                session,
                available,
                request,
                params,
                graph,
                &package.package,
            ));
            match &package.pulled_in_by {
                PulledInBy::NoParents => msg.push_str(" (no parents)\n"),
                PulledInBy::Parents {
                    lines,
                    omitted,
                    selected,
                } => {
                    msg.push_str(" pulled in by\n");
                    for line in lines {
                        render_parent_line(
                            session, available, request, params, graph, &mut msg, line,
                        );
                    }
                    if *selected == 0 {
                        msg.push_str(&format!(
                            "{indent}{indent}(no parents that aren't satisfied by other packages in this slot)\n"
                        ));
                    }
                    if *omitted > 0 {
                        let problems = if *selected > 1 { "problems" } else { "problem" };
                        msg.push_str(&format!(
                            "{indent}{indent}(and {omitted} more with the same {problems})\n"
                        ));
                    }
                }
            }
            msg.push('\n');
        }
    }
    if report.any_omitted_parents {
        msg.push_str(
            "NOTE: Use the '--verbose-conflicts' option to display parents omitted above\n",
        );
    }
    if !report.need_rebuild.is_empty() {
        msg.push_str(
            "\n!!! The slot conflict(s) shown above involve package(s) which may need to\n\
             !!! be rebuilt in order to solve the conflict(s). However, the following\n\
             !!! package(s) cannot be rebuilt for the reason(s) shown:\n\n",
        );
        for (package, reason) in &report.need_rebuild {
            let repr = package_repr(
                session,
                available,
                &package.cpv,
                package.installed,
                !package.installed,
            );
            msg.push_str(&format!("{indent}{repr}: {reason}\n"));
        }
        msg.push('\n');
    }
    msg.push('\n');
    msg
}

/// One parent under "pulled in by": `f"{atom} (Argument)"`, or
/// `f"{atom_str} required by {parent} {use_display}"` and the `^` marker
/// line under the parts `highlight_violations` colored.
fn render_parent_line(
    session: &Session,
    available: &PackageDb,
    request: &EmergeRequest,
    params: &ResolveParams,
    graph: &ConflictGraph,
    msg: &mut String,
    line: &ParentLine,
) {
    let indent = "    ";
    match line {
        ParentLine::AtomArg { atom } => msg.push_str(&format!("{indent}{atom} (Argument)\n")),
        ParentLine::Atom { segments, parent } => {
            let parent = match parent {
                ConflictParent::Package(package) => {
                    package_with_use(session, available, request, params, graph, package)
                }
                // `use_display = ""` for a SetArg, whose str is its `arg`.
                ConflictParent::Argument(argument @ ArgumentParent::Set(_))
                | ConflictParent::Argument(argument @ ArgumentParent::Atom(_)) => {
                    format!("{} ", argument.arg())
                }
            };
            let mut atom_str = String::new();
            let mut colored: BTreeSet<usize> = BTreeSet::new();
            for (text, bad) in segments {
                let start = atom_str.chars().count();
                atom_str.push_str(text);
                if *bad {
                    colored.extend(start..start + text.chars().count());
                }
            }
            let cur_line = format!("{atom_str} required by {parent}\n");
            let marker: String = (0..cur_line.chars().count())
                .map(|index| if colored.contains(&index) { '^' } else { ' ' })
                .collect();
            msg.push_str(indent);
            msg.push_str(&cur_line);
            msg.push_str(indent);
            msg.push_str(&marker);
            msg.push('\n');
        }
    }
}

/// `get_explanation()` (`_emerge/resolver/slot_collision.py:728-784`).
fn render_explanation(explanation: &Explanation) -> String {
    match explanation {
        Explanation::Unspecific => {
            "!!! Enabling --newuse and --update might solve this conflict.\n\
             !!! If not, it might help emerge to give a more specific suggestion.\n\n"
                .to_string()
        }
        Explanation::Solutions {
            several_conflicts,
            one_solution,
            changes,
        } => {
            let mut msg = String::from(if *several_conflicts {
                "It might be possible to solve these slot collisions\n"
            } else {
                "It might be possible to solve this slot collision\n"
            });
            msg.push_str(if *one_solution {
                "by applying all of the following changes:\n"
            } else {
                "by applying one of the following solutions:\n"
            });
            let print_change = |change: &crate::slot_conflict::UseChangeSet, indent: &str| {
                let mut text = String::new();
                for (package, flags) in change {
                    let flags: Vec<String> = flags
                        .iter()
                        .map(|(flag, enabled)| {
                            if *enabled {
                                format!("+{flag}")
                            } else {
                                format!("-{flag}")
                            }
                        })
                        .collect();
                    text.push_str(&format!(
                        "{indent}- {} (Change USE: {})\n",
                        package.cpv,
                        flags.join(" ")
                    ));
                }
                text.push('\n');
                text
            };
            if changes.len() == 1 {
                msg.push_str(&print_change(&changes[0], "   "));
            } else {
                for change in changes {
                    msg.push_str("  Solution: Apply all of:\n");
                    msg.push_str(&print_change(change, "     "));
                }
            }
            msg
        }
    }
}

/// Python's `textwrap.wrap(text, width)` for text without long words: the
/// words and the whitespace between them are kept as written, whitespace
/// is dropped at the start and end of each line.
pub(crate) fn textwrap(text: &str, width: usize) -> Vec<String> {
    let mut chunks: Vec<&str> = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let space = rest.starts_with(' ');
        let end = rest
            .find(|c: char| (c == ' ') != space)
            .unwrap_or(rest.len());
        chunks.push(&rest[..end]);
        rest = &rest[end..];
    }
    let mut lines = Vec::new();
    let mut line = String::new();
    for chunk in chunks {
        let space = chunk.starts_with(' ');
        if line.len() + chunk.len() > width && !line.is_empty() {
            lines.push(line.trim_end().to_string());
            line.clear();
        }
        if space && line.is_empty() {
            continue;
        }
        line.push_str(chunk);
    }
    let line = line.trim_end();
    if !line.is_empty() {
        lines.push(line.to_string());
    }
    lines
}
