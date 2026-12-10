#!/usr/bin/env python3
"""Cases derived from Portage's own resolver tests.

Upstream's tests (research/portage/lib/portage/tests/resolver/**) build each
tree as Python literals: the ebuilds, installed, binpkgs, world, user_config,
profile and repo_configs keywords of ResolverPlayground, and the request and
options of each ResolverPlaygroundTestCase. scenarios() reads those literals
with the ast module (never importing or running the tests), and
upstream_case() turns one into a case, mutated per seed: versions, sub-slots,
USE, built slot-operator deps, options, and dropped or added deps.

    python3 theseus/scenario/upstream.py            the scenarios found, by test

Tests whose trees are not literals (computed in loops, helper functions,
setUp) are skipped.
"""

import ast
import copy
import functools
import os
import re
import subprocess
import sys

PLAYGROUND_KEYS = ("ebuilds", "installed", "binpkgs", "world", "user_config", "profile", "repo_configs", "sets")
# Names upstream's tests import and loop over (portage/const.py).
KNOWN_NAMES = {"SUPPORTED_GENTOO_BINPKG_FORMATS": ("xpak", "gpkg"), "True": True, "False": False, "None": None}


def portage_dir():
    """research/portage of the main checkout (worktrees share it: it is gitignored)."""
    env = os.environ.get("DIVERGE_PORTAGE")
    if env:
        return env
    here = os.path.dirname(os.path.abspath(__file__))
    try:
        common = subprocess.run(["git", "rev-parse", "--path-format=absolute", "--git-common-dir"], cwd=here,
                                capture_output=True, text=True, check=True).stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return None
    return os.path.join(os.path.dirname(common), "research", "portage")


class Unsupported(Exception):
    pass


def ev(node, env):
    """The value of a literal expression, with names looked up in env."""
    if isinstance(node, ast.Constant):
        return node.value
    if isinstance(node, (ast.List, ast.Tuple, ast.Set)):
        out = []
        for elt in node.elts:
            if isinstance(elt, ast.Starred):
                out.extend(ev(elt.value, env))
            else:
                out.append(ev(elt, env))
        return out
    if isinstance(node, ast.Dict):
        out = {}
        for k, v in zip(node.keys, node.values):
            if k is None:
                out.update(ev(v, env))
            else:
                key = ev(k, env)
                if isinstance(key, list):
                    key = tuple(key)
                out[key] = ev(v, env)
        return out
    if isinstance(node, ast.Name):
        if node.id in env:
            return copy.deepcopy(env[node.id])
        if node.id in KNOWN_NAMES:
            return KNOWN_NAMES[node.id]
        raise Unsupported(node.id)
    if isinstance(node, ast.UnaryOp) and isinstance(node.op, ast.USub):
        return -ev(node.operand, env)
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Add):
        a, b = ev(node.left, env), ev(node.right, env)
        if type(a) is not type(b):
            raise Unsupported("mixed +")
        return a + b
    if isinstance(node, ast.JoinedStr):
        parts = []
        for v in node.values:
            if isinstance(v, ast.FormattedValue):
                if v.format_spec is not None or v.conversion != -1:
                    raise Unsupported("format spec")
                value = ev(v.value, env)
                if not isinstance(value, (str, int)):
                    raise Unsupported("f-string value")
                parts.append(str(value))
            else:
                parts.append(v.value)
        return "".join(parts)
    if isinstance(node, ast.Call) and isinstance(node.func, ast.Name) and not node.keywords:
        if node.func.id in ("dict", "list", "tuple", "set", "frozenset") and len(node.args) == 1:
            value = ev(node.args[0], env)
            return dict(value) if node.func.id == "dict" else list(value)
    if (isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute) and node.func.attr == "copy"
            and not node.args and not node.keywords):
        return ev(node.func.value, env)
    raise Unsupported(type(node).__name__)


def call_name(node):
    f = node.func
    return f.id if isinstance(f, ast.Name) else f.attr if isinstance(f, ast.Attribute) else None


def walk_body(body, env, found):
    """Walk statements in order, keeping literal assignments in env and
    recording ResolverPlayground / ResolverPlaygroundTestCase calls with the
    values they see. A for loop binds its target to the first item."""
    for stmt in body:
        if isinstance(stmt, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            continue
        if isinstance(stmt, ast.For):
            try:
                items = ev(stmt.iter, env)
                if isinstance(stmt.target, ast.Name) and items:
                    first = list(items)[0]
                    env[stmt.target.id] = first
            except (Unsupported, TypeError, KeyError):
                pass
            walk_body(stmt.body, env, found)
            continue
        if isinstance(stmt, (ast.If, ast.While)):
            walk_body(stmt.body, env, found)
            continue
        if isinstance(stmt, ast.With):
            walk_body(stmt.body, env, found)
            continue
        if isinstance(stmt, ast.Try):
            walk_body(stmt.body, env, found)
            walk_body(stmt.finalbody, env, found)
            continue
        for node in ast.walk(stmt):
            if isinstance(node, ast.Call) and call_name(node) in ("ResolverPlayground", "ResolverPlaygroundTestCase"):
                found.append((call_name(node), node, dict(env)))
        if isinstance(stmt, ast.Assign) and len(stmt.targets) == 1:
            target = stmt.targets[0]
            try:
                value = ev(stmt.value, env)
            except (Unsupported, TypeError, KeyError):
                if isinstance(target, ast.Name):
                    env.pop(target.id, None)
                continue
            if isinstance(target, ast.Name):
                env[target.id] = value
            elif (isinstance(target, ast.Subscript) and isinstance(target.value, ast.Name)
                  and target.value.id in env and isinstance(env[target.value.id], dict)):
                try:
                    env[target.value.id][ev(target.slice, env)] = value
                except (Unsupported, TypeError):
                    pass


def playground_tree(node, env):
    tree = {}
    for kw in node.keywords:
        if kw.arg is None:
            raise Unsupported("**kwargs")
        if kw.arg in PLAYGROUND_KEYS:
            tree[kw.arg] = ev(kw.value, env)
        elif kw.arg in ("debug", "share_metadata"):
            continue
        else:
            # eprefix, targetroot, eclasses, world_sets, ...: not expressible.
            raise Unsupported(kw.arg)
    if node.args:
        raise Unsupported("positional playground args")
    return tree


def test_case(node, env):
    if not node.args:
        raise Unsupported("no request")
    request = ev(node.args[0], env)
    kwargs = {kw.arg: kw for kw in node.keywords if kw.arg}
    options = ev(kwargs["options"].value, env) if "options" in kwargs else {}
    action = ev(kwargs["action"].value, env) if "action" in kwargs else None
    if not isinstance(request, list) or not all(isinstance(a, str) for a in request) or not isinstance(options, dict):
        raise Unsupported("request")
    return {"request": request, "options": options, "action": action}


def json_safe(value):
    """Tuples to lists, binpkgs dicts kept; anything else non-JSON is refused."""
    if isinstance(value, dict):
        return {str(k): json_safe(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [json_safe(v) for v in value]
    if isinstance(value, (str, int, float, bool)) or value is None:
        return value
    raise Unsupported(type(value).__name__)


def file_scenarios(path, rel):
    tree = ast.parse(open(path).read(), path)
    out = []
    module_env = {}
    walk_body([s for s in tree.body if isinstance(s, ast.Assign)], module_env, [])
    funcs = [n for n in ast.walk(tree) if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef))]
    for func in funcs:
        found = []
        walk_body(func.body, dict(module_env), found)
        playgrounds = []
        for name, node, env in found:
            if name == "ResolverPlayground":
                try:
                    playgrounds.append((node.lineno, json_safe(playground_tree(node, env))))
                except (Unsupported, TypeError, KeyError, ValueError):
                    playgrounds.append((node.lineno, None))
        if not playgrounds:
            continue
        for name, node, env in found:
            if name != "ResolverPlaygroundTestCase":
                continue
            # The playground the test case runs in: the first one after it,
            # else the last one before it.
            after = [p for p in playgrounds if p[0] > node.lineno]
            line, pg = after[0] if after else playgrounds[-1]
            if pg is None:
                continue
            try:
                tc = json_safe(test_case(node, env))
            except (Unsupported, TypeError, KeyError, ValueError):
                continue
            out.append({"source": f"{rel}:{node.lineno}", "tree": pg, **tc})
    return out


@functools.lru_cache(maxsize=1)
def scenarios(root=None):
    """Every upstream resolver test case with a literal tree, in file order."""
    root = root or portage_dir()
    base = os.path.join(root or "", "lib", "portage", "tests", "resolver")
    if not root or not os.path.isdir(base):
        return ()
    out = []
    for dirpath, dirnames, filenames in os.walk(base):
        dirnames.sort()
        for name in sorted(filenames):
            if name.startswith("test_") and name.endswith(".py"):
                path = os.path.join(dirpath, name)
                out += file_scenarios(path, os.path.relpath(path, base))
    return tuple(out)


# Options a mutation adds: the ones the bug mining found the generator never
# produced, plus the common update options. "{cp}" takes a package of the tree.
EXTRA_OPTIONS = [
    "--update", "--deep", "--newuse", "--changed-use", "--emptytree", "--noreplace", "--oneshot", "--onlydeps",
    "--selective=n", "--deep=1", "--deep=0", "--backtrack=0", "--backtrack=3", "--complete-graph=y",
    "--with-bdeps=y", "--with-bdeps=n", "--dynamic-deps=n", "--autounmask=n", "--autounmask-backtrack=y",
    "--autounmask-keep-masks=y", "--autounmask-keep-keywords=y", "--autounmask-use=n", "--autounmask-license=y",
    "--autounmask-continue", "--ignore-built-slot-operator-deps=y", "--rebuild-if-new-rev=y",
    "--rebuild-if-new-ver=y", "--rebuild-if-unbuilt=y", "--rebuild-if-new-slot=n", "--changed-deps=y",
    "--onlydeps-with-rdeps=n", "--onlydeps-with-ideps=y", "--with-test-deps=y", "--exclude={cp}",
    "--reinstall-atoms={cp}", "--usepkg-exclude={cp}", "--useoldpkg-atoms={cp}", "--rebuild-exclude={cp}",
    "--nodeps", "--complete-graph-if-new-use=y", "--verbose-missing-ebuilds=n",
]
DEP_KEYS = ("DEPEND", "RDEPEND", "BDEPEND", "PDEPEND", "IDEPEND")
_CPV = re.compile(r"^(?P<cp>[^/]+/.+?)-(?P<ver>[0-9][^-]*?)(?P<rev>-r[0-9]+)?(?P<repo>::.*)?$")
_ATOM_CP = re.compile(r"^!{0,2}[<>=~]*(?P<cp>[A-Za-z0-9_][A-Za-z0-9+_.-]*/[A-Za-z0-9_][A-Za-z0-9+_-]*?)"
                      r"(?:-[0-9][^:\[]*)?(?:\*)?(?::(?P<slot>[^\[]*))?(?:\[.*\])?$")


def options_args(options):
    """A test case's options dict as emerge arguments."""
    args = []
    for key, value in options.items():
        if not key.startswith("--") or key in ("--pretend", "--debug") or value is False or value is None:
            continue
        if value is True:
            args.append(key)
        elif isinstance(value, list):
            args += [f"{key}={v}" for v in value]
        else:
            args.append(f"{key}={value}")
    return args


def cp_of_cpv(cpv):
    """cat/pkg of cat/pkg-1-r1::repo, or of cat/pkg-1-2 (a binary's build id)."""
    m = _CPV.match(cpv)
    if m and _CPV.match(m.group("cp")):
        return _CPV.match(m.group("cp")).group("cp")
    return m.group("cp") if m else cpv


def tree_cps(case):
    return sorted({cp_of_cpv(c) for k in ("ebuilds", "installed") for c in case.get(k, {})})


def _eapi_int(meta):
    """The package's EAPI as a number; ResolverPlayground's default is 0."""
    eapi = str(meta.get("EAPI", "0"))
    return int(eapi) if eapi.isdigit() else 0


def slot_of(meta):
    return str(meta.get("SLOT", "0"))


def built_slot_operators(case, meta):
    """An installed package's deps as merging writes them: every := (or
    :SLOT=) atom gets the SLOT/SUB of the package it is bound to, here the
    installed one of that cp, else the highest ebuild in the case."""
    changed = False
    for key in DEP_KEYS:
        tokens = str(meta.get(key, "")).split()
        for i, tok in enumerate(tokens):
            m = _ATOM_CP.match(tok)
            if not m or m.group("slot") is None or not m.group("slot").endswith("=") or "/" in m.group("slot"):
                continue
            bound = [c for c in case.get("installed", {}) if cp_of_cpv(c) == m.group("cp")] or \
                    sorted(c for c in case.get("ebuilds", {}) if cp_of_cpv(c) == m.group("cp"))
            if not bound:
                continue
            src = case["installed"].get(bound[-1]) or case["ebuilds"].get(bound[-1], {})
            slot = slot_of(src)
            if "/" not in slot:
                slot += "/" + slot
            tokens[i] = tok.replace(":" + m.group("slot"), ":" + slot + "=", 1)
            changed = True
        if tokens:
            meta[key] = " ".join(tokens)
    return changed


def bump(version, r):
    m = re.match(r"^([0-9][^-]*?)(-r([0-9]+))?$", version)
    if not m:
        return None
    base, rev = m.group(1), m.group(3)
    choice = r.random()
    if choice < 0.4:
        return f"{base}-r{int(rev or 0) + 1}"
    if choice < 0.8:
        return base + ".1"
    lead = re.match(r"^([0-9]+)", base).group(1)
    return str(int(lead) + 1)


def top_level_atoms(depstr):
    """Indices of the tokens of depstr that are plain atoms outside any group."""
    tokens = depstr.split()
    depth, out = 0, []
    for i, tok in enumerate(tokens):
        if tok == "(":
            depth += 1
        elif tok == ")":
            depth -= 1
        elif depth == 0 and tok != "||" and not tok.endswith("?") and (i + 1 == len(tokens) or tokens[i + 1] != "("):
            out.append(i)
    return tokens, out


def mutate(r, case, args, feats):
    """One deterministic change to an upstream case."""
    ebuilds, installed = case.setdefault("ebuilds", {}), case.setdefault("installed", {})
    cps = tree_cps(case) or ["app-misc/A"]
    kind = r.choice(["option", "option", "drop_option", "version", "drop_version", "subslot", "use",
                     "drop_dep", "add_dep", "built_slot_operator", "world"])
    feats["upstream_mut_" + kind] = True
    if kind == "option":
        args.insert(0, r.choice(EXTRA_OPTIONS).format(cp=r.choice(cps)))
    elif kind == "drop_option":
        opts = [a for a in args if a.startswith("-")]
        if opts:
            args.remove(r.choice(opts))
    elif kind in ("version", "drop_version") and ebuilds:
        cpv = r.choice(sorted(ebuilds))
        m = _CPV.match(cpv)
        if kind == "drop_version":
            del ebuilds[cpv]
        elif not m or re.search(r"-[0-9]", m.group("cp")):
            # cat/pkg-1-1: a build id, not a version to bump.
            pass
        else:
            new = bump(m.group("ver") + (m.group("rev") or ""), r)
            if new:
                ebuilds[f"{m.group('cp')}-{new}{m.group('repo') or ''}"] = copy.deepcopy(ebuilds[cpv])
    elif kind == "subslot":
        pool = [(k, c) for k in ("ebuilds", "installed") for c in sorted(case[k])]
        if pool:
            k, cpv = r.choice(pool)
            meta = case[k][cpv]
            slot, _, sub = slot_of(meta).partition("/")
            meta["SLOT"] = f"{slot}/{(sub or slot) + '.1' if r.random() < 0.7 else slot}"
    elif kind == "use":
        pool = [(k, c) for k in ("installed", "ebuilds") for c in sorted(case[k]) if case[k][c].get("IUSE")]
        if pool:
            k, cpv = r.choice(pool)
            meta = case[k][cpv]
            flag = r.choice(meta["IUSE"].split()).lstrip("+-")
            if k == "installed" and r.random() < 0.5:
                use = set(str(meta.get("USE", "")).split())
                use ^= {flag}
                meta["USE"] = " ".join(sorted(use))
            else:
                line = f"{cp_of_cpv(cpv)} {r.choice(['', '-'])}{flag}"
                case.setdefault("user_config", {}).setdefault("package.use", []).append(line)
    elif kind in ("drop_dep", "add_dep"):
        pool = [(k, c, d) for k in ("ebuilds", "installed") for c in sorted(case[k]) for d in DEP_KEYS
                if case[k][c].get(d)] if kind == "drop_dep" else \
            [(k, c, r.choice(["RDEPEND", "DEPEND", "BDEPEND", "PDEPEND"])) for k in ("ebuilds",) for c in sorted(ebuilds)]
        if pool:
            k, cpv, dep = r.choice(pool)
            meta = case[k][cpv]
            if kind == "drop_dep":
                tokens, atoms = top_level_atoms(str(meta[dep]))
                if atoms:
                    del tokens[r.choice(atoms)]
                    meta[dep] = " ".join(tokens)
            else:
                other = r.choice([c for c in cps if c != cp_of_cpv(cpv)] or cps)
                atom = r.choice(["", "", ">=", "!"]) + other
                if atom.startswith(">="):
                    atom += "-" + (_CPV.match(sorted(c for c in ebuilds if cp_of_cpv(c) == other)[-1]).group("ver")
                                   if any(cp_of_cpv(c) == other for c in ebuilds) else "1")
                # Slot operators need EAPI 5 (eapi.py eapi_has_slot_operator).
                if r.random() < 0.3 and not atom.startswith("!") and _eapi_int(meta) >= 5:
                    atom += ":="
                meta[dep] = (str(meta.get(dep, "")) + " " + atom).strip()
    elif kind == "built_slot_operator":
        for cpv in sorted(installed):
            built_slot_operators(case, installed[cpv])
    elif kind == "world" and installed:
        world = case.setdefault("world", [])
        cp = cp_of_cpv(r.choice(sorted(installed)))
        if cp not in world:
            world.append(cp)


def upstream_case(r, found):
    """A case from one upstream test case, usually mutated."""
    # A test file first, then one of its test cases: test_autounmask.py has
    # 45 of them, test_installkernel.py two.
    files = sorted({f["source"].split(":")[0] for f in found})
    name = r.choice(files)
    s = r.choice([f for f in found if f["source"].split(":")[0] == name])
    case = copy.deepcopy(s["tree"])
    args = options_args(s["options"])
    action = s["action"] or ("depclean" if s["options"].get("--depclean") else
                             "prune" if s["options"].get("--prune") else None)
    feats = {"kind_upstream": True, "upstream_" + re.sub(r"\W", "_", s["source"].split(":")[0][:-3]): True}
    for _ in range(r.choice([0, 0, 1, 1, 2])):
        mutate(r, case, args, feats)
    # Built slot-operator deps, as a real merge records them (the trees of
    # upstream's tests usually copy the ebuild's := into installed).
    if case.get("installed") and r.random() < 0.3:
        for cpv in sorted(case["installed"]):
            if built_slot_operators(case, case["installed"][cpv]):
                feats["upstream_built_slot_operator"] = True
    targets = list(s["request"])
    if action in ("depclean", "prune"):
        args = [a for a in args if a not in ("--depclean", "--prune")]
        case["kind"] = "emerge"
        args = ["-p", "--" + action] + args
    elif action is None and r.random() < 0.3:
        case["kind"] = "emerge"
        args = [r.choice(["-p", "-pv"])] + args
    else:
        case["kind"] = "resolve"
    if action not in (None, "depclean", "prune"):
        feats["upstream_action_" + action] = True
    case["args"] = args + targets
    case["upstream"] = s["source"]
    return case, feats


if __name__ == "__main__":
    found = scenarios()
    by_file = {}
    for s in found:
        by_file.setdefault(s["source"].split(":")[0], 0)
        by_file[s["source"].split(":")[0]] += 1
    for f, n in sorted(by_file.items()):
        print(f"{n:4} {f}")
    print(f"{len(found)} scenarios from {len(by_file)} files", file=sys.stderr)
