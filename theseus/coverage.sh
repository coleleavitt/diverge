#!/usr/bin/env bash
# theseus coverage hook (Target.coverage): which parts of diverge the
# generated cases do not reach. Runs a sample of cases through an
# instrumented adapter and prints one hint per line, least-covered source
# files first ("src/sets.rs 12% of lines reached"). The supervisor stores the
# hints in .theseus/coverage-hints.txt; theseus/scenario/cases.py reads them
# from THESEUS_HINTS and generates more of the cases that reach those files.
set -euo pipefail
cd "$(dirname "$0")/.."
# Instrumented builds need the compiler's profiler runtime; a toolchain built
# without it (rustc-rdr-main here) cannot measure coverage: no hints then.
if ! ls "$(rustc --print sysroot)"/lib/rustlib/*/lib/libprofiler_builtins-*.rlib >/dev/null 2>&1; then
    echo "coverage.sh: this toolchain has no profiler runtime (profiler_builtins); no coverage hints" >&2
    exit 0
fi
export CARGO_TARGET_DIR="$PWD/.theseus/cache/coverage"
cases=$(mktemp)
trap 'rm -f "$cases"' EXIT
python3 theseus/scenario/cases.py "${COVERAGE_CASES:-60}" "$RANDOM" > "$cases"
cargo llvm-cov clean --workspace >/dev/null 2>&1 || true
cargo llvm-cov run --quiet --example theseus_adapter --no-report < "$cases" > /dev/null 2>&1
cargo llvm-cov report --json --summary-only 2>/dev/null | python3 -c '
import json, os, sys
data = json.load(sys.stdin)["data"][0]["files"]
root = os.getcwd() + "/"
rows = []
for f in data:
    name = f["filename"].replace(root, "")
    if not name.startswith("src/"):
        continue
    lines = f["summary"]["lines"]
    if lines["count"] < 40:
        continue
    rows.append((lines["percent"], name, lines["count"]))
for pct, name, count in sorted(rows)[:25]:
    print(f"{name} {pct:.0f}% of {count} lines reached")
'
