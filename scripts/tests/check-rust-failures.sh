#!/bin/bash
set -eu
cd "$(dirname "$0")/../.."
for fixture in scripts/tests/fixtures/rust-{terse,uncaptured}.txt; do
    report=$(awk -f scripts/check-rust-failures.awk "$fixture")
    grep -Fxq 'FAIL foo' <<<"$report"
    grep -Fxq 'FAIL bar' <<<"$report"
    grep -Fq 'assertion `left == right` failed' <<<"$report"
    grep -Fq 'oops' <<<"$report"
    grep -Fq 'panicked at' <<<"$report"
    test "$(grep -c '^FAIL ' <<<"$report")" = 2
done
# Rustdoc's test names contain spaces, including the source and line.
report=$(awk -f scripts/check-rust-failures.awk scripts/tests/fixtures/rust-doctest.txt)
grep -Fxq 'FAIL /private/tmp/check-doc-sample.rs - example (line 1)' <<<"$report"
grep -Fq 'assertion `left == right` failed' <<<"$report"
# A terse progress line and the final list are usable even without a panic header.
report=$(awk -f scripts/check-rust-failures.awk <<'LOG'
running 5 tests
...one --- FAILED
two --- FAILED
failures:
    one
    two
test result: FAILED. 3 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out
LOG
)
grep -Fxq 'FAIL one' <<<"$report"
grep -Fxq 'FAIL two' <<<"$report"
echo 'check parser fixtures passed'

# Exercise the entry point, too: a fake cargo replays two recorded failing
# binaries, including one whose panics did not have stdout headers.
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cat >"$tmp/cargo" <<'CARGO'
#!/bin/bash
cat scripts/tests/fixtures/rust-terse.txt
cat scripts/tests/fixtures/rust-uncaptured.txt
exit 101
CARGO
chmod +x "$tmp/cargo"
if report=$(PATH="$tmp:$PATH" scripts/check); then
    echo 'check incorrectly succeeded' >&2
    exit 1
fi
grep -Fq '[workspace] FAILED: 0 passed, 4 failed' <<<"$report"
grep -Fq '[styr] FAILED: 0 passed, 4 failed' <<<"$report"
test "$(grep -c '^FAIL foo$' <<<"$report")" = 4
test "$(grep -c '^FAIL bar$' <<<"$report")" = 4
test "$(grep -c 'panicked at' <<<"$report")" = 8
echo 'check entry point fixtures passed'
