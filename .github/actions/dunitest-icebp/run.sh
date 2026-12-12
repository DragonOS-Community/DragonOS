#!/bin/bash
set -euo pipefail

trap 'if [[ -f serial_opt.txt ]]; then mv -- serial_opt.txt serial_icebp.txt; fi' EXIT
qemu-system-x86_64 --version
make run-dunit DUNITEST_PATTERN=ptrace_x86_debug
grep -aF "[       OK ] $DUNITEST_GTEST_FILTER (" serial_opt.txt
