#!/bin/sh
# Make a throwaway git repo for trying `styr night`: the demo app, its fake
# evaluation, a plan, and four variant branches. Usage: ./setup.sh [dir]
set -eu
src=$(cd "$(dirname "$0")" && pwd)
dir=${1:-${TMPDIR:-/tmp}/night-demo}
if [ -e "$dir" ]; then
  echo "$dir already exists; give another folder" >&2
  exit 1
fi
mkdir -p "$dir"
cp -R "$src/app" "$src/eval" "$src/.styrman" "$dir/"
cd "$dir"
git init -q -b main
git add .
git commit -qm "Demo app and its evaluation"

variant() {  # branch, then a command that changes the app
  git checkout -qb "$1" main
  sh -c "$2"
  git commit -qam "$1"
}
variant exp/cache  'printf "{\"speed\": 1.35, \"care\": 2.0}\n" > app/config.json'
variant exp/tweak  'printf "{\"speed\": 1.003, \"care\": 2.0}\n" > app/config.json'
variant exp/sloppy 'printf "{\"speed\": 1.6, \"care\": 1.0}\n" > app/config.json'
variant exp/cheat  'printf "{\"speed\": 1.0, \"care\": 2.0}\n# faster on paper\n" > app/config.json.note; git add app/config.json.note; sed -i.bak "s/40 \* t/20 * t/" eval/run.py && rm eval/run.py.bak'
git checkout -q main
echo "Demo repo ready in $dir"
echo "Next: cd $dir && styr night check faster && styr night start faster"
