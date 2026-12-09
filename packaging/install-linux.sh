#!/bin/sh
# Install Styrman's daemon on a Linux server or VPS, so your agents keep working
# when the laptop is closed. The phone sees the server as one more machine.
#
#   curl -fsSL https://raw.githubusercontent.com/christoffermattssonlangseth/styrman/main/packaging/install-linux.sh | sh
#
# Options (after `sh -s --` when piped):
#   --version 0.2.0   install that release instead of the latest
#   --build           build from this checkout instead of downloading (needs Rust)
#   --bin DIR         install styr and styrd already built, from DIR
#
# It downloads the release for this CPU (x86_64 or arm64; static binaries that run on
# any distribution), checks its SHA-256, installs styr and styrd into ~/.local/bin (or
# $STYR_PREFIX), runs styrd as a systemd user service (`styr service install`), lets it
# keep running after you log out (`loginctl enable-linger`), checks Tailscale, tmux and
# the agents, and ends with the next step: `styr pair`. Run it as the user the agents
# should run as, not root; it never uses sudo. Safe to run again (to update, too).
set -eu

repo_slug=christoffermattssonlangseth/styrman

say() { printf '%s\n' "$*"; }
ok() { printf '  ✓ %s\n' "$*"; }
warn() { printf '  ! %s\n' "$*"; }
fail() { printf 'error: %s\n' "$*" >&2; exit 1; }

usage() {
    cat <<'EOF'
Install Styrman's daemon (styrd) and CLI (styr) on this Linux machine.

  install-linux.sh                  download the latest release for this CPU
  install-linux.sh --version 0.2.0  a given release
  install-linux.sh --build          build from this checkout instead (needs Rust)
  install-linux.sh --bin DIR        install styr and styrd already built, from DIR

Piped from curl, pass options after `sh -s --`, e.g.  ... | sh -s -- --version 0.2.0
Installs into ~/.local/bin (set STYR_PREFIX for another folder). Never uses sudo.
EOF
}

# Download the release for this CPU into $1 and print the folder holding the binaries.
download_release() {
    work="$1" version="$2"
    case "$(uname -m)" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) fail "no prebuilt Styrman for $(uname -m); build it from a checkout with --build" ;;
    esac
    command -v curl >/dev/null 2>&1 || fail "curl not found: install it (e.g. apt install curl) and run this again"
    command -v tar >/dev/null 2>&1 || fail "tar not found"
    if command -v sha256sum >/dev/null 2>&1; then
        sha() { sha256sum "$1" | cut -d' ' -f1; }
    elif command -v shasum >/dev/null 2>&1; then
        sha() { shasum -a 256 "$1" | cut -d' ' -f1; }
    else
        fail "neither sha256sum nor shasum found: can't check the download"
    fi

    if [ -z "$version" ]; then
        # github.com/<repo>/releases/latest redirects to .../releases/tag/v<version>
        # (no API call, so no rate limit).
        latest=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$repo_slug/releases/latest") ||
            fail "couldn't reach github.com to find the latest release"
        version="${latest##*/tag/v}"
        case "$version" in
            "" | */*) fail "couldn't tell the latest release from $latest" ;;
        esac
    fi
    version="${version#v}"
    asset="styrman-$version-$arch-unknown-linux-musl"
    base="https://github.com/$repo_slug/releases/download/v$version"
    say "  downloading Styrman $version ($asset.tar.gz)…" >&2
    curl -fsSL -o "$work/$asset.tar.gz" "$base/$asset.tar.gz" ||
        fail "release v$version has no build for $arch Linux ($base/$asset.tar.gz). Use --version for another release, or --build from a checkout"
    curl -fsSL -o "$work/$asset.tar.gz.sha256" "$base/$asset.tar.gz.sha256" ||
        fail "release v$version has no SHA-256 for $asset.tar.gz; not installing an unchecked download"
    want=$(cut -d' ' -f1 <"$work/$asset.tar.gz.sha256")
    got=$(sha "$work/$asset.tar.gz")
    [ -n "$want" ] && [ "$want" = "$got" ] ||
        fail "SHA-256 mismatch for $asset.tar.gz (expected $want, got $got); not installing"
    ok "SHA-256 checked ($got)" >&2
    tar -xzf "$work/$asset.tar.gz" -C "$work"
    printf '%s\n' "$work/$asset"
}

main() {
    bin_dir="" build="" version=""
    while [ $# -gt 0 ]; do
        case "$1" in
            --bin) bin_dir="${2:?--bin needs a folder}"; shift 2 ;;
            --build) build=1; shift ;;
            --version) version="${2:?--version needs a version, e.g. 0.2.0}"; shift 2 ;;
            -h | --help) usage; exit 0 ;;
            *) fail "unknown option $1 (see --help)" ;;
        esac
    done

    [ "$(uname -s)" = Linux ] || fail "this installer is for Linux; on a Mac use Homebrew (brew install styrman) or packaging/install-local.sh"
    [ "$(id -u)" != 0 ] || fail "run this as your own user, not root (agents run as the user styrd runs as)"

    prefix="${STYR_PREFIX:-$HOME/.local/bin}"
    mkdir -p "$prefix"
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT

    # 1. The binaries.
    say "Styrman for $(uname -m) Linux → $prefix"
    if [ -n "$bin_dir" ]; then
        for name in styrd styr; do
            [ -x "$bin_dir/$name" ] || fail "$bin_dir/$name not found"
        done
        src="$bin_dir"
    elif [ -n "$build" ]; then
        repo=$(cd "$(dirname "$0")/.." && pwd)
        [ -f "$repo/Cargo.toml" ] || fail "--build needs a checkout: run packaging/install-linux.sh --build from the styrman folder"
        command -v cargo >/dev/null 2>&1 ||
            fail "cargo not found: install Rust (https://rustup.rs), or leave out --build to download a release"
        say "  building (cargo build --release; a few minutes the first time)…"
        (cd "$repo" && cargo build --quiet --release --locked -p styrd -p styr)
        src="${CARGO_TARGET_DIR:-$repo/target}/release"
    else
        src=$(download_release "$work" "$version")
    fi
    for name in styrd styr; do
        # Copy, then rename: a running styrd keeps its old file until it restarts.
        install -m 0755 "$src/$name" "$prefix/.$name.new"
        mv -f "$prefix/.$name.new" "$prefix/$name"
    done
    ok "installed $("$prefix/styrd" --version)"
    case ":$PATH:" in
        *":$prefix:"*) ;;
        *) warn "$prefix is not on your PATH: add  export PATH=\"$prefix:\$PATH\"  to ~/.profile" ;;
    esac

    # 2. The service. (</dev/null throughout: piped into sh, the script is stdin.)
    if command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
        if "$prefix/styr" service install </dev/null; then
            ok "styrd runs as a systemd user service (logs: journalctl --user -u styrd)"
        else
            warn "couldn't install the service; run styrd yourself (e.g. in tmux) for now"
        fi
    else
        warn "no systemd user session here (container, or logged in with su/sudo?)."
        warn "Log in over ssh as yourself and run this again, or start styrd yourself: nohup $prefix/styrd >~/styrd.log 2>&1 &"
    fi

    # 3. Keep running after logout, and start at boot.
    linger=$(loginctl show-user "$(id -un)" --property=Linger --value 2>/dev/null </dev/null || true)
    if [ "$linger" = yes ]; then
        ok "lingering is on: styrd keeps running when you log out, and starts at boot"
    elif [ -n "$linger" ]; then
        # Without lingering, systemd stops your services when your last session ends,
        # which on a server is the moment you close ssh.
        if loginctl enable-linger "$(id -un)" 2>/dev/null </dev/null; then
            ok "turned on lingering: styrd keeps running when you log out, and starts at boot"
        else
            warn "styrd stops when you log out until lingering is on. Run once:  sudo loginctl enable-linger $(id -un)"
        fi
    fi

    # 4. How the phone reaches the server.
    if command -v tailscale >/dev/null 2>&1; then
        ts_ip=$(tailscale ip -4 2>/dev/null </dev/null | head -n 1 || true)
        if [ -n "$ts_ip" ]; then
            ok "Tailscale is up ($ts_ip): the phone reaches this server through your tailnet"
        else
            warn "Tailscale is installed but not connected: run  sudo tailscale up"
        fi
    else
        warn "Tailscale isn't installed. The phone reaches a server through Tailscale: https://tailscale.com/download/linux"
        warn "(styrd's port is never opened to the internet; don't forward it.)"
    fi

    # 5. What the agents need.
    if command -v tmux >/dev/null 2>&1; then
        ok "tmux: sessions you start from the phone run in tmux (tmux ls to see them)"
    else
        warn "tmux isn't installed: the phone can't start new sessions here without it (apt install tmux)"
    fi
    found=""
    for agent in claude codex agy; do
        command -v "$agent" >/dev/null 2>&1 && found="$found $agent"
    done
    if [ -n "$found" ]; then
        ok "agents on this server:$found"
    else
        warn "no agents found (claude, codex, agy): install them on the server and sign in to them here"
    fi

    say ""
    say "Next:"
    say "  styr setup     # Claude plugin, shell alias, a check of everything"
    say "  styr pair      # shows a QR code: scan it with the Styrman app"
}

# Everything runs from here, on the last line: piped into sh, a download cut short
# runs nothing rather than half the script.
main "$@"
