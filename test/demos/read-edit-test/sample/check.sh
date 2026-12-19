#!/usr/bin/env bash
# 样例项目自检：只读取同目录 greeting.txt，不联网、不编译。
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
file="$root/greeting.txt"

fail() {
    printf 'check failed: %s\n' "$1" >&2
    exit 1
}

[ -f "$file" ] || fail "missing greeting.txt"

grep -qx 'Hello from the WitCode P7 demo.' "$file" || fail "greeting line changed"
grep -qx 'Status: ready' "$file" || fail "Status is not ready"
grep -qx 'Owner: p7-demo' "$file" || fail "Owner is not p7-demo"

printf 'check passed\n'
