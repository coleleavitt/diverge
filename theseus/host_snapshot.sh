#!/usr/bin/env bash
# A read-only copy of this machine's Portage state for theseus's "host" cases:
# /etc/portage, the installed packages (/var/db/pkg), the world file and every
# repository repos.conf names, under one root whose repos.conf points inside
# it. Both emerge and diverge then run on a real system (ROOT and
# PORTAGE_CONFIGROOT set to the copy) without touching the real one.
#
# The copy is local (DIVERGE_HOST_ROOT, default ~/.cache/diverge/host-root)
# and is never committed: /etc/portage can hold credentials (binhost tokens,
# mirror logins). Rerun to refresh it.
set -eu
dest="${DIVERGE_HOST_ROOT:-$HOME/.cache/diverge/host-root}"
mkdir -p "$dest/etc" "$dest/var/db" "$dest/var/lib/portage"
copy() { # copy SRC DEST: mirror a tree, skipping files this user cannot read
    mkdir -p "$2"
    if command -v rsync >/dev/null; then
        rsync -a --delete --ignore-errors "$1/" "$2/" 2>/dev/null || true
    else
        rm -rf "$2" && cp -a "$1" "$2" 2>/dev/null || true
    fi
}
copy /etc/portage "$dest/etc/portage"
# Run as a prefix (PORTAGE_OVERRIDE_EPREFIX), Portage reads make.globals and
# its other defaults from the root: real files, since diverge refuses config
# that resolves outside its root.
mkdir -p "$dest/usr/share/portage"
rm -rf "$dest/usr/share/portage/config" && cp -rL /usr/share/portage/config "$dest/usr/share/portage/config"
mkdir -p "$dest/var/cache/edb" "$dest/tmp"
copy /var/db/pkg "$dest/var/db/pkg"
for f in world world_sets; do
    [ -r "/var/lib/portage/$f" ] && cp -a "/var/lib/portage/$f" "$dest/var/lib/portage/$f"
done
# Every repository location, copied under the root, and repos.conf rewritten.
mapfile -t locations < <(cat /etc/portage/repos.conf /etc/portage/repos.conf/* 2>/dev/null \
    | sed -nE 's/^[[:space:]]*location[[:space:]]*=[[:space:]]*(.*[^[:space:]])[[:space:]]*$/\1/p' | sort -u)
for loc in "${locations[@]}"; do
    [ -d "$loc" ] && copy "$loc" "$dest$loc"
done
conf="$dest/etc/portage/repos.conf"
if [ -d "$conf" ]; then files=("$conf"/*); else files=("$conf"); fi
for f in "${files[@]}"; do
    [ -f "$f" ] && sed -i -E "s#^([[:space:]]*location[[:space:]]*=[[:space:]]*)(/.*)#\1$dest\2#" "$f"
done
# Portage lets make.conf's PORTDIR override the gentoo repository's location
# (it wins over repos.conf), so it must point into the copy as well, or
# emerge on the copy reads the live tree's ebuilds and eclasses.
mc="$dest/etc/portage/make.conf"
if [ -d "$mc" ]; then files=("$mc"/*); else files=("$mc"); fi
for f in "${files[@]}"; do
    [ -f "$f" ] && sed -i -E "s#^([[:space:]]*(export[[:space:]]+)?PORTDIR=[\"']?)/#\1$dest/#" "$f"
done
# Fetch sizes ("Size of downloads", porttree.getfetchsizes) stat the files in
# DISTDIR, so an absolute DISTDIR would have emerge read this machine's real
# distfiles. The copy gets its own: sparse files of the same sizes (tens of GB
# of downloads cost no space), and make.conf points DISTDIR at it.
distdir="$(portageq distdir 2>/dev/null || echo /var/cache/distfiles)"
mkdir -p "$dest$distdir"
find "$distdir" -maxdepth 1 -type f -printf '%s\t%f\n' 2>/dev/null | while IFS=$'\t' read -r size name; do
    copy_file="$dest$distdir/$name"
    [ -f "$copy_file" ] && [ "$(stat -c %s "$copy_file")" = "$size" ] && continue
    rm -f "$copy_file" && truncate -s "$size" "$copy_file"
done
find "$dest$distdir" -maxdepth 1 -type f -printf '%f\n' | while read -r name; do
    [ -e "$distdir/$name" ] || rm -f "$dest$distdir/$name"
done
found_distdir=
for f in "${files[@]}"; do
    [ -f "$f" ] || continue
    grep -qE "^[[:space:]]*(export[[:space:]]+)?DISTDIR=" "$f" && found_distdir=1
    sed -i -E "s#^([[:space:]]*(export[[:space:]]+)?DISTDIR=[\"']?)/#\1$dest/#" "$f"
done
if [ -z "$found_distdir" ]; then
    if [ -d "$mc" ]; then target="$mc/zz-host-snapshot"; else target="$mc"; fi
    printf 'DISTDIR="%s"\n' "$dest$distdir" >>"$target"
fi
# Host cases run on an overlay of this copy (theseus/legacy/private_trees.py),
# so the depcache entries they write are not kept. After a refresh, run one
# `emerge -p @world` on the copy (as a host case would) to warm its cache, or
# every adapter regenerates the uncached ebuilds on its own.
echo "host snapshot: $dest ($(find "$dest/var/db/pkg" -mindepth 2 -maxdepth 2 | wc -l) installed packages, ${#locations[@]} repositories)"
