#!/usr/bin/env bash
# E9: service installation for real on Linux. A privileged container boots systemd as PID 1.
# `ubique service install` as root must leave an enabled, active unit whose daemon answers,
# which comes back after `systemctl restart` and after being killed (Restart=on-failure);
# `ubique service status` reports it and `ubique service uninstall` stops it and removes the
# unit file. The per-user variant runs in a user systemd instance of the same container.
SCEN=E9
. "$(dirname "$0")/../lib.sh"

IMG=ubique-e2e-systemd
mkimg $IMG --build-arg UBIQUE_IMAGE="$E2E_IMAGE" -f "$E2E_DIR/Dockerfile.systemd" "$E2E_DIR" || fail "systemd image build (see the end of $LOG)"
NET=$(mknet lan) || fail "network"
M=$P-machine
mkctr $M --network "$NET" --privileged $IMG || fail "start the systemd container"
sx() { docker exec "$M" "$@"; }
wait_for 90 "systemd to finish booting" sx sh -c 'systemctl is-system-running --wait 2>/dev/null | grep -E "running|degraded" >/dev/null' || { evrun docker logs --tail 30 $M; fail "systemd did not boot in the container"; }
ev "PID 1: $(sx cat /proc/1/comm), systemd state: $(sx systemctl is-system-running)"
sx systemctl is-active dbus.service >/dev/null 2>&1 || sx systemctl start dbus.service 2>/dev/null || sx systemctl start dbus-broker.service 2>/dev/null || ev "no system bus service started (ubique runs without the D-Bus service)"

unit_active() { [ "$(sx systemctl is-active ubique.service)" = active ]; }
main_pid() { sx systemctl show -p MainPID --value ubique.service; }
ready() { sx ubique status >/dev/null 2>&1; }

ev "---- 1. install as root"
sx test ! -e /etc/systemd/system/ubique.service || fail "unit file exists before install"
evrun docker exec $M ubique service install --dry-run
evrun docker exec $M ubique service install || fail "service install failed"
sx cat /etc/systemd/system/ubique.service | tee -a "$LOG" >&2
[ "$(sx systemctl is-enabled ubique.service)" = enabled ] || fail "unit is not enabled"
ev "systemctl is-enabled: enabled"
wait_for 30 "the unit to be active" unit_active || { evrun docker exec $M systemctl status ubique.service --no-pager; evrun docker exec $M journalctl -u ubique --no-pager -n 30; fail "unit is not active"; }
ev "systemctl is-active: active, MainPID $(main_pid)"
wait_for 30 "ubique status" ready || fail "ubique status does not answer"
evrun docker exec $M ubique status || fail "ubique status"
evrun docker exec $M ubique service status || fail "ubique service status failed while the service runs"

ev "---- 2. restart keeps state and brings the daemon back"
sx sh -c 'head -c 100000 /dev/urandom > /tmp/svc.bin'
H=$(sx sha256sum /tmp/svc.bin | cut -d' ' -f1)
evrun docker exec $M ubique publish /tmp/svc.bin 3600 0 || fail "publish through the service"
PID1=$(main_pid)
evrun docker exec $M systemctl restart ubique.service || fail "systemctl restart"
wait_for 30 "the unit to be active again" unit_active || fail "not active after restart"
wait_for 30 "ubique status after restart" ready || fail "daemon does not answer after restart"
PID2=$(main_pid)
[ "$PID1" != "$PID2" ] && [ -n "$PID2" ] && [ "$PID2" != 0 ] || fail "MainPID did not change on restart ($PID1 -> $PID2)"
ev "MainPID $PID1 -> $PID2"
sx ubique dump | grepq "$H" || fail "the published item is gone after restart"
ev "the published item survived the restart"

ev "---- 3. killed with SIGKILL: Restart=on-failure brings it back"
evrun docker exec $M ps -o pid,cmd -p "$PID2"
sx kill -KILL "$PID2" || fail "kill"
sleep 1
ev "right after the kill: is-active=$(sx systemctl is-active ubique.service)"
wait_for 40 "the unit to restart after the kill" unit_active || fail "the unit did not come back after SIGKILL"
wait_for 30 "ubique status after the kill" ready || fail "daemon does not answer after the kill"
PID3=$(main_pid)
[ "$PID3" != "$PID2" ] && [ "$PID3" != 0 ] || fail "MainPID did not change after the kill ($PID2 -> $PID3)"
ev "MainPID $PID2 -> $PID3; NRestarts=$(sx systemctl show -p NRestarts --value ubique.service)"
sx ubique dump | grepq "$H" || fail "the published item is gone after the kill"
evrun docker exec $M ubique service status || fail "ubique service status after the kill"

ev "---- 4. uninstall"
evrun docker exec $M ubique service uninstall || fail "service uninstall failed"
sx test ! -e /etc/systemd/system/ubique.service || fail "the unit file is still there"
ev "unit file removed"
[ "$(sx systemctl is-active ubique.service)" != active ] || fail "unit still active"
ev "systemctl is-active: $(sx systemctl is-active ubique.service)"
ev "systemctl is-enabled: $(sx systemctl is-enabled ubique.service 2>&1)"
sx sh -c 'systemctl list-unit-files ubique.service --no-legend | grep ubique >/dev/null' && fail "systemd still lists the unit file"
sx sh -c 'ls /etc/systemd/system/multi-user.target.wants/ | grep ubique >/dev/null' && fail "an enablement symlink is left behind"
ev "systemd lists no ubique unit and no enablement symlink is left"
sleep 2
sx ubique status >/dev/null 2>&1 && fail "a daemon still answers after uninstall"
ev "no daemon answers any more"
if evrun docker exec $M ubique service status; then ev "note: service status exited 0 after uninstall"; else ev "ubique service status exits non-zero after uninstall"; fi

ev "---- 5. per-user variant (a user systemd instance)"
USERPART=ok
sx useradd -m tester || USERPART=no
sx loginctl enable-linger tester 2>&1 | tee -a "$LOG" >&2
UID_T=$(sx id -u tester)
user_manager() { sx systemctl is-active user@"$UID_T".service 2>/dev/null | grepq active && sx test -S /run/user/"$UID_T"/bus; }
wait_for 40 "the user systemd instance" user_manager || { USERPART=no; evrun docker exec $M systemctl status user@"$UID_T".service --no-pager; }
if [ "$USERPART" = ok ]; then
  ux() { docker exec -u tester -e XDG_RUNTIME_DIR=/run/user/$UID_T -e DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$UID_T/bus -e HOME=/home/tester -e UBIQUE_MODE=user "$M" "$@"; }
  uactive() { [ "$(ux systemctl --user is-active ubique.service)" = active ]; }
  uready() { ux ubique status >/dev/null 2>&1; }
  evrun docker exec -u tester -e XDG_RUNTIME_DIR=/run/user/$UID_T -e DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$UID_T/bus -e HOME=/home/tester "$M" ubique service install --user || USERPART="install failed"
fi
if [ "$USERPART" = ok ]; then
  wait_for 30 "the user unit to be active" uactive || USERPART="user unit not active"
fi
if [ "$USERPART" = ok ]; then
  wait_for 30 "ubique status as the user" uready || USERPART="user daemon does not answer"
fi
if [ "$USERPART" = ok ]; then
  ev "user unit active; MainPID $(ux systemctl --user show -p MainPID --value ubique.service)"
  evrun docker exec -u tester -e XDG_RUNTIME_DIR=/run/user/$UID_T -e DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$UID_T/bus -e HOME=/home/tester "$M" ubique service status --user || USERPART="user service status failed"
  UP1=$(ux systemctl --user show -p MainPID --value ubique.service)
  ux systemctl --user restart ubique.service
  wait_for 30 "user unit after restart" uactive && wait_for 30 "user daemon after restart" uready || USERPART="user daemon not back after restart"
  UP2=$(ux systemctl --user show -p MainPID --value ubique.service)
  [ "$UP1" != "$UP2" ] || USERPART="user MainPID did not change on restart"
  ux kill -KILL "$UP2"; sleep 1
  wait_for 40 "user unit after kill" uactive && wait_for 30 "user daemon after kill" uready || USERPART="user daemon not back after kill"
fi
if [ "$USERPART" = ok ]; then
  evrun docker exec -u tester -e XDG_RUNTIME_DIR=/run/user/$UID_T -e DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$UID_T/bus -e HOME=/home/tester "$M" ubique service uninstall --user
  sx test ! -e /home/tester/.config/systemd/user/ubique.service || USERPART="user unit file left behind"
  sleep 2
  uready && USERPART="user daemon still answers after uninstall"
fi
if [ "$USERPART" = ok ]; then
  ev "per-user variant: install, active, status, restart, kill and restart, uninstall all worked"
else
  ev "per-user variant NOT VERIFIED or failed: $USERPART"
  evrun docker exec $M sh -c "journalctl -u user@$UID_T --no-pager -n 20 2>&1 | tail -20"
  echo "$USERPART" > "$E2E_OUT/.E9.userpart"
  fail "per-user variant: $USERPART"
fi
pass "system service: install, enabled and active, status, restart, SIGKILL recovery, uninstall; per-user service the same"
