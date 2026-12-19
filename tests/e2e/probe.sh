#!/bin/sh
# Print the status code of a fixed set of requests against the peer protocol on localhost.
# Run inside a container with curl, against either daemon, to compare their behaviour.
# usage: probe.sh HASH_OF_A_PUBLISHED_ITEM
H=$1
B=https://localhost:27500
code() { printf '%-34s %s\n' "$1" "$(shift; curl -sk -o /dev/null -w '%{http_code}' "$@")"; }
Z=0000000000000000000000000000000000000000000000000000000000000000
code "no query string" "$B/x"
code "only unknown key" "$B/x?foo=bar"
code "sha256 without value" "$B/x?sha256"
code "empty sha256" "$B/x?sha256="
code "missing sha256, localhost=true" "$B/x?localhost=true"
code "malformed sha256" "$B/x?sha256=zz"
code "short sha256" "$B/x?sha256=$(echo $H | cut -c1-63)"
code "bad localhost value" "$B/x?sha256=$H&localhost=maybe"
code "bad sha256 and bad localhost" "$B/x?sha256=zz&localhost=maybe"
code "repeated sha256" "$B/x?sha256=$H&sha256=$H"
code "item present" "$B/x?sha256=$H"
code "item present, unknown key" "$B/x?sha256=$H&foo=bar"
code "item present, pair without =" "$B/x?foo&sha256=$H"
code "item present, upper-case hash" "$B/x?sha256=$(echo $H | tr a-f A-F)"
code "item present, localhost=true" "$B/x?sha256=$H&localhost=true"
code "item present, localhost=false" "$B/x?sha256=$H&localhost=false"
code "item present, nested path" "$B/a/b/c?sha256=$H"
code "item present, range 0-3" -H "Range: bytes=0-3" "$B/x?sha256=$H"
code "unknown hash" "$B/x?sha256=$Z"
code "POST" -X POST "$B/x?sha256=$H"
code "PUT" -X PUT "$B/x?sha256=$H"
code "DELETE" -X DELETE "$B/x?sha256=$H"
code "index" "$B/"
code "style.css" "$B/style.css"
code "favicon.ico" "$B/favicon.ico"
