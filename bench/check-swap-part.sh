#!/usr/bin/env bash
# Changes parts of the RC reference circuit under the same firmware: a resistor
# 5 % off must pass, and one of another value must not.
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

output="$(cargo xtask swap-part --part R1 --value 10.5k)" || fail "A resistor 5 % off failed: $output"
[[ "$output" == *"Close enough: "* ]] || fail "The 5 % swap gave no verdict: $output"

for swap in "R1 22k" "C1 47n"; do
    read -r part value <<<"$swap"
    if output="$(cargo xtask swap-part --part "$part" --value "$value")"; then
        fail "$part at $value passed: $output"
    fi
    [[ "$output" == *"Too different: "* ]] || fail "$part at $value gave no verdict: $output"
done

echo "Part swap bench passed: R1 5 % off accepted, R1 at 22k and C1 at 47n rejected"
