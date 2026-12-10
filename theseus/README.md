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
| black-box `emerge` cases: `bin/emerge` vs diverge's binary as processes | both adapters, `run_emerge` |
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

## How an emerge case runs (the black-box test)

An `emerge` case has the same tree as a resolve case, plus a real command
line: `--help`, `--version`, `--info`, `--list-sets`, `--search`/`-s`/`-S`,
`-p` with `-v -t -q --columns -N -e -u -D --nodeps --onlydeps -f`, `@world`,
`--depclean`/`-c`/`-P`/`-C`/`--deselect` with `--pretend`, and bad options.
Only read-only commands for now.

Portage's `bin/emerge` and diverge's binary each run as a process in the tree,
with the same arguments and the same fixed environment. Nothing comes from the
host: `PORTAGE_OVERRIDE_EPREFIX` and `PORTAGE_REPOSITORIES` as upstream's
emerge tests set them, plus `NOCOLOR`, `TERM=dumb` and `LC_ALL=C.UTF-8`.
The port side is the adapter re-running itself with `--emerge`, which does
exactly what `src/main.rs` does. The steps are `stdout`, `exit` and
`stderr`. Both sides write the tree's path as `${EPREFIX}` and wall-clock
timings (`took 0.01 s`) as `took ? s`.

## How a merge case runs (real installs, sandboxed)

A `merge` case is an `emerge` without `--pretend`: both sides build and
install (or unmerge, or deselect) into the case's playground tree. The
ebuilds carry phase bodies (`MISC_CONTENT`) that install files, directories,
symlinks and config files, log a message, or fail the build on purpose.

Each side runs under bubblewrap (`bwrap`) when it is installed: the whole
filesystem read-only except the case's tree and the gpg home, no network,
`TMPDIR` inside the tree. A merge that tries to write anywhere else fails
inside the sandbox instead of touching the machine.

The steps put the result first: `exit`, then `installed` (each vdb entry's
cpv, SLOT, USE and repository and its CONTENTS without mtimes, then every
file of each entry: BINPKGMD5, BUILD_TIME and COUNTER by presence only, the consolidated
`metadata` file with those two masked and its directory stamp checked, and
`environment.bz2` by the variable and function names it defines), `world`,
`files` (every file the merge left in the tree outside Portage's own
directories, with mode and content hash), then `stdout` and `stderr` without
the job and load lines. The legacy adapter reads both trees
(`merge_state`), so they are normalized the same way.

A merge case can carry commands to run first (`before`): each side runs
them in the same sandbox and tree, drops their output, then runs the case's
command, and only that command and the final tree are compared. A broken build
followed by `--resume` (or `--resume --skipfirst`) works this way: Portage
keeps the resume list in the tree's `var/cache/edb/mtimedb`. `--jobs` cases
merge a dependency chain only: emerge prints independent packages in the order
their parallel builds finish, which changed between runs of Portage itself.

A `sync` case adds a repository that `emerge --sync` fetches from a git
repository built in the tree (`var/cache/theseus-sync/<name>`, with fixed
author, committer and dates, so the commit hashes repeat). repos.conf names it
with `sync-type = git` and a `file://` sync-uri; the copy may already be
cloned at an older commit, with local edits. The `files` step shows each git
checkout's branch, HEAD, origin, shallowness and status instead of its `.git`
directory. Portage's sync also tries `git config --system` (adding a
safe.directory); the sandbox keeps `/etc/gitconfig` read-only, so that fails
the same way every run.

A few merge cases build real Gentoo code: an `app-alternatives/*` ebuild
(no `SRC_URI`, so nothing to fetch) and the eclasses it inherits, copied from
the host snapshot's `::gentoo` into the case (`eclasses`), so the case stays
the same after the snapshot is refreshed. They are drawn only when the
snapshot exists. Packages with source archives are not used: they need the
network or the host's distfiles, and a toolchain build of real sources takes
far longer than a case may run.

## Binary packages

Resolve and emerge cases can carry binary packages: `binpkgs` (PKGDIR) and
`binrepos` (a binhost that `binrepos.conf` names by a local path), written
by ResolverPlayground from metadata only, the way upstream's resolver tests
make them (`test_binary_pkg_ebuild_visibility.py`, `test_changed_deps.py`,
`binpkg_multi_instance/`). The generator makes them differ from their
ebuilds on purpose (USE, IUSE, deps, SLOT, no ebuild, masked, several build
ids) and runs them with `-k`, `-K`, `-g`, `-G`, `--binpkg-respect-use`,
`--binpkg-changed-deps`, `--rebuilt-binaries`, `--with-bdeps`,
`--use-ebuild-visibility`, in gpkg or xpak format.

A merge case can start with real binary packages: `binpkg_builds` are
emerge commands (`--buildpkgonly`) that Portage itself runs in the tree when
the legacy adapter writes it, for both sides, so both install from the same
files. An entry's `env` changes the build (other USE), its `binrepo` moves
the result to a binhost that `binrepos.conf` names with a `file://` URI, and
`drop_ebuilds` removes ebuilds afterwards. With `binpkg_state`, the
`packages` step also shows PKGDIR's `Packages` index (without build times,
sizes and hashes) and what each package holds: a gpkg's members, every
metadata file, and the image's paths and modes. `--buildpkg` and
`--buildpkgonly` cases compare the packages each side made this way.

## How a host case runs (this machine, copied)

`theseus/host_snapshot.sh` copies this machine's Portage state, `/etc/portage`,
`/var/db/pkg`, the world file and every repository `repos.conf` names, into
`~/.cache/diverge/host-root` (`DIVERGE_HOST_ROOT`), with `repos.conf`
pointing inside the copy. The copy stays local: `/etc/portage` can hold
credentials. Rerun the script to refresh it.

A `host` case runs one read-only command (`-p`, `-pv`, `--nodeps`, `-pc`,
`-pu`, `-pvN`, `--search`, `-puDN @world`) on real package names from the
copy, run as a prefix (`PORTAGE_OVERRIDE_EPREFIX`), so every cache either side
writes stays in the copy. The generator draws them only when the copy
exists, so a machine without one generates the same other cases.

## The test gate

`theseus/run_tests.sh` is the port's test command: `cargo test --all-targets`,
then any failing test binary rerun alone up to twice. Three workers building
at once make the timing-sensitive tests (signal delivery, process deadlines)
fail at random, and without the rerun the gate rejected correct fixes.
`scheduler_signal_integration` also fails about one run in four on an idle
machine, which deserves its own investigation.

Formatting and lints: the harness runs `cargo fmt --all` before it commits a
change (the target's `format` hook), and `run_tests.sh` ends with
`clippy_ratchet.sh`, which fails a change that adds a clippy warning main does
not have (`clippy-baseline.txt`, compared without line numbers; regenerate
with `bash theseus/clippy_ratchet.sh --baseline`).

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
