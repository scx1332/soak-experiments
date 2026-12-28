#!/usr/bin/env bash
# Keeps a machine's part of a soak test going when the drive under the database
# drops off the bus: reboots, checks and mounts the drive, continues the test.
# Runs as root from soak-keeper.service; settings in /etc/soak-keeper.conf.
#
# A test that ends while the drive is fine has failed or was stopped by hand:
# it is left alone, also after a reboot, until it is started again
# (`soak-keeper.sh start`).
set -uo pipefail
# TEST RUN_AS DIR BINARY CONFIG DB OUT TOKEN URL DEVICE MOUNT
. /etc/soak-keeper.conf
STATE=/var/lib/soak-keeper; mkdir -p "$STATE"
say() { echo "$(date '+%F %T') $*" | tee -a "$STATE/log"; }

start_test() {
  systemctl reset-failed "$TEST" 2>/dev/null
  systemd-run -p Delegate=cpu -p DelegateSubgroup=control -p KillMode=mixed -p TimeoutStopSec=300 -p Nice=10 \
    --collect --quiet --unit="$TEST" --uid="$RUN_AS" -p StandardOutput=append:"$DIR/run.log" -p StandardError=append:"$DIR/run.log" \
    --setenv=THROTTLE=1 --setenv=DASHBOARD_URL="$URL" --setenv=DASHBOARD_TOKEN_FILE="$TOKEN" \
    "$DIR/run-test.sh" "$TEST" "$BINARY" "$CONFIG" "$DB" "$OUT" --resume && rm -f "$STATE/stopped" && say "test continued"
}

mounted() { findmnt -n "$MOUNT" >/dev/null; }

drive_ok() { # reads the drive itself, past the cache, and looks at the mount
  timeout -k 5 20 dd if="$DEVICE" of=/dev/null bs=4096 count=1 iflag=direct status=none 2>/dev/null || return 1
  ! mounted || findmnt -n -o OPTIONS "$MOUNT" | grep -qE '^rw(,|$)' || return 1
  ! findmnt -n -o OPTIONS "$MOUNT" | grep -qE 'emergency_ro|shutdown'
}

mount_drive() {
  mounted && return 0
  local code=0
  e2fsck -p "$DEVICE" >> "$STATE/log" 2>&1 || code=$?
  if ((code >= 4)); then
    say "the file system needs a check by hand (e2fsck code $code): not mounted"; return 1
  fi
  mount -o rw,noatime "$DEVICE" "$MOUNT" && say "drive checked (code $code) and mounted"
}

restart_machine() { # at most 3 times an hour and 8 times a day
  local now hour day
  now=$(date +%s); touch "$STATE/reboots"
  hour=$(awk -v t=$((now - 3600)) '$1 > t' "$STATE/reboots" | wc -l)
  day=$(awk -v t=$((now - 86400)) '$1 > t' "$STATE/reboots" | wc -l)
  if ((hour >= 3 || day >= 8)); then
    [[ -e $STATE/waiting ]] || say "drive still gone after $hour reboots in an hour, $day in a day: waiting"
    touch "$STATE/waiting"; return
  fi
  echo "$now" >> "$STATE/reboots"; rm -f "$STATE/waiting"
  say "drive lost: rebooting. The kernel's last words about it:"
  journalctl -k --no-pager | grep -E 'nvme nvme|nvme [0-9a-f]+:|pcieport|brcm-pcie' | tail -15 >> "$STATE/log"
  systemctl kill -s KILL "$TEST" 2>/dev/null
  sync -f "$STATE/log"; systemctl reboot; sleep 600; systemctl reboot --force --force
}

keep() {
  local bad=0 idle=0
  for _ in $(seq 30); do [[ -b $DEVICE ]] && break; sleep 2; done
  if drive_ok; then
    mount_drive || exit 0
    if [[ ! -e $STATE/stopped ]] && ! systemctl is-active -q "$TEST"; then start_test; fi
  fi
  while sleep 10; do
    if drive_ok; then
      bad=0
      if systemctl is-active -q "$TEST"; then
        idle=0; rm -f "$STATE/stopped"
      elif ((++idle == 6)) && [[ ! -e $STATE/stopped ]]; then
        touch "$STATE/stopped"; say "the test ended and the drive is fine: left alone"
      fi
    elif ((++bad >= 3)); then
      restart_machine; bad=0
    fi
  done
}

case ${1:-} in
  keep) keep ;;
  start) mount_drive && start_test ;;
  *) echo "usage: soak-keeper.sh keep | start" >&2; exit 1 ;;
esac
