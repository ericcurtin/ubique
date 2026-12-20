#!/usr/bin/env bash
# E10: coexistence refusal. A machine where the packaged upstream passim daemon runs and owns
# org.freedesktop.Passim and TCP 27500. Starting ubique there as a system daemon must end with
# a clear message and a non-zero exit status, must leave passim undisturbed, and `ubique doctor`
# must name the conflict. A per-user daemon, which does not use D-Bus, must refuse to start
# because the peer port is taken.
SCEN=E10
. "$(dirname "$0")/../lib.sh"

mkimg ubique-e2e-passim --build-arg UBIQUE_IMAGE="$E2E_IMAGE" -f "$E2E_DIR/Dockerfile.passim" "$E2E_DIR" || notverified "could not build the passim image (distribution package unavailable?)"
NET=$(mknet lan) || fail "network"
M=$P-machine
mkctr $M --network "$NET" ubique-e2e-passim sleep 3600 || fail "start the container"
evrun docker exec $M passim-up || fail "the upstream daemon did not start"
evrun docker exec $M sh -c 'rpm -q passim; passim --version'

ev "---- the upstream daemon before ubique is started"
docker exec $M sh -c 'echo "coexistence probe" > /tmp/probe.txt'
H=$(docker exec $M sha256sum /tmp/probe.txt | cut -d' ' -f1)
evrun docker exec $M passim publish /tmp/probe.txt 86400 1000 || fail "passim publish"
evrun docker exec $M passim status
# the Age line moves with the clock; everything else must stay as it is
dump() { docker exec $M passim dump 2>&1 | grep -v 'Age:'; }
dump > "$E2E_OUT/.E10.dump.before"
cat "$E2E_OUT/.E10.dump.before" | tee -a "$LOG" >&2
UNKNOWN=0000000000000000000000000000000000000000000000000000000000000000
code() { docker exec $M curl -sk -o /dev/null -D /tmp/hdr -w '%{http_code}' "$1"; }
C1=$(code "https://localhost:27500/x?sha256=$UNKNOWN")
SRV=$(docker exec $M grep -i '^server:' /tmp/hdr | tr -d '\r')
ev "passim answers an unknown hash with HTTP $C1 ($SRV)"
[ "$C1" = 404 ] || fail "unexpected answer of the upstream daemon: $C1"
evrun docker exec $M sh -c 'ps -eo pid,user,cmd | grep -E "[p]assimd"'
PASSIM_PID=$(docker exec $M sh -c 'ps -eo pid,cmd | grep "[p]assimd" | sed -n 1p | sed "s/^ *\([0-9]*\) .*/\1/"')
ev "passimd pid $PASSIM_PID"

ev "---- 1. ubique as a system daemon (root) while passim owns the D-Bus name and the port"
docker exec $M sh -c 'timeout -s KILL 60 ubique daemon > /tmp/ubique-system.log 2>&1; echo $? > /tmp/ubique-system.rc'
RC=$(docker exec $M cat /tmp/ubique-system.rc)
ev "exit status: $RC"
docker exec $M cat /tmp/ubique-system.log | tee -a "$LOG" >&2
[ "$RC" != 0 ] && [ "$RC" != 137 ] || fail "ubique did not exit with an error (status $RC)"
docker exec $M grep -q 'org.freedesktop.Passim is already owned' /tmp/ubique-system.log || fail "the message does not name the D-Bus name"
docker exec $M grep -q -i 'passim' /tmp/ubique-system.log || fail "the message does not name passim"
docker exec $M grep -q 'Stop passim first' /tmp/ubique-system.log || fail "the message does not say what to do"
docker exec $M sh -c 'ps -eo pid,cmd | grep -E "[u]bique daemon"' && fail "an ubique daemon is still running"
ev "no ubique process is left running"

ev "---- 2. ubique as a per-user daemon (no D-Bus) while passim holds the port"
docker exec $M sh -c 'UBIQUE_MODE=user HOME=/tmp/uhome UBIQUE_STATE_DIR=/tmp/ustate timeout -s KILL 60 ubique daemon > /tmp/ubique-user.log 2>&1; echo $? > /tmp/ubique-user.rc'
RC2=$(docker exec $M cat /tmp/ubique-user.rc)
ev "exit status: $RC2"
docker exec $M cat /tmp/ubique-user.log | tee -a "$LOG" >&2
[ "$RC2" != 0 ] && [ "$RC2" != 137 ] || fail "per-user ubique did not exit with an error (status $RC2)"
docker exec $M grep -q '27500' /tmp/ubique-user.log || fail "the message does not name port 27500"
docker exec $M grep -q -i 'passim' /tmp/ubique-user.log || fail "the message does not mention passim"

ev "---- 3. ubique doctor names the conflict"
docker exec $M sh -c 'ubique doctor --offline > /tmp/doctor.txt 2>&1; echo $? > /tmp/doctor.rc'
docker exec $M cat /tmp/doctor.txt | tee -a "$LOG" >&2
ev "doctor exit status: $(docker exec $M cat /tmp/doctor.rc)"
docker exec $M grep -q 'org.freedesktop.Passim is already owned by' /tmp/doctor.txt || fail "doctor does not report the D-Bus name conflict"
docker exec $M grep -q 'upstream passim daemon' /tmp/doctor.txt || fail "doctor does not name the upstream passim daemon"
docker exec $M grep -q 'TCP port 27500 is already answered by another program' /tmp/doctor.txt || fail "doctor does not report the port conflict"

ev "---- 4. passim is undisturbed"
evrun docker exec $M passim status || fail "passim does not answer on D-Bus"
dump > "$E2E_OUT/.E10.dump.after"
diff -q "$E2E_OUT/.E10.dump.before" "$E2E_OUT/.E10.dump.after" >/dev/null || fail "passim's item list changed"
ev "passim dump unchanged"
PASSIM_PID2=$(docker exec $M sh -c 'ps -eo pid,cmd | grep "[p]assimd" | sed -n 1p | sed "s/^ *\([0-9]*\) .*/\1/"')
[ "$PASSIM_PID" = "$PASSIM_PID2" ] || fail "passimd was restarted ($PASSIM_PID -> $PASSIM_PID2)"
ev "passimd still pid $PASSIM_PID2"
C2=$(code "https://localhost:27500/x?sha256=$UNKNOWN")
[ "$C2" = 404 ] || fail "passim's peer port answers $C2 afterwards"
C3=$(code "https://localhost:27500/probe.txt?sha256=$H")
ev "passim serves its own item afterwards: HTTP $C3"
[ "$C3" = 200 ] || fail "passim does not serve its item afterwards ($C3)"
pass "ubique refused to start in both modes with a message naming passim, exited non-zero, doctor named the conflict, passim kept running and serving"
