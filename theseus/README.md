# theseus on diverge

[theseus](../../../../WebstormProjects/theseus) (`~/WebstormProjects/theseus`)
shadows a port against its legacy implementation, fingerprints each case's
first divergence without keeping the case, groups fingerprints into bugs, and
gives each bug to a coding agent in its own git worktree. A fix merges only
when its repro diverges on the build the worker started from, matches on its
branch, every earlier repro (`tests/fixtures/theseus/`) still matches, and
`cargo test` passes. After the merge, the fingerprint has to vanish from fresh
traffic while main-without-the-fix still shows it.

Here the legacy is **real Portage emerge** (`research/portage/`) and the port
is **diverge**.

| piece | file |
|---|---|
| target (build, test, cases, adapters) | `theseus.config.ts` |
| legacy adapter: Portage's `vercmp`, `Atom`, `parse_opts` + `ResolverPlayground.run` | `theseus/legacy/portage_adapter.py` |
| port adapter: `version::vercmp`, `Atom::parse_with_options`, `EmergeRequest::parse` + `Session::load` + `Session::resolve` | `examples/theseus_adapter.rs` |
| production traffic (hidden from workers) | `theseus/scenario/cases.py` |
| workers' memory | `theseus/AGENTS.md` |
| approved exemptions and lints | `parity/` |
| one regression fixture per merged fix | `tests/fixtures/theseus/` |

## How a resolve case runs

Each `resolve` case is a small Portage world: ebuilds (EAPI, SLOT/sub-slot,
KEYWORDS, IUSE defaults, DEPEND/RDEPEND/BDEPEND/PDEPEND with `||`, USE
conditionals, USE deps, slot operators, blockers), installed packages with USE,
a world file, `make.conf` USE, `package.mask`, `package.accept_keywords`,
and emerge arguments (`--update --deep --newuse --emptytree --noreplace
--oneshot --selective --onlydeps --with-test-deps --changed-use --autounmask*`,
`@world`).

Portage's own `ResolverPlayground` writes the case to disk, the same layout
upstream's resolver tests use. The legacy resolves it as
`ResolverPlayground.run` does. The port adapter asks the same Python file
(`--materialize`) to write an identical tree, then runs diverge's real
loading path: make.conf, profile, repos.conf, ebuilds, vdb. So a divergence can
come from config loading, CLI parsing, repository reads or the resolver, and
the step that differs shows which one.

Steps, in Portage's order: `request` (action, atoms), `resolve` (success),
`mergelist` (Portage's `_mergelist_str` lines), `autounmask`
(unstable_keywords, use_changes, p_mask_changes).

Change from the Portage fixture: the playground symlinks `make.globals` and
`sets/portage.conf` into Portage's `cnf/`. diverge refuses config paths that
resolve outside the root (a security rule), so the port's copy of the tree
holds the same files as plain copies.

## Running it

```sh
(cd ~/WebstormProjects/theseus && bun install && bun link)   # once
bun install                                  # links theseus here
bunx theseus shadow --cases 60 --seed 3000   # one pass, no workers
bunx theseus run --worker claude-code --workers 3            # the loop, every review by hand
bunx theseus review T03 approve              # or: bunx theseus review T03 "<what is wrong>"
bunx theseus check repro.json                # one case through both sides, in full
```

The harness must run on a clean `main`: it commits merged fixes, memory
notes and fixtures there. Its state lives in `.theseus/` (gitignored). The
legacy and port adapters can also be run alone:

```sh
python3 theseus/scenario/cases.py 20 1 > /tmp/cases.jsonl
python3 theseus/legacy/portage_adapter.py < /tmp/cases.jsonl
cargo run -q --example theseus_adapter < /tmp/cases.jsonl
```

The Portage checkout is found through `git rev-parse --git-common-dir`, so
worker worktrees use the main checkout's `research/portage/`. Set
`DIVERGE_PORTAGE` to point elsewhere.
