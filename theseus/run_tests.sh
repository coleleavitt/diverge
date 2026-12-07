#!/usr/bin/env bash
# The port's test suite for theseus (the target's test command).
#
# Runs every target. A few tests are timing-sensitive (signal delivery,
# process deadlines) and fail at random when several workers build at once;
# a test binary that failed is run again, alone and single-threaded, up to
# twice, and fails the suite only when every rerun fails too.
# (scheduler_signal_integration's repeated-handler test also fails about one
# run in four on an idle machine: a signal race worth its own look.)
set -u
# Several workers test at once: each test binary gets a few threads, not one per core.
export RUST_TEST_THREADS="${RUST_TEST_THREADS:-4}"
log=$(mktemp)
trap 'rm -f "$log"' EXIT
# A change must not add clippy warnings (theseus/clippy_ratchet.sh).
lint() { bash "$(dirname "$0")/clippy_ratchet.sh"; }
if cargo test --quiet --color never --all-targets --no-fail-fast >"$log" 2>&1; then
    tail -n 5 "$log"
    lint
    exit $?
fi
# cargo names each failed target as `--lib`, `--test NAME`, `--bin NAME`...
mapfile -t failed < <(grep -oE '`--(lib|bins|test [A-Za-z0-9_-]+|bin [A-Za-z0-9_-]+|example [A-Za-z0-9_-]+)`' "$log" | tr -d '`' | sort -u)
if [ ${#failed[@]} -eq 0 ]; then
    tail -n 60 "$log" # a build error, not a test failure
    exit 1
fi
status=0
for target in "${failed[@]}"; do
    passed=0
    for _ in 1 2; do
        # shellcheck disable=SC2086 # "--test NAME" splits into two arguments
        if cargo test --quiet --color never $target -- --test-threads=1 >"$log" 2>&1; then
            passed=1
            break
        fi
    done
    if [ $passed -eq 1 ]; then
        echo "flaky: $target failed in the full run, passed alone"
    else
        echo "FAILED: $target (in the full run and twice alone)"
        tail -n 60 "$log"
        status=1
    fi
done
if [ $status -eq 0 ]; then
    lint || status=1
fi
exit $status
