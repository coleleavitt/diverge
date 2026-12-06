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
    "",
    "examples/theseus_adapter.rs only projects diverge's answers into this text; the behavior belongs in src/.",
    "Portage's own resolver tests (research/portage/lib/portage/tests/resolver/) are the best place to find how a feature should behave.",
  ].join("\n"),
  paths: {
    legacy: [],
    port: ["src/", "tests/", "examples/theseus_adapter.rs", "docs/portage-test-inventory.md"],
    code: ["src/", "examples/theseus_adapter.rs"],
    tests: "tests/",
    fixtures: "tests/fixtures/theseus",
    hidden: ["theseus/scenario/"],
    memory: "theseus/AGENTS.md",
  },
  legacy: { command: ["python3", "theseus/legacy/portage_adapter.py"] },
  port: {
    build: {
      command: ["cargo", "build", "--quiet", "--color", "never", "--example", "theseus_adapter"],
      sources: ["src", "examples", "Cargo.toml", "Cargo.lock", ".cargo"],
      artifact: "debug/examples/theseus_adapter",
      env: cargoEnv,
    },
  },
  test: { command: ["cargo", "test", "--quiet", "--color", "never", "--all-targets"], env: cargoEnv },
  cases: { command: ["python3", "theseus/scenario/cases.py"] },
  timeoutMs: 60_000,
});
