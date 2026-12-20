#!/usr/bin/env bash
# E7: llmman model pull through the LAN. Models are OCI images. Node A has internet and pulls a
# small public model; node B has no route to the internet at all and pulls the same model by
# digest, so every layer byte must come from A through the two ubique daemons.
# llmman is configured only with "ubique setup llmman --user". Everything (the llmman daemon that
# llmman starts for a pull, its model store) lives inside the containers.
SCEN=E7
. "$(dirname "$0")/../lib.sh"

MODEL=${E7_MODEL:-ai/smollm2:135M-Q4_K_M}
REF=docker.io/$MODEL
MIN_BYTES=${E7_MIN_BYTES:-90000000}

mkimg ubique-e2e-llmman --build-arg UBIQUE_IMAGE="$E2E_IMAGE" -f "$E2E_DIR/Dockerfile.llmman" "$E2E_DIR" || fail "llmman image build (see the end of $LOG)"
LAN=$(mknet lan --internal) || fail "internal network"
A=$P-a; B=$P-b
for n in $A $B; do
  mkctr $n --network "$LAN" -e HOME=/root -e LLMMAN_MODELS=/var/lib/llmman-store ubique-e2e-llmman \
    sh -c 'ubique daemon > /tmp/ubique.log 2>&1' || fail "start $n"
done
# only A may reach the internet
docker network connect bridge $A || fail "connect A to the default network"
for n in $A $B; do wait_for 30 "ubique on $n" ubique_ready $n || fail "ubique on $n did not start"; done
evrun docker exec $A llmman --version

ev "B has no route to the internet:"
docker exec $B sh -c 'ip -4 route; ip -6 route' 2>&1 | sed 's/^/    /' | tee -a "$LOG" >&2
if docker exec $B sh -c 'curl -sS -m 5 -o /dev/null https://registry-1.docker.io/v2/' 2>>"$LOG"; then fail "B can reach the registry; the test would prove nothing"; fi
ev "(confirmed: registry-1.docker.io unreachable from B)"

for n in $A $B; do
  ev "==== llmman setup on $n"
  evrun docker exec $n ubique setup llmman --user --dry-run || fail "setup dry run on $n"
  evrun docker exec $n ubique setup llmman --user || fail "setup on $n"
  evrun docker exec $n cat /root/.config/llmman/llmman.conf
  docker exec $n grep -q 'mirrors = "http://127.0.0.1:27501"' /root/.config/llmman/llmman.conf || fail "llmman.conf on $n lacks the ubique mirror"
done

ev "==== A pulls $REF through its ubique (llmman starts its own daemon inside the container)"
evrun docker exec $A llmman pull "$REF" || notverified "A could not pull $REF from the internet (no network access?)"
evrun docker exec $A sh -c 'ps -eo pid,args | grep "[l]lmman serve"'
evrun docker exec $A llmman list --no-pager
UP_A=$(counter $A bytes_from_upstream)
ev "A: bytes_from_upstream=$UP_A (the registry bytes came through A's mirror)"
[ "${UP_A:-0}" -gt "$MIN_BYTES" ] || fail "A's mirror did not carry the pull (bytes_from_upstream=$UP_A)"
DIGEST=$(docker exec $A llmman list --no-pager --format '{{.Digest}}' "$REF" | sed -n 1p)
case $DIGEST in sha256:????????????????????????????????????????????????????????????????) ;; *) fail "cannot determine the manifest digest of $REF on A (got '$DIGEST')";; esac
ev "manifest digest on A: $DIGEST"
docker exec $A sh -c "ls -l /var/lib/llmman-store/blobs/sha256/"
LAYER=$(docker exec $A sh -c 'ls -S /var/lib/llmman-store/blobs/sha256/ | sed -n 1p')
LSIZE=$(docker exec $A stat -c %s /var/lib/llmman-store/blobs/sha256/$LAYER)
ev "model layer: sha256:$LAYER, $LSIZE bytes"
evrun docker exec $A ubique dump

sleep 3
BREF=docker.io/${MODEL%%:*}@$DIGEST
ev "==== B pulls $BREF with no route to the internet (a tag cannot be resolved without the registry, a digest can)"
evrun docker exec $B llmman pull "$BREF" || fail "B could not pull $BREF through the LAN"
evrun docker exec $B llmman list --no-pager
evrun docker exec $B llmman show "$BREF"

PEER_B=$(counter $B bytes_from_peers)
UP_B=$(counter $B bytes_from_upstream)
SERVED_A=$(counter $A bytes_served)
ev "B: bytes_from_peers=$PEER_B bytes_from_upstream=$UP_B ; A: bytes_served=$SERVED_A"
[ "${PEER_B:-0}" -gt "$MIN_BYTES" ] || fail "B did not receive the layer from a peer (bytes_from_peers=$PEER_B)"
[ "${UP_B:-1}" -eq 0 ] || fail "B fetched $UP_B bytes from upstream"
[ "${SERVED_A:-0}" -ge "${PEER_B:-1}" ] || fail "A served less than B received"

ev "the layer in B's llmman store, verified by sha256:"
GOT=$(docker exec $B sha256sum /var/lib/llmman-store/blobs/sha256/$LAYER | cut -d' ' -f1)
ev "B store blob $LAYER hashes to $GOT"
[ "$GOT" = "$LAYER" ] || fail "the layer in B's store does not hash to its digest"
[ "$(docker exec $B stat -c %s /var/lib/llmman-store/blobs/sha256/$LAYER)" = "$LSIZE" ] || fail "layer size differs on B"
evrun docker exec $B ubique status
pass "B pulled $MODEL with no internet route: $PEER_B bytes came from A over the LAN, 0 from the registry"
