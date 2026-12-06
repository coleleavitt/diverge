# DOCS KNOWLEDGE BASE

## OVERVIEW

`docs/` is the durable map between upstream Portage behavior, Rust test coverage, and repo verification policy.

## WHERE TO LOOK

| Task | Location | Notes |
| --- | --- | --- |
| Upstream test map | `portage-test-inventory.md` | Canonical status for 239 upstream Python test files. |
| Test workflow | `testing-spec.md` | Fixture rules, porting workflow, coverage gate. |

## CONVENTIONS

- Keep `portage-test-inventory.md` synchronized with implemented parity tests.
- Use `todo`, `ported-representative`, or `ported-complete` deliberately.
- If coverage numbers are recorded, update them only after running `cargo llvm-cov --workspace --all-targets --summary-only`.
- Keep remaining-gap text honest: separate implemented action dispatch from true drop-in Portage parity.
- Refer to concrete files and commands, not broad roadmap claims.
- `testing-spec.md` should describe workflow and acceptance criteria, not transient implementation notes.

## ANTI-PATTERNS

- Do not mark upstream tests complete because adjacent behavior exists.
- Do not copy upstream GPL test bodies verbatim into docs or Rust tests.
- Do not claim full drop-in replacement while `research/portage` gaps remain.
- Do not let docs drift from the command gate in root `CLAUDE.md` / `AGENTS.md`.

## COMMANDS

```bash
cargo test --workspace --all-targets
cargo llvm-cov --workspace --all-targets --summary-only
```
