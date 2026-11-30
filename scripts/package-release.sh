#!/usr/bin/env bash
# Modified by kdnk for wm on 2026-12-01. Original attribution is preserved in LICENSE.
set -euo pipefail
umask 077

if [[ $# != 2 || ! $1 =~ ^[0-9a-f]{40}$ ]]; then
    echo "usage: bash scripts/package-release.sh FULL_COMMIT_SHA OUTPUT_DIRECTORY" >&2
    exit 2
fi
sha=$1
repo=$(cd "$(dirname "$0")/.." && pwd -P)
[[ $(git -C "$repo" rev-parse --verify "$sha^{commit}") == "$sha" ]]
mkdir -p "$2"
output=$(cd "$2" && pwd -P)
work=$(mktemp -d /private/tmp/wm-package.XXXXXXXX)
trap 'rm -rf "$work"' EXIT
umask 022
source_dir="$work/source"
package="$work/package"
mkdir -p "$source_dir" "$package/licenses/cgs"
git -C "$repo" archive "$sha" | tar -x -C "$source_dir"
cd "$source_dir"

identity="$HOME/.local/share/wm/release-signing"
certificate=assets/release-signing.pem
cmp "$certificate" "$identity/certificate.pem"
openssl x509 -in "$certificate" -checkend 0 -noout
if ! openssl pkcs12 -help 2>&1 | grep -w -- -noenc >/dev/null; then
    echo "Packaging requires OpenSSL 3 or later on PATH." >&2
    exit 1
fi
command -v rcodesign >/dev/null || { echo "Install rcodesign or add it to PATH." >&2; exit 1; }
target=aarch64-apple-darwin
cargo=$(rustup which --toolchain stable cargo)
export PATH="$(dirname "$cargo"):$PATH"
version=$("$cargo" metadata --locked --no-deps --format-version 1 | python3 -c 'import json, sys; packages = json.load(sys.stdin)["packages"]; print(next(p["version"] for p in packages if p["name"] == "wm"))')
asset="wm-universal-macos-$version.tar.gz"
if [[ -e "$output/$asset" || -L "$output/$asset" ]]; then
    echo "Archive already exists: $output/$asset" >&2
    exit 1
fi
"$cargo" build --locked --release --package wm --bin wm --target "$target" --target-dir "$work/target"
cp "$work/target/$target/release/wm" "$package/wm"
strip -x "$package/wm"
[[ $(lipo -archs "$package/wm") == arm64 ]]

fingerprint=$(openssl x509 -in "$certificate" -noout -fingerprint -sha1 | cut -d= -f2 | tr -d :)
csreq -r "=identifier \"git.kdnk.wm\" and certificate root = H\"$fingerprint\"" -b "$work/requirement.bin"
openssl pkcs12 -in "$identity/identity.p12" -passin "file:$identity/password" -nocerts -noenc | openssl pkcs8 -topk8 -nocrypt | rcodesign sign --pem-file /dev/stdin --pem-file "$certificate" --timestamp-url none --binary-identifier git.kdnk.wm --code-requirements-file "$work/requirement.bin" "$package/wm"
cp wm.default.toml "$package/"
cp "$certificate" "$package/release-signing.pem"
cp LICENSE "$package/licenses/wm-LICENSE"
cp NOTICE "$package/licenses/wm-NOTICE"
cp cgs/LICENSE "$package/licenses/cgs/LICENSE"
cp cgs/third-party/ProgressiveBlurHeader.LICENSE "$package/licenses/cgs/"

pending=$(mktemp -d "$output/.wm-package.XXXXXXXX")
trap 'rm -rf "$work" "$pending"' EXIT
COPYFILE_DISABLE=1 tar --uid 0 --gid 0 --uname root --gname wheel -czf "$pending/$asset" -C "$package" wm wm.default.toml release-signing.pem licenses
python3 scripts/install-release.py "$pending/$asset" --prefix "$work/installed"
[[ $("$work/installed/bin/wm" --version) == "wm $version" ]]
ln "$pending/$asset" "$output/$asset"
shasum -a 256 "$output/$asset"
