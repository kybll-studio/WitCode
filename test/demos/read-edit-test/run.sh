#!/usr/bin/env bash
# P7 真实仓库 read-edit-test demo（Git Bash / Linux / macOS）。
#
# 在临时 git 仓库中复制 sample/，完成：
#   读 → 第一次编辑 → 运行 check.sh 失败 → 修复 → 运行 check.sh 通过。
# 不联网、不编译、不依赖当前工作目录；临时仓库位于 tmp/p7/demo/。
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
BASE_DIR="$REPO_ROOT/tmp/p7/demo"
mkdir -p "$BASE_DIR"
WORK_DIR="$(mktemp -d "$BASE_DIR/run.XXXXXX")"

cleanup() {
    if [ "${P7_DEMO_KEEP:-0}" = "1" ]; then
        printf '[demo] kept workspace: %s\n' "$WORK_DIR"
    else
        rm -rf "$WORK_DIR"
    fi
}
trap cleanup EXIT

step() {
    printf '[demo] %s\n' "$1"
}

replace_line_once() {
    local file="$1" old="$2" new="$3" count tmp
    count="$(awk -v old="$old" '$0 == old { n++ } END { print n + 0 }' "$file")"
    if [ "$count" -ne 1 ]; then
        printf '[demo] expected exactly one line %s in %s, found %s\n' \
            "\"$old\"" "$file" "$count" >&2
        exit 1
    fi
    tmp="$file.tmp.$$"
    awk -v old="$old" -v new="$new" '
        $0 == old { print new; next }
        { print }
    ' "$file" >"$tmp"
    mv "$tmp" "$file"
}

run_check() {
    local expected="$1" output status
    set +e
    output="$(cd "$WORK_DIR" && bash ./check.sh 2>&1)"
    status=$?
    set -e
    printf '%s\n' "$output"
    if [ "$expected" = "fail" ] && [ "$status" -eq 0 ]; then
        printf '[demo] expected check to fail, but it passed\n' >&2
        exit 1
    fi
    if [ "$expected" = "pass" ] && [ "$status" -ne 0 ]; then
        printf '[demo] expected check to pass, but it failed (%s)\n' "$status" >&2
        exit 1
    fi
}

cp -R "$SCRIPT_DIR/sample/." "$WORK_DIR/"

git -C "$WORK_DIR" init -q
git -C "$WORK_DIR" config user.email "p7-demo@example.invalid"
git -C "$WORK_DIR" config user.name "P7 Demo"
git -C "$WORK_DIR" add .
git -C "$WORK_DIR" commit -q -m "demo: initial draft"

step "read greeting.txt"
grep -qx 'Hello from the WitCode P7 demo.' "$WORK_DIR/greeting.txt"
grep -qx 'Status: draft' "$WORK_DIR/greeting.txt"
grep -qx 'Owner: unassigned' "$WORK_DIR/greeting.txt"

step "edit #1: mark owner, leave status wrong"
replace_line_once "$WORK_DIR/greeting.txt" "Owner: unassigned" "Owner: p7-demo"
replace_line_once "$WORK_DIR/greeting.txt" "Status: draft" "Status: done"

step "check after edit #1 (expected failure)"
run_check fail

step "read back and fix status"
grep -qx 'Status: done' "$WORK_DIR/greeting.txt"
replace_line_once "$WORK_DIR/greeting.txt" "Status: done" "Status: ready"

step "check after fix (expected pass)"
run_check pass

changed="$(git -C "$WORK_DIR" diff --name-only)"
if [ "$changed" != "greeting.txt" ]; then
    printf '[demo] expected only greeting.txt to change, got: %s\n' "$changed" >&2
    exit 1
fi

step "final diff"
git -C "$WORK_DIR" --no-pager diff -- greeting.txt

printf 'read-edit-test demo PASSED\n'
