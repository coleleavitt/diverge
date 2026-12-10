#!/usr/bin/env python3
"""theseus production traffic for diverge: seeded emerge cases.

    python3 theseus/scenario/cases.py <count> <seed>

Prints <count> cases as JSON lines (the format in theseus/README.md). Hidden
from worker worktrees: workers see fingerprints, never these cases.

The mix: version comparisons and atom parses (cheap, wide), and mostly
resolver requests against small generated repositories, with installed
packages, slots and sub-slots, keywords, IUSE defaults, USE-conditional and
|| deps, slot operators, USE deps, blockers, and emerge's update options.
Merge cases install for real: plain merges, --jobs on a dependency chain,
--resume after a broken build, emerge --sync from a local git repository,
and real ::gentoo ebuilds copied from the host snapshot. Binary package
cases resolve with binary packages present, install Portage-built ones
(-k, -K, -g, -G) or build them (--buildpkg, --buildpkgonly).

Edge shapes: a tenth of the resolver trees get a few of the inputs Portage's
fixed bugs needed (edge_tree), and a few cases a pass are Portage's own
resolver tests, mutated per seed (upstream.py).
"""

import json
import os
import random
import re
import sys

import upstream


def coverage_boosts():
    """Weights from the coverage loop's hints (THESEUS_HINTS): more of the cases
    that reach the source files the last cases reached least."""
    path = os.environ.get("THESEUS_HINTS", "")
    boosts = {}
    if not path or not os.path.exists(path):
        return boosts
    areas = {
        "atom.rs": ["atom"], "version.rs": ["vercmp"], "matching.rs": ["use_dep"], "dep.rs": ["dep_syntax"],
        "depgraph.rs": ["resolve"], "resolver.rs": ["resolve"], "cli.rs": ["emerge"], "session.rs": ["emerge"],
        "session_targets.rs": ["world"], "sets.rs": ["world", "sets"], "profile.rs": ["config"], "config.rs": ["config"],
        "vardb.rs": ["installed"], "dbapi.rs": ["installed"], "repository.rs": ["ebuilds"],
    }
    for line in open(path):
        parts = line.split()
        if len(parts) < 2 or not parts[1].endswith("%"):
            continue
        name, pct = os.path.basename(parts[0]), float(parts[1].rstrip("%"))
        for area in areas.get(name, []):
            boosts[area] = max(boosts.get(area, 1.0), 1.0 + (100.0 - pct) / 100.0)
    return boosts


BOOST = coverage_boosts()


def boost(area, p):
    return min(0.95, p * BOOST.get(area, 1.0))

CATS = ["app-misc", "dev-libs", "sys-apps", "media-libs"]
NAMES = ["foo", "bar", "baz", "qux", "zlib", "ncurses", "glib", "libpng", "util", "core"]
FLAGS = ["ssl", "gtk", "qt", "doc", "test", "static-libs", "ipv6", "X"]
SUFFIXES = ["_alpha", "_beta", "_pre", "_rc", "_p"]


def version(r, invalid_rate=0.0):
    if r.random() < invalid_rate:
        return r.choice(["1..2", "a1", "1.0-r", "1_foo", "", "1.0b2c", "-1", "1.0_rc1_", "01.2.3-r01"])
    parts = [str(r.choice([0, 1, 1, 2, 3, 10, 2024, r.randrange(100)]))]
    for _ in range(r.choice([0, 1, 1, 2, 3])):
        parts.append(r.choice(["0", "1", "2", "9", "10", "01", "001", str(r.randrange(50))]))
    v = ".".join(parts)
    if r.random() < 0.15:
        v += r.choice("abcz")
    for _ in range(r.choice([0, 0, 0, 1, 1, 2])):
        v += r.choice(SUFFIXES) + r.choice(["", "", "1", "2", "10", "0"])
    if r.random() < 0.25:
        v += "-r" + r.choice(["0", "1", "2", "10", "00"])
    return v


def use_dep(r):
    out = []
    for f in r.sample(FLAGS, r.choice([1, 1, 2])):
        form = r.choice(["{f}", "-{f}", "{f}?", "!{f}?", "{f}=", "!{f}=", "{f}(+)", "-{f}(-)"])
        out.append(form.format(f=f))
    return "[" + ",".join(out) + "]"


def atom(r, cp=None, invalid_rate=0.0):
    if r.random() < invalid_rate:
        return r.choice(["dev-libs", "=dev-libs/foo", "dev-libs/foo-1", ">=dev-libs/foo",
                         "dev-libs/foo:", "dev-libs/foo[]", "!!!dev-libs/foo", "dev-libs/foo::",
                         "dev-libs/foo:0/", "=dev-libs/foo-1**", "~dev-libs/foo-1-r1", "dev-libs/-foo"])
    cp = cp or r.choice(CATS) + "/" + r.choice(NAMES)
    s = cp
    op = r.choice([None, None, None, "=", ">=", "<=", ">", "<", "~", "=*"])
    if op:
        v = version(r)
        if op == "~":
            v = v.split("-r")[0]
        s = (op.rstrip("*") if op == "=*" else op) + cp + "-" + v + ("*" if op == "=*" else "")
    if r.random() < 0.3:
        s += ":" + r.choice(["0", "1", "2", "*", "=", "0=", "1/2", "1/2=", "2.1"])
    if r.random() < 0.1:
        s += "::" + r.choice(["gentoo", "test_repo", "my-overlay"])
    if r.random() < 0.3:
        s += use_dep(r)
    if r.random() < 0.08:
        s = r.choice(["!", "!!"]) + s
    return s


def dep_atom(r, pkgs, owner):
    """An atom that usually names a generated package other than its owner."""
    cp = r.choice([p for p in pkgs if p != owner] or pkgs)
    s = cp
    op = r.choice([None, None, None, ">=", "<", "="])
    if op:
        s = op + cp + "-" + r.choice(["1", "2", "1.5", "3"])
    if r.random() < 0.2:
        s += ":" + r.choice(["0", "1", "2", "=", "0=", "*"])
    if r.random() < 0.15:
        f = r.choice(FLAGS)
        s += "[" + r.choice([f, "-" + f, f + "?", f + "(+)"]) + "]"
    return s


def depstring(r, pkgs, owner, feats, iuse):
    terms = []
    for _ in range(r.choice([0, 1, 1, 2, 3])):
        kind = r.random()
        if kind < 0.6:
            terms.append(dep_atom(r, pkgs, owner))
        elif kind < 0.75:
            # A conditional on a flag missing from IUSE makes the ebuild invalid
            # (Portage masks it); keep a few of those on purpose.
            pool = iuse if iuse and r.random() < 0.95 else FLAGS
            if pool is FLAGS and iuse:
                feats["invalid_conditional"] = True
            if not iuse and r.random() < 0.9:
                terms.append(dep_atom(r, pkgs, owner))
                continue
            if not iuse:
                feats["invalid_conditional"] = True
            feats["use_conditional"] = True
            terms.append(r.choice(["", "!"]) + r.choice(pool) + "? ( " + dep_atom(r, pkgs, owner) + " )")
        elif kind < 0.9:
            feats["any_of"] = True
            terms.append("|| ( " + dep_atom(r, pkgs, owner) + " " + dep_atom(r, pkgs, owner) + " )")
        else:
            feats["blocker"] = True
            terms.append(r.choice(["!", "!!"]) + dep_atom(r, pkgs, owner))
    s = " ".join(terms)
    if ":=" in s or ":0=" in s:
        feats["slot_operator"] = True
    if "[" in s:
        feats["use_dep"] = True
    return s


def resolve_case(r):
    feats = {"kind_resolve": True}
    cats = r.sample(CATS, 2)
    pkgs = sorted({r.choice(cats) + "/" + n for n in r.sample(NAMES, r.randint(2, 6))})
    ebuilds = {}
    for cp in pkgs:
        for v in sorted(set(r.choice(["1", "1.5", "2", "2-r1", "3"]) for _ in range(r.randint(1, 3)))):
            meta = {"EAPI": r.choice(["7", "8", "8", "6"])}
            if r.random() < 0.3:
                meta["SLOT"] = r.choice(["0", "1", "2"]) + (r.choice(["/1", "/2"]) if r.random() < 0.4 else "")
                feats["slots"] = True
            if r.random() < 0.25:
                meta["KEYWORDS"] = "~x86"
                feats["unstable"] = True
            iuse = r.sample(FLAGS, r.choice([0, 0, 1, 2]))
            if iuse:
                meta["IUSE"] = " ".join(r.choice(["", "+", "-"]) + f for f in iuse)
                feats["iuse"] = True
            for var in ("DEPEND", "RDEPEND", "BDEPEND", "PDEPEND"):
                if r.random() < (0.5 if var == "RDEPEND" else 0.2):
                    d = depstring(r, pkgs, cp, feats, iuse)
                    if d:
                        meta[var] = d
            ebuilds[cp + "-" + v] = meta
    installed = {}
    for cpv in r.sample(sorted(ebuilds), r.randint(0, min(3, len(ebuilds)))):
        meta = {k: v for k, v in ebuilds[cpv].items() if k in ("EAPI", "SLOT", "IUSE", "RDEPEND", "DEPEND")}
        if "IUSE" in meta and r.random() < 0.6:
            meta["USE"] = " ".join(f.lstrip("+-") for f in meta["IUSE"].split() if r.random() < 0.5)
        # A real vardb gives every merge a higher COUNTER; Portage's FakeVartree
        # keeps the highest one per slot, so two installed versions in one slot
        # (which the sample allows) resolve the same way every run.
        meta["COUNTER"] = str(len(installed) + 1)
        installed[cpv] = meta
        feats["installed"] = True
    world = sorted({cpv.rsplit("-", 1)[0] if not cpv.split("-")[-1].startswith("r") else cpv.rsplit("-", 2)[0]
                    for cpv in installed if r.random() < 0.6})
    args = []
    for o in ["--update", "--deep", "--newuse", "--emptytree", "--noreplace", "--oneshot",
              "--selective", "--onlydeps", "--with-test-deps=y", "--changed-use"]:
        if r.random() < (0.3 if o in ("--update", "--deep") else 0.08):
            args.append(o)
            feats["opt_" + o.lstrip("-").split("=")[0].replace("-", "_")] = True
    if r.random() < 0.3:
        a = r.choice(["--autounmask=n", "--autounmask=y", "--autounmask-keep-masks=y"])
        args.append(a)
        feats["opt_autounmask"] = True
    targets = r.sample(pkgs, r.choice([1, 1, 1, 2]))
    if r.random() < 0.2:
        targets = [">=" + targets[0] + "-2"] + targets[1:]
    if world and r.random() < boost("world", 0.2):
        targets = ["@world"]
        feats["world"] = True
    user_config = {}
    if r.random() < boost("config", 0.2):
        user_config["make.conf"] = ['USE="' + " ".join(r.sample(FLAGS, 2)) + '"']
        feats["make_conf_use"] = True
    if r.random() < boost("config", 0.1):
        user_config["package.accept_keywords"] = [pkgs[0] + " ~x86"]
        feats["accept_keywords"] = True
    if r.random() < boost("config", 0.1):
        user_config["package.mask"] = [">=" + pkgs[-1] + "-2"]
        feats["package_mask"] = True
    case = {"kind": "resolve", "ebuilds": ebuilds, "installed": installed, "world": world,
            "user_config": user_config, "args": args + targets}
    if r.random() < EDGE_RATE:
        edge_tree(r, case, feats)
    return case, feats


# Edge shapes the bug mining (Portage's fixed bugs) found the plain trees
# never have. edge_tree() adds a few of them to a generated tree: a profile,
# built slot-operator deps in the vdb, a virtual/*, IDEPEND, REQUIRED_USE,
# LICENSE, RESTRICT, PROPERTIES, KEYWORDS ""/-*, =cp-1* and (-) USE-dep
# defaults in deps, nested ||, an overlay repository, package.use,
# FEATURES=test, the same name in two categories, an installed package
# without an ebuild, and the options the plain cases never pass.
EDGE_OPTIONS = [
    "--exclude={cp}", "--backtrack=0", "--backtrack=3", "--deep=1", "--complete-graph=y", "--rebuild-if-new-rev=y",
    "--rebuild-if-new-ver=y", "--rebuild-if-unbuilt=y", "--rebuild-if-new-slot=n", "--autounmask-backtrack=y",
    "--autounmask-use=n", "--autounmask-keep-keywords=y", "--autounmask-license=y", "--onlydeps-with-rdeps=n",
    "--onlydeps-with-ideps=y", "--ignore-built-slot-operator-deps=y", "--reinstall-atoms={cp}",
    "--usepkg-exclude={cp}", "--dynamic-deps=n", "--complete-graph-if-new-use=y", "--verbose-missing-ebuilds=n",
]


EDGE_RATE = 0.1
UPSTREAM_RATE = 0.07


def edge_tree(r, case, feats):
    ebuilds, installed = case["ebuilds"], case["installed"]
    pkgs = sorted({cp_of(c) for c in ebuilds})

    def add_dep(cpv, var, term):
        meta = ebuilds[cpv]
        meta[var] = (meta.get(var, "") + " " + term).strip()

    def edge(name, p):
        hit = r.random() < p
        if hit:
            feats["edge_" + name] = True
        return hit

    if edge("profile", 0.3):
        profile = {}
        for key in r.sample(["use.mask", "use.force", "package.use.mask", "package.use.force", "packages",
                             "package.provided", "package.mask", "eapi"], r.randint(1, 3)):
            cp, flag = r.choice(pkgs), r.choice(FLAGS)
            profile[key] = {"use.mask": [flag], "use.force": [flag], "package.use.mask": [f"{cp} {flag}"],
                            "package.use.force": [f"{cp} {flag}"], "packages": ["*" + cp],
                            "package.provided": [r.choice(sorted(ebuilds))],
                            "package.mask": [r.choice([cp, "<" + cp + "-2", ">=" + cp + "-2"])],
                            "eapi": [r.choice(["5", "8"])]}[key]
        case["profile"] = profile
    if edge("virtual", 0.2) and len(pkgs) >= 2:
        a, b = r.sample(pkgs, 2)
        alt = r.choice([f"|| ( {a} {b} )", f"|| ( {a} {b} ) || ( {b} {a} )", f"|| ( ( {a} {b} ) {b} )"])
        virtual = "virtual/" + r.choice(NAMES)
        user = r.choice(sorted(ebuilds))
        ebuilds[virtual + "-0"] = {"EAPI": "7", "RDEPEND": alt}
        add_dep(user, r.choice(["RDEPEND", "DEPEND"]), virtual)
    if edge("idepend", 0.15):
        cpv = r.choice(sorted(ebuilds))
        ebuilds[cpv]["EAPI"] = "8"
        add_dep(cpv, "IDEPEND", r.choice([p for p in pkgs if p != cp_of(cpv)] or pkgs))
    if edge("required_use", 0.15):
        cpv = r.choice(sorted(ebuilds))
        flags = r.sample(FLAGS, 2)
        ebuilds[cpv]["IUSE"] = (ebuilds[cpv].get("IUSE", "") + " " + " ".join(
            f for f in flags if f not in ebuilds[cpv].get("IUSE", ""))).strip()
        a, b = flags
        ebuilds[cpv]["REQUIRED_USE"] = r.choice([f"^^ ( {a} {b} )", f"|| ( {a} {b} )", f"?? ( {a} {b} )",
                                                 f"{a}? ( {b} )", f"!{a}? ( !{b} )"])
    if edge("license", 0.15):
        cpv = r.choice(sorted(ebuilds))
        ebuilds[cpv]["LICENSE"] = r.choice(["TEST", "GPL-2", "|| ( GPL-2 TEST )", "ssl? ( TEST )"])
        if "ssl?" in ebuilds[cpv]["LICENSE"] and "ssl" not in ebuilds[cpv].get("IUSE", ""):
            ebuilds[cpv]["IUSE"] = (ebuilds[cpv].get("IUSE", "") + " ssl").strip()
        if r.random() < 0.6:
            case["user_config"].setdefault("make.conf", []).append(
                'ACCEPT_LICENSE="' + r.choice(["-*", "-* GPL-2", "* -@EULA", "-* @EULA"]) + '"')
        if r.random() < 0.3:
            case["user_config"]["package.license"] = [cp_of(cpv) + " TEST"]
    if edge("restrict_properties", 0.15):
        cpv = r.choice(sorted(ebuilds))
        key = r.choice(["RESTRICT", "PROPERTIES"])
        if key == "RESTRICT":
            ebuilds[cpv]["IUSE"] = (ebuilds[cpv].get("IUSE", "") + (" test" if "test" not in ebuilds[cpv].get("IUSE", "") else "")).strip()
            ebuilds[cpv][key] = r.choice(["test", "!test? ( test )", "fetch", "bindist mirror"])
        else:
            ebuilds[cpv][key] = r.choice(["interactive", "live", "test_network"])
    if edge("keywords", 0.15):
        cpv = r.choice(sorted(ebuilds))
        ebuilds[cpv]["KEYWORDS"] = r.choice(["", "-*", "-* ~x86", "~amd64", "**"])
        if r.random() < 0.4:
            case["user_config"].setdefault("package.accept_keywords", []).append(
                cp_of(cpv) + " " + r.choice(["**", "~x86", "*", ""]).strip())
    if edge("wildcard_atom", 0.15) and len(pkgs) >= 2:
        cpv = r.choice(sorted(ebuilds))
        other = r.choice([p for p in pkgs if p != cp_of(cpv)])
        add_dep(cpv, r.choice(["RDEPEND", "DEPEND"]), f"={other}-{r.choice(['1', '2', '1.5'])}*")
    if edge("use_dep_default", 0.15) and len(pkgs) >= 2:
        cpv = r.choice(sorted(ebuilds))
        other = r.choice([p for p in pkgs if p != cp_of(cpv)])
        f = r.choice(FLAGS)
        add_dep(cpv, "RDEPEND", other + "[" + r.choice([f + "(-)", f + "(+)", "-" + f + "(-)", "-" + f + "(+)"]) + "]")
    if edge("nested_any_of", 0.15) and len(pkgs) >= 3:
        cpv = r.choice(sorted(ebuilds))
        a, b, c = r.sample(pkgs, 3)
        add_dep(cpv, r.choice(["RDEPEND", "DEPEND"]),
                r.choice([f"|| ( {a} ( {b} {c} ) )", f"|| ( {a} {b} {c} )", f"|| ( {a} || ( {b} {c} ) )"]))
    if edge("overlay", 0.15):
        cpv = r.choice(sorted(ebuilds))
        meta = dict(ebuilds[cpv])
        if r.random() < 0.5:
            cpv = cp_of(cpv) + "-" + (upstream.bump(cpv[len(cp_of(cpv)) + 1:], r) or "1")
        ebuilds[cpv + "::overlay"] = meta
        if r.random() < 0.3:
            case["user_config"].setdefault("package.mask", []).append(cp_of(cpv) + "::" + r.choice(["overlay", "test_repo"]))
    if edge("package_use", 0.2):
        cp = r.choice(pkgs)
        case["user_config"].setdefault("package.use", []).append(
            cp + " " + " ".join(r.choice(["", "-"]) + f for f in r.sample(FLAGS, r.choice([1, 2]))))
    if edge("features_test", 0.1):
        case["user_config"].setdefault("make.conf", []).append('FEATURES="${FEATURES} test"')
        if r.random() < 0.5:
            case["user_config"]["make.conf"].append(r.choice(['USE="-test"', 'USE=""']))
    if edge("two_categories", 0.15):
        cpv = r.choice(sorted(ebuilds))
        cat = r.choice([c for c in CATS if c != cpv.split("/")[0]])
        ebuilds[cat + "/" + cpv.split("/", 1)[1]] = {"EAPI": "8"}
    if edge("installed_no_ebuild", 0.15):
        cp = r.choice(pkgs)
        installed[cp + "-0.5"] = {"EAPI": "8", "COUNTER": str(len(installed) + 1),
                                  **({"RDEPEND": r.choice(pkgs) + ":="} if r.random() < 0.4 else {})}
        if r.random() < 0.7 and cp not in case["world"]:
            case["world"] = sorted(case["world"] + [cp])
    # Installed packages record their slot-operator deps built (:SLOT/SUB=),
    # as merging writes them (vartree); without it the vdb holds the := of
    # the ebuild, which no real merge leaves.
    if installed and edge("built_slot_operator", 0.6):
        for cpv in sorted(installed):
            upstream.built_slot_operators(case, installed[cpv])
    if edge("options", 0.5):
        for opt in r.sample(EDGE_OPTIONS, r.choice([1, 1, 2])):
            case["args"].insert(0, opt.format(cp=r.choice(pkgs)))
            feats["opt_" + opt.lstrip("-").split("=")[0].replace("-", "_")] = True
    return case


EMERGE_COMMANDS = [
    # (args before targets, takes targets)
    (["--help"], False), (["-h"], False), ([], False), (["--version"], False), (["-V"], False),
    (["--list-sets"], False), (["--info"], False), (["--bogus-option"], False), (["-Z"], False),
    (["--search"], "term"), (["-s"], "term"), (["--searchdesc"], "term"), (["-S"], "term"),
    (["--pretend"], True), (["-p"], True), (["-pv"], True), (["-pvt"], True), (["-pq"], True),
    (["--pretend", "--tree"], True), (["--pretend", "--columns"], True), (["-pN"], True),
    (["-pe"], True), (["-p", "--oneshot"], True), (["-p", "--nodeps"], True), (["-p", "--onlydeps"], True),
    (["-puD"], "world"), (["-puDN"], "world"), (["-p", "--update", "--deep"], "world"),
    (["-p", "--noreplace"], True), (["-pf"], True), (["-p", "--fetch-all-uri"], True),
    (["--depclean", "--pretend"], False), (["-pc"], "installed"), (["-pP"], "installed"),
    (["-pC"], "installed"), (["--unmerge", "--pretend"], "installed"), (["--deselect", "--pretend"], "installed"),
    (["-p", "--color=n"], True), (["-p", "--verbose", "--verbose-conflicts"], True),
    (["--pretend", "--ask=n"], True), (["-p", "--usepkg"], True),
]


def emerge_case(r):
    tree, feats = resolve_case(r)
    feats = {k: v for k, v in feats.items() if not k.startswith("opt_") and k != "kind_resolve"}
    feats["kind_emerge"] = True
    weights = [boost("sets", 1.0) if (t == "world" or "--list-sets" in h) else 1.0 for h, t in EMERGE_COMMANDS]
    head, targets = r.choices(EMERGE_COMMANDS, weights=weights)[0]
    args = list(head)
    pkgs = sorted({cpv.rsplit("-", 1)[0] if not cpv.split("-")[-1].startswith("r") else cpv.rsplit("-", 2)[0]
                   for cpv in tree["ebuilds"]})
    if targets is True:
        args += r.sample(pkgs, r.choice([1, 1, 2]))
        if r.random() < 0.1:
            args.append(r.choice(["dev-libs/missing", "=" + pkgs[0], ">=" + pkgs[0] + "-9", "notacat"]))
    elif targets == "term":
        args.append(r.choice([p.split("/")[1] for p in pkgs] + ["nothing-matches", "lib", "%^fo", "@glib"]))
    elif targets == "world":
        args.append("@world")
    elif targets == "installed":
        inst = sorted({p for p in pkgs if any(c.startswith(p + "-") for c in tree["installed"])})
        args += r.sample(inst, min(len(inst), 1)) if inst else [pkgs[0]]
    feats["cmd_" + "_".join(a.lstrip("-").replace("-", "_").replace("=", "_") for a in head) if head else "cmd_none"] = True
    if any(k.startswith("edge_") for k in feats) and targets:
        # An edge tree's command: an option the plain cases never pass, a
        # bare package name (two categories may have it), options after
        # the targets.
        named = [a for a in args if not a.startswith("-")]
        opts = [a for a in args if a.startswith("-")]
        if r.random() < 0.5:
            opts.append(r.choice(EDGE_OPTIONS).format(cp=r.choice(pkgs)))
        if named and r.random() < 0.3 and "/" in named[0]:
            named[0] = named[0].split("/", 1)[1]
            feats["edge_bare_name"] = True
        if len(opts) > 1 and r.random() < 0.3:
            args = opts[:1] + named + opts[1:]
            feats["edge_options_after_targets"] = True
        else:
            args = opts + named
    tree["kind"] = "emerge"
    tree["args"] = args
    return tree, feats


HOST_ROOT = os.environ.get("DIVERGE_HOST_ROOT") or os.path.join(
    os.path.expanduser("~"), ".cache", "diverge", "host-root")
# Read-only commands on the copy of this machine (theseus/host_snapshot.sh),
# with what they take: any package of the repositories, an installed one, an
# installed version (=cpv) or a package name to search for.
HOST_COMMANDS = [
    (["-p"], "any"), (["-pv"], "any"), (["-p", "--nodeps"], "any"), (["-pq"], "any"),
    (["-p", "--oneshot"], "any"), (["-pv", "--nodeps"], "installed_cpv"), (["-pu"], "installed"),
    (["-pvN"], "installed"), (["-pc"], "installed"), (["-pe", "--nodeps"], "installed"),
    (["--search"], "name"), (["-puDN"], "world"),
]
_host = None


def host_packages():
    """(installed cpvs, repository cps) of the host snapshot, or None without one."""
    global _host
    if _host is None:
        vdb = os.path.join(HOST_ROOT, "var", "db", "pkg")
        if not os.path.isdir(vdb):
            _host = False
            return None
        installed = sorted(f"{c}/{p}" for c in os.listdir(vdb) if os.path.isdir(os.path.join(vdb, c))
                           for p in os.listdir(os.path.join(vdb, c)) if not p.startswith("-MERGING-"))
        repo = os.path.join(HOST_ROOT, "var", "db", "repos", "gentoo")
        cps = []
        try:
            for c in open(os.path.join(repo, "profiles", "categories")).read().split():
                d = os.path.join(repo, c)
                if os.path.isdir(d):
                    cps += [f"{c}/{p}" for p in os.listdir(d) if os.path.isdir(os.path.join(d, p))]
        except OSError:
            pass
        _host = (installed, sorted(cps))
    return _host or None


def cp_of(cpv):
    cat, pf = cpv.split("/", 1)
    parts = pf.split("-")
    for i in range(len(parts) - 1, 0, -1):
        if parts[i][:1].isdigit():
            return f"{cat}/{'-'.join(parts[:i])}"
    return cpv


def host_case(r, host):
    installed, cps = host
    head, takes = r.choice(HOST_COMMANDS)
    if takes == "world":
        target = "@world"
    elif takes == "installed_cpv":
        target = "=" + r.choice(installed)
    elif takes == "installed":
        target = cp_of(r.choice(installed))
    elif takes == "name":
        target = r.choice(cps or [cp_of(c) for c in installed]).split("/", 1)[1]
    else:
        pool = cps if cps and r.random() < 0.5 else [cp_of(c) for c in installed]
        target = r.choice(pool)
    feats = {"kind_host": True, "cmd_" + "_".join(a.lstrip("-").replace("-", "_") for a in head): True}
    return {"kind": "host", "args": [*head, target]}, feats


# Phase bodies for merge cases: real files, directories, symlinks, a failing
# build, a message. S is the work directory (no sources to unpack).
MERGE_BODIES = [
    'S="${WORKDIR}"\nsrc_install() {\n\tinsinto /usr/share/${PN}\n\tnewins - version <<< "${PV}"\n}',
    'S="${WORKDIR}"\nsrc_install() {\n\texeinto /usr/bin\n\tnewexe - ${PN} <<< "#!/bin/sh"\n\tinsinto /etc/${PN}\n\tnewins - ${PN}.conf <<< "version=${PV}"\n}',
    'S="${WORKDIR}"\nsrc_install() {\n\tkeepdir /var/lib/${PN}\n\tinsinto /usr/share/${PN}\n\tnewins - data <<< "${PF}"\n\tdosym data /usr/share/${PN}/link\n}',
    'S="${WORKDIR}"\nsrc_install() {\n\tinsinto /usr/share/${PN}\n\tnewins - version <<< "${PV}"\n}\npkg_postinst() {\n\telog "${PN} ${PV} is installed"\n}',
    'S="${WORKDIR}"\nsrc_compile() {\n\tdie "the build is broken"\n}',
]


CONF_BODY = 'S="${WORKDIR}"\nsrc_install() {\n\tinsinto /etc/${PN}\n\tnewins - ${PN}.conf <<< "version=${PV}"\n}'
TARBALL_BODY = 'SRC_URI="${P}.tar.gz"\nS="${WORKDIR}/${P}"\nsrc_install() {\n\tinsinto /usr/share/${PN}\n\tdoins data.txt\n}'
NO_SIGNING = {"make.conf": ['FEATURES="${FEATURES} -binpkg-signing -gpg-keepalive"']}


def tarball(p):
    """A deterministic <p>.tar.gz holding <p>/data.txt, base64-encoded."""
    import base64, gzip, io, tarfile
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.GNU_FORMAT) as tar:
        data = f"{p}\n".encode()
        info = tarfile.TarInfo(f"{p}/data.txt")
        info.size, info.mtime, info.mode = len(data), 0, 0o644
        tar.addfile(info, io.BytesIO(data))
    packed = io.BytesIO()
    with gzip.GzipFile(fileobj=packed, mode="wb", mtime=0) as gz:
        gz.write(raw.getvalue())
    return base64.b64encode(packed.getvalue()).decode()


def merge_case(r):
    """A real merge (no --pretend) of a small tree whose ebuilds install files."""
    feats = {"kind_merge": True}
    names = r.sample(["app-misc/alpha", "app-misc/beta", "dev-libs/gamma", "dev-libs/delta"], r.randint(1, 3))
    ebuilds = {}
    for i, cp in enumerate(names):
        for v in sorted(r.sample(["1", "1.5", "2", "2-r1", "3"], r.randint(1, 2))):
            body = r.choices(range(len(MERGE_BODIES)), weights=[4, 3, 3, 2, 1])[0]
            feats[f"merge_body_{body}"] = True
            meta = {"EAPI": r.choice(["7", "8"]), "MISC_CONTENT": MERGE_BODIES[body]}
            later = names[i + 1:]
            if later and r.random() < 0.5:
                meta["RDEPEND"] = r.choice(later)
                feats["deps"] = True
            ebuilds[f"{cp}-{v}"] = meta
    installed = {}
    if r.random() < 0.4:
        cpv = r.choice(sorted(ebuilds))
        installed[cpv] = {"EAPI": ebuilds[cpv]["EAPI"], "COUNTER": "1"}
        feats["installed"] = True
    world = sorted({cpv.rsplit("-", 1)[0] if not cpv.split("-")[-1].startswith("r") else cpv.rsplit("-", 2)[0]
                    for cpv in installed if r.random() < 0.7})
    target = names[0]
    inst_cps = sorted({cp for cp in names if any(c.startswith(cp + "-") for c in installed)})
    options = [([], target), (["--oneshot"], target), (["--nodeps"], target), (["--update"], target),
               (["--noreplace"], target)]
    if inst_cps:
        options += [(["--unmerge"], inst_cps[0]), (["--deselect"], inst_cps[0])]
    options += [(["--buildpkg"], target)]
    if installed and world:
        options += [(["--depclean"], None)]
    head, atom = r.choice(options)
    feats["cmd_" + ("_".join(a.lstrip("-") for a in head) or "merge")] = True
    case = {"kind": "merge", "ebuilds": ebuilds, "installed": installed, "world": world,
            "user_config": {}, "args": ["--quiet-build=y", *head, *([atom] if atom else [])]}
    if head == ["--buildpkg"]:
        case["user_config"] = NO_SIGNING
        case["binpkg_state"] = True
    # Source tarballs (fetch from DISTDIR, unpack ${A}) and config
    # protection (an edited /etc file the merge must not overwrite).
    variant = r.random()
    target_cpvs = [cpv for cpv in sorted(ebuilds) if cpv.startswith(target + "-")]
    pn = target.split("/")[1]
    if variant < 0.2:
        feats["merge_tarball"] = True
        case["distfiles"] = {}
        for cpv in target_cpvs:
            p = cpv.split("/")[1]
            if p.rsplit("-", 1)[-1].startswith("r") and p.rsplit("-", 1)[-1][1:].isdigit():
                p = p.rsplit("-", 1)[0]  # ${P} has no revision
            ebuilds[cpv]["MISC_CONTENT"] = TARBALL_BODY
            case["distfiles"][f"{p}.tar.gz"] = tarball(p)
    elif variant < 0.4:
        feats["merge_confprotect"] = True
        for cpv in target_cpvs:
            ebuilds[cpv]["MISC_CONTENT"] = CONF_BODY
        case["root_files"] = {f"/etc/{pn}/{pn}.conf": "locally edited\n"}
    return case, feats


def jobs_case(r):
    """A parallel merge (--jobs). Only a dependency chain: emerge starts
    independent packages together and prints them in the order they finish,
    which changes from run to run, while a chain finishes in one order."""
    feats = {"kind_merge": True, "cmd_jobs": True}
    names = r.sample(["app-misc/alpha", "app-misc/beta", "dev-libs/gamma", "dev-libs/delta"], r.randint(2, 4))
    dep = r.choice(["RDEPEND", "DEPEND", "BDEPEND"])
    feats["jobs_" + dep.lower()] = True
    ebuilds = {}
    for i, cp in enumerate(names):
        body = r.choices(range(len(MERGE_BODIES)), weights=[4, 3, 3, 2, 1])[0]
        feats[f"merge_body_{body}"] = True
        meta = {"EAPI": r.choice(["7", "8"]), "MISC_CONTENT": MERGE_BODIES[body]}
        if i + 1 < len(names):
            meta[dep] = names[i + 1]
        ebuilds[f"{cp}-1"] = meta
    jobs = r.choice([["--jobs=2"], ["--jobs=4"], ["--jobs"], ["-j3"], ["--jobs=3", "--load-average=100"]])
    extra = []
    if r.random() < 0.3:
        extra.append("--keep-going")
        feats["jobs_keep_going"] = True
    # Every target is in the chain, so the order stays fixed.
    targets = sorted(r.sample(names, r.choice([1, 1, 2])), key=names.index)
    case = {"kind": "merge", "ebuilds": ebuilds, "installed": {}, "world": [], "user_config": {},
            "args": ["--quiet-build=y", *jobs, *extra, *targets]}
    return case, feats


def resume_case(r):
    """A merge that fails on a broken build, then emerge --resume (with or
    without --skipfirst) in the same tree: Portage keeps the resume list in
    var/cache/edb/mtimedb."""
    feats = {"kind_merge": True}
    names = ["app-misc/alpha", "app-misc/beta", "dev-libs/gamma", "dev-libs/delta"]
    broken = r.choice(names[:3])
    ebuilds = {}
    for cp in names:
        body = 4 if cp == broken else r.choice([0, 1, 2, 3])
        ebuilds[f"{cp}-1"] = {"EAPI": r.choice(["7", "8"]), "MISC_CONTENT": MERGE_BODIES[body]}
    if r.random() < 0.5:
        # A chain: alpha needs beta needs gamma needs delta.
        feats["resume_chain"] = True
        for a, b in zip(names, names[1:]):
            ebuilds[f"{a}-1"]["RDEPEND"] = b
        targets = [names[0]]
    else:
        targets = r.sample(names, r.randint(2, 4))
        if broken not in targets:
            targets[0] = broken
    first = ["--quiet-build=y", *targets]
    if r.random() < 0.2:
        first.insert(1, "--oneshot")
        feats["resume_oneshot"] = True
    head = r.choice([["--resume"], ["--resume", "--skipfirst"], ["--resume", "--skipfirst"], ["--resume", "--pretend"]])
    feats["cmd_" + "_".join(a.lstrip("-") for a in head)] = True
    case = {"kind": "merge", "ebuilds": ebuilds, "installed": {}, "world": [], "user_config": {},
            "before": [first], "args": ["--quiet-build=y", *head]}
    if r.random() < 0.1:
        del case["before"]  # nothing to resume
        feats["resume_nothing"] = True
    return case, feats


def synced_ebuild(r, v):
    """An ebuild of the synced repository, which installs a file."""
    return f'EAPI=8\nSLOT="0"\nKEYWORDS="x86"\n{MERGE_BODIES[r.choice([0, 3])]}\n'


def sync_case(r):
    """emerge --sync of a repository whose source is a local git repository
    (file://, built in the tree with fixed commit dates): a first clone, an
    update, or nothing new; sometimes followed by a merge from it."""
    feats = {"kind_merge": True, "cmd_sync": True}
    pkg = "app-misc/synced"
    commits = [{"profiles/repo_name": "synced\n", "metadata/layout.conf": "masters = test_repo\nthin-manifests = true\n",
                f"{pkg}/synced-1.ebuild": synced_ebuild(r, "1")}]
    removed = False
    for v in r.sample(["1.5", "2", "3"], r.randint(0, 2)):
        change = {f"{pkg}/synced-{v}.ebuild": synced_ebuild(r, v)}
        if not removed and r.random() < 0.3:
            change[f"{pkg}/synced-1.ebuild"] = None  # the old version is removed
            removed = True
        commits.append(change)
    cloned = r.choice([0, 0, 1, len(commits)])
    spec = {"repo": "synced", "commits": commits, "cloned": cloned}
    feats["sync_" + ("clone" if cloned == 0 else "update" if cloned < len(commits) else "current")] = True
    if cloned and r.random() < 0.3:
        spec["local"] = {"profiles/repo_name": "synced\n# edited\n"}
        feats["sync_local_edit"] = True
    if r.random() < 0.3:
        spec["conf"] = {"volatile": r.choice(["yes", "no"])}
        feats["sync_volatile_" + spec["conf"]["volatile"]] = True
    ebuilds = {"app-misc/alpha-1": {"EAPI": "8", "MISC_CONTENT": MERGE_BODIES[0]}}
    head = r.choice([["--sync"], ["--sync"], ["--sync", "synced"], ["--quiet", "--sync"], ["--sync", "test_repo"]])
    case = {"kind": "merge", "ebuilds": ebuilds, "installed": {}, "world": [], "user_config": {}, "sync": spec,
            "args": head}
    if r.random() < 0.3:
        # The synced repository is read by the next command.
        feats["sync_then_merge"] = True
        case["before"] = [["--sync"]]
        case["args"] = ["--quiet-build=y", pkg]
    return case, feats


# Binary packages. Resolution: the binary packages of a case are written by
# ResolverPlayground (binpkgs= for PKGDIR, binrepos= for a binhost whose
# binrepos.conf sync-uri is a local path), from metadata only, as upstream's
# resolver tests do (tests/resolver/test_binary_pkg_ebuild_visibility.py,
# test_useflags.py, test_changed_deps.py, binpkg_multi_instance/). They differ
# from their ebuilds on purpose: USE, IUSE, deps, SLOT, no ebuild at all, a
# mask, several build ids.
BINPKG_RESOLVE_OPTIONS = [
    ["--usepkg"], ["-k"], ["--usepkgonly"], ["-K"], ["--usepkg", "--update", "--deep"],
    ["--usepkgonly", "--update", "--deep"], ["-k", "--newuse"], ["-K", "--changed-use"],
]


def binpkg_meta(r, ebuild, feats):
    """A binary package of an ebuild, built some while ago: usually the same,
    sometimes with other USE, IUSE, deps or SLOT."""
    meta = {k: v for k, v in ebuild.items() if k in ("EAPI", "SLOT", "IUSE", "DEPEND", "RDEPEND", "BDEPEND", "KEYWORDS")}
    iuse = [f.lstrip("+-") for f in meta.get("IUSE", "").split()]
    defaults = [f[1:] for f in meta.get("IUSE", "").split() if f.startswith("+")]
    meta["USE"] = " ".join(defaults)
    change = r.random()
    if change < 0.15 and iuse:
        meta["USE"] = " ".join(f for f in iuse if r.random() < 0.5)
        feats["binpkg_other_use"] = True
    elif change < 0.25:
        extra = r.choice([f for f in FLAGS if f not in iuse])
        meta["IUSE"] = (meta.get("IUSE", "") + " " + extra).strip()
        if r.random() < 0.5:
            meta["USE"] = (meta["USE"] + " " + extra).strip()
        feats["binpkg_other_iuse"] = True
    elif change < 0.4:
        var = r.choice(["RDEPEND", "DEPEND"])
        if meta.get(var):
            del meta[var]
        else:
            meta[var] = r.choice(["app-misc/foo", "dev-libs/bar", ">=sys-apps/baz-2"])
        feats["binpkg_changed_deps"] = True
    elif change < 0.47:
        meta["SLOT"] = r.choice(["1", "2", "0/1"])
        feats["binpkg_other_slot"] = True
    return meta


def binpkg_resolve_case(r):
    """A resolution with binary packages present (resolve or emerge -p)."""
    case, feats = resolve_case(r)
    feats = {k: v for k, v in feats.items() if not k.startswith("opt_") and k != "kind_resolve"}
    feats["kind_binpkg"] = True
    ebuilds, user_config = case["ebuilds"], case["user_config"]
    multi = r.random() < 0.2
    binpkgs = []
    for cpv in sorted(ebuilds):
        if r.random() < 0.6:
            for build_id in range(1, (r.choice([2, 3]) if multi else 1) + 1):
                meta = binpkg_meta(r, ebuilds[cpv], feats)
                if multi:
                    meta["BUILD_ID"], meta["BUILD_TIME"] = str(build_id), str(build_id)
                binpkgs.append([cpv, meta])
    if multi:
        feats["binpkg_build_id"] = True
        user_config.setdefault("make.conf", []).append('FEATURES="${FEATURES} binpkg-multi-instance"')
        # Installed with an older build id (test_rebuilt_binaries.py).
        for cpv, meta in binpkgs:
            if cpv in case["installed"]:
                case["installed"][cpv].update(BUILD_ID="1", BUILD_TIME="1")
    if r.random() < 0.25:
        # A binary package newer than every ebuild (no ebuild for it).
        cpv = sorted(ebuilds)[-1]
        cp = cp_of(cpv)
        binpkgs.append([cp + "-9", {"EAPI": "8"}])
        feats["binpkg_no_ebuild"] = True
    if binpkgs and r.random() < 0.15:
        cpv = r.choice(binpkgs)[0]
        user_config.setdefault("package.mask", []).append("=" + cpv)
        feats["binpkg_masked"] = True
    if binpkgs and r.random() < 0.1:
        r.choice(binpkgs)[1]["KEYWORDS"] = "~x86"
        feats["binpkg_unstable"] = True
    if r.random() < 0.3:
        user_config.setdefault("make.conf", []).append('BINPKG_FORMAT="xpak"')
        feats["binpkg_xpak"] = True
    args = list(r.choice(BINPKG_RESOLVE_OPTIONS))
    if binpkgs and r.random() < 0.3:
        # Some of them on a binhost instead of PKGDIR.
        remote = [b for b in binpkgs if r.random() < 0.6] or binpkgs[:1]
        binpkgs = [b for b in binpkgs if b not in remote]
        case["binrepos"] = {"test_binhost": remote}
        args = [r.choice(["--getbinpkg", "-g", "--getbinpkgonly", "-G"])] + [a for a in args[1:]]
        feats["binpkg_binhost"] = True
    case["binpkgs"] = binpkgs
    for opt, values, p in [("--binpkg-respect-use", ["y", "n"], 0.3), ("--binpkg-changed-deps", ["y", "n"], 0.25),
                           ("--with-bdeps", ["y", "n"], 0.2), ("--use-ebuild-visibility", ["y"], 0.15),
                           ("--changed-deps", ["y"], 0.1), ("--dynamic-deps", ["n"], 0.1)]:
        if r.random() < p:
            args.append(f"{opt}={r.choice(values)}")
            feats["opt_" + opt.lstrip("-").replace("-", "_")] = True
    if multi and r.random() < 0.5:
        args.append("--rebuilt-binaries")
        feats["opt_rebuilt_binaries"] = True
    for a in args:
        feats["opt_" + a.lstrip("-").split("=")[0].replace("-", "_")] = True
    targets = [t for t in case["args"] if not t.startswith("-")]
    if r.random() < 0.35:
        case["kind"] = "emerge"
        args = [r.choice(["-p", "-pv"])] + args
    case["args"] = args + targets
    return case, feats


# Real merges from binary packages: Portage's own emerge builds them in the
# case's tree when it is written (the adapters' "binpkg_builds"), so both
# sides start from the very same files; then emerge -k/-K/-g/-G installs them.
# Or no packages yet, and --buildpkg/--buildpkgonly makes them. Every one
# compares PKGDIR afterwards: its Packages index and what each package holds
# ("binpkg_state").
def binpkg_merge_case(r):
    feats = {"kind_merge": True, "kind_binpkg_merge": True}
    names = r.sample(["app-misc/alpha", "app-misc/beta", "dev-libs/gamma"], r.randint(1, 3))
    ebuilds = {}
    for i, cp in enumerate(names):
        for v in sorted(r.sample(["1", "2"], r.randint(1, 2))):
            body = r.choices(range(4), weights=[4, 3, 3, 2])[0]
            meta = {"EAPI": r.choice(["7", "8"]), "MISC_CONTENT": MERGE_BODIES[body]}
            if r.random() < 0.3:
                meta["IUSE"] = r.choice(["ssl", "+ssl", "doc +X"])
                feats["binpkg_iuse"] = True
            if i + 1 < len(names) and r.random() < 0.5:
                meta["RDEPEND"] = names[i + 1]
                feats["deps"] = True
            ebuilds[f"{cp}-{v}"] = meta
    fmt = r.choice(["gpkg", "gpkg", "xpak"])
    feats["binpkg_" + fmt] = True
    make_conf = list(NO_SIGNING["make.conf"]) + [f'BINPKG_FORMAT="{fmt}"']
    target = names[0]
    case = {"kind": "merge", "ebuilds": ebuilds, "installed": {}, "world": [], "user_config": {"make.conf": make_conf},
            "binpkg_state": True}
    shape = r.choices(["usepkg", "use", "binhost", "no_ebuild", "build_id", "buildpkg"], weights=[4, 2, 2, 1, 1, 3])[0]
    feats["binpkg_merge_" + shape] = True
    if shape == "buildpkg":
        head = r.choice([["--buildpkg"], ["-b"], ["--buildpkgonly"], ["-B"], ["--buildpkgonly", "--nodeps"],
                         ["--buildpkg", "--oneshot"]])
        feats["cmd_" + "_".join(a.lstrip("-") for a in head)] = True
        case["args"] = ["--quiet-build=y", *head, target]
        return case, feats
    # What is built first: every version, or only the oldest (so -k sees a
    # newer ebuild than its binary package).
    built = sorted(ebuilds) if r.random() < 0.6 else [min(c for c in ebuilds if c.startswith(cp + "-")) for cp in names]
    build = {"args": ["--buildpkgonly", "--nodeps", "--oneshot", *("=" + c for c in built)]}
    head = r.choice([["--usepkgonly"], ["-K"], ["--usepkg"], ["-k"]])
    if shape == "use":
        # Built with other USE than the case's config.
        build["env"] = {"USE": r.choice(["ssl", "-ssl", "doc", "-X"])}
        head = [*head, f"--binpkg-respect-use={r.choice(['y', 'n'])}"]
    builds = [build]
    if shape == "build_id":
        builds.append(dict(build))  # a second build: a second build id
    if shape == "binhost":
        build["binrepo"] = "test_binhost"
        # A real fetch runs the trust helper first (bintree.py:1376-1384),
        # /usr/bin/getuto by default (make.globals:156), which refuses to run
        # as a user; upstream's emerge tests use one that does nothing
        # (tests/emerge/test_baseline.py:134, 168).
        make_conf.append('PORTAGE_TRUST_HELPER="true"')
        if fmt == "gpkg":
            # A binhost's gpkg must be signed (verify-signature, on for gpkg):
            # signed with the playground's test key, or the check turned off,
            # or neither (the merge fails verifying it).
            trust = r.choices(["signed", "unverified", "unsigned"], weights=[2, 2, 1])[0]
            feats["binpkg_binhost_" + trust] = True
            if trust == "signed":
                make_conf.remove(NO_SIGNING["make.conf"][0])
            elif trust == "unverified":
                build["binrepo_conf"] = {"verify-signature": "false"}
        head = r.choice([["--getbinpkg"], ["-g"], ["--getbinpkgonly"], ["-G"]])
    if shape == "no_ebuild":
        case["drop_ebuilds"] = [built[-1]]
        head = r.choice([["--usepkgonly"], ["-K"]])
    case["binpkg_builds"] = builds
    if r.random() < 0.2:
        head = [*head, "--update"]
    feats["cmd_" + "_".join(a.lstrip("-").split("=")[0] for a in head)] = True
    case["args"] = ["--quiet-build=y", *head, target]
    return case, feats


_gentoo = None


def gentoo_alternatives():
    """{cpv: (EAPI, the ebuild after its EAPI line, {eclass: text})} for the
    app-alternatives/* ebuilds of the host snapshot's ::gentoo, or None.
    They have no SRC_URI: real Gentoo ebuild and eclass code that builds
    without fetching anything."""
    global _gentoo
    if _gentoo is None:
        repo = os.path.join(HOST_ROOT, "var", "db", "repos", "gentoo")
        found = {}
        for cat_pkg in sorted(os.listdir(os.path.join(repo, "app-alternatives"))) if os.path.isdir(
                os.path.join(repo, "app-alternatives")) else []:
            d = os.path.join(repo, "app-alternatives", cat_pkg)
            for name in sorted(os.listdir(d)) if os.path.isdir(d) else []:
                if not name.endswith(".ebuild"):
                    continue
                text = open(os.path.join(d, name)).read()
                eapi = re.search(r"^EAPI=(\S+)$", text, re.M)
                if not eapi or "SRC_URI" in text:
                    continue
                eclasses, todo = {}, re.findall(r"^inherit (.*)$", text, re.M)
                while todo:
                    for ec in todo.pop().split():
                        if ec not in eclasses:
                            eclasses[ec] = open(os.path.join(repo, "eclass", ec + ".eclass")).read()
                            todo += re.findall(r"^\s*inherit (.*)$", eclasses[ec], re.M)
                body = text[eapi.end() + 1:]
                found[f"app-alternatives/{name[:-len('.ebuild')]}"] = (eapi.group(1), body, eclasses)
        _gentoo = found
    return _gentoo or None


# Real ::gentoo packages with a build system, each with the distfiles its
# SRC_URI names: small sources that build in seconds, one per build style
# (plain make, autotools econf, cmake, meson). They build in the case's
# prefix (EPREFIX is the tree), so nothing may need ${BROOT}/bin/bash
# (sys-apps/which does). The case names the distfiles;
# both adapters copy them from this machine's DISTDIR (HOST_DISTFILES, the
# legacy adapter's HOST_DISTDIR) into the case's DISTDIR, where egencache
# writes the Manifest's DIST lines from them.
REAL_BUILDS = {
    "app-text/tree-2.2.1": ["unix-tree-2.2.1.tar.bz2"],
    "net-misc/sipcalc-1.1.6-r1": ["sipcalc-1.1.6.tar.gz"],
    "net-libs/llhttp-9.4.3": ["llhttp-release-v9.4.3.tar.gz"],
    "dev-libs/inih-62": ["inih-62.tar.gz"],
}
HOST_DISTFILES = "/var/cache/distfiles"
# profiles/base/make.defaults' IUSE_IMPLICIT, as make.conf lines.
GENTOO_IMPLICIT_IUSE = ('IUSE_IMPLICIT="prefix prefix-guest prefix-stack"',)

_real_builds = None


def gentoo_ebuild(repo, cpv):
    """(EAPI, the ebuild after its EAPI line, {eclass: text}) of a ::gentoo
    ebuild of the host snapshot, with every eclass it inherits."""
    cat, pf = cpv.split("/")
    pn = re.sub(r"-[0-9][^-]*(-r[0-9]+)?$", "", pf)
    text = open(os.path.join(repo, cat, pn, pf + ".ebuild")).read()
    eapi = re.search(r"^EAPI=(\S+)$", text, re.M)
    # Every inherit, conditional ones too ("[[ ${EAPI} == 8 ]] && inherit
    # eapi9-pipestatus"), of the eclasses that exist.
    eclasses, todo = {}, [text]
    while todo:
        for line in todo.pop().split("\n"):
            if line.lstrip().startswith("#"):
                continue
            for m in re.finditer(r"(?:^|[\s;&|])inherit\s+([^;&|#]*)", line):
                for ec in m.group(1).split():
                    path = os.path.join(repo, "eclass", ec + ".eclass")
                    if ec not in eclasses and os.path.exists(path):
                        eclasses[ec] = open(path).read()
                        todo.append(eclasses[ec])
    return eapi.group(1), text[eapi.end() + 1:], eclasses


def gentoo_real_builds():
    """{cpv: (EAPI, body, eclasses, distfiles)} for the REAL_BUILDS whose
    ebuild is in the host snapshot and whose distfiles this machine has, with
    the size the snapshot's Manifest records; or None."""
    global _real_builds
    if _real_builds is None:
        repo = os.path.join(HOST_ROOT, "var", "db", "repos", "gentoo")
        found = {}
        for cpv, distfiles in REAL_BUILDS.items():
            cat, pf = cpv.split("/")
            pkg_dir = os.path.join(repo, cat, re.sub(r"-[0-9][^-]*(-r[0-9]+)?$", "", pf))
            try:
                sizes = {f[1]: int(f[2]) for f in (l.split() for l in open(os.path.join(pkg_dir, "Manifest")))
                         if f and f[0] == "DIST"}
                if not os.path.exists(os.path.join(pkg_dir, pf + ".ebuild")) or any(
                        os.path.getsize(os.path.join(HOST_DISTFILES, d)) != sizes.get(d) for d in distfiles):
                    continue
            except OSError:
                continue
            found[cpv] = (*gentoo_ebuild(repo, cpv), distfiles)
        _real_builds = found
    return _real_builds or None


def gentoo_build_case(r, builds):
    """A real ::gentoo package fetched (from DISTDIR), unpacked, configured,
    compiled and installed with its own build system."""
    cpv = r.choice(sorted(builds))
    eapi, body, eclasses, distfiles = builds[cpv]
    cp = cpv.rsplit("-", 2)[0] if re.search(r"-r[0-9]+$", cpv) else cpv.rsplit("-", 1)[0]
    feats = {"kind_merge": True, "gentoo_build": True, "gentoo_real_build": True}
    # The playground's profile has none of ::gentoo's base profile; eclasses
    # ask for its implicit IUSE (cmake.eclass: usex prefix-guest).
    user_config = {"make.conf": list(GENTOO_IMPLICIT_IUSE)}
    head = r.choice([["--nodeps"], ["--nodeps", "--oneshot"], ["--nodeps", "--buildpkg"]])
    feats["cmd_" + "_".join(a.lstrip("-") for a in head)] = True
    if "--buildpkg" in head:
        user_config["make.conf"] += NO_SIGNING["make.conf"]
    case = {"kind": "merge", "ebuilds": {cpv: {"EAPI": eapi, "MISC_CONTENT": body}}, "installed": {}, "world": [],
            "eclasses": eclasses, "host_distfiles": distfiles, "user_config": user_config,
            "args": ["--quiet-build=y", *head, cp]}
    return case, feats


def gentoo_case(r, ebuilds):
    """A real ::gentoo ebuild and its eclasses (copied into the case), built
    and merged: an app-alternatives/* package, whose alternative is a USE flag."""
    cpv = r.choice(sorted(ebuilds))
    eapi, body, eclasses = ebuilds[cpv]
    cp = cpv.rsplit("-", 2)[0] if re.search(r"-r[0-9]+$", cpv) else cpv.rsplit("-", 1)[0]
    flags = re.findall(r'^\s*"?([a-z0-9]+):', re.search(r"ALTERNATIVES=\((.*?)\)", body, re.S).group(1), re.M)
    feats = {"kind_merge": True, "gentoo_build": True}
    user_config = {}
    if len(flags) > 1 and r.random() < 0.4:
        # Another alternative than the default (the first).
        user_config["package.use"] = [f"{cp} -{flags[0]} {r.choice(flags[1:])}"]
        feats["gentoo_alternative"] = True
    head = r.choice([["--nodeps"], ["--nodeps", "--oneshot"], ["--nodeps", "--buildpkg"]])
    feats["cmd_" + "_".join(a.lstrip("-") for a in head)] = True
    if "--buildpkg" in head:
        user_config["make.conf"] = NO_SIGNING["make.conf"]
    case = {"kind": "merge", "ebuilds": {cpv: {"EAPI": eapi, "MISC_CONTENT": body}}, "installed": {}, "world": [],
            "eclasses": eclasses, "user_config": user_config, "args": ["--quiet-build=y", *head, cp]}
    return case, feats

# --autounmask-write: where emerge appends each change (depgraph.py
# find_config_file) and how CONFIG_PROTECT redirects it. Each config file
# the changes go to is absent, a file (with or without a final newline), an
# empty directory, a directory holding only skipped names (dot files, ~
# backups, VCS directories), or a directory of several files and
# subdirectories, maybe with ._cfg files already there.
AUTOUNMASK_LAYOUTS = ("absent", "file", "file_no_newline", "empty_dir", "skipped_only", "several", "cfg_present")
AUTOUNMASK_LINES = {"package.accept_keywords": "dev-libs/Other ~x86", "package.use": "dev-libs/Other foo",
                    "package.unmask": "dev-libs/Other", "package.license": "dev-libs/Other TEST"}
AUTOUNMASK_PROTECT = ((), ('CONFIG_PROTECT_MASK="/etc/portage"',), ('CONFIG_PROTECT="-* /usr"',),
                      ('CONFIG_PROTECT="/etc/portage/package.use"',))


def autounmask_layout(r, name, line, root_files, root_dirs):
    layout = r.choice(AUTOUNMASK_LAYOUTS)
    base = "etc/portage/" + name
    if layout == "file":
        root_files[base] = line + "\n"
    elif layout == "file_no_newline":
        root_files[base] = line
    elif layout == "empty_dir":
        root_dirs.append(base)
    elif layout == "skipped_only":
        root_files[base + "/.keep"] = ""
        root_files[base + "/old~"] = line + "\n"
        root_files[base + "/CVS/Entries"] = line + "\n"
    elif layout in ("several", "cfg_present"):
        root_files[base + "/10-first"] = line + "\n"
        root_files[base + "/sub/20-second"] = line + "\n"
        root_files[base + "/zz-last~"] = line + "\n"
        if layout == "cfg_present":
            root_files[base + "/sub/._cfg0002_20-second"] = line + "\n"
            root_files[base + "/._cfg0000_package.x"] = line + "\n"
    return layout


def autounmask_write_case(r):
    feats = {"kind_autounmask_write": True}
    kinds = r.sample(["keyword", "use", "mask", "license"], r.choice([1, 1, 2]))
    ebuilds = {"dev-libs/A-1": {"EAPI": "7"}}
    rdepend = []
    make_conf, mask = [], []
    if "keyword" in kinds:
        ebuilds["dev-libs/A-1"]["KEYWORDS"] = "~x86"
    if "use" in kinds:
        ebuilds["dev-libs/B-1"] = {"EAPI": "7", "IUSE": "foo bar"}
        if r.random() < 0.5:
            ebuilds["dev-libs/B-2"] = {"EAPI": "7", "IUSE": "foo bar", "KEYWORDS": "~x86"}
        rdepend.append(r.choice(["dev-libs/B[foo]", "dev-libs/B[foo,-bar]"]))
    if "mask" in kinds:
        ebuilds["dev-libs/C-1"] = {"EAPI": "7"}
        rdepend.append("dev-libs/C")
        mask = ["# masked for testing", "# (two comment lines)", "dev-libs/C"]
    if "license" in kinds:
        ebuilds["dev-libs/D-1"] = {"EAPI": "7", "LICENSE": "TEST"}
        rdepend.append("dev-libs/D")
        make_conf.append('ACCEPT_LICENSE="-* GPL-2"')
    if rdepend:
        ebuilds["dev-libs/A-1"]["RDEPEND"] = " ".join(rdepend)
    root_files, root_dirs = {}, []
    for name in ("package.accept_keywords", "package.use", "package.unmask", "package.license"):
        feats["autounmask_" + name.replace(".", "_") + "_" + autounmask_layout(
            r, name, AUTOUNMASK_LINES[name], root_files, root_dirs)] = True
    protect = r.choice(AUTOUNMASK_PROTECT)
    make_conf += list(protect)
    feats["autounmask_protect_" + str(AUTOUNMASK_PROTECT.index(protect))] = True
    head = ["--autounmask-write"]
    # Keyword, mask and license changes need --autounmask=y
    # (create_depgraph_params.py:57-95); USE changes are on by default.
    if any(k in kinds for k in ("keyword", "mask", "license")) or r.random() < 0.3:
        head.insert(0, "--autounmask=y")
    extra = r.choice([[], [], ["--autounmask-write=n"], ["-p"], ["--quiet"], ["--autounmask-unrestricted-atoms=y"], ["-v"]])
    args = head + extra + ["dev-libs/A"]
    user_config = {"make.conf": make_conf} if make_conf else {}
    if mask:
        user_config["package.mask"] = mask
    case = {"kind": "emerge", "config_state": True, "ebuilds": ebuilds, "installed": {}, "world": [],
            "user_config": user_config, "root_files": root_files, "root_dirs": root_dirs, "args": args}
    # --autounmask-continue writes without CONFIG_PROTECT and goes on to merge.
    if r.random() < 0.2:
        case["kind"] = "merge"
        case["args"] = (["--autounmask=y"] if "--autounmask=y" in head else []) + [
            "--autounmask-continue", "--quiet-build=y", "dev-libs/A"]
        feats["autounmask_continue"] = True
    for k in kinds:
        feats["autounmask_change_" + k] = True
    for a in extra:
        feats["autounmask_opt_" + a.lstrip("-").replace("-", "_").replace("=", "_")] = True
    return case, feats


def make_case(r):
    # A few cases a pass run on the copy of this machine, when there is one.
    # The draw happens either way, so a machine without a snapshot generates
    # the same other cases.
    if r.random() < 0.025 * BOOST.get("host", 1.0):
        host = host_packages()
        if host:
            return host_case(r, host)
    # A real ::gentoo build, from the same copy.
    if r.random() < 0.015 * BOOST.get("merge", 1.0):
        # A quarter of them a package with a real build system (slower).
        builds = gentoo_real_builds()
        if builds and r.random() < 0.25:
            return gentoo_build_case(r, builds)
        gentoo = gentoo_alternatives()
        if gentoo:
            return gentoo_case(r, gentoo)
    # A case from Portage's own resolver tests, mutated (upstream.py). The
    # draw happens either way, as for host cases.
    if r.random() < UPSTREAM_RATE * BOOST.get("resolve", 1.0):
        found = upstream.scenarios()
        if found:
            return upstream.upstream_case(r, found)
    # Binary packages: a resolution with them present, or a real merge of
    # Portage-built ones (or building them).
    if r.random() < 0.02 * BOOST.get("emerge", 1.0):
        return autounmask_write_case(r)
    pick, weight = r.random(), BOOST.get("binpkg", 1.0)
    if pick < 0.035 * weight:
        return binpkg_resolve_case(r)
    if pick < 0.06 * weight:
        return binpkg_merge_case(r)
    shares = [("merge", 0.05 * BOOST.get("merge", 1.0)), ("jobs", 0.02 * BOOST.get("merge", 1.0)),
              ("resume", 0.02 * BOOST.get("merge", 1.0)), ("sync", 0.02 * BOOST.get("sync", 1.0)), ("emerge", 0.35 * BOOST.get("emerge", 1.0)), ("vercmp", 0.1 * BOOST.get("vercmp", 1.0)),
              ("atom", 0.1 * BOOST.get("atom", 1.0)), ("resolve", 0.45 * BOOST.get("resolve", 1.0))]
    pick = r.choices([s for s, _ in shares], weights=[w for _, w in shares])[0]
    if pick == "emerge":
        return emerge_case(r)
    if pick == "merge":
        return merge_case(r)
    if pick == "jobs":
        return jobs_case(r)
    if pick == "resume":
        return resume_case(r)
    if pick == "sync":
        return sync_case(r)
    k = {"vercmp": 0.0, "atom": 0.2, "resolve": 0.5}[pick]
    if k < 0.15:
        return {"kind": "vercmp", "a": version(r, 0.08), "b": version(r, 0.08)}, {"kind_vercmp": True}
    if k < 0.3:
        a = atom(r, invalid_rate=0.1)
        f = {"kind_atom": True, "atom_use": "[" in a, "atom_slot": ":" in a.split("::")[0], "atom_repo": "::" in a}
        return {"kind": "atom", "atom": a}, f
    return resolve_case(r)


def main():
    count, seed = int(sys.argv[1]), int(sys.argv[2])
    r = random.Random(seed)
    for _ in range(count):
        case, feats = make_case(r)
        case["features"] = feats
        print(json.dumps(case, sort_keys=True))


if __name__ == "__main__":
    main()
