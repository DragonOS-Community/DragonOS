#!/bin/busybox sh

set -u

SCRIPT_DIR="$(cd -- "$(dirname "$0")" && pwd)"
if [ -x "$SCRIPT_DIR/dunitest-runner" ] && [ -d "$SCRIPT_DIR/bin" ]; then
    BASE_DIR="$SCRIPT_DIR"
else
    BASE_DIR="$(cd -- "$SCRIPT_DIR/.." && pwd)"
fi
RUNNER="$BASE_DIR/dunitest-runner"
BIN_DIR="$BASE_DIR/bin"
RESULTS="$BASE_DIR/results"
WHITELIST="$BASE_DIR/whitelist.txt"
NO_SKIP="$BASE_DIR/no_skip.txt"

# Cache protection requires disk-backed files, not the guest's tmpfs /tmp.
# The installed test directory exists on the rootfs even in minimal images
# without /var/tmp. The test verifies its filesystem rather than skipping.
export DUNITEST_MEMORY_FILE_DIR="${DUNITEST_MEMORY_FILE_DIR:-$BASE_DIR}"

if [ "${DUNITEST_USE_EXT4_SCRATCH:-0}" = 1 ]; then
    # The launcher attaches the scratch disk immediately after the root disk.
    scratch=$(/bin/busybox mktemp -d) || exit 1
    if ! /bin/busybox mount -t ext4 /dev/vdb "$scratch"; then
        /bin/busybox rmdir "$scratch"
        exit 1
    fi
    trap '/bin/busybox umount "$scratch" && /bin/busybox rmdir "$scratch"' EXIT
    export DUNITEST_MEMORY_FILE_DIR="$scratch"
fi

if [ -n "${DUNITEST_GTEST_FILTER:-}" ]; then
    export GTEST_FILTER="$DUNITEST_GTEST_FILTER"
fi

RUNNER_ARGS="--bin-dir $BIN_DIR --results-dir $RESULTS --whitelist $WHITELIST --no-skip $NO_SKIP"

echo "[dunit] start running tests..."
if [ "${DUNITEST_PATTERN:-}" != "" ]; then
    "$RUNNER" $RUNNER_ARGS --pattern "$DUNITEST_PATTERN"
else
    "$RUNNER" $RUNNER_ARGS
fi
status=$?
echo "[dunit] 测试完成, status=$status"
exit $status
