#!/usr/bin/env python3
"""theseus legacy adapter: real Portage (research/portage) as the oracle.

Reads one case per line (JSON) on stdin, writes one JSON line per case:

    {"steps": [{"step": "<name>", "pieces": [{"label": "<name>", "text": "<exact>"}]}]}
    {"crash": "<message>"}

Case kinds (see theseus/README.md for the full format):

    {"kind": "vercmp", "a": "1.0", "b": "1.0_rc1"}
    {"kind": "atom", "atom": ">=dev-libs/A-1:2/3=[foo,-bar]::repo"}
    {"kind": "resolve", "ebuilds": {...}, "installed": {...}, "world": [...],
     "profile": {...}, "user_config": {...}, "args": ["--update", "dev-libs/A"]}
    {"kind": "emerge", <the same tree fields>, "args": ["-pv", "dev-libs/A"]}

An emerge case runs bin/emerge as a process on the tree, with a fixed
environment (emerge_env), and compares stdout, the exit code and stderr, with
the tree's path written as ${EPREFIX}.

A resolve case is materialized with Portage's own ResolverPlayground, the
same fixture layout upstream's resolver tests use. With --materialize the
adapter only writes that layout and prints its EPREFIX, so the port reads the
very same files (the port adapter runs this mode; it never resolves here).
"""

import base64
import bz2
import glob
import grp
import gzip
import hashlib
import io
import json
import lzma
import os
import pwd
import re
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile

import private_trees


def portage_lib():
    env = os.environ.get("DIVERGE_PORTAGE")
    if env:
        return os.path.join(env, "lib")
    # Worktrees share the main checkout's research/ (it is gitignored).
    common = subprocess.run(
        ["git", "rev-parse", "--path-format=absolute", "--git-common-dir"],
        cwd=os.path.dirname(os.path.abspath(__file__)),
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    return os.path.join(os.path.dirname(common), "research", "portage", "lib")


LIB = portage_lib()
sys.path.insert(0, LIB)

# The environment upstream's conftest.py prepares for ResolverPlayground.
os.environ["PORTAGE_USERNAME"] = pwd.getpwuid(os.getuid()).pw_name
os.environ["PORTAGE_GRPNAME"] = grp.getgrgid(os.getgid()).gr_name
os.environ.setdefault("NOCOLOR", "true")

import portage  # noqa: E402

portage._internal_caller = True
portage._disable_legacy_globals()
portage.output.nocolor()

from portage.const import PORTAGE_BIN_PATH  # noqa: E402

os.environ["PATH"] = PORTAGE_BIN_PATH + ":" + os.environ.get("PATH", "")
# The owner's pid is in the name, so a later adapter can tell a home whose
# adapter is gone (sweep_stale_gpg).
GPG_PREFIX = "theseus_gpg_"
GPG_HOME = tempfile.mkdtemp(prefix=f"{GPG_PREFIX}{os.getpid()}_")
shutil.copytree(os.path.join(LIB, "portage", "tests", ".gnupg"), GPG_HOME, dirs_exist_ok=True)
os.chmod(GPG_HOME, 0o700)
os.environ["PORTAGE_GNUPGHOME"] = GPG_HOME

from portage.dep import Atom  # noqa: E402
from portage.exception import InvalidAtom  # noqa: E402
from portage.tests.resolver.ResolverPlayground import ResolverPlayground  # noqa: E402
from portage.versions import vercmp  # noqa: E402
from _emerge.main import parse_opts  # noqa: E402


def piece(label, text):
    return {"label": label, "text": text}


def sign(n):
    if n is None:
        return "None"
    return "0" if n == 0 else ("1" if n > 0 else "-1")


def run_vercmp(case):
    try:
        out = sign(vercmp(case["a"], case["b"]))
    except Exception as e:  # noqa: BLE001 - an exception is an observable answer
        out = "error: " + type(e).__name__
    return [{"step": "vercmp", "pieces": [piece("sign", out)]}]


def opt(v):
    return "" if v is None else str(v)


def run_atom(case):
    try:
        a = Atom(case["atom"], allow_repo=True, allow_wildcard=False)
    except InvalidAtom:
        return [{"step": "atom", "pieces": [piece("valid", "false")]}]
    blocker = ""
    if a.blocker:
        blocker = "!!" if a.blocker.overlap.forbid else "!"
    pieces = [
        piece("valid", "true"),
        piece("str", str(a)),
        piece("cp", a.cp),
        piece("cpv", a.cpv),
        piece("operator", opt(a.operator)),
        piece("version", opt(a.version)),
        piece("slot", opt(a.slot)),
        piece("sub_slot", opt(a.sub_slot)),
        piece("slot_operator", opt(a.slot_operator)),
        piece("repo", opt(a.repo)),
        piece("blocker", blocker),
        piece("use", "" if a.use is None else str(a.use)),
    ]
    return [{"step": "atom", "pieces": pieces}]


def case_root(case):
    """The case's tree path: one per case content, the same string for the
    legacy and the port (each runs in its own private_trees namespace, so the
    directories do not collide). Portage's set order hashes EROOT
    (Package._hash_key, Blocker._hash_key), so both sides need the same path."""
    if os.environ.get(private_trees.MARK) != "1":
        raise RuntimeError("case trees need a private /tmp/theseus-trees: run the port adapter under theseus/legacy/private_trees.py")
    key = hashlib.sha256(json.dumps(case, sort_keys=True).encode()).hexdigest()[:16]
    root = os.path.join(private_trees.TREES, key)
    shutil.rmtree(root, ignore_errors=True)
    os.makedirs(root)
    return root


# Where "host_distfiles" are read from: this machine's real distfiles, which
# real ::gentoo cases build from (the host snapshot's DISTDIR only holds sparse
# placeholders of the same sizes).
HOST_DISTDIR = "/var/cache/distfiles"
HOST_DISTFILE_MAX_BYTES = 16 * 1024 * 1024


def host_distfile(name):
    """The bytes of one distfile of HOST_DISTDIR, named by a case: a plain
    file name (no directory part), a regular file, of bounded size."""
    if not name or name.startswith(".") or "/" in name or "\0" in name:
        raise ValueError(f"bad host distfile name: {name!r}")
    path = os.path.join(HOST_DISTDIR, name)
    st = os.lstat(path)
    if not stat.S_ISREG(st.st_mode) or st.st_size > HOST_DISTFILE_MAX_BYTES:
        raise ValueError(f"host distfile is not a regular file of at most {HOST_DISTFILE_MAX_BYTES} bytes: {path}")
    with open(path, "rb") as f:
        return f.read()


def playground(case):
    # Source archives (distfiles) travel base64-encoded in the case, or by
    # name from HOST_DISTDIR ("host_distfiles"); both land in the tree's
    # DISTDIR before egencache writes the Manifests (their DIST lines).
    distfiles = {name: base64.b64decode(data) for name, data in case.get("distfiles", {}).items()}
    for name in case.get("host_distfiles", []):
        distfiles[name] = host_distfile(name)
    pg = ResolverPlayground(
        eprefix=case_root(case),
        ebuilds=case.get("ebuilds", {}),
        installed=case.get("installed", {}),
        binpkgs=case.get("binpkgs", {}),
        binrepos=case.get("binrepos", {}),
        distfiles=distfiles,
        world=case.get("world", []),
        profile=case.get("profile", {}),
        repo_configs=case.get("repo_configs", {}),
        user_config=case.get("user_config", {}),
        sets=case.get("sets", {}),
        eclasses=case.get("eclasses", {}),
    )
    # Files already in the root before the command (config files a merge may
    # protect, say), owned by no package.
    for path, content in case.get("root_files", {}).items():
        full = os.path.join(pg.eprefix, path.lstrip("/"))
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w") as f:
            f.write(content)
    # Directories in the root before the command, empty unless root_files
    # put something in them (an empty etc/portage/package.use, say).
    for path in case.get("root_dirs", []):
        os.makedirs(os.path.join(pg.eprefix, path.lstrip("/")), exist_ok=True)
    return pg


def request(args):
    """emerge's own option parsing, as bin/emerge does it."""
    action, opts, files = parse_opts(list(args), silent=True)
    options = {k: v for k, v in opts.items()}
    return action, options, files


def run_resolve(case):
    pg = playground(case)
    try:
        action, options, files = request(case.get("args", []))
        steps = [
            {
                "step": "request",
                "pieces": [
                    piece("action", opt(action)),
                    piece("atoms", "\n".join(files)),
                ],
            }
        ]
        real_stdout = sys.stdout
        sys.stdout = sys.stderr  # the merge list display and problems go to stderr
        try:
            result = pg.run(files, options, action)
        finally:
            sys.stdout = real_stdout
        mergelist = result.mergelist
        steps.append({"step": "resolve", "pieces": [piece("success", "true" if result.success else "false")]})
        steps.append(
            {
                "step": "mergelist",
                # Portage 3.0.83's _mergelist_str gives a blocker's Atom, not a str.
                "pieces": [piece("mergelist", "None" if mergelist is None else "\n".join(map(str, mergelist)))],
            }
        )
        unstable = sorted(result.unstable_keywords or [])
        use_changes = []
        for cpv in sorted(result.use_changes or {}):
            flags = result.use_changes[cpv]
            use_changes.append(
                cpv + " " + " ".join(("" if on else "-") + f for f, on in sorted(flags.items()))
            )
        steps.append(
            {
                "step": "autounmask",
                "pieces": [
                    piece("unstable_keywords", "\n".join(unstable)),
                    piece("use_changes", "\n".join(use_changes)),
                    piece("p_mask_changes", "\n".join(sorted(result.needed_p_mask_changes or []))),
                ],
            }
        )
        return steps
    finally:
        pg.cleanup()


EMERGE = os.path.join(os.path.dirname(LIB), "bin", "emerge")


def emerge_env(eprefix, repositories):
    """The whole environment both emerge processes get: nothing from the host.

    PORTAGE_REPOSITORIES is what upstream's emerge tests pass (for example
    tests/emerge/test_emerge_slot_abi.py): without it Portage also reads the
    host's repos.conf defaults (/var/db/repos/gentoo).
    """
    return {
        "PORTAGE_OVERRIDE_EPREFIX": eprefix,
        "PORTAGE_REPOSITORIES": repositories,
        "PATH": ":".join([PORTAGE_BIN_PATH, os.path.join(eprefix, "usr", "bin"), "/usr/bin", "/bin"]),
        "PYTHONPATH": LIB,
        "PYTHONDONTWRITEBYTECODE": "1",
        # emerge's argparse usage text lists options in frozenset order, which
        # follows the per-process string hash seed: fix it so output repeats.
        "PYTHONHASHSEED": "0",
        "HOME": eprefix,
        "TERM": "dumb",
        "NOCOLOR": "true",
        "LC_ALL": "C.UTF-8",
        "PORTAGE_USERNAME": os.environ["PORTAGE_USERNAME"],
        "PORTAGE_GRPNAME": os.environ["PORTAGE_GRPNAME"],
        "PORTAGE_INST_UID": str(os.getuid()),
        "PORTAGE_INST_GID": str(os.getgid()),
    }


def normalize(text, eprefix):
    """The tree's path and wall-clock timings are not behavior, nor is where
    the legacy itself is installed: a depend-phase die report names line
    numbers in Portage's own bin/ebuild.sh and its working directory
    (PORTAGE_PYM_PATH, the portage package's directory). A die in a phase
    that sourced the saved environment names a line of ${T}/environment,
    whose length depends on the installation too: its PATH and PYTHONPATH,
    the sandbox variables, and the QA interceptor functions ebuild.sh
    defines for the build tools found on the host (ebuild.sh:540-570)."""
    text = text.replace(eprefix, "${EPREFIX}")
    text = re.sub(r"(ebuild\.sh, line +)[0-9]+:", r"\1?:", text)
    text = re.sub(r"(environment, line +)[0-9]+:", r"\1?:", text)
    text = re.sub(r"^( \* Working directory: ').*'$", r"\1?'", text, flags=re.M)
    return re.sub(r"took [0-9]+(\.[0-9]+)? s", "took ? s", text)


def run_emerge(case):
    """bin/emerge as a user runs it, on the case's tree."""
    eprefix, repositories = materialize(case)
    try:
        cmd = [sys.executable, EMERGE, *case.get("args", [])]
        # A command that writes config files (--autounmask-write) runs in
        # the merge sandbox: only the tree is writable.
        if case.get("config_state"):
            cmd = sandboxed(cmd, eprefix)
        proc = subprocess.run(
            cmd,
            cwd=eprefix,
            env=emerge_env(eprefix, repositories),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=50,
        )
        out = proc.stdout.decode("utf-8", "replace")
        err = proc.stderr.decode("utf-8", "replace")
        return [
            {"step": "stdout", "pieces": [piece("stdout", normalize(out, eprefix))]},
            {"step": "exit", "pieces": [piece("code", str(proc.returncode))]},
            {"step": "stderr", "pieces": [piece("stderr", normalize(err, eprefix))]},
            *([config_state(eprefix)] if case.get("config_state") else []),
        ]
    finally:
        stop_gpg()
        shutil.rmtree(eprefix, ignore_errors=True)


# What a merge leaves in the tree that is not the merge's result: Portage's own
# config and caches, build directories, the repositories, binary packages
# (PKGDIR and binhosts; each side's binhost was built by Portage separately, so
# its files differ in their build times).
MERGE_SKIP = (
    "etc/portage", "home", "pkgdir", "tmp", "usr/share/portage", "var/cache", "var/db/pkg",
    "var/binrepos", "var/lib/portage", "var/log", "var/portage", "var/repositories", "var/tmp",
)


def sandboxed(cmd, eprefix):
    """Run a merge under bubblewrap when it is installed: everything read-only
    but the case's tree (and the gpg home), no network. A merge
    that tries to write outside its tree fails there instead of touching the
    machine."""
    if not shutil.which("bwrap"):
        return list(cmd)
    # /tmp stays visible (read-only, like the rest): the tree, the gpg home and
    # a build of the port can live there. Temporary files go in the tree.
    tmp = os.path.join(eprefix, "tmp")
    os.makedirs(tmp, exist_ok=True)
    return [
        "bwrap", "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc",
        "--bind", eprefix, eprefix, "--bind", GPG_HOME, GPG_HOME, "--setenv", "TMPDIR", tmp,
        "--unshare-net", "--die-with-parent", "--", *cmd,
    ]


def git_state(worktree):
    """A git checkout's branch, HEAD commit, remote and uncommitted changes."""
    def out(*args):
        proc = subprocess.run(
            ["git", "--no-optional-locks", *args], cwd=worktree, capture_output=True, text=True,
            env={"PATH": "/usr/bin:/bin", "HOME": worktree, "GIT_CONFIG_NOSYSTEM": "1",
                 "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CEILING_DIRECTORIES": os.path.dirname(worktree)},
        )
        return " ".join(proc.stdout.split()) or "-"
    return (f"branch={out('symbolic-ref', '--quiet', 'HEAD')} head={out('rev-parse', 'HEAD')} "
            f"origin={out('remote', 'get-url', 'origin')} shallow={out('rev-parse', '--is-shallow-repository')} "
            f"status={out('status', '--porcelain')}")


def merge_output(text, eprefix):
    """Build output without what changes from run to run: the job and load lines."""
    text = normalize(text, eprefix)
    return "\n".join(l for l in text.split("\n") if not re.match(r"^>>> Jobs: |.*Load avg: ", l))


# What a vdb entry holds that changes from run to run: the merge's time and
# COUNTER, and the MD5 of a binary package (its tar members carry the build's
# mtimes); the installed step's CONTENTS lines already leave out mtimes.
# Only their presence is compared.
VDB_RUN_KEYS = ("BINPKGMD5", "BUILD_TIME", "COUNTER")


def vdb_entry(d, cpv, eprefix):
    """Every file of one installed package's vdb entry (dblink.treewalk copies
    the build-info directory, then writes COUNTER, CONTENTS and the
    consolidated metadata file, vartree.py:5002-5012, 5161), as lines.
    CONTENTS is the installed step's."""
    lines = [f"{cpv}:"]
    for name in sorted(os.listdir(d)):
        p = os.path.join(d, name)
        if name == "CONTENTS":
            lines.append("  CONTENTS (installed step)")
            continue
        if not os.path.isfile(p) or os.path.islink(p):
            lines.append(f"  {name}: not a regular file")
            continue
        data = open(p, "rb").read()
        if name.endswith(".bz2"):
            try:
                data = bz2.decompress(data)
            except (OSError, ValueError) as e:
                lines.append(f"  {name}: not bzip2: {e}")
                continue
        text = data.decode("utf-8", "replace").replace(eprefix, "${EPREFIX}")
        if name == "environment.bz2":
            # The saved environment's values name per-run paths (the gpg
            # home, temp dirs): what it defines is compared, by name.
            # PYTHONPATH is the harness's (emerge_env gives both sides
            # Portage's lib, for the legacy): Portage drops it as its own
            # PORTAGE_PYM_PATH (save-ebuild-env.sh:35-42), which the port
            # has no counterpart of.
            variables = sorted({m.group(1) for m in re.finditer(r"^declare (?:-\S+ )?([A-Za-z_][A-Za-z0-9_]*)", text, re.M)} - {"PYTHONPATH"})
            functions = sorted({m.group(1) for m in re.finditer(r"^(\S+) \(\) $", text, re.M)})
            text = "variables: " + " ".join(variables) + "\nfunctions: " + " ".join(functions)
        elif name in VDB_RUN_KEYS:
            text = f"<{'set' if text.strip() else 'empty'}>"
        elif name == "metadata":
            # The fields' values, BUILD_TIME and COUNTER masked, and whether
            # the recorded directory mtime still validates (_read_metadata_file).
            out = []
            for l in text.split("\n"):
                k, _, v = l.partition("=")
                if k in VDB_RUN_KEYS:
                    l = f"{k}=<set>"
                elif k == "#dir_mtime":
                    l = "#dir_mtime=" + ("valid" if v == str(os.stat(d).st_mtime_ns) else "stale")
                out.append(l)
            text = "\n".join(out)
        lines.append(f"  {name}:" + "".join(f"\n    {l}" for l in text.split("\n")))
    return lines


def merge_state(eprefix):
    """The tree after a merge: installed packages (vdb), the world file, and every
    file the merges left, as steps."""
    def rel(p):
        return p.replace(eprefix, "${EPREFIX}")

    vdb = os.path.join(eprefix, "var", "db", "pkg")
    installed = []
    for cat in sorted(os.listdir(vdb)) if os.path.isdir(vdb) else []:
        if not os.path.isdir(os.path.join(vdb, cat)):
            # Portage leaves nothing but category directories in the vdb.
            installed.append(f"stray file in the vdb: {cat}")
            continue
        for pf in sorted(os.listdir(os.path.join(vdb, cat))):
            if not os.path.isdir(os.path.join(vdb, cat, pf)):
                installed.append(f"stray file in the vdb: {cat}/{pf}")
                continue
            d = os.path.join(vdb, cat, pf)

            def key(name):
                try:
                    return open(os.path.join(d, name), encoding="utf-8", errors="replace").read().strip()
                except OSError:
                    return ""

            use = " ".join(sorted(key("USE").split()))
            installed.append(f"{cat}/{pf} SLOT={key('SLOT')} USE={use} repository={key('repository')}")
            # dblink.mergeme writes CONTENTS in os.listdir order, which the
            # filesystem decides: the order is not part of the result.
            for line in sorted(key("CONTENTS").splitlines()):
                parts = line.split(" ")
                if parts[0] == "obj":  # obj path md5 mtime
                    installed.append("  obj " + rel(" ".join(parts[1:-2])) + " " + parts[-2])
                elif parts[0] == "sym":  # sym path -> target mtime
                    installed.append("  sym " + rel(" ".join(parts[1:-1])))
                elif parts[0] == "dir":
                    installed.append("  dir " + rel(" ".join(parts[1:])))
    vdb_entries = []
    for cat in sorted(os.listdir(vdb)) if os.path.isdir(vdb) else []:
        for pf in sorted(os.listdir(os.path.join(vdb, cat))) if os.path.isdir(os.path.join(vdb, cat)) else []:
            if os.path.isdir(os.path.join(vdb, cat, pf)):
                vdb_entries.extend(vdb_entry(os.path.join(vdb, cat, pf), f"{cat}/{pf}", eprefix))
    try:
        world = open(os.path.join(eprefix, "var", "lib", "portage", "world")).read()
    except OSError:
        world = ""
    files = []
    for dirpath, dirnames, filenames in os.walk(eprefix):
        r = os.path.relpath(dirpath, eprefix)
        r = "" if r == "." else r
        dirnames[:] = sorted(d for d in dirnames if os.path.join(r, d) not in MERGE_SKIP)
        if ".git" in dirnames:
            # A synced repository: its git state, not git's own files (the
            # index holds inode numbers and times).
            dirnames.remove(".git")
            files.append(f"{os.path.join(r, '.git')} {git_state(dirpath)}".replace(eprefix, "${EPREFIX}"))
        links = [d for d in dirnames if os.path.islink(os.path.join(dirpath, d))]
        dirnames[:] = [d for d in dirnames if d not in links]
        for name in sorted(filenames + links):
            p = os.path.join(dirpath, name)
            rp = os.path.join(r, name)
            if os.path.islink(p):
                files.append(f"{rp} -> {os.readlink(p)}")
            else:
                with open(p, "rb") as f:
                    # Generated files (env-update's) name the tree: hash them as
                    # if it were ${EPREFIX}, like every other path here.
                    data = f.read().replace(eprefix.encode(), b"${EPREFIX}")
                    h = hashlib.sha256(data).hexdigest()[:16]
                files.append(f"{rp} {oct(os.stat(p).st_mode & 0o7777)} {h}")
        if not filenames and not dirnames and not links and r:
            files.append(r + "/")
    # The binary packages in PKGDIR (--buildpkg): their paths; the archives
    # themselves hold build times.
    pkgdir = os.path.join(eprefix, "pkgdir")
    packages = []
    for dirpath, dirnames, filenames in os.walk(pkgdir):
        dirnames.sort()
        for name in sorted(filenames):
            if name != "Packages":
                packages.append(os.path.relpath(os.path.join(dirpath, name), pkgdir))
    return [
        {"step": "installed", "pieces": [piece("installed", "\n".join(installed)),
                                         piece("vdb", "\n".join(vdb_entries))]},
        {"step": "world", "pieces": [piece("world", world)]},
        {"step": "files", "pieces": [piece("files", "\n".join(files))]},
        {"step": "packages", "pieces": [piece("packages", "\n".join(packages)), *(
            [piece("index", binpkg_index(pkgdir)),
             piece("contents", "\n".join(binpkg_contents(pkgdir, p, eprefix) for p in packages if p != "Packages.gz"))]
            if eprefix in BINPKG_STATE else []
        )]},
    ]


# The trees of cases with "binpkg_state": their packages step also shows
# PKGDIR's Packages index and what each binary package holds. Older merge
# cases (and their fixtures) compare only the package paths.
BINPKG_STATE = set()


# Keys of a binary package (its Packages entry, its metadata) that record when
# and from which bytes it was built, not what was built.
BINPKG_VOLATILE = {"BUILD_TIME", "MD5", "MTIME", "SHA1", "SIZE", "TIMESTAMP"}


def binpkg_index(pkgdir):
    """PKGDIR's Packages index (bintree._populate_local writes it): the header
    and every entry, in file order, without BINPKG_VOLATILE keys."""
    try:
        text = open(os.path.join(pkgdir, "Packages"), encoding="utf-8", errors="replace").read()
    except OSError:
        return ""
    return "\n".join(l for l in text.split("\n") if l.split(":", 1)[0] not in BINPKG_VOLATILE)


def decompressed(data):
    """A compressed stream (BINPKG_COMPRESS) unpacked, by its magic bytes."""
    if data[:4] == b"\x28\xb5\x2f\xfd":
        return subprocess.run(["zstd", "-dcq"], input=data, capture_output=True, check=True).stdout
    for magic, unpack in ((b"BZh", bz2.decompress), (b"\xfd7zXZ", lzma.decompress), (b"\x1f\x8b", gzip.decompress)):
        if data.startswith(magic):
            return unpack(data)
    return data


def tar_listing(data, eprefix):
    """Each member of a tar archive: path, type and mode (no owners, no times)."""
    with tarfile.open(fileobj=io.BytesIO(data)) as tar:
        return [f"{m.name} {'d' if m.isdir() else 'l -> ' + m.linkname if m.issym() else 'f'} {oct(m.mode)}"
                .replace(eprefix.lstrip("/"), "${EPREFIX}")
                for m in sorted(tar.getmembers(), key=lambda m: m.name)]


def binpkg_contents(pkgdir, rel, eprefix):
    """One binary package as it was packed: a gpkg's own members
    (gpkg.py compress), then its metadata (one KEY: value per file;
    environment.bz2 only by name, it holds the build's whole environment),
    then its image's members. An xpak (.tbz2/.xpak) has its metadata in the
    xpak segment at the end (xpak.py tbz2.scan, get_data) and the image as
    the compressed tar before it."""
    path = os.path.join(pkgdir, rel)
    lines = [rel]
    meta = {}
    image = b""
    if rel.endswith(".gpkg.tar"):
        with tarfile.open(path) as outer:
            for m in outer.getmembers():
                lines.append(f"  member {m.name}")
                part = os.path.basename(m.name)
                if part.startswith("metadata.tar"):
                    with tarfile.open(fileobj=io.BytesIO(decompressed(outer.extractfile(m).read()))) as mt:
                        for f in mt.getmembers():
                            if f.isfile():
                                meta[os.path.basename(f.name)] = mt.extractfile(f).read()
                elif part.startswith("image.tar"):
                    image = decompressed(outer.extractfile(m).read())
    else:
        xpak = portage.xpak.tbz2(path)
        meta = {k.decode(): v for k, v in xpak.get_data().items()}
        with open(path, "rb") as f:
            raw = f.read()
        image = decompressed(raw[: len(raw) - xpak.xpaksize])
    for key in sorted(meta):
        if key in BINPKG_VOLATILE or key == "environment.bz2":
            lines.append(f"  meta {key}")
        else:
            value = meta[key].decode("utf-8", "replace").strip().replace(eprefix, "${EPREFIX}")
            lines.append(f"  meta {key}: " + value.replace("\n", "\n    "))
    lines += ["  image " + l for l in (tar_listing(image, eprefix) if image else [])]
    return "\n".join(lines)


# What the harness itself writes in etc/portage (make.conf names this run's
# gpg home): not the command's result.
CONFIG_STATE_SKIP = ("make.conf", "make.profile", "repos.conf", "binrepos.conf")


def config_state(eprefix):
    """The tree's user config directory (etc/portage) after a command, as a
    step: every file with its mode and whole content (the tree's path written
    as ${EPREFIX}), symlinks with their targets, and empty directories.
    --autounmask-write appends to these files (depgraph._display_autounmask),
    so the names it picks, the ._cfg files CONFIG_PROTECT makes and the text
    it writes are compared here."""
    top = os.path.join(eprefix, "etc", "portage")
    lines = []
    for dirpath, dirnames, filenames in os.walk(top):
        dirnames.sort()
        r = os.path.relpath(dirpath, eprefix)
        links = [d for d in dirnames if os.path.islink(os.path.join(dirpath, d))]
        dirnames[:] = [d for d in dirnames if d not in links]
        for name in sorted(filenames + links):
            p = os.path.join(dirpath, name)
            rp = os.path.join(r, name)
            if dirpath == top and name in CONFIG_STATE_SKIP:
                continue
            if os.path.islink(p):
                lines.append(f"{rp} -> {os.readlink(p)}".replace(eprefix, "${EPREFIX}"))
                continue
            with open(p, "rb") as f:
                text = f.read().decode("utf-8", "replace").replace(eprefix, "${EPREFIX}")
            lines.append(f"{rp} {oct(os.stat(p).st_mode & 0o7777)}")
            # repr-like markers keep a missing final newline visible.
            lines.extend("  | " + line for line in text.split("\n"))
        if not filenames and not dirnames and not links:
            lines.append(r + "/")
    return {"step": "config", "pieces": [piece("etc/portage", "\n".join(lines))]}


def merge_steps(code, out, err, eprefix, config=False):
    """The steps of a merge case, the same for both sides: the result first.
    With "config_state" the case also compares etc/portage."""
    return [
        {"step": "exit", "pieces": [piece("code", str(code))]},
        *merge_state(eprefix),
        {"step": "stdout", "pieces": [piece("stdout", merge_output(out, eprefix))]},
        {"step": "stderr", "pieces": [piece("stderr", merge_output(err, eprefix))]},
        *([config_state(eprefix)] if config else []),
    ]


def run_merge(case):
    """bin/emerge merging for real (no --pretend) into the case's tree, sandboxed."""
    eprefix, repositories = materialize(case)
    try:
        # Commands that set the tree up (a failed merge --resume continues,
        # say): run first, in order, their output and exit code dropped.
        for args in case.get("before", []):
            subprocess.run(
                sandboxed([sys.executable, EMERGE, *args], eprefix),
                cwd=eprefix,
                env=emerge_env(eprefix, repositories),
                stdin=subprocess.DEVNULL,
                capture_output=True,
                timeout=140,
            )
        proc = subprocess.run(
            sandboxed([sys.executable, EMERGE, *case.get("args", [])], eprefix),
            cwd=eprefix,
            env=emerge_env(eprefix, repositories),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=140,
        )
        out = proc.stdout.decode("utf-8", "replace")
        err = proc.stderr.decode("utf-8", "replace")
        return merge_steps(proc.returncode, out, err, eprefix, bool(case.get("config_state")))
    finally:
        stop_gpg()
        shutil.rmtree(eprefix, ignore_errors=True)


def host_root():
    """The copy of this machine's Portage state (theseus/host_snapshot.sh),
    overlaid in this namespace by private_trees.enter."""
    root = private_trees.host_root()
    if not os.path.isdir(os.path.join(root, "var", "db", "pkg")):
        raise RuntimeError("no host snapshot: run theseus/host_snapshot.sh")
    return root


def host_env(root):
    """emerge_env on the snapshot run as a prefix: its own repos.conf names the
    repositories (copied into it), and every cache Portage writes stays inside."""
    env = emerge_env(root, "")
    del env["PORTAGE_REPOSITORIES"]
    return env


def run_host(case):
    """bin/emerge on the copy of this machine, read-only commands only."""
    root = host_root()
    proc = subprocess.run(
        [sys.executable, EMERGE, *case.get("args", [])],
        cwd=root,
        env=host_env(root),
        stdin=subprocess.DEVNULL,
        capture_output=True,
        timeout=140,
    )
    out = proc.stdout.decode("utf-8", "replace")
    err = proc.stderr.decode("utf-8", "replace")
    return [
        {"step": "stdout", "pieces": [piece("stdout", normalize(out, root))]},
        {"step": "exit", "pieces": [piece("code", str(proc.returncode))]},
        {"step": "stderr", "pieces": [piece("stderr", normalize(err, root))]},
    ]


KINDS = {
    "vercmp": run_vercmp,
    "atom": run_atom,
    "resolve": run_resolve,
    "emerge": run_emerge,
    "host": run_host,
    "merge": run_merge,
}


def git(args, cwd):
    """git with no host configuration and fixed identities and dates, so commit
    hashes are the same on every run."""
    stamp = "1700000000 +0000"
    env = {
        "PATH": "/usr/bin:/bin", "HOME": cwd, "LC_ALL": "C",
        "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_AUTHOR_NAME": "theseus", "GIT_AUTHOR_EMAIL": "theseus@example.org", "GIT_AUTHOR_DATE": stamp,
        "GIT_COMMITTER_NAME": "theseus", "GIT_COMMITTER_EMAIL": "theseus@example.org", "GIT_COMMITTER_DATE": stamp,
    }
    subprocess.run(["git", *args], cwd=cwd, env=env, check=True, stdin=subprocess.DEVNULL,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def sync_source(spec, eprefix):
    """A case's synced repository: its source, a git repository built in the
    tree (one commit per entry of "commits", each a {path: content} change),
    and, when "cloned" is n > 0, a local copy already holding the first n
    commits, with the local edits in "local" ({path: content}). Returns the
    repos.conf section that names it: sync-type=git, a file:// sync-uri and
    the keys in "conf"."""
    name = spec["repo"]
    src = os.path.join(eprefix, "var", "cache", "theseus-sync", name)
    location = os.path.join(eprefix, "var", "db", "repos", name)
    os.makedirs(src)
    git(["init", "--quiet", "--initial-branch=master"], src)
    for i, files in enumerate(spec["commits"]):
        for path, content in files.items():
            full = os.path.join(src, path)
            if content is None:
                os.unlink(full)
                continue
            os.makedirs(os.path.dirname(full), exist_ok=True)
            with open(full, "w") as f:
                f.write(content)
        git(["add", "--all"], src)
        git(["commit", "--quiet", "--message", f"commit {i + 1}"], src)
        if i + 1 == spec.get("cloned", 0):
            # Portage clones from the path itself (GitSync.new drops file://).
            os.makedirs(os.path.dirname(location), exist_ok=True)
            git(["clone", "--quiet", src, location], eprefix)
            # Local edits in the copy (a sync may clobber them).
            for path, content in spec.get("local", {}).items():
                with open(os.path.join(location, path), "w") as f:
                    f.write(content)
    extra = "".join(f"{k} = {v}\n" for k, v in sorted(spec.get("conf", {}).items()))
    return f"[{name}]\nlocation = {location}\nsync-type = git\nsync-uri = file://{src}\n{extra}"


def build_binpkgs(case, eprefix, repositories):
    """Binary packages a case starts with, built by Portage's own emerge in the
    tree before either side runs, so both read the very same files:
    "binpkg_builds" is a list of {"args": [...], "env": {...}, "binrepo": name,
    "binrepo_conf": {key: value}}.
    Each entry runs bin/emerge (sandboxed) with args, usually --buildpkgonly,
    and env added to emerge_env (USE="...", say, so the package is built
    with other flags than the case's config). With "binrepo", whatever the
    entry left in PKGDIR (packages and the Packages index) moves to
    var/binrepos/<name>, a binhost binrepos.conf names with a file:// URI
    and the keys of binrepo_conf (verify-signature = false, say),
    which --getbinpkg fetches from (BinpkgFetcher.py:99 copies a file:// URI
    locally). Then "drop_ebuilds" (cpvs) are removed from test_repo: a
    binary package with no ebuild. A build that fails is a broken case."""
    pkgdir = os.path.join(eprefix, "pkgdir")
    sections = []
    for build in case["binpkg_builds"]:
        proc = subprocess.run(
            sandboxed([sys.executable, EMERGE, *build["args"]], eprefix),
            cwd=eprefix,
            env={**emerge_env(eprefix, repositories), **build.get("env", {})},
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=140,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"binpkg build {build['args']} failed: {proc.stderr.decode('utf-8', 'replace')[-1500:]}")
        if "binrepo" in build:
            name = build["binrepo"]
            binrepo = os.path.join(eprefix, "var", "binrepos", name)
            os.makedirs(binrepo, exist_ok=True)
            for entry in os.listdir(pkgdir):
                shutil.move(os.path.join(pkgdir, entry), os.path.join(binrepo, entry))
            extra = "".join(f"{k} = {v}\n" for k, v in sorted(build.get("binrepo_conf", {}).items()))
            sections.append(f"[{name}]\nsync-uri = file://{binrepo}\n{extra}")
    if sections:
        with open(os.path.join(eprefix, "etc", "portage", "binrepos.conf"), "a") as f:
            f.write("\n".join(sections))
    for cpv in case.get("drop_ebuilds", []):
        cat, pf = cpv.split("/")
        pn = re.sub(r"-[0-9][^-]*(-r[0-9]+)?$", "", pf)
        os.unlink(os.path.join(eprefix, "var", "repositories", "test_repo", cat, pn, pf + ".ebuild"))


def materialize(case):
    """Write the case's tree; returns (EPREFIX, the repositories config string)."""
    pg = playground(case)
    repositories = pg.settings.repositories.config_string()
    if case.get("binpkg_state"):
        BINPKG_STATE.add(pg.eprefix)
    if "sync" in case:
        section = sync_source(case["sync"], pg.eprefix)
        repositories += "\n" + section
        # The tree's repos.conf names it too, for a reader that does not take
        # PORTAGE_REPOSITORIES.
        with open(os.path.join(pg.eprefix, "etc", "portage", "repos.conf"), "a") as f:
            f.write(section)
    if case.get("binpkg_builds"):
        build_binpkgs(case, pg.eprefix, repositories)
    # Keep the files; drop Portage's in-memory state. The port deletes the tree.
    portage.const.EPREFIX = pg._orig_eprefix
    # The playground links make.globals and sets/portage.conf into Portage's
    # own cnf/. diverge refuses config paths that resolve outside the root (a
    # deliberate hardening), so the port gets copies with the same bytes.
    config = os.path.join(pg.eprefix, "usr", "share", "portage", "config")
    # Portage run from its checkout reads cnf/binrepos.conf (bintree.py:935-
    # 938: verify-signature = true by default); an installed Portage, as the
    # port reads it, the same file from the global config path (:940-942).
    shutil.copyfile(os.path.join(os.path.dirname(LIB), "cnf", "binrepos.conf"), os.path.join(config, "binrepos.conf"))
    for dirpath, _dirs, files in os.walk(config):
        for name in files:
            path = os.path.join(dirpath, name)
            if os.path.islink(path):
                target = os.path.realpath(path)
                os.unlink(path)
                shutil.copyfile(target, path)
    return pg.eprefix, repositories


def main():
    # Portage's set and dict order follows str hashes. emerge subprocesses get
    # PYTHONHASHSEED=0 from emerge_env, but resolve cases run Portage inside
    # this process, so it needs the same fixed seed or their order is random.
    if os.environ.get("PYTHONHASHSEED") != "0":
        os.execve(sys.executable, [sys.executable, *sys.argv], {**os.environ, "PYTHONHASHSEED": "0"})
    # The port's materializer runs inside the port adapter's namespace; the
    # legacy adapter makes its own.
    if "--materialize" not in sys.argv[1:]:
        private_trees.enter()
    # The harness stops an adapter with SIGTERM (a check runs one case in a fresh
    # process, then kills it); without a handler Python skips the finally below and
    # the gpg-agent outlives it.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    sweep_stale_gpg()
    mode_materialize = "--materialize" in sys.argv[1:]
    # Nothing but answers on the real stdout: Python's prints and the fetch
    # commands Portage spawns (a binhost's Packages) write to stderr.
    out = os.fdopen(os.dup(1), "w")
    os.dup2(2, 1)
    sys.stdout = sys.stderr
    try:
        for line in sys.stdin:
            if not line.strip():
                continue
            try:
                case = json.loads(line)
                if mode_materialize and case.get("kind") == "config-state":
                    # The port ran a command in this tree: its config dir, read like ours.
                    answer = {"steps": [config_state(case["eprefix"])]}
                elif mode_materialize and case.get("kind") == "merge-state":
                    # The port merged into a tree: its result, normalized like ours.
                    answer = {"steps": merge_steps(case["code"], case["stdout"], case["stderr"], case["eprefix"],
                                                   bool(case.get("config_state")))}
                elif mode_materialize and case.get("kind") == "host":
                    # The snapshot is shared and kept: the port must not delete it.
                    root = host_root()
                    answer = {"eprefix": root, "env": host_env(root), "keep": True}
                elif mode_materialize:
                    eprefix, repositories = materialize(case)
                    answer = {"eprefix": eprefix, "env": emerge_env(eprefix, repositories)}
                    if case.get("kind") == "merge" or case.get("config_state"):
                        answer["wrap"] = sandboxed([], eprefix)
                else:
                    answer = {"steps": KINDS[case["kind"]](case)}
            except Exception as e:  # noqa: BLE001
                answer = {"crash": f"{type(e).__name__}: {e}"[:2000]}
            # An agent started for this case stops with it, whatever ends the process later.
            stop_gpg()
            out.write(json.dumps(answer) + "\n")
            out.flush()
    finally:
        stop_gpg()
        shutil.rmtree(GPG_HOME, ignore_errors=True)


def sweep_stale_gpg():
    """Stop the agents and remove the homes of adapters that are gone.

    stop_gpg runs after every case and on exit, but an adapter killed with
    SIGKILL, or dead mid-case, never gets there, and its agent runs on (each
    also holds one of the user's 128 inotify instances). A home is stale
    when its owner's pid is dead, or when it is this process's own from
    before the PYTHONHASHSEED re-exec.
    """
    for home in glob.glob(os.path.join(tempfile.gettempdir(), GPG_PREFIX + "*")):
        match = re.match(re.escape(GPG_PREFIX) + r"([0-9]+)_", os.path.basename(home))
        if not match or home == GPG_HOME:
            continue
        owner = int(match.group(1))
        if owner != os.getpid():
            try:
                os.kill(owner, 0)
                continue
            except ProcessLookupError:
                pass
            except PermissionError:
                continue
        subprocess.run(
            ["gpgconf", "--homedir", home, "--kill", "all"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            check=False,
        )
        shutil.rmtree(home, ignore_errors=True)


def stop_gpg():
    """Stop the gpg-agent (and its scdaemon) Portage started in GPG_HOME.

    The playground's make.conf turns on binpkg signing, so emerge starts an
    agent there. The agent outlives this process and the directory: tens of
    thousands of them had piled up after a day of checks.
    """
    subprocess.run(
        ["gpgconf", "--homedir", GPG_HOME, "--kill", "all"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )


if __name__ == "__main__":
    main()
