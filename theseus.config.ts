// theseus target for diverge: real Portage emerge is the legacy, diverge the port.
//
// Run from the repository root (see theseus/README.md):
//
//   bun install
//   bunx theseus shadow --cases 60          one pass, no workers
//   bunx theseus run --worker claude-code   the loop
import { commandTarget } from "theseus";

const cargoEnv = (cache: string) => ({ CARGO_TARGET_DIR: cache });

export default commandTarget({
  name: "diverge",
  description: [
    "The legacy is Gentoo Portage's emerge (Python, the reference checkout at research/portage, read-only).",
    "The port is diverge, its Rust rewrite (src/). Both sides read the same case as one JSON line and answer with steps.",
    "",
    "Case kinds and their steps, in the order Portage computes them:",
    '- {"kind":"vercmp","a":"1.0","b":"1.0_rc1"}: step vercmp, piece sign ("-1", "0", "1", or "None" when either side is not a version).',
    '- {"kind":"atom","atom":">=dev-libs/foo-1:2/3=[ssl,-doc]::gentoo"}: step atom, pieces valid, str, cp, cpv, operator, version, slot, sub_slot,',
    "  slot_operator, repo, blocker, use. Parsed with allow_repo=True, allow_wildcard=False. An invalid atom has only valid=false.",
    '- {"kind":"resolve","ebuilds":{cpv:{EAPI,SLOT,KEYWORDS,IUSE,DEPEND,RDEPEND,BDEPEND,PDEPEND}},"installed":{cpv:{...,USE}},',
    '   "world":["cat/pkg"],"user_config":{"make.conf":[...],"package.mask":[...],"package.accept_keywords":[...]},"args":["--update","cat/pkg"]}:',
    "  the case is written to disk by Portage's ResolverPlayground (research/portage/lib/portage/tests/resolver/ResolverPlayground.py:",
    "  ARCH=x86, ACCEPT_KEYWORDS=x86, ebuild defaults EAPI=0 SLOT=0 KEYWORDS=x86, installed default KEYWORDS=~x86, repo test_repo),",
    "  then emerge resolves the args with --pretend (parse_opts, then backtrack_depgraph as ResolverPlayground.run does).",
    "  The port loads the same files with Session::load, parses the args with EmergeRequest::parse and resolves with Session::resolve.",
    "  Steps: request (action, atoms), resolve (success), mergelist (mergelist: one entry per line in Portage's",
    "  _mergelist_str form, e.g. [uninstall]cat/pkg-1, !cat/pkg, [binary]cat/pkg-1; 'None' when there is no merge list),",
    "  autounmask (unstable_keywords, use_changes, p_mask_changes: sorted cpvs, one per line).",
    '  Binary packages: "binpkgs":[[cpv,{metadata, e.g. USE, IUSE, SLOT, RDEPEND, BUILD_ID, BUILD_TIME}],...] are written to PKGDIR and',
    '  "binrepos":{name:[[cpv,{...}],...]} to a binhost (binrepos.conf, a local sync-uri) by ResolverPlayground._create_binpkgs, from',
    "  metadata only (BINPKG_FORMAT from make.conf, gpkg by default); args then use --usepkg/-k, --usepkgonly/-K, --getbinpkg/-g,",
    "  --getbinpkgonly/-G, --binpkg-respect-use, --binpkg-changed-deps, --rebuilt-binaries, --with-bdeps, --use-ebuild-visibility.",
    "  Upstream's tests of these: tests/resolver/test_binary_pkg_ebuild_visibility.py, test_useflags.py, test_changed_deps.py,",
    "  test_binpackage_selection.py, binpkg_multi_instance/.",
    '- {"kind":"emerge", <the same tree fields as resolve>, "args":["-pv","cat/pkg"]}: the black-box test. The tree is written the same way,',
    "  then research/portage/bin/emerge and diverge's binary (src/main.rs; the adapter re-runs itself with --emerge) run as processes",
    "  with the same arguments, cwd and a fixed environment (PORTAGE_OVERRIDE_EPREFIX=<tree>, PORTAGE_REPOSITORIES, NOCOLOR=true,",
    "  TERM=dumb, LC_ALL=C.UTF-8; see emerge_env in theseus/legacy/portage_adapter.py). Steps: stdout (stdout), exit (code), stderr",
    "  (stderr), with the tree's path written as ${EPREFIX} and 'took <n> s' timings as 'took ? s'. Commands are read-only: --help,",
    "  --version, --info, --list-sets, --search/-s/-S, -p with -v/-t/-q/--columns/-N/-e/-u/-D/--nodeps/--onlydeps/-f, @world,",
    "  --depclean/-c/-P/-C/--deselect with --pretend, and bad options. Match emerge's output byte for byte; the emerge code is in",
    "  research/portage/lib/_emerge/ (main.py, actions.py, depgraph.py display, resolver/output.py, search.py).",
    '  With "config_state":true (emerge or merge cases) the command may write config files (--autounmask-write,',
    "  --autounmask-continue): it runs in the merge sandbox, and a last step config lists the tree's etc/portage (each file",
    "  with its mode and whole text, ${EPREFIX} for the tree, ._cfg files included; make.conf, make.profile, repos.conf and",
    '  binrepos.conf left out). "root_files":{path:text} and "root_dirs":[path] put files and empty directories in the tree',
    "  first (e.g. an etc/portage/package.use directory). Port depgraph._display_autounmask (find_config_file, write_changes,",
    "  ConfigProtect / new_protect_filename in portage/util/__init__.py).",
    '- {"kind":"merge", <tree fields; ebuilds carry MISC_CONTENT phase bodies>, "args":["--quiet-build=y","cat/pkg"]}: a real merge,',
    "  no --pretend: emerge and diverge build and install (or --unmerge, --deselect) into the case's tree, each under bubblewrap",
    "  (only the tree is writable, no network). Steps, the result first: exit (code); installed (each vdb entry: cpv, SLOT, USE,",
    "  repository, then CONTENTS without mtimes); world (the world file); files (every file the merge left in the tree, outside",
    "  Portage's own dirs: path, mode and a content hash, symlink targets, empty dirs); stdout and stderr (job and load lines",
    "  dropped). The legacy adapter reads both trees (merge_state in theseus/legacy/portage_adapter.py). Port what emerge does:",
    "  research/portage/lib/_emerge/Scheduler.py, EbuildBuild.py, EbuildPhase.py, EbuildMerge.py, PackageUninstall.py,",
    "  portage/dbapi/vartree.py (dblink merge/unmerge, CONTENTS), portage/package/ebuild/doebuild.py, bin/*.sh, env-update.",
    '  Optional merge fields: "before":[[args...],...] are emerge commands each side runs first, in order, in the same sandbox',
    "  and tree, their output and exit code dropped; only the last command (args) and the final tree are compared. This is how",
    "  --resume / --resume --skipfirst cases work: a merge that fails on a broken build leaves the resume list in",
    "  var/cache/edb/mtimedb (Scheduler.py, _emerge/actions.py action_build, main.py --resume). Parallel merges use --jobs on",
    "  a dependency chain (_emerge/Scheduler.py _choose_pkg, _schedule_tasks). \"sync\":{\"repo\":name,\"commits\":[{path:content|null}],",
    '  "cloned":n,"local":{path:content},"conf":{key:value}} adds a repository synced by emerge --sync: its source is a git',
    "  repository built in the tree (var/cache/theseus-sync/<name>, fixed commit dates, so hashes repeat), and repos.conf",
    "  (PORTAGE_REPOSITORIES) names it with location var/db/repos/<name>, sync-type=git, sync-uri=file://<source>, plus conf; with",
    "  cloned=n>0 the location already holds a clone of the first n commits (with the local edits). The files step shows a",
    "  checkout's git state (branch, HEAD, origin, shallow, status) in place of its .git. Port portage/sync/ (controller.py,",
    "  modules/git/git.py) and _emerge/actions.py action_sync; git runs as a process inside the sandbox.",
    '  "binpkg_builds":[{"args":[...],"env":{...},"binrepo":name}] are emerge commands (usually --buildpkgonly) that Portage itself runs',
    "  when the tree is written, before either side starts, so both sides start from the same binary packages in PKGDIR (or, with",
    "  binrepo, moved to var/binrepos/<name>, a binhost named in binrepos.conf by a file:// sync-uri, for --getbinpkg); env is added",
    '  to the build environment (e.g. USE). "drop_ebuilds":[cpv] then removes those ebuilds (binary packages with no ebuild).',
    "  The packages step lists the files in PKGDIR; with \"binpkg_state\":true it also shows PKGDIR's Packages index without the",
    "  BUILD_TIME/MTIME/SIZE/MD5/SHA1/TIMESTAMP lines (index), and each package's members, metadata files and image members",
    "  (contents). Port portage/dbapi/bintree.py (populate, inject, the Packages index), portage/gpkg.py, portage/xpak.py,",
    "  _emerge/Binpkg.py, BinpkgFetcher.py, BinpkgExtractorAsync.py and EbuildBinpkg.py.",
    '  "eclasses":{name:text} adds eclasses to test_repo: a real ::gentoo ebuild (app-alternatives/*, no SRC_URI) is copied',
    "  into the case with the eclasses it inherits and built for real (inherit, the eclass's IUSE/REQUIRED_USE/RDEPEND,",
    "  phase functions, dosym, newman).",
    '- {"kind":"host","args":["-pv","cat/pkg"]}: an emerge command on a copy of this machine\'s Portage state (installed packages,',
    "  /etc/portage, world, every repository; theseus/host_snapshot.sh), run as a prefix (PORTAGE_OVERRIDE_EPREFIX). Read-only",
    "  commands only (-p, -pv, --nodeps, -pc, -pu, -pvN, --search, -puDN @world). Steps as for emerge, with the snapshot's path",
    "  written as ${EPREFIX}. These are real repositories and a real vdb: thousands of packages, real eclasses and profiles.",
    "",
    "examples/theseus_adapter.rs only projects diverge's answers into this text; the behavior belongs in src/.",
    "Portage's own resolver tests (research/portage/lib/portage/tests/resolver/) are the best place to find how a feature should behave.",
  ].join("\n"),
  paths: {
    legacy: [],
    reference: ["research/portage"],
    port: ["src/", "tests/", "examples/theseus_adapter.rs", "docs/portage-test-inventory.md"],
    code: ["src/", "examples/theseus_adapter.rs"],
    tests: "tests/",
    fixtures: "tests/fixtures/theseus",
    hidden: ["theseus/scenario/"],
    memory: "theseus/AGENTS.md",
  },
  legacy: { command: ["python3", "theseus/legacy/portage_adapter.py"] },
  port: {
    // A private /tmp/theseus-trees (see theseus/legacy/private_trees.py), as
    // the legacy adapter enters at startup: both sides build a case at the
    // same path string without sharing a directory.
    // Resolved from this file, so a worker checkout that predates the
    // launcher still runs its build through main's.
    command: ["python3", new URL("theseus/legacy/private_trees.py", import.meta.url).pathname, "{artifact}"],
    build: {
      command: ["cargo", "build", "--quiet", "--color", "never", "--example", "theseus_adapter"],
      sources: ["src", "examples", "Cargo.toml", "Cargo.lock", ".cargo"],
      artifact: "debug/examples/theseus_adapter",
      env: cargoEnv,
    },
  },
  // theseus/run_tests.sh also fails a change that adds clippy warnings
  // (theseus/clippy_ratchet.sh against theseus/clippy-baseline.txt).
  test: { command: ["bash", "theseus/run_tests.sh"], env: cargoEnv },
  // Workers edit without a shell; the harness formats every change it commits.
  format: { command: ["cargo", "fmt", "--all"] },
  cases: { command: ["python3", "theseus/scenario/cases.py"] },
  // The scale check: diverge on this machine's real repositories and installed
  // packages, read-only (--pretend), a full dependency resolution within about
  // twice the time emerge itself needs (emerge -p app-editors/nano: about 7 s
  // here under the loop's load; the debug build took about 19 s on 2026-12-07).
  // Generated cases have a handful of packages; this is what catches a
  // diverge that is right but cannot start, or is too slow, on a real system.
  scale: {
    command: ["{artifact}", "--emerge", "--pretend", "app-editors/nano"],
    timeoutMs: 15_000,
    env: { NOCOLOR: "true", TERM: "dumb", PORTAGE_CONFIGROOT: "/", ROOT: "/" },
  },
  // The coverage check: least-covered source files after a sample of cases,
  // fed back to the case generator through THESEUS_HINTS.
  coverage: { command: ["bash", "theseus/coverage.sh"], timeoutMs: 1_800_000 },
  // Host cases (the copy of this machine) take up to a minute or two a side.
  timeoutMs: 150_000,
});
