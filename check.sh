#!/usr/bin/env bash
# Formats, lints and runs the tests on every backend: the real kernel, the
# fake natively, then the fake under miri with several seeds and both
# borrow models.
#
# Usage: ./check.sh [test filter]
#   SEEDS="1 2 3"  seeds for the miri runs (miri's and the fake's)
set -euo pipefail
cd "$(dirname "$0")"

SEEDS=${SEEDS:-"1 2 3 4"}
FILTER=("$@")

step() {
    printf '\n\033[1;34m==> %s\033[0m\n' "$*"
}

step "fmt"
cargo fmt --all

step "clippy"
cargo clippy --workspace --all-targets

step "test (kernel)"
cargo test --workspace -- "${FILTER[@]}"

# separate target dir so the different rustflags don't trigger full rebuilds
step "test (fake)"
CARGO_TARGET_DIR=target/fake \
    cargo test --workspace --config 'build.rustflags=["--cfg","inel_fake"]' \
    -- "${FILTER[@]}"

# build once, so the parallel runs below only interpret
step "miri (build)"
cargo +nightly miri test --workspace --no-run

# the file tests open host paths, which needs isolation disabled; the fake's
# seed is forwarded explicitly anyway, in case the host environment is hidden
miri_flags="-Zmiri-disable-isolation -Zmiri-env-forward=INEL_FAKE_SEED"
logs=target/miri-logs
rm -rf "$logs"
mkdir -p "$logs"

# miri is single-threaded, so every seed and borrow model gets its own process
step "miri (seeds: $SEEDS, stacked and tree borrows, logs in $logs)"
runs=()
pids=()
for seed in $SEEDS; do
    for borrows in stacked tree; do
        flags="$miri_flags -Zmiri-seed=$seed"
        [[ $borrows == tree ]] && flags="$flags -Zmiri-tree-borrows"

        run="seed-$seed-$borrows"
        INEL_FAKE_SEED=$seed MIRIFLAGS="$flags ${MIRIFLAGS:-}" \
            cargo +nightly miri test --workspace -- "${FILTER[@]}" \
            >"$logs/$run.log" 2>&1 &
        runs+=("$run")
        pids+=("$!")
    done
done

failed=()
for i in "${!pids[@]}"; do
    if wait "${pids[$i]}"; then
        echo "ok      ${runs[$i]}"
    else
        echo "FAILED  ${runs[$i]}"
        failed+=("${runs[$i]}")
    fi
done

for run in "${failed[@]}"; do
    step "miri log: $run"
    cat "$logs/$run.log"
done
if ((${#failed[@]})); then
    printf '\n\033[1;31m==> miri failed: %s\033[0m\n' "${failed[*]}"
    exit 1
fi

step "all checks passed"
