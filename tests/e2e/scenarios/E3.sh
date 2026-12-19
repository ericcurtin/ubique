#!/usr/bin/env bash
# E3: Docker Engine. Two docker-in-docker nodes, each with its own ubique acting as the
# engine's registry mirror. A pulls a public image from the internet; B, which has no route
# to the internet at all, then pulls the same image by digest and every byte comes from A.
SCEN=E3
. "$(dirname "$0")/../lib.sh"

DIND_IMAGE=${DIND_IMAGE:-docker:dind}
IMAGE_REF=${E3_IMAGE_REF:-alpine:3.21}
mkimg ubique-e2e-node --build-arg UBIQUE_IMAGE="$E2E_IMAGE" -f "$E2E_DIR/Dockerfile.node" "$E2E_DIR" || fail "node image build"
docker image inspect "$DIND_IMAGE" >/dev/null 2>&1 || evrun docker pull "$DIND_IMAGE" || notverified "cannot pull $DIND_IMAGE"

LAN=$(mknet lan --internal) || fail "internal network"
A=$P-a; B=$P-b
# Each node is two containers: the engine (docker-in-docker) and ubique. ubique is the engine's
# registry mirror, reached by name on the LAN. Engines may reach the internet (docker 29 asks
# the registry directly for signature "referrers" after a pull); ubique on B may not, so every
# manifest, config and layer byte that B's mirror serves has to come from A.
for n in $A $B; do
  mkctr $n-ubique --network "$LAN" -e UBIQUE_MIRROR_LISTEN=0.0.0.0:27501 ubique-e2e-node || fail "start ubique $n"
done
docker network connect bridge $A-ubique || fail "connect A's ubique to the default network"
for n in $A $B; do
  mkctr $n --privileged --network "$LAN" -e DOCKER_TLS_CERTDIR= "$DIND_IMAGE" \
    --registry-mirror=http://$n-ubique:27501 --insecure-registry=$n-ubique:27501 || fail "start engine $n"
  docker network connect bridge $n || fail "connect engine $n to the default network"
done
for n in $A $B; do
  wait_for 90 "engine $n" docker exec $n docker info || fail "engine $n did not start"
  wait_for 30 "ubique $n" ubique_ready $n-ubique || fail "ubique $n did not start"
done
evrun docker exec $A docker info --format 'A engine {{.ServerVersion}} mirrors={{.RegistryConfig.Mirrors}}'
evrun docker exec $B docker info --format 'B engine {{.ServerVersion}} mirrors={{.RegistryConfig.Mirrors}}'

ev "B's ubique has no route to the internet:"
if docker exec $B-ubique sh -c 'curl -s -m 4 -o /dev/null https://registry-1.docker.io/v2/' 2>>"$LOG"; then fail "B's ubique can reach the internet; the test would prove nothing"; fi
ev "(confirmed: registry-1.docker.io unreachable from B's ubique)"

evrun docker exec $A docker pull "$IMAGE_REF" || notverified "A could not pull $IMAGE_REF from the internet (no network access?)"
DIGEST=$(docker exec $A docker image inspect "$IMAGE_REF" --format '{{index .RepoDigests 0}}')
ev "image digest reference: $DIGEST"
UP_A=$(counter $A-ubique bytes_from_upstream)
ev "A's mirror fetched $UP_A bytes from the registry"
[ "${UP_A:-0}" -gt 1000 ] || fail "A's mirror did not carry the pull (bytes_from_upstream=$UP_A)"

sleep 2
evrun docker exec $B docker pull "$DIGEST" || fail "B could not pull $DIGEST through the LAN"
PEER_B=$(counter $B-ubique bytes_from_peers)
UP_B=$(counter $B-ubique bytes_from_upstream)
HITS_B=$(counter $B-ubique mirror_peer_hits)
REQ_B=$(counter $B-ubique mirror_requests)
SERVED_A=$(counter $A-ubique bytes_served)
ev "B's mirror: requests=$REQ_B peer_hits=$HITS_B bytes_from_peers=$PEER_B bytes_from_upstream=$UP_B ; A: bytes_served=$SERVED_A"
[ "${PEER_B:-0}" -gt 1000 ] || fail "B's bytes did not come from peers"
[ "${HITS_B:-0}" -ge 3 ] || fail "expected manifests, config and layer from peers (peer_hits=$HITS_B)"
[ "${UP_B:-1}" -eq 0 ] || fail "B's mirror fetched from upstream"
[ "${SERVED_A:-0}" -ge "${PEER_B:-1}" ] || fail "A served less than B received"
evrun docker exec $B-ubique ubique status --json
evrun docker exec $B docker run --rm "$DIGEST" sh -c 'echo "container from the LAN-pulled image runs: alpine $(cat /etc/alpine-release)"' || fail "the pulled image does not run"
pass "B pulled $IMAGE_REF; its mirror (no internet route) took $PEER_B bytes from A over the LAN and 0 from the registry"
