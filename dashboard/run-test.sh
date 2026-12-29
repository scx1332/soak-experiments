#!/usr/bin/env bash
# Runs the loader and reports it to the dashboard until both are done.
#   run-test.sh <test name> <golemdb-soak binary> <config.toml> <db dir> <out dir> [loader flags]
# Needs DASHBOARD_URL and DASHBOARD_TOKEN_FILE. Exits with the loader's code.
#
# THROTTLE=1 keeps this machine at the pace of the slowest one by limiting the
# loader's CPU time. That needs a cgroup of its own, from systemd:
#   systemd-run -p Delegate=cpu -p DelegateSubgroup=control ...
set -uo pipefail
test=$1 binary=$2 config=$3 db=$4 out=$5; shift 5
mkdir -p "$out"
[[ " $* " == *" --resume "* ]] || rm -f "$out/summary.json" "$out/started" # an older run's
group="" options=()
if [[ ${THROTTLE:-} == 1 ]]; then
  top=$(dirname "/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)")
  group=$top/loader
  { echo +cpu > "$top/cgroup.subtree_control" && mkdir -p "$group"; } || exit 1
  options=(--cgroup "$group" --every 1)
fi
(
  if [[ -n $group ]]; then echo $BASHPID > "$group/cgroup.procs" || exit 1; fi
  exec "$binary" "$config" --db-dir "$db" --out "$out" "$@"
) & loader=$!
patience=600
stop() { # at a low limit it would take minutes to stop
  patience=20 # in a shutdown the network may be gone; a resume sends the rest
  kill $push 2>/dev/null; [[ -z $group ]] || { sleep 0.2; echo max > "$group/cpu.max"; echo 0 > "$group/cgroup.freeze"; }; kill -TERM $loader 2>/dev/null
}
python3 "$(dirname "$0")/push.py" --url "$DASHBOARD_URL" --token-file "$DASHBOARD_TOKEN_FILE" \
  --test "$test" --out "$out" --pid $loader --db "$db" "${options[@]}" & push=$!
trap stop TERM INT
wait $loader; code=$?
while kill -0 $loader 2>/dev/null; do wait $loader; code=$?; done
if ! kill -0 $push 2>/dev/null; then # stopped above, before the end was sent
  python3 "$(dirname "$0")/push.py" --url "$DASHBOARD_URL" --token-file "$DASHBOARD_TOKEN_FILE" \
    --test "$test" --out "$out" & push=$!
fi
if [[ -e $out/summary.json ]]; then timeout $patience tail --pid=$push -f /dev/null || kill $push; else kill $push; fi
exit $code
