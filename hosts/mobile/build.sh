#!/usr/bin/env bash
# Builds what goes on an Android phone: the mobile gateway for Android, the web
# app, and a record of what they were built from.
#
# Usage: hosts/mobile/build.sh [arm64-v8a|x86_64]
#   arm64-v8a  phones (the default)
#   x86_64     the Android emulator on a PC
# Writes target/phone/<abi>/ and target/phone/nixy-phone-<abi>.tar.gz.
# Needs rustup, trunk, and the Android NDK in ANDROID_NDK_LATEST_HOME or
# ANDROID_NDK_HOME.
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.."

# Android 11, which is what the bench phone shipped with.
api=30
abi="${1:-arm64-v8a}"
case "$abi" in
arm64-v8a) target=aarch64-linux-android ;;
x86_64) target=x86_64-linux-android ;;
*)
    echo "Unknown ABI $abi: use arm64-v8a or x86_64" >&2
    exit 1
    ;;
esac
ndk="${ANDROID_NDK_LATEST_HOME:-${ANDROID_NDK_HOME:-}}"
tools="$ndk/toolchains/llvm/prebuilt/linux-x86_64/bin"
if [[ ! -x "$tools/$target$api-clang" ]]; then
    echo "No Android NDK compiler at $tools/$target$api-clang; set ANDROID_NDK_HOME" >&2
    exit 1
fi

rustup target add "$target"
variable="${target//-/_}"
env "CC_$variable=$tools/$target$api-clang" \
    "AR_$variable=$tools/llvm-ar" \
    "CARGO_TARGET_${variable^^}_LINKER=$tools/$target$api-clang" \
    cargo build --locked --release -p mobile-gateway --target "$target"
(cd apps/mobile-ui && trunk build --locked)

out="target/phone/$abi"
rm -rf -- "$out"
mkdir -p "$out"
"$tools/llvm-strip" -o "$out/mobile-gateway" "target/$target/release/mobile-gateway"
chmod +x "$out/mobile-gateway"
cp -R apps/mobile-ui/dist "$out/ui"
{
    echo "commit $(git rev-parse HEAD)$(git diff --quiet HEAD || echo ' with local changes')"
    echo "target $target, Android API $api"
    rustc --version
    sed -n 's/^Pkg.Revision *= */NDK /p' "$ndk/source.properties"
} >"$out/BUILD"
(cd "$out" && find . -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 sha256sum >SHA256SUMS)
tar -C "$out" -czf "target/phone/nixy-phone-$abi.tar.gz" .

cat "$out/BUILD"
echo "Phone build passed: target/phone/nixy-phone-$abi.tar.gz"
