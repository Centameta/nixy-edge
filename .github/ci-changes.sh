#!/usr/bin/env bash
# Prints which CI jobs a change needs, as GitHub step outputs:
#   code=true     anything other than Markdown changed
#   circuit=true  an input of the Circuit Lab browser build changed
# Usage: ci-changes.sh <event> [base] [head]. Anything but a pull request runs
# everything. A pull request checkout is a merge commit, so HEAD^1 is its base.
set -euo pipefail

event="$1" base="${2:-HEAD^1}" head="${3:-HEAD}"
code=false
circuit=false
if [[ "$event" != pull_request ]]; then
    code=true
    circuit=true
else
    files="$(git diff --name-only --no-renames "$base" "$head")"
    while IFS= read -r file; do
        case "$file" in
        '') continue ;;
        third_party/labwired/*) code=true circuit=true ;;
        *.md) continue ;;
        apps/dashboard/* | crates/* | xtask/* | .cargo/* | .github/* | \
            Cargo.toml | Cargo.lock | flake.* | rust-toolchain.toml)
            code=true circuit=true
            ;;
        *) code=true ;;
        esac
    done <<<"$files"
fi
printf 'code=%s\ncircuit=%s\n' "$code" "$circuit"
