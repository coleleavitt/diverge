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

## Notes from review
- T101: The diagnosis is right, but the fix guesses instead of porting Backtracker.get_best_run. In lib/_emerge/resolver/backtracking.py, get_best_run starts from the root node and replaces it with the deepest node that has node.terminal set. _feedback_missing_dep creates nodes with terminal=False. The other feedback kinds (slot conflicts, runtime_pkg_mask, needed USE/keyword changes, etc.) keep the default terminal=True. So after backtracking runs out, _backtrack_depgraph reruns with the parameters of the deepest terminal node, or with the root's if there is none, and shows whatever that run reports. The new branch in src/depgraph.rs resolve_core (`attempt > 0 && failure is Unsatisfied && first_missing_failure`) keys on what kind the last failure was, not on how the attempts were reached. That gives the wrong answer in two cases: (a) A terminal backtrack step (e.g. a slot-conflict mask) comes before the missing-dep step. Portage then shows that deeper terminal run, but the port returns the first run. (b) The first run failed for some reason other than a missing dependency, and every later step was a missing-dep step. Portage shows the root run's problem, but the port falls through to the last attempt. What to change: for each backtrack attempt in resolve_core, record its depth and whether it is terminal (missing-dependency feedback is non-terminal; every other feedback kind is terminal). When backtracking is exhausted, return the outcome of the deepest terminal attempt, or of the first run if there is none. Do this whatever the failure kind is, and keep each outcome's own chain and missing_parent. Cite get_best_run and _feedback_missing_dep in the comment. Add tests for at least the plain case already covered and one case where the first run's failure is not a missing dependency. If the port has a backtrack path with terminal feedback, also add a case where a terminal step comes before the missing-dep step.
