#!/bin/sh
# Pack a release build into dist/: styrman-<version>-<target>.tar.gz and its .sha256.
#   packaging/package-release.sh <target> <folder with styr and styrd>
# The version is the tag (GITHUB_REF_NAME, v1.2.3 -> 1.2.3), else Cargo's.
set -eu
target="$1" bin=$(cd "$2" && pwd)
root="$(cd "$(dirname "$0")/.." && pwd)"
v="${GITHUB_REF_NAME:-}"
v="${v#v}"
[ -n "$v" ] || v=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -n 1)
name="styrman-$v-$target"
work=$(mktemp -d)
mkdir "$work/$name"
cp "$bin/styr" "$bin/styrd" "$root/README.md" "$root/LICENSE" "$work/$name/"
mkdir -p "$root/dist"
tar -C "$work" -czf "$root/dist/$name.tar.gz" "$name"
rm -rf "$work"
# sha256sum's format, made with whichever tool this system has.
cd "$root/dist"
if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$name.tar.gz" > "$name.tar.gz.sha256"
else
    shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256"
fi
cat "$name.tar.gz.sha256"
