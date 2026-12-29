#!/usr/bin/env bash
# Downloads the slice of the latest successful CI run on main into $1. Runs that
# changed only documents have none, so this looks at a few.
set -euo pipefail

runs="repos/$GITHUB_REPOSITORY/actions/workflows/ci.yml/runs?branch=main&event=push&status=success&per_page=10"
for run in $(gh api "$runs" --jq '.workflow_runs[].id'); do
    if gh run download "$run" --repo "$GITHUB_REPOSITORY" --name slice-run --dir "$1" 2>/dev/null; then
        echo "Comparing with CI run $run of main"
        exit
    fi
done
echo "No slice of main found" >&2
exit 1
