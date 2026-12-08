"""A private /tmp/theseus-trees for this process and its children.

Portage's set order hashes EROOT (Package._hash_key, Blocker._hash_key), so
the legacy and the port must build a case's tree at the same path string. Many
processes run the same case at once (every worker's gate replays every
fixture), so one shared directory would make them queue. Each adapter instead
gets its own mount namespace with a tmpfs at the same path: the strings match,
the directories do not collide.

Entered in-process (unshare, then mount, before any exec), so the adapter
keeps its pid and the harness's SIGTERM still reaches it. As a command,
`private_trees.py <program> <args...>` enters the namespace and execs the
program (the port's adapter).
"""

import ctypes
import os
import sys

TREES = "/tmp/theseus-trees"
MARK = "THESEUS_PRIVATE_TREES"


def host_root():
    """The copy of this machine's Portage state (theseus/host_snapshot.sh)."""
    return os.environ.get("DIVERGE_HOST_ROOT") or os.path.join(os.path.expanduser("~"), ".cache", "diverge", "host-root")

MS_REC = 0x4000
MS_PRIVATE = 0x40000


def enter():
    """Unshare user and mount namespaces (uid and gid mapped to themselves)
    and mount a tmpfs at TREES. Children inherit it; a child that runs this
    again sees the mark and keeps the namespace it is in."""
    if os.environ.get(MARK) == "1":
        return
    uid, gid = os.getuid(), os.getgid()
    os.makedirs(TREES, exist_ok=True)
    os.unshare(os.CLONE_NEWUSER | os.CLONE_NEWNS)
    for name, text in (("setgroups", "deny"), ("uid_map", f"{uid} {uid} 1"), ("gid_map", f"{gid} {gid} 1")):
        with open(f"/proc/self/{name}", "w") as f:
            f.write(text)
    libc = ctypes.CDLL(None, use_errno=True)
    libc.mount.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_ulong, ctypes.c_char_p]
    mounts = [
        (b"none", b"/", None, MS_REC | MS_PRIVATE, None),
        (b"tmpfs", TREES.encode(), b"tmpfs", 0, b"mode=0755"),
    ]
    # Host cases run emerge and diverge on the shared snapshot, which both
    # write to (depcache entries, the vdb lock FakeVartree.sync takes). An
    # overlay keeps those writes in this namespace, so concurrent host cases
    # neither wait on nor see each other.
    host = host_root()
    if os.path.isdir(os.path.join(host, "var", "db", "pkg")):
        upper, work = os.path.join(TREES, ".host-upper"), os.path.join(TREES, ".host-work")
        options = f"lowerdir={host},upperdir={upper},workdir={work}".encode()
        mounts.append((b"overlay", host.encode(), b"overlay", 0, options))
    for source, target, fstype, flags, data in mounts:
        if source == b"overlay":
            os.makedirs(upper)
            os.makedirs(work)
        if libc.mount(source, target, fstype, flags, data) != 0:
            err = ctypes.get_errno()
            raise OSError(err, f"mount {target.decode()}: {os.strerror(err)}")
    os.environ[MARK] = "1"


if __name__ == "__main__":
    enter()
    os.execv(sys.argv[1], sys.argv[1:])
