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
- When a resolution fails after backtracking, report the failure Portage reports, which is usually the first run's. Check a package's unselectable atoms before the sibling atoms that select something (depgraph._minimize_children), and keep the backtrack counter (e.g. 0/20) identical.
- Validate metadata against the package's EAPI the way Portage does (Package._validate_deps, Atom eapi checks, IUSE defaults in EAPI 0) and mask the package if anything is invalid. Never strip or quietly accept syntax newer than the EAPI, because Portage masks those ebuilds.
- Derive option defaults and implications from Portage, not from which flags were passed. Examples: create_depgraph_params ('selective' for --noreplace/--reinstall, dropped by --selective=n), dynamic deps on unless --dynamic-deps=n, --autounmask-keep-* removing autounmask levels. The port has missed implicit defaults several times.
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
- T101: The diagnosis is right, but the fix guesses instead of porting Backtracker.get_best_run. In lib/_emerge/resolver/backtracking.py, get_best_run starts from the root node and replaces it with the deepest node that has node.terminal set. _feedback_missing_dep creates nodes with terminal=False. The other feedback kinds (slot conflicts, runtime_pkg_mask, needed USE/keyword changes, etc.) keep the default terminal=True. So after backtracking runs out, _backtrack_depgraph reruns with the parameters of the deepest terminal node, or with the root's if there is none, and shows whatever that run reports. The new branch in src/depgraph.rs resolve_core (`attempt > 0 && failure is Unsatisfied && first_missing_failure`) keys on what kind the last failure was, not on how the attempts were reached. That gives the wrong answer in two cases: (a) A terminal backtrack step (e.g. a slot-conflict mask) comes before the missing-dep step. Portage then shows that deeper terminal run, but the port returns the first run. (b) The first run failed for some reason other than a missing dependency, and every later step was a missing-dep step. Portage shows the root run's problem, but the port falls through to the last attempt. What to change: for each backtrack attempt in resolve_core, record its depth and whether it is terminal (missing-dependency feedback is non-terminal; every other feedback kind is terminal). When backtracking is exhausted, return the outcome of the deepest terminal attempt, or of the first run if there is none. Do this whatever the failure kind is, and keep each outcome's own chain and missing_parent. Cite get_best_run and _feedback_missing_dep in the comment. Add tests for at least the plain case already covered and one case where the first run's failure is not a missing dependency. If the port has a backtrack path with terminal feedback, also add a case where a terminal step comes before the missing-dep step.
