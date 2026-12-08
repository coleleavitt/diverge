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
echo "host snapshot: $dest ($(find "$dest/var/db/pkg" -mindepth 2 -maxdepth 2 | wc -l) installed packages, ${#locations[@]} repositories)"
