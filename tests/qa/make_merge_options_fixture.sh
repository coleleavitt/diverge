#!/usr/bin/env bash
set -euo pipefail

usage() {
    printf 'usage: %s TARGET_DIR\n' "$0" >&2
}

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

if [[ $# -ne 1 ]]; then
    usage
    exit 64
fi

target_arg=$1
target_parent_arg=$(dirname -- "$target_arg")
target_base=$(basename -- "$target_arg")

if [[ -z "$target_arg" || "$target_arg" == "/" || "$target_base" == "." || "$target_base" == ".." ]]; then
    die "refusing unsafe target directory: ${target_arg:-<empty>}"
fi

mkdir -p -- "$target_parent_arg"
target_parent=$(cd -- "$target_parent_arg" && pwd -P)
target="${target_parent}/${target_base}"

if [[ "$target" == "/" ]]; then
    die "refusing to recreate /"
fi

rm -rf -- "$target"

repo="${target}/var/db/repos/gentoo"
distdir="${target}/var/cache/distfiles"
mirror="${target}/mirror"
distfile_name="hello-1.tar.gz"
distfile="${mirror}/${distfile_name}"

mkdir -p -- \
    "${target}/etc/portage" \
    "$distdir" \
    "$mirror" \
    "${repo}/profiles" \
    "${repo}/metadata/md5-cache/app-misc" \
    "${repo}/app-misc/hello" \
    "${repo}/app-misc/leaf" \
    "${repo}/app-misc/dep"

cat >"${target}/etc/portage/make.conf" <<EOF
ARCH=amd64
ACCEPT_KEYWORDS=amd64
USE=foo
DISTDIR="/var/cache/distfiles"
EOF

cat >"${target}/etc/portage/repos.conf" <<EOF
[gentoo]
location = ${repo}
EOF

printf 'gentoo\n' >"${repo}/profiles/repo_name"
printf 'hello distfile\n' >"$distfile"

file_size() {
    wc -c <"$1" | tr -d '[:space:]'
}

python_digest() {
    local algo=$1
    local path=$2

    if ! command -v python3 >/dev/null 2>&1; then
        die "python3 is required when checksum tools are unavailable"
    fi

    python3 - "$algo" "$path" <<'PY'
import hashlib
import pathlib
import sys

algo = sys.argv[1]
path = pathlib.Path(sys.argv[2])
data = path.read_bytes()

if algo == "blake2b":
    print(hashlib.blake2b(data).hexdigest())
elif algo == "sha512":
    print(hashlib.sha512(data).hexdigest())
else:
    raise SystemExit(f"unsupported digest: {algo}")
PY
}

blake2b_digest() {
    if command -v b2sum >/dev/null 2>&1; then
        b2sum "$1" | awk '{print $1}'
    else
        python_digest blake2b "$1"
    fi
}

sha512_digest() {
    if command -v sha512sum >/dev/null 2>&1; then
        sha512sum "$1" | awk '{print $1}'
    else
        python_digest sha512 "$1"
    fi
}

dist_size=$(file_size "$distfile")
dist_blake2b=$(blake2b_digest "$distfile")
dist_sha512=$(sha512_digest "$distfile")

cat >"${repo}/app-misc/hello/hello-1.ebuild" <<EOF
EAPI=7
SLOT=0
KEYWORDS=amd64
IUSE=foo
SRC_URI="file://${distfile}"

src_unpack() {
    :
}

src_install() {
    mkdir -p "\${D}/usr/bin"
    printf '%s\n' hello > "\${D}/usr/bin/hello"
    chmod 0755 "\${D}/usr/bin/hello"
}
EOF

cat >"${repo}/metadata/md5-cache/app-misc/hello-1" <<EOF
EAPI=7
SLOT=0
KEYWORDS=amd64
IUSE=foo
USE=foo
SRC_URI=file://${distfile}
EOF

cat >"${repo}/app-misc/hello/Manifest" <<EOF
DIST ${distfile_name} ${dist_size} BLAKE2B ${dist_blake2b} SHA512 ${dist_sha512}
EOF

cat >"${repo}/app-misc/leaf/leaf-1.ebuild" <<'EOF'
EAPI=7
SLOT=0
KEYWORDS=amd64
RDEPEND="app-misc/dep"

src_install() {
    mkdir -p "${D}/usr/bin"
    printf '%s\n' leaf > "${D}/usr/bin/leaf"
    chmod 0755 "${D}/usr/bin/leaf"
}
EOF

cat >"${repo}/metadata/md5-cache/app-misc/leaf-1" <<'EOF'
EAPI=7
SLOT=0
KEYWORDS=amd64
RDEPEND=app-misc/dep
EOF

cat >"${repo}/app-misc/dep/dep-1.ebuild" <<'EOF'
EAPI=7
SLOT=0
KEYWORDS=amd64

src_install() {
    mkdir -p "${D}/usr/bin"
    printf '%s\n' dep > "${D}/usr/bin/dep"
    chmod 0755 "${D}/usr/bin/dep"
}
EOF

cat >"${repo}/metadata/md5-cache/app-misc/dep-1" <<'EOF'
EAPI=7
SLOT=0
KEYWORDS=amd64
EOF

printf 'created merge-options fixture at %s\n' "$target"
