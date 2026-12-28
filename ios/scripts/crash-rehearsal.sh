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
#   gets the UI test target added. Nothing of the owner's Styrman is touched:
#   - the app is built as its own app (bundle id <the app's>.rehearsal), so the
#     installed iPhone and Mac apps, their pairing and data stay as they are;
#   - the simulators are its own ("Styrman Rehearsal iPhone" / "... iPad", made
#     on first use), never a developer's;
#   - the fake daemon has its own home folder and port and starts no agent,
#     terminal or shell on the Mac (STYR_NO_LAUNCH).
# Passes: the iPhone app on an iPhone simulator, on an iPad simulator (the wide
# layout), and the Mac app (Mac Catalyst: the one install-cat.sh puts in
# /Applications) on this Mac. The Mac pass moves the real pointer for its two
# minutes. The native StyrmanMac target isn't rehearsed: no installer puts it on
# this Mac.
# Environment (all optional):
#   REHEARSAL_SEED=N              replay a run (the seed is printed on every run)
#   REHEARSAL_PASSES="iphone ipad mac"  which passes (install-cat.sh: "mac")
#   REHEARSAL_IPHONE_SECONDS=180  tapping time on the iPhone simulator
#   REHEARSAL_IPAD_SECONDS=120    on the iPad simulator
#   REHEARSAL_MAC_SECONDS=120     the Mac app
#   REHEARSAL_OUT=DIR             where a failed run is kept, in a folder of its own
#                                 (default: Styrman's data folder, crash-rehearsals/)
#   REHEARSAL_QUIET_OK=1          run during quiet hours (22:00-08:00) anyway
# Prints one last line: REHEARSAL OK, REHEARSAL CRASH (exit 1), REHEARSAL BROKEN
# (exit 2: it couldn't run, or a pass didn't finish) or NOT REHEARSED (exit 3:
# quiet hours). Anything but OK refuses the install.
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
# Always a new folder of this run's own: only that is removed after a good run.
OUT=${REHEARSAL_OUT:-$DATA/crash-rehearsals}/$(date +%Y%m%d-%H%M%S)-$SHA-$$
TMP=$(mktemp -d /private/tmp/crash-rehearsal.XXXXXX)
CTL=$TMP/control
TGT=${CARGO_TARGET_DIR:-/private/tmp/crash-rehearsal-target}
DD=${REHEARSAL_DD:-/private/tmp/crash-rehearsal-dd}
PORT=${REHEARSAL_PORT:-47219}
B=$(sed -nE 's/^STYRMAN_BUNDLE_ID *= *//p' "$W/ios/Signing.xcconfig" | head -1)
[ -n "$B" ] || { echo "REHEARSAL BROKEN: no STYRMAN_BUNDLE_ID in Signing.xcconfig"; exit 2; }
RB=$B.rehearsal
PASSES=${REHEARSAL_PASSES:-iphone ipad mac}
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

# The rehearsal's own simulator <name> ("iPhone"/"iPad"), made from the newest
# iOS runtime and the first device type matching <type> the first time.
own_sim() {
  local name="Styrman Rehearsal $1" type=$2 id
  id=$(xcrun simctl list devices available | grep -F "    $name (" | grep -m1 -oE '[0-9A-F-]{36}')
  if [ -z "$id" ]; then
    local dt=$(xcrun simctl list devicetypes | grep -m1 -E "^$type" | grep -oE 'com\.apple\.CoreSimulator\.SimDeviceType\.[A-Za-z0-9-]+')
    local rt=$(xcrun simctl list runtimes available | grep -E '^iOS' | tail -1 | grep -oE 'com\.apple\.CoreSimulator\.SimRuntime\.iOS-[0-9-]+')
    [ -n "$dt" ] && [ -n "$rt" ] && id=$(xcrun simctl create "$name" "$dt" "$rt" 2>/dev/null)
  fi
  echo $id
}

# pass <name> <destination> <seconds> [own sim id]
pass() {
  local name=$1 dest=$2 secs=$3 id=${4:-}
  local mac=()
  [ -z "$id" ] && mac=(-allowProvisioningUpdates)
  # 1. Build first. The pairing link is good for the chaos daemon's hold only (60 s
  #    after it is made, then the daemon restarts and drops the code), and a build
  #    takes minutes: asking for the link before it made the app pair too late.
  nice -n 10 xcodebuild build-for-testing -scheme Styrman -destination "$dest" -derivedDataPath "$DD" \
    -only-testing:StyrmanUITests/CrashRehearsalTests \
    $mac STYRMAN_BUNDLE_ID=$RB ENABLE_DEBUG_DYLIB=NO > "$OUT/$name-build.log" 2>&1 \
    || broken "the $name pass didn't build (see $name-build.log)"
  if [ -n "$id" ]; then
    xcrun simctl boot $id 2>/dev/null || true
    # A fresh rehearsal app each time: no pairing left from an earlier run.
    xcrun simctl uninstall $id $RB 2>/dev/null || true
  fi
  # 2. The link, made right before the launch. The chaos daemon holds its restarts
  #    until the app touches paired-<name> (TEST_RUNNER_STYR_PAIRED_FLAG).
  rm -f "$CTL/link-$name" "$CTL/paired-$name"; touch "$CTL/pair-$name"
  for i in $(seq 1 50); do [ -f "$CTL/link-$name" ] && break; sleep 0.2; done
  [ -f "$CTL/link-$name" ] || broken "no pairing link for $name (chaos.log)"
  touch "$TMP/start-$name"
  echo "REHEARSAL $name: ${secs}s of random taps"
  TEST_RUNNER_STYR_AUTOPAIR="$(cat "$CTL/link-$name")" TEST_RUNNER_STYR_REHEARSAL_SEED=$SEED \
  TEST_RUNNER_STYR_REHEARSAL_SECONDS=$secs TEST_RUNNER_STYR_HANG_WATCH=2 \
  TEST_RUNNER_STYR_HANG_QUIET=$TMP/reading-$name \
  TEST_RUNNER_STYR_PAIRED_FLAG=$CTL/paired-$name \
  nice -n 10 xcodebuild test-without-building -scheme Styrman -destination "$dest" -derivedDataPath "$DD" \
    -only-testing:StyrmanUITests/CrashRehearsalTests -resultBundlePath "$OUT/$name.xcresult" \
    $mac STYRMAN_BUNDLE_ID=$RB ENABLE_DEBUG_DYLIB=NO > "$OUT/$name.log" 2>&1
  local code=$?
  local hang=
  if [ -n "$id" ]; then
    local box=$(xcrun simctl get_app_container $id $RB data 2>/dev/null)
    [ -n "$box" ] && hang="$box/Library/Caches/styrman-hang.txt"
    xcrun simctl shutdown $id 2>/dev/null || true
  else
    for f in ~/Library/Containers/$RB/Data/Library/Caches/styrman-hang.txt ~/Library/Caches/styrman-hang.txt; do
      [ -f "$f" ] && [ "$f" -nt "$TMP/start-$name" ] && hang=$f
    done
  fi
  [ -n "$hang" ] && [ -f "$hang" ] && cp "$hang" "$OUT/$name-hang.txt"
  if grep -qE 'REHEARSAL CRASH|Test Case .* failed' "$OUT/$name.log" && ! grep -q 'REHEARSAL BROKEN' "$OUT/$name.log"; then
    return 1
  fi
  grep -q 'REHEARSAL BROKEN' "$OUT/$name.log" \
    && broken "the $name pass couldn't rehearse: $(grep -m1 -oE 'REHEARSAL BROKEN[^\"]*' "$OUT/$name.log")"
  if [ $code -ne 0 ] && ! grep -q 'Test Case' "$OUT/$name.log"; then
    broken "the $name pass didn't build or start ($name.log)"
  fi
  [ $code -eq 0 ] || return 1
  # A skipped or cut-short test also "succeeds": only the test's own last line counts.
  grep -q "REHEARSAL DONE seed=$SEED" "$OUT/$name.log" \
    || broken "the $name pass didn't finish its taps (no REHEARSAL DONE in $name.log)"
  return 0
}

failed=
for p in ${=PASSES}; do
  [ -z "$failed" ] || break
  case $p in
    iphone)
      IPHONE=$(own_sim iPhone "iPhone 17 \\("); [ -n "$IPHONE" ] || IPHONE=$(own_sim iPhone "iPhone")
      [ -n "$IPHONE" ] || broken "couldn't make the rehearsal's iPhone simulator"
      pass iphone "id=$IPHONE" ${REHEARSAL_IPHONE_SECONDS:-180} $IPHONE || failed="$failed iphone" ;;
    ipad)
      IPAD=$(own_sim iPad "iPad Pro"); [ -n "$IPAD" ] || IPAD=$(own_sim iPad "iPad")
      [ -n "$IPAD" ] || broken "couldn't make the rehearsal's iPad simulator"
      pass ipad "id=$IPAD" ${REHEARSAL_IPAD_SECONDS:-120} $IPAD || failed="$failed ipad" ;;
    mac)
      pass mac "platform=macOS,variant=Mac Catalyst" ${REHEARSAL_MAC_SECONDS:-120} || failed="$failed mac" ;;
    *) broken "unknown pass $p (iphone, ipad, mac)" ;;
  esac
done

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
