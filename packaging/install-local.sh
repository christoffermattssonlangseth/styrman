#!/bin/sh
# Build styr and styrd from this checkout, install them into ~/.cargo/bin, sign them
# with a stable identity, and restart the daemon.
#
# Why sign: cargo signs ad hoc, with an identifier that changes on every build
# (styrd-<hash>). macOS ties privacy permissions (Files and Folders, removable
# volumes, local network) to the signature, so each new build looked like a new app
# and had to be approved again. Signed with the same certificate and a fixed
# identifier, later builds keep the permissions given once.
#
# Identity: $STYRMAN_SIGN_IDENTITY, else the first Developer ID Application or
# Apple Development certificate in the keychain, else ad hoc (with a warning).
set -eu

cd "$(dirname "$0")/.."

cargo install --quiet --locked --path crates/styrd
cargo install --quiet --locked --path crates/styr

identity="${STYRMAN_SIGN_IDENTITY:-}"
if [ -z "$identity" ]; then
    identity=$(security find-identity -v -p codesigning 2>/dev/null |
        sed -n 's/.*"\(Developer ID Application: .*\)"/\1/p' | head -n 1)
fi
if [ -z "$identity" ]; then
    identity=$(security find-identity -v -p codesigning 2>/dev/null |
        sed -n 's/.*"\(Apple Development: .*\)"/\1/p' | head -n 1)
fi

bin="${CARGO_HOME:-$HOME/.cargo}/bin"
for name in styrd styr; do
    if [ -n "$identity" ]; then
        codesign --force --timestamp=none \
            --identifier "com.styrman.$name" --sign "$identity" "$bin/$name"
    else
        echo "warning: no signing certificate found; $name stays ad hoc, so macOS will ask for its permissions again after every build" >&2
        codesign --force --identifier "com.styrman.$name" --sign - "$bin/$name"
    fi
done
codesign -dv "$bin/styrd" 2>&1 | grep -E '^(Identifier|Authority)=' | head -n 2

"$bin/styr" service restart
