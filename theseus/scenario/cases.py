#!/usr/bin/env python3
"""theseus production traffic for diverge: seeded emerge cases.

    python3 theseus/scenario/cases.py <count> <seed>

Prints <count> cases as JSON lines (the format in theseus/README.md). Hidden
from worker worktrees: workers see fingerprints, never these cases.

The mix: version comparisons and atom parses (cheap, wide), and mostly
resolver requests against small generated repositories, with installed
packages, slots and sub-slots, keywords, IUSE defaults, USE-conditional and
|| deps, slot operators, USE deps, blockers, and emerge's update options.
"""

import json
import os
import random
import sys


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
    return case, feats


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
    tree["kind"] = "emerge"
    tree["args"] = args
    return tree, feats


def make_case(r):
    shares = [("emerge", 0.35 * BOOST.get("emerge", 1.0)), ("vercmp", 0.1 * BOOST.get("vercmp", 1.0)),
              ("atom", 0.1 * BOOST.get("atom", 1.0)), ("resolve", 0.45 * BOOST.get("resolve", 1.0))]
    pick = r.choices([s for s, _ in shares], weights=[w for _, w in shares])[0]
    if pick == "emerge":
        return emerge_case(r)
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
