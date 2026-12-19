#!/usr/bin/env bash
# E5: CRI-O. Two nodes, each running ubique and CRI-O (vfs storage, cgroupfs). CRI-O is pointed
# at ubique only through "ubique setup crio". A pulls a public image through the CRI; B, which
# has no route to the internet, then pulls the same image by digest and every byte comes from A.
SCEN=E5
. "$(dirname "$0")/../lib.sh"

IMAGE_REF=${E5_IMAGE_REF:-docker.io/library/alpine:3.21}
IMAGE_REPO=${IMAGE_REF%:*}
export_ep='export CONTAINER_RUNTIME_ENDPOINT=unix:///var/run/crio/crio.sock'
mkimg ubique-e2e-crio --build-arg UBIQUE_IMAGE="$E2E_IMAGE" -f "$E2E_DIR/Dockerfile.crio" "$E2E_DIR" || fail "CRI-O node image build"

LAN=$(mknet lan --internal) || fail "internal network"
A=$P-a; B=$P-b
for n in $A $B; do
  mkctr $n --privileged --network "$LAN" ubique-e2e-crio || fail "start node $n"
done
# only A may reach the internet
docker network connect bridge $A || fail "connect A to the default network"
for n in $A $B; do
  wait_for 30 "ubique $n" ubique_ready $n || fail "ubique $n did not start"
  docker exec $n nested-cgroup || fail "cgroup preparation on $n"
done

for n in $A $B; do
  ev "--- $n: configure CRI-O with ubique setup"
  evrun docker exec $n ubique setup crio --dry-run || fail "setup dry run on $n"
  evrun docker exec $n ubique setup crio || fail "setup on $n"
  evrun docker exec $n cat /etc/containers/registries.conf.d/50-ubique.conf
  # setup reports that CRI-O needs a restart; it is started only now, so it reads the new file
  docker exec -d $n sh -c 'crio > /tmp/crio.log 2>&1'
  wait_for 60 "CRI-O $n" docker exec $n sh -c "$export_ep; crictl version" || { docker exec $n tail -n 30 /tmp/crio.log | tee -a "$LOG" >&2; fail "CRI-O on $n did not start"; }
done
evrun docker exec $A sh -c "$export_ep; crictl version"

ev "B has no route to the internet:"
if docker exec $B sh -c 'curl -s -m 4 -o /dev/null https://registry-1.docker.io/v2/' 2>>"$LOG"; then fail "B can reach the internet; the test would prove nothing"; fi
ev "(confirmed: registry-1.docker.io unreachable from B)"

evrun docker exec $A sh -c "$export_ep; crictl pull $IMAGE_REF" || notverified "A could not pull $IMAGE_REF from the internet (no network access?)"
# the digest of the image index, as the registry reports it (the mirror passes it through)
IDX=$(docker exec $A sh -c "curl -sI -H 'Accept: application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json' http://127.0.0.1:27501/v2/docker.io/library/alpine/manifests/${IMAGE_REF##*:}" | tr -d '\r' | sed -n 's/^[Dd]ocker-[Cc]ontent-[Dd]igest: *//p')
ev "index digest of $IMAGE_REF: $IDX"
case $IDX in sha256:*) ;; *) fail "could not read the image digest on A" ;; esac
REF="$IMAGE_REPO@$IDX"
UP_A=$(counter $A bytes_from_upstream)
ev "A fetched $UP_A bytes from the registry through its mirror"
[ "${UP_A:-0}" -gt 1000 ] || fail "A's mirror did not carry the pull (bytes_from_upstream=$UP_A)"

sleep 2
evrun docker exec $B sh -c "$export_ep; crictl pull $REF" || fail "B could not pull $REF through the LAN"
PEER_B=$(counter $B bytes_from_peers)
UP_B=$(counter $B bytes_from_upstream)
SERVED_A=$(counter $A bytes_served)
ev "B: bytes_from_peers=$PEER_B bytes_from_upstream=$UP_B ; A: bytes_served=$SERVED_A"
ev "image in CRI-O's store on B:"
evrun docker exec $B sh -c "$export_ep; crictl images --digests"
evrun docker exec $B sh -c "$export_ep; crictl inspecti $REF | grep -A3 -i -E 'repoDigests|\"size\"'"
[ "${PEER_B:-0}" -gt 1000 ] || fail "B's bytes did not come from peers"
[ "${UP_B:-1}" -eq 0 ] || fail "B fetched from upstream"
[ "${SERVED_A:-0}" -ge "${PEER_B:-1}" ] || fail "A served less than B received"
docker exec $B sh -c "$export_ep; crictl inspecti $REF" | grep -qF "$REF" || fail "image not present in B's CRI-O store"
evrun docker exec $B ubique status
pass "B pulled $IMAGE_REF into CRI-O with no internet route; $PEER_B bytes came from A over the LAN, 0 from the registry"
