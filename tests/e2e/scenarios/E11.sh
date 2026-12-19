#!/usr/bin/env bash
# E11: metered connections on Linux. Machine M has a system bus and a mock of
# org.freedesktop.NetworkManager (tests/e2e/nm-mock.py) whose Metered property the scenario
# changes. While it says yes (1) or guess yes (3), ubique on M stops answering mDNS subtype
# queries and refuses other machines, and its status says why; when it says no (2) it resumes
# by itself. Node B, on the same docker network, proves each state by trying to find and fetch
# a published item.
SCEN=E11
. "$(dirname "$0")/../lib.sh"

mkimg ubique-e2e-systemd --build-arg UBIQUE_IMAGE="$E2E_IMAGE" -f "$E2E_DIR/Dockerfile.systemd" "$E2E_DIR" || fail "machine image build (see the end of $LOG)"
mkimg ubique-e2e-node --build-arg UBIQUE_IMAGE="$E2E_IMAGE" -f "$E2E_DIR/Dockerfile.node" "$E2E_DIR" || fail "node image build"
NET=$(mknet lan --internal) || fail "network"
M=$P-m; B=$P-b
mkctr $M --network "$NET" ubique-e2e-systemd sleep 3600 || fail "start M"
mkctr $B --network "$NET" ubique-e2e-node || fail "start B"
wait_for 30 "B" ubique_ready $B || fail "B did not start"
setmeter() { docker exec $M sh -c "echo $1 > /run/nm-mock-metered"; ev "mock NetworkManager: Metered = $1"; }
setmeter 2
docker exec $M sh -c 'mkdir -p /run/dbus && rm -f /run/dbus/pid && dbus-daemon --system --fork' || fail "system bus"
docker exec -d $M sh -c 'exec /usr/bin/python3 /usr/local/bin/nm-mock > /tmp/nm-mock.log 2>&1'
nm_up() { docker exec $M busctl --system status org.freedesktop.NetworkManager >/dev/null 2>&1 || docker exec $M python3 -c "
import dbus,sys
b=dbus.SystemBus()
p=dbus.Interface(b.get_object('org.freedesktop.NetworkManager','/org/freedesktop/NetworkManager'),'org.freedesktop.DBus.Properties')
sys.exit(0 if p.Get('org.freedesktop.NetworkManager','Metered')>=0 else 1)"; }
wait_for 30 "the NetworkManager mock" nm_up || { docker exec $M cat /tmp/nm-mock.log | tee -a "$LOG" >&2; fail "mock did not start"; }
ev "the mock owns org.freedesktop.NetworkManager"
docker exec -d $M sh -c 'exec ubique daemon > /tmp/ubique.log 2>&1'
wait_for 30 "ubique on M" ubique_ready $M || { docker exec $M cat /tmp/ubique.log | tee -a "$LOG" >&2; fail "ubique on M did not start"; }
ev "M address: $(docker inspect -f '{{(index .NetworkSettings.Networks "'"$NET"'").IPAddress}}' $M)"
MIP=$(docker inspect -f '{{(index .NetworkSettings.Networks "'"$NET"'").IPAddress}}' $M)

# published item N (one per attempt: the per-client cooldown would refuse a repeat)
publish() { # publish NAME -> hash
  docker exec $M sh -c "head -c 300000 /dev/urandom > /tmp/$1.bin"
  docker exec $M sha256sum /tmp/$1.bin | cut -d' ' -f1
  docker exec $M ubique publish /tmp/$1.bin 3600 0 >/dev/null
}
paused() { docker exec $M ubique status --json 2>/dev/null | grep -q '"paused": *true'; }
notpaused() { docker exec $M ubique status --json 2>/dev/null | grep -q '"paused": *false'; }
b_fetch_ok() { # b_fetch_ok HASH: B finds and fetches it
  ev "B: ubique fetch $1"
  timeout 90 docker exec $B ubique fetch "$1" -o /tmp/got-$1.bin 2>&1 | tee -a "$LOG" >&2
  [ "${PIPESTATUS[0]}" = 0 ] && [ "$(docker exec $B sha256sum /tmp/got-$1.bin | cut -d' ' -f1)" = "$1" ]
}
b_fetch_refused() {
  ev "B: ubique fetch $1 (expected to fail)"
  timeout 90 docker exec $B ubique fetch "$1" -o /tmp/got-$1.bin 2>&1 | tee -a "$LOG" >&2
  [ "${PIPESTATUS[0]}" != 0 ] && ! docker exec $B test -e /tmp/got-$1.bin
}
direct_code() { docker exec $B curl -sk -o /dev/null -w '%{http_code}' "https://$MIP:27500/x?sha256=$1"; }
cooldown() { sleep 3; }

ev "---- 1. Metered = 2 (no): M shares"
H1=$(publish i1)
notpaused || fail "M is paused while the connection is not metered"
docker exec $M ubique status | tee -a "$LOG" >&2
b_fetch_ok "$H1" || fail "B could not fetch while Metered = no"
ev "B fetched $H1 from M (direct HTTPS answer for a second item: $(direct_code "$(publish i1b)"))"

for state in "1 yes" "3 guess-yes"; do
  set -- $state
  ev "---- Metered = $1 ($2): M stops sharing"
  setmeter "$1"
  wait_for 50 "M to pause" paused || { docker exec $M ubique status | tee -a "$LOG" >&2; docker exec $M cat /tmp/ubique.log | tee -a "$LOG" >&2; fail "M did not pause for Metered = $1"; }
  docker exec $M ubique status | tee -a "$LOG" >&2
  docker exec $M ubique status | grep -q -i 'metered' || fail "ubique status does not say that the connection is metered"
  docker exec $M ubique status --json | grep -i 'metered' | tee -a "$LOG" >&2
  Hx=$(publish "m$1")
  CODE=$(direct_code "$Hx")
  ev "B asks M's peer port directly: HTTP $CODE"
  [ "$CODE" = 503 ] || fail "M's peer port answered $CODE instead of 503 while metered"
  b_fetch_refused "$Hx" || fail "B could fetch (or left a file) while M was metered ($1)"
  ev "B could neither find nor fetch $Hx while Metered = $1"
  ev "---- Metered = 2 (no) again: M resumes by itself"
  setmeter 2
  T0=$SECONDS
  wait_for 50 "M to resume" notpaused || fail "M did not resume after Metered = 2"
  ev "M resumed $((SECONDS - T0)) s after the property changed (poll interval 30 s)"
  b_fetch_ok "$Hx" || fail "B could not fetch the item after M resumed"
  ev "B fetched $Hx after the resume"
done
docker exec $M ubique status | tee -a "$LOG" >&2
pass "Metered 1 and 3 paused M (503 for other machines, B's mDNS search found nothing, status says metered); Metered 2 resumed it within 50 s each time; B's finds and fetches matched each state"
