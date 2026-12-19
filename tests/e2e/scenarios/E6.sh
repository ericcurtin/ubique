#!/usr/bin/env bash
# E6: Podman. Two nodes, each running ubique and rootful Podman (vfs storage, cgroupfs).
# Podman is pointed at ubique only through "ubique setup podman". A pulls a public image; B,
# which has no route to the internet, then pulls the same image by digest and every byte comes
# from A.
SCEN=E6
. "$(dirname "$0")/../lib.sh"

IMAGE_REF=${E6_IMAGE_REF:-docker.io/library/alpine:3.21}
IMAGE_REPO=${IMAGE_REF%:*}
mkimg ubique-e2e-podman --build-arg UBIQUE_IMAGE="$E2E_IMAGE" -f "$E2E_DIR/Dockerfile.podman" "$E2E_DIR" || fail "podman node image build"

LAN=$(mknet lan --internal) || fail "internal network"
A=$P-a; B=$P-b
for n in $A $B; do
  mkctr $n --privileged --network "$LAN" ubique-e2e-podman || fail "start node $n"
done
# only A may reach the internet
docker network connect bridge $A || fail "connect A to the default network"
for n in $A $B; do
  wait_for 30 "ubique $n" ubique_ready $n || fail "ubique $n did not start"
  docker exec $n nested-cgroup || fail "cgroup preparation on $n"
done

for n in $A $B; do
  ev "--- $n: configure Podman with ubique setup"
  evrun docker exec $n ubique setup podman --dry-run || fail "setup dry run on $n"
  evrun docker exec $n ubique setup podman || fail "setup on $n"
  evrun docker exec $n cat /etc/containers/registries.conf.d/50-ubique.conf
  evrun docker exec $n podman info --format 'podman {{.Version.Version}} storage={{.Store.GraphDriverName}} cgroups={{.Host.CgroupManager}}' || fail "podman does not work on $n"
done

ev "B has no route to the internet:"
if docker exec $B sh -c 'curl -s -m 4 -o /dev/null https://registry-1.docker.io/v2/' 2>>"$LOG"; then fail "B can reach the internet; the test would prove nothing"; fi
ev "(confirmed: registry-1.docker.io unreachable from B)"

evrun docker exec $A podman pull "$IMAGE_REF" || notverified "A could not pull $IMAGE_REF from the internet (no network access?)"
# the digest of the image index, as the registry reports it (the mirror passes it through)
IDX=$(docker exec $A sh -c "curl -sI -H 'Accept: application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json' http://127.0.0.1:27501/v2/docker.io/library/alpine/manifests/${IMAGE_REF##*:}" | tr -d '\r' | sed -n 's/^[Dd]ocker-[Cc]ontent-[Dd]igest: *//p')
ev "index digest of $IMAGE_REF: $IDX"
case $IDX in sha256:*) ;; *) fail "could not read the image digest on A" ;; esac
REF="$IMAGE_REPO@$IDX"
UP_A=$(counter $A bytes_from_upstream)
ev "A fetched $UP_A bytes from the registry through its mirror"
[ "${UP_A:-0}" -gt 1000 ] || fail "A's mirror did not carry the pull (bytes_from_upstream=$UP_A)"

sleep 2
evrun docker exec $B podman pull "$REF" || fail "B could not pull $REF through the LAN"
PEER_B=$(counter $B bytes_from_peers)
UP_B=$(counter $B bytes_from_upstream)
SERVED_A=$(counter $A bytes_served)
ev "B: bytes_from_peers=$PEER_B bytes_from_upstream=$UP_B ; A: bytes_served=$SERVED_A"
ev "image in Podman's store on B:"
evrun docker exec $B podman images --digests
[ "${PEER_B:-0}" -gt 1000 ] || fail "B's bytes did not come from peers"
[ "${UP_B:-1}" -eq 0 ] || fail "B fetched from upstream"
[ "${SERVED_A:-0}" -ge "${PEER_B:-1}" ] || fail "A served less than B received"
docker exec $B podman images --digests --format '{{.Repository}}@{{.Digest}}' | grep -q "^$IMAGE_REPO@sha256:" || fail "image not present in B's Podman store"
evrun docker exec $B podman run --rm --network none "$REF" sh -c 'echo "container from LAN-pulled image runs: $(cat /etc/alpine-release)"' || fail "the pulled image does not run on B"
evrun docker exec $B ubique status
pass "B pulled $IMAGE_REF into Podman with no internet route; $PEER_B bytes came from A over the LAN, 0 from the registry"
