#!/usr/bin/env bash
# E4: containerd. Two nodes, each running containerd and ubique. containerd is pointed at
# ubique only through "ubique setup containerd". A pulls a public image; B, which has no
# route to the internet, then pulls the same image by digest and every byte comes from A.
SCEN=E4
. "$(dirname "$0")/../lib.sh"

IMAGE_REF=${E4_IMAGE_REF:-docker.io/library/alpine:3.21}
HOSTS_DIR=/etc/containerd/certs.d
mkimg ubique-e2e-containerd --build-arg UBIQUE_IMAGE="$E2E_IMAGE" -f "$E2E_DIR/Dockerfile.containerd" "$E2E_DIR" || fail "containerd node image build"

LAN=$(mknet lan --internal) || fail "internal network"
A=$P-a; B=$P-b
for n in $A $B; do
  mkctr $n --privileged --network "$LAN" ubique-e2e-containerd || fail "start node $n"
done
# only A may reach the internet
docker network connect bridge $A || fail "connect A to the default network"
for n in $A $B; do
  wait_for 30 "ubique $n" ubique_ready $n || fail "ubique $n did not start"
done

for n in $A $B; do
  docker exec $n nested-cgroup || fail "cgroup preparation on $n"
  ev "--- $n: configure containerd with ubique setup"
  evrun docker exec $n ubique setup containerd --dry-run || fail "setup dry run on $n"
  evrun docker exec $n ubique setup containerd || fail "setup on $n"
  evrun docker exec $n cat $HOSTS_DIR/_default/hosts.toml
  # setup reports that config.toml changed; containerd is started afterwards, so it reads it
  docker exec -d $n sh -c 'containerd > /tmp/containerd.log 2>&1'
  wait_for 30 "containerd $n" docker exec $n ctr version || { docker exec $n tail -n 30 /tmp/containerd.log | tee -a "$LOG" >&2; fail "containerd on $n did not start"; }
done
evrun docker exec $A ctr version

ev "B has no route to the internet:"
if docker exec $B sh -c 'curl -s -m 4 -o /dev/null https://registry-1.docker.io/v2/' 2>>"$LOG"; then fail "B can reach the internet; the test would prove nothing"; fi
ev "(confirmed: registry-1.docker.io unreachable from B)"

# ctr prints a progress table for every platform in the index; keep only the end of it
pull() { docker exec "$1" bash -c "set -o pipefail; ctr images pull --hosts-dir $HOSTS_DIR --snapshotter native '$2' 2>&1 | tail -n 3"; }
evrun pull $A "$IMAGE_REF" || notverified "A could not pull $IMAGE_REF from the internet (no network access?)"
IDX=$(docker exec $A ctr images ls | awk -v r="$IMAGE_REF" '$1==r {print $3}')
ev "index digest of $IMAGE_REF: $IDX"
case $IDX in sha256:*) ;; *) fail "could not read the image digest on A" ;; esac
REF="docker.io/library/alpine@$IDX"
UP_A=$(counter $A bytes_from_upstream)
ev "A fetched $UP_A bytes from the registry through its mirror"
[ "${UP_A:-0}" -gt 1000 ] || fail "A's mirror did not carry the pull (bytes_from_upstream=$UP_A)"

sleep 2
evrun pull $B "$REF" || fail "B could not pull $REF through the LAN"
PEER_B=$(counter $B bytes_from_peers)
UP_B=$(counter $B bytes_from_upstream)
SERVED_A=$(counter $A bytes_served)
ev "B: bytes_from_peers=$PEER_B bytes_from_upstream=$UP_B ; A: bytes_served=$SERVED_A"
ev "image in containerd's store on B:"
evrun docker exec $B ctr images ls
[ "${PEER_B:-0}" -gt 1000 ] || fail "B's bytes did not come from peers"
[ "${UP_B:-1}" -eq 0 ] || fail "B fetched from upstream"
[ "${SERVED_A:-0}" -ge "${PEER_B:-1}" ] || fail "A served less than B received"
docker exec $B ctr images ls -q | grepq -F "alpine@$IDX" || fail "image not present in B's containerd store"
evrun docker exec $B ctr content ls
evrun docker exec $B ctr run --rm --snapshotter native "$REF" ubique-e2e-run cat /etc/alpine-release || fail "the image pulled over the LAN does not run on B"
evrun docker exec $B ubique status
pass "B pulled $IMAGE_REF into containerd with no internet route; $PEER_B bytes came from A over the LAN, 0 from the registry"
