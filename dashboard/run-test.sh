#!/usr/bin/env bash
# Runs the loader and reports it to the dashboard until both are done.
#   run-test.sh <test name> <golemdb-soak binary> <config.toml> <db dir> <out dir> [loader flags]
# Needs DASHBOARD_URL and DASHBOARD_TOKEN_FILE. Exits with the loader's code.
set -uo pipefail
test=$1 binary=$2 config=$3 db=$4 out=$5; shift 5
mkdir -p "$out"
[[ " $* " == *" --resume "* ]] || rm -f "$out/summary.json" # an older run's
"$binary" "$config" --db-dir "$db" --out "$out" "$@" & loader=$!
trap 'kill -TERM $loader 2>/dev/null' TERM INT
python3 "$(dirname "$0")/push.py" --url "$DASHBOARD_URL" --token-file "$DASHBOARD_TOKEN_FILE" \
  --test "$test" --out "$out" & push=$!
wait $loader; code=$?
while kill -0 $loader 2>/dev/null; do wait $loader; code=$?; done
if [[ -e $out/summary.json ]]; then timeout 600 tail --pid=$push -f /dev/null || kill $push; else kill $push; fi
exit $code
