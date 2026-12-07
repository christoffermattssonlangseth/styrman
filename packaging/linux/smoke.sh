#!/bin/sh
# Smoke test of a real styrd on Linux, in a throwaway home: start it, check it
# answers (`styr ping`, `styr status`), open a card deck on a sample folder if this
# build has `styr deck`, and look at `styr service status`. Never touches ~/.styrman.
set -eu

root=$(mktemp -d)
export STYR_HOME="$root/home"
export STYR_SOCKET="$root/styrd.sock"
# Phone API on a random loopback port only: no Tailscale, no LAN.
export STYR_PORT=0 STYR_TAILSCALE=0 STYR_LAN=0

say() { printf '\n== %s\n' "$*"; }

say "styrd $(styrd --version | cut -d' ' -f2) on $(uname -sm)"
styrd >"$root/styrd.log" 2>&1 &
pid=$!
trap 'kill $pid 2>/dev/null || true' EXIT

i=0
until styr ping >/dev/null 2>&1; do
  i=$((i + 1))
  if [ $i -gt 100 ]; then
    echo "styrd did not answer; its log:"; cat "$root/styrd.log"; exit 1
  fi
  sleep 0.1
done

say "styr ping";            styr ping
say "styr status";          styr status
say "styr status --json";   styr status --json
say "styr service status";  styr service status || true

if styr deck --help >/dev/null 2>&1; then
  say "styr deck"
  deck="$root/sample"
  mkdir -p "$deck"
  # Three 1×1 PNGs.
  png=iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==
  for n in 1 2 3; do echo "$png" | base64 -d >"$deck/cell-$n.png"; done
  echo '{"title": "Smoke test"}' >"$deck/deck.json"
  out=$(styr deck "$deck" --labels right=real,left=false --json)
  echo "$out"
  id=$(echo "$out" | sed -n 's/.*"id": *"\([^"]*\)".*/\1/p')
  [ -n "$id" ] || { echo "no deck id"; exit 1; }
  styr deck status "$id"
  styr deck list
else
  say "styr deck: skipped (this build has no styr deck)"
fi

say "styrd log"
cat "$root/styrd.log"

kill $pid
wait $pid 2>/dev/null || true
trap - EXIT
say "smoke test passed"
