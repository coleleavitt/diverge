#!/usr/bin/env bash
# Clippy for theseus's test check, as a ratchet: a change fails only when it
# adds a clippy warning that main does not have. theseus/clippy-baseline.txt
# holds main's warnings without line numbers ("file: warning: message"), so
# moving code does not count; a warning fixed on a branch lowers nothing here
# until the baseline is regenerated (theseus/clippy_ratchet.sh --baseline).
set -u
here=$(cd "$(dirname "$0")" && pwd)
baseline="$here/clippy-baseline.txt"
log=$(mktemp)
trap 'rm -f "$log"' EXIT
if ! cargo clippy --quiet --color never --all-targets --message-format short >"$log" 2>&1; then
    if grep -qE '^error' "$log"; then
        echo "clippy failed:"
        grep -E '^(error|[^ ]+:[0-9]+:[0-9]+: error)' "$log" | head -40
        exit 1
    fi
fi
normalize() { grep -E '^[^ ]+\.rs:[0-9]+:[0-9]+: warning: ' "$1" | sed -E 's/:[0-9]+:[0-9]+: /: /' | sort; }
if [ "${1:-}" = "--baseline" ]; then
    normalize "$log" >"$baseline"
    echo "clippy baseline: $(wc -l <"$baseline") warnings"
    exit 0
fi
python3 - "$baseline" "$log" <<'EOF'
import collections, re, sys
base = collections.Counter(l.rstrip("\n") for l in open(sys.argv[1]))
full = [l.rstrip("\n") for l in open(sys.argv[2]) if re.match(r"^\S+\.rs:\d+:\d+: warning: ", l)]
seen = collections.Counter()
new = []
for line in full:
    key = re.sub(r":\d+:\d+: ", ": ", line, count=1)
    seen[key] += 1
    if seen[key] > base[key]:
        new.append(line)
if new:
    print(f"clippy: {len(new)} new warning(s) main does not have (fix them; cargo clippy --all-targets):")
    for line in new[:60]:
        print("  " + line)
    sys.exit(1)
print(f"clippy: no new warnings ({len(full)} total, all already on main)")
EOF
