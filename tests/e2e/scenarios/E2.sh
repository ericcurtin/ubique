#!/usr/bin/env bash
# E2: interoperability with the upstream passim daemon (Fedora package), both directions,
# including a redirect from the upstream daemon to ubique and from ubique to the upstream daemon.
SCEN=E2
. "$(dirname "$0")/../lib.sh"

mkimg ubique-e2e-node --build-arg UBIQUE_IMAGE="$E2E_IMAGE" -f "$E2E_DIR/Dockerfile.node" "$E2E_DIR" || fail "node image build"
mkimg ubique-e2e-passim --build-arg UBIQUE_IMAGE="$E2E_IMAGE" -f "$E2E_DIR/Dockerfile.passim" "$E2E_DIR" || notverified "could not build the passim image (distribution package unavailable?)"
NET=$(mknet lan) || fail "network"
PA=$P-passim; U=$P-ubique
mkctr $PA --network "$NET" ubique-e2e-passim sleep 3600 || fail "start passim container"
mkctr $U --network "$NET" ubique-e2e-node || fail "start ubique container"
evrun docker exec $PA passim-up || fail "the upstream daemon did not start"
wait_for 30 "ubique" ubique_ready $U || fail "ubique did not start"
evrun docker exec $PA sh -c 'rpm -q passim avahi; passim --version'
evrun docker exec $PA passim status

# ---- a: black-box comparison of the HTTP behaviour, same probe against both daemons
docker exec $PA sh -c 'echo "compat probe file" > /tmp/probe.txt'
docker exec $U sh -c 'echo "compat probe file" > /tmp/probe.txt'
PH=$(docker exec $PA sha256sum /tmp/probe.txt | cut -d' ' -f1)
evrun docker exec $PA passim publish /tmp/probe.txt 86400 1000 || fail "passim publish"
evrun docker exec $U ubique publish /tmp/probe.txt 86400 0 || fail "ubique publish"
docker cp "$E2E_DIR/probe.sh" $PA:/tmp/probe.sh; docker cp "$E2E_DIR/probe.sh" $U:/tmp/probe.sh
docker exec $PA sh /tmp/probe.sh "$PH" > "$E2E_OUT/E2-probe-passim.txt" 2>&1
docker exec $U sh /tmp/probe.sh "$PH" > "$E2E_OUT/E2-probe-ubique.txt" 2>&1
ev "status codes, upstream passim:"; sed 's/^/    /' "$E2E_OUT/E2-probe-passim.txt" | tee -a "$LOG" >&2
ev "status codes, ubique:"; sed 's/^/    /' "$E2E_OUT/E2-probe-ubique.txt" | tee -a "$LOG" >&2
if diff -u "$E2E_OUT/E2-probe-passim.txt" "$E2E_OUT/E2-probe-ubique.txt" > "$E2E_OUT/E2-probe.diff"; then
  ev "the two daemons answer every probe identically"
else
  ev "differences (expected: HEAD-like and range handling are ubique additions; see docs/protocol.md):"
  tee -a "$LOG" < "$E2E_OUT/E2-probe.diff" >&2
fi
# the only differences that are acceptable are none: every probe above is a documented behaviour
[ ! -s "$E2E_OUT/E2-probe.diff" ] || fail "ubique and upstream passim disagree on a status code (see E2-probe.diff)"
evrun docker exec $PA sh -c "curl -sk -D - -o /dev/null 'https://localhost:27500/x?sha256=$PH' | sed -n 1,3p"
evrun docker exec $U sh -c "curl -sk -D - -o /dev/null 'https://localhost:27500/x?sha256=$PH' | sed -n 1,3p"

# ---- b: ubique fetches from passim (Avahi-registered subtype found by ubique's mDNS client)
docker exec $PA sh -c 'head -c 2000000 /dev/urandom > /tmp/from-passim.bin'
H1=$(docker exec $PA sha256sum /tmp/from-passim.bin | cut -d' ' -f1)
evrun docker exec $PA passim publish /tmp/from-passim.bin 3600 100 || fail "passim publish"
evrun docker exec $U ubique fetch "$H1" -o /tmp/got1.bin || fail "ubique could not fetch from passim"
[ "$(docker exec $U sha256sum /tmp/got1.bin | cut -d' ' -f1)" = "$H1" ] || fail "content from passim differs"
ev "ubique fetched $H1 from the upstream daemon, sha256 verified"

# ---- c: passim redirects to ubique (loopback client of passim, item held only by ubique)
docker exec $U sh -c 'head -c 2000000 /dev/urandom > /tmp/from-ubique.bin'
H2=$(docker exec $U sha256sum /tmp/from-ubique.bin | cut -d' ' -f1)
evrun docker exec $U ubique publish /tmp/from-ubique.bin 3600 0 || fail "ubique publish"
sleep 2
evrun docker exec $PA sh -c "curl -sk -o /tmp/got2.bin -w 'http %{http_code} redirects %{num_redirects} final %{url_effective}\n' -L 'https://localhost:27500/from-ubique.bin?sha256=$H2'" || fail "redirect from passim failed"
[ "$(docker exec $PA sha256sum /tmp/got2.bin | cut -d' ' -f1)" = "$H2" ] || fail "content via passim redirect differs"
ev "upstream daemon redirected to ubique and the client got $H2"
docker exec $PA sh -c "curl -sk -o /dev/null -D - 'https://localhost:27500/from-ubique.bin?sha256=$H2'" | tee -a "$LOG" | sed -n 1,3p >&2

# ---- d: ubique redirects to passim (a fresh item: the upstream daemon refuses the same client
# asking for the same hash again for a long time, observed to exceed 40 s)
docker exec $PA sh -c 'head -c 1500000 /dev/urandom > /tmp/from-passim2.bin'
H4=$(docker exec $PA sha256sum /tmp/from-passim2.bin | cut -d' ' -f1)
evrun docker exec $PA passim publish /tmp/from-passim2.bin 3600 100 || fail "passim publish"
sleep 3
evrun docker exec $U sh -c "curl -sk -o /tmp/got3.bin -w 'http %{http_code} redirects %{num_redirects} final %{url_effective}\n' -L 'https://localhost:27500/from-passim2.bin?sha256=$H4'" || fail "redirect from ubique failed"
[ "$(docker exec $U sha256sum /tmp/got3.bin | cut -d' ' -f1)" = "$H4" ] || fail "content via ubique redirect differs"
ev "ubique redirected to the upstream daemon and the client got $H4"

# ---- e: passim's own download command against ubique
docker exec $U sh -c 'head -c 500000 /dev/urandom > /tmp/second.bin'
H3=$(docker exec $U sha256sum /tmp/second.bin | cut -d' ' -f1)
evrun docker exec $U ubique publish /tmp/second.bin 3600 0 || fail "ubique publish"
sleep 2
if evrun docker exec $PA passim download second.bin "$H3"; then ev "passim download worked against ubique"; else ev "passim download did not complete (see output above); informational"; fi

evrun docker exec $U ubique status
pass "both daemons answer the HTTP probes identically; fetch works both ways; redirects work in both directions"
