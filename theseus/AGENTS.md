# Rules for parity workers

This file is the memory loop: every theseus worker reads it at the start of
every run. An engineer's review rejection is added under "Notes from review"
right away; the rules curator later groups the notes into "Rules learned from
review", which an engineer approves. The repository's own `AGENTS.md` and
`CLAUDE.md` still apply.

- Portage (`research/portage/`) is the definition of correct. Never edit it,
  and never change diverge to what seems right: match Portage's output.
- Read the Portage code for a step before changing diverge; never guess its
  behavior. `_emerge/depgraph.py`, `_emerge/main.py`, `portage/dep/`,
  `portage/versions.py` and `portage/tests/resolver/` are where to look.
- Fix the class of input, not the repro. No code in `src/` may test for
  package names, versions or flags taken from your repro.
- Fixes belong in `src/`. `examples/theseus_adapter.rs` only turns
  diverge's answers into text; change it only when it misreports what diverge
  decided, never to paper over a difference.
- Do not delete or weaken a test or an assertion to make it pass. Add a test
  next to the behavior you fix, citing the upstream Portage test or source.
- The harness owns `tests/fixtures/theseus/`.
- diverge refuses config paths that resolve outside the configured root on
  purpose (security rule); the harness copies those files into the fixture
  root. Do not loosen that check.
- When matching Portage is impossible or the difference is a deliberate
  decision, propose an exemption with the reason instead of a workaround; an
  engineer decides.

## Rules learned from review
- Model blocker handling on Portage's _validate_blockers exactly: a weak blocker on an installed package nothing replaces schedules an [uninstall] unless a strong blocker or a required set still needs that package; drop the blockers of installed packages being replaced; skip !atom matches in the owner's own slot; ignore blockers of --onlydeps argument packages. The port has diverged on each of these.
- Never backtrack to an older or installed version where Portage doesn't. Unsolvable blockers stay unsolved and the resolution fails. A dep that fails only on its USE deps (its USE-less form selects a package) records no 'missing dependency' backtrack. Several fixes came from the port backtracking where Portage just reports the failure.
- When backtracking runs out, report what Backtracker.get_best_run picks: the deepest terminal attempt, or the root run if there is none. _feedback_missing_dep steps are non-terminal and every other feedback kind is terminal. Decide this from how the attempts were reached, never from the kind of the last failure, and apply it on every failure path (Unsatisfied and Blocked alike). Keep each outcome's own chain and missing_parent, and keep the backtrack counter (e.g. 0/20) identical. Reviewers rejected fixes that keyed on the failure kind.
- When choosing which failure to report, check a package's unselectable atoms before the sibling atoms that do select something (depgraph._minimize_children). Otherwise the port reports a different failure than Portage.
- Only stop backtracking for autounmask when the run that just finished recorded an autounmask change. This is need_config_change -> _have_autounmask_changes: USE, unstable keywords, p_mask and license changes, plus the --autounmask-backtrack check. Never base the halt on state carried over from other runs, such as accumulated use_overrides, because a rerun would then skip a backtrack Portage still takes.
- Port the Portage mechanism itself, not a condition that happens to make the failing test pass. Cite the Portage function in the code comment, and say why each call site is classified the way it is. Keep one version of each rule, not two overlapping variables. Fixes built on guessed conditions were rejected because they broke the cases they didn't cover.
- Tests for a ported mechanism must cover every case the mechanism tells apart, not just the plain one. Examples: a root failure that is not a missing dep, a terminal step before a missing-dep step, and the reviewer's counter-example. Each test cites the Portage function. Reviewers rejected fixes that only covered the plain case.
- Validate metadata against the package's EAPI the way Portage does (Package._validate_deps, Atom eapi checks, IUSE defaults in EAPI 0) and mask the package if anything is invalid. Never strip or quietly accept syntax newer than the EAPI, because Portage masks those ebuilds.
- Derive option defaults and implications from Portage, not from which flags were passed. Examples: create_depgraph_params ('selective' for --noreplace/--reinstall, dropped by --selective=n), dynamic deps on unless --dynamic-deps=n, --autounmask-keep-* removing autounmask levels, and --pretend with --fetchonly/--fetch-all-uri skipping display(). The port has missed implicit defaults several times.
- Pick || ( ) choices the way dep_zapdeps does: promote the choice that upgrades a shared package, and when nothing is selectable prefer the choice whose packages are installed. Never default to the first listed choice, because the choice changes both the result and the error report.
- Selecting a package for an atom must follow _wrapped_select_pkg_highest_available_imp. Don't fall back to a lower version or the installed package when the highest visible ebuild fails the atom's USE deps in a way a USE change can fix. Outside selective mode, arguments never fall back to installed packages, because Portage reinstalls arguments.
- Autounmask records each change (keywords in _needed_unstable_keywords, USE in _needed_use_config_changes) as soon as the package is selected, and keeps resolving. Report those changes even when the relaxed resolution still fails.
- Unsatisfied-dependency output must follow _show_unsatisfied_dep's branches. Print the masked_packages report (show_masked_packages + show_mask_docs) when every match is masked, and the 'built with USE flags' report when only USE deps fail, each with the '(dependency required by ...)' chain. Print the bare 'no ebuilds to satisfy' only when nothing matches.
- Send each piece of output to the same stream as emerge: the merge header and spinner go to stdout; errors, suggestions and reports go to stderr. Misspell suggestions use difflib ranking, not the port's own distance.
- On option errors, exit 2 and print argparse's full wrapped emerge usage plus argparse's or Portage's exact error text on stderr. PYTHONHASHSEED=0 makes the usage text stable, so match it exactly; no exemption is needed.
- Render the merge list like resolver/output.py Display at every verbosity: attribute columns (N/S/R/U/D, keyword mask), old versions, and the _create_use_string USE string with its trailing space. Print counters only at verbosity 3.
- Copy Portage's parsing semantics exactly, including edge cases. Example: vercmp returns None when ver_regexp fails, takes the identical-string shortcut, and Python's `$` matches before a trailing newline. A looser parser makes the port answer where Portage refuses.
- Break dependency cycles in Portage's DepPrioritySatisfiedRange order: try soft edges (build-time deps already satisfied by installed packages) before declaring a circular dependency.
- Before depclean/prune/unmerge/deselect, run emerge's own pre-checks: expand targets against the installed db, abort on an ambiguous short name, and abort on an empty @world where emerge does. These aborts print only to stderr.

## Notes from review
- T137: Rejected: the halt is built on carried-over state and a guessed condition. 1. The halt in src/depgraph.rs (`may_backtrack` in resolve_core) treats "this pass selected a cpv that is a key in `self.params.use_overrides`" as "this run recorded a USE change". `use_overrides` is the set of changes gathered from earlier runs. The review rule says not to base the halt on that. Selecting such a package does not mean this pass needed the change. Counter-example: top-2 has a missing dependency, and top-1 pulls cat/lib through a plain `cat/lib` atom with no [gtk]. lib is in the overrides only because some other parent needs gtk. Portage's run records no USE change there (`_have_autounmask_changes` is false), so it keeps backtracking. This gate stops it. Fix: record the change in the pass itself. When a dependency atom's USE requirements are met only because of an override (the atom fails against the package's USE without the override, as in `_needed_use_config_changes`), set a flag or add the cpv to a list on `SearchTrace`. Gate `may_backtrack` on that list, plus --autounmask-backtrack. Add a test for the counter-example above: a plain atom pulls an overridden package in a pass that still backtracks. 2. In GraphBuilder, `kinds.sort_by_key(portage_add_order)` runs only when some atom is unselectable. `_add_pkg_deps` always adds RDEPEND, PDEPEND, DEPEND, BDEPEND in that order. Either sort unconditionally, or explain in the comment, citing Portage, why the order is not visible when every atom is selectable. As written, it is a condition chosen to avoid side effects, not the Portage mechanism. The dependency-order tests and the counter-example test are good; keep them.
