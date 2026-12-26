#!/bin/zsh
# Crash rehearsal: run before any install of the app (install-ios.sh calls it, so
# Ship it does too). The app, built from <checkout>, pairs in the simulator with the
# fake daemon in chaos mode (styr-chaos-daemon: a recorded big session streaming
# fast, dropped connections and catch-up, sessions deleted mid-stream) while
# CrashRehearsalTests taps at random from every root for a few minutes. Any crash,
# or a main thread stuck over 2 s (the app's hang watch makes that a crash), refuses
# the install and keeps the crash.
#
# Usage: crash-rehearsal.sh <checkout>
#   <checkout> is a throwaway checkout of the commit to install: its ios/project.yml
#   gets the UI test target added. Nothing of the owner's Styrman is touched; the
#   fake daemon has its own home folder and port.
# Environment (all optional):
#   REHEARSAL_SEED=N              replay a run (the seed is printed on every run)
#   REHEARSAL_IPHONE_SECONDS=180  tapping time on an iPhone simulator
#   REHEARSAL_IPAD_SECONDS=120    on an iPad simulator (the Mac's wide layout); 0 skips
#   REHEARSAL_MAC=1               also the Mac (Catalyst) app on this Mac; off by
#                                 default: it moves the real pointer and replaces the
#                                 running Mac app while it runs
#   REHEARSAL_OUT=DIR             where a failed run is kept (default: Styrman's data
#                                 folder, crash-rehearsals/)
#   REHEARSAL_QUIET_OK=1          run during quiet hours (22:00-08:00) anyway
# Prints one last line: REHEARSAL OK, REHEARSAL CRASH (exit 1), REHEARSAL BROKEN
# (exit 2: it couldn't run) or NOT REHEARSED (exit 3: quiet hours).
set -u
W=${1:?usage: crash-rehearsal.sh <checkout>}
W=${W:A}
[ -f "$W/ios/project.yml" ] && [ -f "$W/crates/styr-testkit/Cargo.toml" ] || {
  echo "REHEARSAL BROKEN: $W is not a Styrman checkout"; exit 2; }

hour=$(date +%H)
if (( 10#$hour >= 22 || 10#$hour < 8 )) && [ "${REHEARSAL_QUIET_OK:-}" != 1 ]; then
  echo "NOT REHEARSED: quiet hours (22:00-08:00), no heavy builds now. REHEARSAL_QUIET_OK=1 runs it anyway."
  exit 3
fi
# One heavy build at a time: wait for a place in the Mac's workload queue.
if [ -z "${STYR_TURN_SLOT:-}" ] && command -v styr >/dev/null 2>&1; then
  exec styr turn --label "crash rehearsal" -- zsh "${0:A}" "$@"
fi

SEED=${REHEARSAL_SEED:-$(( (RANDOM << 15 | RANDOM) % 999999999 + 1 ))}
SHA=$(git -C "$W" rev-parse --short HEAD 2>/dev/null || echo unknown)
DATA=${STYR_HOME:-$HOME/Library/Application Support/Styrman}
OUT=${REHEARSAL_OUT:-$DATA/crash-rehearsals/$(date +%Y%m%d-%H%M%S)-$SHA}
TMP=$(mktemp -d /private/tmp/crash-rehearsal.XXXXXX)
CTL=$TMP/control
TGT=${CARGO_TARGET_DIR:-/private/tmp/crash-rehearsal-target}
DD=${REHEARSAL_DD:-/private/tmp/crash-rehearsal-dd}
PORT=${REHEARSAL_PORT:-47219}
B=$(sed -nE 's/^STYRMAN_BUNDLE_ID *= *//p' "$W/ios/Signing.xcconfig" | head -1)
mkdir -p "$OUT" "$CTL"
echo "REHEARSAL seed=$SEED commit=$SHA (replay with REHEARSAL_SEED=$SEED)"

CHAOS_PID=
finish() {
  [ -n "$CHAOS_PID" ] && { touch "$CTL/stop"; sleep 1; kill $CHAOS_PID 2>/dev/null; }
  rm -rf "$TMP"
}
trap finish EXIT
broken() { echo "REHEARSAL BROKEN ($SHA, seed $SEED): $1. Logs: $OUT"; exit 2; }

# 1. The fake daemon.
(cd "$W" && CARGO_TARGET_DIR=$TGT CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4} nice -n 10 \
  cargo build -q --locked -p styr-testkit --bin styr-chaos-daemon) > "$OUT/build-chaos.log" 2>&1 \
  || broken "the chaos daemon didn't build (build-chaos.log)"

# 2. The app with the UI test target (the same one the lead's uitest harness adds).
cd "$W/ios"
grep -q '^  StyrmanUITests:' project.yml || python3 -I - <<'PY' || broken "couldn't add the UI test target"
p = 'project.yml'
s = open(p).read()
target = """  StyrmanUITests:
    type: bundle.ui-testing
    platform: iOS
    supportedDestinations: [iOS, macCatalyst]
    sources:
      - path: StyrmanUITests
    dependencies:
      - target: Styrman
    settings:
      base:
        GENERATE_INFOPLIST_FILE: YES
        PRODUCT_BUNDLE_IDENTIFIER: $(STYRMAN_BUNDLE_ID).uitests
        TEST_TARGET_NAME: Styrman
"""
assert s.count("\nschemes:\n") == 1, "no schemes"
s = s.replace("\nschemes:\n", "\n" + target + "schemes:\n", 1)
a = "      targets: [StyrmanTests]\n  StyrmanMac:"
assert s.count(a) == 1, "Styrman scheme not found"
s = s.replace(a, "      targets: [StyrmanTests, StyrmanUITests]\n  StyrmanMac:", 1)
open(p, 'w').write(s)
PY
xcodegen -q > "$OUT/xcodegen.log" 2>&1 || broken "xcodegen failed (xcodegen.log)"

# 3. Chaos on, then each pass pairs with its own link.
"$TGT/debug/styr-chaos-daemon" --control "$CTL" --seed $SEED --port $PORT --seconds 3600 \
  > "$OUT/chaos.log" 2>&1 &
CHAOS_PID=$!
for i in $(seq 1 100); do [ -f "$CTL/ready" ] && break; sleep 0.3; done
[ -f "$CTL/ready" ] || broken "the chaos daemon didn't start (chaos.log)"

reports() { ls ~/Library/Logs/DiagnosticReports 2>/dev/null | grep -i '^Styrman' | sort; }
reports > "$TMP/before"

sim() { xcrun simctl list devices available | grep -m1 -E "^ +$1" | grep -oE '[0-9A-F-]{36}'; }

# pass <name> <destination> <seconds> [sim id]
pass() {
  local name=$1 dest=$2 secs=$3 id=${4:-}
  rm -f "$CTL/link-$name"; touch "$CTL/pair-$name"
  for i in $(seq 1 50); do [ -f "$CTL/link-$name" ] && break; sleep 0.2; done
  [ -f "$CTL/link-$name" ] || broken "no pairing link for $name (chaos.log)"
  if [ -n "$id" ]; then
    xcrun simctl boot $id 2>/dev/null || true
    # A fresh app each time: no pairing left from an earlier run.
    [ -n "$B" ] && xcrun simctl uninstall $id $B 2>/dev/null || true
  fi
  echo "REHEARSAL $name: ${secs}s of random taps"
  TEST_RUNNER_STYR_AUTOPAIR="$(cat "$CTL/link-$name")" TEST_RUNNER_STYR_REHEARSAL_SEED=$SEED \
  TEST_RUNNER_STYR_REHEARSAL_SECONDS=$secs TEST_RUNNER_STYR_HANG_WATCH=2 \
  nice -n 10 xcodebuild test -scheme Styrman -destination "$dest" -derivedDataPath "$DD" \
    -only-testing:StyrmanUITests/CrashRehearsalTests -resultBundlePath "$OUT/$name.xcresult" \
    ENABLE_DEBUG_DYLIB=NO > "$OUT/$name.log" 2>&1
  local code=$?
  if [ -n "$id" ] && [ -n "$B" ]; then
    local box=$(xcrun simctl get_app_container $id $B data 2>/dev/null)
    [ -n "$box" ] && [ -f "$box/Library/Caches/styrman-hang.txt" ] && cp "$box/Library/Caches/styrman-hang.txt" "$OUT/$name-hang.txt"
    xcrun simctl shutdown $id 2>/dev/null || true
  fi
  if grep -qE 'REHEARSAL CRASH|Test Case .* failed' "$OUT/$name.log"; then return 1; fi
  if [ $code -ne 0 ]; then
    grep -qE 'error:|Testing failed' "$OUT/$name.log" && ! grep -q 'Test Case' "$OUT/$name.log" \
      && broken "the $name pass didn't build or start ($name.log)"
    return 1
  fi
  return 0
}

failed=
IPHONE=$(sim "iPhone 17 \\(" ); [ -n "$IPHONE" ] || IPHONE=$(sim "iPhone")
[ -n "$IPHONE" ] || broken "no iPhone simulator"
pass iphone "id=$IPHONE" ${REHEARSAL_IPHONE_SECONDS:-180} $IPHONE || failed="$failed iphone"
if [ -z "$failed" ] && [ "${REHEARSAL_IPAD_SECONDS:-120}" -gt 0 ]; then
  IPAD=$(sim "iPad")
  if [ -n "$IPAD" ]; then pass ipad "id=$IPAD" ${REHEARSAL_IPAD_SECONDS:-120} $IPAD || failed="$failed ipad"
  else echo "(no iPad simulator: iPad pass skipped)"; fi
fi
if [ -z "$failed" ] && [ "${REHEARSAL_MAC:-}" = 1 ]; then
  pass mac "platform=macOS,variant=Mac Catalyst" ${REHEARSAL_MAC_SECONDS:-120} || failed="$failed mac"
fi

# 4. Any new crash report counts, even one the test didn't see.
reports > "$TMP/after"
new=$(comm -13 "$TMP/before" "$TMP/after")
for f in ${(f)new}; do cp ~/Library/Logs/DiagnosticReports/$f "$OUT/" 2>/dev/null; done
if [ -n "$failed" ] || [ -n "$new" ]; then
  where=$(ls "$OUT"/*-hang.txt 2>/dev/null | head -1)
  why=${where:+hang over 2 s}; why=${why:-crash}
  echo "seed $SEED commit $SHA failed:${failed:- (crash report only)}" > "$OUT/SUMMARY.txt"
  echo "REHEARSAL CRASH ($SHA, seed $SEED): $why in${failed:- the background}; kept in $OUT. Replay: REHEARSAL_SEED=$SEED"
  exit 1
fi
rm -rf "$OUT"
echo "REHEARSAL OK ($SHA, seed $SEED)"
