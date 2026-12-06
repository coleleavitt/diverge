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
