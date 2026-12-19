#!/usr/bin/env bash
# E8: an unmodified fwupd publishes its metadata to ubique over D-Bus (ubique owns
# org.freedesktop.Passim), and a second node's fwupd obtains that metadata through its own local
# ubique from the first node, over the LAN.
#
# Each node is a Fedora container with a system D-Bus, fwupd from the distribution (the passim
# daemon package is not installed) and ubique running as root. Both nodes reach the internet
# (fwupd downloads the small signature file from the LVFS CDN directly) and share an internal
# LAN network that carries the multicast DNS discovery and the peer transfer.
SCEN=E8
. "$(dirname "$0")/../lib.sh"

mkimg ubique-e2e-fwupd --build-arg UBIQUE_IMAGE="$E2E_IMAGE" -f "$E2E_DIR/Dockerfile.fwupd" "$E2E_DIR" || fail "fwupd image build (see the end of $LOG)"
LAN=$(mknet lan --internal) || fail "internal network"
A=$P-a; B=$P-b
for n in $A $B; do
  mkctr $n --network "$LAN" ubique-e2e-fwupd sleep 3600 || fail "start $n"
  docker network connect bridge $n || fail "connect $n to the default network"
done
addrs() { docker exec "$1" sh -c "ip -4 -o addr show scope global | sed 's/.*inet \([0-9.]*\)\/.*/\1/'"; }
ev "A addresses: $(addrs $A | tr '\n' ' ')"
ev "B addresses: $(addrs $B | tr '\n' ' ')"

# node_up NAME: system bus, ubique's D-Bus policy, ubique daemon, fwupd daemon
node_up() {
  local n=$1
  ev "---- bringing up $n"
  docker exec $n sh -c 'mkdir -p /run/dbus && rm -f /run/dbus/pid && dbus-daemon --system --fork' || return 1
  ev "no passim daemon in this image: $(docker exec $n sh -c 'rpm -q passim 2>&1; ls /usr/libexec/passimd 2>&1' | tr '\n' ';')"
  evrun docker exec $n ubique setup fwupd --dry-run || return 1
  evrun docker exec $n ubique setup fwupd || return 1
  # the bus daemon is already running: make it re-read its policy directory
  evrun docker exec $n busctl --system call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus ReloadConfig || return 1
  docker exec -d $n sh -c 'exec ubique daemon > /tmp/ubique.log 2>&1'
  wait_for 30 "ubique on $n" ubique_ready $n || return 1
  wait_for 30 "D-Bus service on $n" docker exec $n grep -q 'D-Bus: serving org.freedesktop.Passim' /tmp/ubique.log || return 1
  ev "ubique log on $n:"; docker exec $n cat /tmp/ubique.log | sed 's/^/    /' | tee -a "$LOG" >&2
  docker exec -d $n sh -c 'FWUPD_VERBOSE=1 exec /usr/libexec/fwupd/fwupd > /tmp/fwupd.log 2>&1'
  wait_for 60 "fwupd on $n" docker exec $n grep -q 'ready for requests' /tmp/fwupd.log || return 1
}

# refresh NODE: fwupdmgr refresh --force with curl tracing; keeps the interesting lines in the evidence log
refresh() {
  local n=$1
  ev "\$ docker exec $n fwupdmgr refresh --force   (FWUPD_VERBOSE=1 FWUPD_CURL_VERBOSE=1)"
  timeout 110 docker exec -e FWUPD_VERBOSE=1 -e FWUPD_CURL_VERBOSE=1 $n sh -c 'fwupdmgr refresh --force > /tmp/refresh.log 2>&1; echo exit=$? >> /tmp/refresh.log'
  docker exec $n grep -v 'Downloading' /tmp/refresh.log | grep -E 'OPENED stream|:path:|Host localhost|Host [0-9.]+:|Established connection|^< (HTTP|location)|SSL Trust|Successfully|exit=|failed|Failed|rror' | cut -c1-220 | sed 's/^/    /' | tee -a "$LOG" >&2
  docker exec $n grep -q 'exit=0' /tmp/refresh.log
}

node_up $A || fail "node A did not come up"

ev "==== fwupd is built with Passim support and uses the D-Bus name that ubique owns"
evrun docker exec $A fwupdmgr --version
docker exec $A fwupdmgr --version 2>&1 | grep -q 'org.freedesktop.Passim' || fail "this fwupd build has no Passim support"
evrun docker exec $A sh -c 'fwupdmgr get-remotes 2>&1 | grep -A12 "Remote ID:          lvfs$"'
docker exec $A fwupdmgr get-remotes 2>&1 | grep -A3 'Remote ID:          lvfs$' | grep -q 'Enabled:            true' || fail "the lvfs remote is not enabled"
evrun docker exec $A busctl --system status org.freedesktop.Passim
evrun docker exec $A busctl --system introspect org.freedesktop.Passim /
evrun docker exec $A gdbus introspect --system --dest org.freedesktop.Passim --object-path / --only-properties
for prop in DaemonVersion Uri Name Status DownloadSaving CarbonSaving; do
  docker exec $A busctl --system get-property org.freedesktop.Passim / org.freedesktop.Passim $prop 2>&1 | sed "s/^/    $prop: /" | tee -a "$LOG" >&2
done
for member in GetItems Publish Unpublish Changed DaemonVersion Uri Name Status DownloadSaving CarbonSaving; do
  docker exec $A busctl --system introspect org.freedesktop.Passim / org.freedesktop.Passim | grep -q "^\.$member " || fail "org.freedesktop.Passim lacks $member"
done
ev "all members of org.freedesktop.Passim are present"

ev "==== A: fwupdmgr refresh downloads from the LVFS CDN and publishes the metadata to ubique over D-Bus"
docker exec -d $A sh -c 'exec gdbus monitor --system --dest org.freedesktop.Passim > /tmp/passim-signals.log 2>&1'
docker exec -d $A sh -c 'exec busctl --system monitor > /tmp/bus.log 2>&1'
SERVED0=$(counter $A bytes_served)
refresh $A || fail "A: fwupdmgr refresh failed (see the log above; the node needs internet access to cdn.fwupd.org)"
sleep 2
ev "fwupd daemon log lines about Passim on A:"
docker exec $A grep -i 'passim' /tmp/fwupd.log | sed 's/^/    /' | tee -a "$LOG" >&2
if docker exec $A grep -q 'failed to publish metadata to Passim' /tmp/fwupd.log; then
  ev "fwupd could not publish to ubique. The Publish method call and the error reply seen on the bus:"
  docker exec $A grep -E -B2 -A1 'Member=Publish|org.freedesktop.zbus.Error' /tmp/bus.log | cut -c1-220 | sed 's/^/    bus: /' | tee -a "$LOG" >&2
  ev "ubique's own log:"
  docker exec $A cat /tmp/ubique.log | sed 's/^/    ubique: /' | tee -a "$LOG" >&2
  fail "fwupd reported: $(docker exec $A grep -h 'failed to publish metadata to Passim' /tmp/fwupd.log | sed 's/.*Passim: //' | head -1)"
fi
evrun docker exec $A ubique dump
FILE=/var/lib/fwupd/metadata/lvfs/firmware.xml.zst
HASH=$(docker exec $A sha256sum $FILE | cut -d' ' -f1)
SIZE=$(docker exec $A stat -c %s $FILE)
ev "fwupd's metadata file on A: sha256 $HASH, $SIZE bytes"
docker exec $A ubique dump | grep -q "^$HASH " || fail "ubique on A does not list the metadata (hash $HASH) that fwupd published"
docker exec $A ubique dump | grep "^$HASH " | grep -q 'share-limit: 50' || fail "the item published by fwupd does not carry share-limit 50"
ev "ubique lists the metadata published by fwupd, share-limit 50"
evrun docker exec $A busctl --system call org.freedesktop.Passim / org.freedesktop.Passim GetItems
ev "Changed signals seen on the bus:"
docker exec $A grep -c 'Changed' /tmp/passim-signals.log | sed 's/^/    count: /' | tee -a "$LOG" >&2
docker exec $A grep -q 'Changed' /tmp/passim-signals.log || fail "no Changed signal was emitted after the publish"
evrun docker exec $A ubique status

node_up $B || fail "node B did not come up"
ev "==== B: the metadata item is not on B, B's fwupd must get it through B's ubique from A"
[ "$(docker exec $B ubique dump | wc -l)" -eq 0 ] || fail "B already holds items"
docker exec $B sh -c 'rm -f /var/lib/fwupd/metadata/lvfs/*'
sleep 3
refresh $B || fail "B: fwupdmgr refresh failed"
sleep 1

ev "B's fwupd asked its local ubique, was redirected to A, and did not fetch the metadata file from the CDN:"
docker exec $B grep -q 'Host localhost:27500' /tmp/refresh.log || fail "B's fwupd never asked localhost:27500"
docker exec $B grep -q "location: https://.*:27500/.*sha256=$HASH" /tmp/refresh.log || fail "B's local ubique did not redirect to a peer for $HASH"
if docker exec $B grep -E '\[:path: /downloads/[^ ]*\.xml\.zst\]' /tmp/refresh.log | grep -v jcat; then fail "B downloaded the metadata file from the CDN"; fi
docker exec $B grep -q '\[:path: /downloads/.*\.jcat\]' /tmp/refresh.log || fail "expected B to fetch the small signature file from the CDN"
HASHB=$(docker exec $B sha256sum $FILE | cut -d' ' -f1)
[ "$HASHB" = "$HASH" ] || fail "B's metadata differs from A's ($HASHB)"
ev "B holds the same metadata file: sha256 $HASHB"

SERVED1=$(counter $A bytes_served)
GROWTH=$((SERVED1 - SERVED0))
ev "A bytes_served grew by $GROWTH bytes (file size $SIZE)"
[ "$GROWTH" -ge "$SIZE" ] || fail "A did not serve the file to B"
evrun docker exec $A sh -c "ubique status --json | sed -n '/\"transfers\"/,/\"health\"/p'"
BADDRS=$(addrs $B)
PEER=$(docker exec $A ubique status --json | tr -d '\n ' | grep -o '"kind":"upload","hash":"'$HASH'","peer":"[0-9.]*"' | sed 's/.*"peer":"\([0-9.]*\)"/\1/' | head -1)
ev "upload peer on A: $PEER"
echo "$BADDRS" | grep -qx "$PEER" || fail "the upload on A went to $PEER, which is not one of B's addresses"
evrun docker exec $B ubique status
pass "A's unmodified fwupd published $HASH to ubique over D-Bus; B's fwupd got the $SIZE byte metadata through B's local ubique from A ($PEER is B)"
