#!/bin/sh
# Install Styrman's daemon on a Linux server or VPS, so your agents keep working
# when the laptop is closed. The phone sees the server as one more machine.
#
#   packaging/install-linux.sh              # build from this checkout (needs Rust)
#   packaging/install-linux.sh --bin DIR    # use styr and styrd already built, in DIR
#
# It installs styr and styrd into ~/.local/bin (or $STYR_PREFIX), runs styrd as a
# systemd user service (`styr service install`), lets it keep running after you log
# out (`loginctl enable-linger`), checks Tailscale, tmux and the agents, and ends
# with the next step: `styr pair`. Run it as the user the agents should run as,
# not root. Safe to run again (to update, too).
set -eu

say() { printf '%s\n' "$*"; }
ok() { printf '  ✓ %s\n' "$*"; }
warn() { printf '  ! %s\n' "$*"; }
fail() { printf 'error: %s\n' "$*" >&2; exit 1; }

bin_dir=""
while [ $# -gt 0 ]; do
    case "$1" in
        --bin) bin_dir="${2:?--bin needs a folder}"; shift 2 ;;
        -h|--help) sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) fail "unknown option $1 (see --help)" ;;
    esac
done

[ "$(uname -s)" = Linux ] || fail "this installer is for Linux; on a Mac use packaging/install-local.sh or Homebrew"
[ "$(id -u)" != 0 ] || fail "run this as your own user, not root (agents run as the user styrd runs as)"

prefix="${STYR_PREFIX:-$HOME/.local/bin}"
mkdir -p "$prefix"

# 1. The binaries.
say "Styrman for $(uname -m) Linux → $prefix"
if [ -n "$bin_dir" ]; then
    for name in styrd styr; do
        [ -x "$bin_dir/$name" ] || fail "$bin_dir/$name not found"
    done
    src="$bin_dir"
else
    command -v cargo >/dev/null 2>&1 ||
        fail "cargo not found: install Rust (https://rustup.rs), or pass --bin with built binaries"
    repo=$(cd "$(dirname "$0")/.." && pwd)
    say "  building (cargo build --release; a few minutes the first time)…"
    (cd "$repo" && cargo build --quiet --release --locked -p styrd -p styr)
    src="${CARGO_TARGET_DIR:-$repo/target}/release"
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

# 2. The service.
if command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
    if "$prefix/styr" service install; then
        ok "styrd runs as a systemd user service (logs: journalctl --user -u styrd)"
    else
        warn "couldn't install the service; run styrd yourself (e.g. in tmux) for now"
    fi
else
    warn "no systemd user session here (container, or logged in with su/sudo?)."
    warn "Log in over ssh as yourself and run this again, or start styrd yourself: nohup $prefix/styrd >~/styrd.log 2>&1 &"
fi

# 3. Keep running after logout, and start at boot.
linger=$(loginctl show-user "$USER" --property=Linger --value 2>/dev/null || true)
if [ "$linger" = yes ]; then
    ok "lingering is on: styrd keeps running when you log out, and starts at boot"
elif [ -n "$linger" ]; then
    # Without lingering, systemd stops your services when your last session ends,
    # which on a server is the moment you close ssh.
    if loginctl enable-linger "$USER" 2>/dev/null; then
        ok "turned on lingering: styrd keeps running when you log out, and starts at boot"
    else
        warn "styrd stops when you log out until lingering is on. Run once:  sudo loginctl enable-linger $USER"
    fi
fi

# 4. How the phone reaches the server.
if command -v tailscale >/dev/null 2>&1; then
    ts_ip=$(tailscale ip -4 2>/dev/null | head -n 1 || true)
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
