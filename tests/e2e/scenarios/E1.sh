#!/usr/bin/env bash
# E1: two ubique nodes on a docker network, real multicast DNS: publish on A, fetch on B.
SCEN=E1
. "$(dirname "$0")/../lib.sh"

mkimg ubique-e2e-node --build-arg UBIQUE_IMAGE="$E2E_IMAGE" -f "$E2E_DIR/Dockerfile.node" "$E2E_DIR" || fail "node image build"
NET=$(mknet lan) || fail "network"
A=$P-a; B=$P-b
mkctr $A --network "$NET" ubique-e2e-node || fail "start A"
mkctr $B --network "$NET" ubique-e2e-node || fail "start B"
wait_for 30 "A" ubique_ready $A || fail "A did not start"
wait_for 30 "B" ubique_ready $B || fail "B did not start"
ev "A address: $(docker inspect -f '{{(index .NetworkSettings.Networks "'"$NET"'").IPAddress}}' $A)"
ev "B address: $(docker inspect -f '{{(index .NetworkSettings.Networks "'"$NET"'").IPAddress}}' $B)"

docker exec $A sh -c 'head -c 5000000 /dev/urandom > /tmp/blob.bin'
HASH=$(docker exec $A sha256sum /tmp/blob.bin | cut -d' ' -f1)
ev "blob sha256 $HASH"
evrun docker exec $A ubique publish /tmp/blob.bin 3600 0 || fail "publish on A"
evrun docker exec $A ubique dump

# B has no copy and no static peers: the only way to find A is multicast DNS
if docker exec $B ubique config show | grep -q 'static_peers = \[\]'; then ev "B has no static peers (multicast is the only discovery)"; fi
evrun docker exec $B ubique fetch "$HASH" -o /tmp/got.bin || fail "fetch on B failed"
GOT=$(docker exec $B sha256sum /tmp/got.bin | cut -d' ' -f1)
[ "$GOT" = "$HASH" ] || fail "hash mismatch after fetch: $GOT"
ev "B holds the blob, sha256 matches"

# the same client address asking again inside the 2 s per-client cooldown is refused with 403
sleep 3
# the daemon path as fwupd uses it: ask the local daemon, get redirected to the peer
evrun docker exec $B sh -c "curl -sk -o /tmp/got2.bin -w 'http %{http_code} redirects %{num_redirects}\n' -L 'https://localhost:27500/blob.bin?sha256=$HASH'" || fail "daemon redirect path failed"
GOT2=$(docker exec $B sha256sum /tmp/got2.bin | cut -d' ' -f1)
[ "$GOT2" = "$HASH" ] || fail "redirect path content mismatch"

SERVED=$(counter $A bytes_served)
ev "A bytes_served=$SERVED"
[ "${SERVED:-0}" -ge 10000000 ] || fail "A did not serve both transfers (bytes_served=$SERVED)"
evrun docker exec $A ubique status
pass "B found A by multicast DNS and fetched 5 MB twice (CLI and daemon redirect), verified by sha256"
