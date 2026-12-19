# Wire protocol

ubique speaks the same protocol as the passim daemon, so ubique machines and passim machines
on one network are peers of each other in both directions. This page describes the protocol in
our own words, including the places where observing the packaged upstream daemon showed
behaviour that is easy to get wrong, and the compatible additions ubique makes.

## Discovery

* Service type `_cache._tcp` in the `local` domain, one instance per machine. The port in the
  SRV record is the HTTPS port (default 27500). The TXT record is empty.
* The instance name is `Passim-XXXX` for the upstream daemon and `Ubique-XXXX` for ubique,
  with four random hexadecimal digits chosen when the daemon starts. Nothing depends on the
  prefix; clients only ignore their own instance.
* Every shared item is a DNS-SD subtype of that single instance. The subtype label is an
  underscore followed by the first 60 hexadecimal characters of the item's lower-case sha256
  (a DNS label holds at most 63 bytes). A client browses
  `_<60 hex>._sub._cache._tcp.local`, resolves the answers to addresses and ports, drops its
  own machine, and picks one result at random.
* ubique does not publish one record per item. It keeps one service registration and answers
  subtype queries on demand by looking the prefix up in its index (see `docs/architecture.md`).
  The periodic traffic is therefore the same whether the machine holds ten items or fifty
  thousand. `tests/scale.rs` checks this.
* ubique's mDNS implementation binds UDP 5353 with address reuse, so it coexists with Avahi,
  mDNSResponder or the Windows DNS client on the same machine. It uses IPv4 multicast
  (224.0.0.251). IPv6 mDNS is not implemented; peers can still be reached over IPv6 through a
  static peer list.
* A machine on a metered connection or one that was paused stops answering and sends goodbye
  records.

## HTTP

HTTPS only, HTTP/1.1, default port 27500, on all interfaces. The certificate is self-signed
and generated at first start (files `cert.pem` and `secret.key` in the state directory).
Clients do not verify it: the sha256 they already hold is the integrity check.

### Item requests

`GET /<any basename>?sha256=<64 hex>[&localhost=true|false]`

The basename is cosmetic (it becomes the file name in `Content-Disposition`); only the hash
selects the item. Status codes, as observed on the upstream daemon:

| Situation | Status |
|---|---|
| Method other than GET (ubique also accepts HEAD) | 403 |
| No query string, or no usable `sha256` pair (a bare `sha256` without `=` counts as missing) | 400 |
| `localhost` present with a value other than `true` or `false` (checked before the hash) | 400 |
| `sha256` given twice | 400 |
| `sha256` present but not exactly 64 hexadecimal characters (including an empty value) | 406 |
| Unknown query keys and pairs without `=` | ignored |
| Client outside the private, link-local and loopback ranges (ubique default) | 403 |
| Non-loopback client repeating a request for the same hash inside the cooldown | 403 |
| Item present, flagged disabled | 423 |
| Item present | 200 (see below) |
| Item absent (or `localhost=false`), client is not on loopback | 403 |
| Item absent, loopback client, no peer found | 404 |
| Item absent, loopback client, a peer found | 302 to `https://<peer>/<basename>?sha256=<hash>` |

The hash is compared as given: an upper-case hash is well formed but never matches.

A 200 response carries `Content-Length`, a `Content-Type` guessed from the name and
`Content-Disposition: attachment; filename="<percent-encoded basename>"`. Serving an item
increments its share count; at the share limit the item is deleted.

Only a loopback client may make the daemon search the LAN. This is how fwupd uses it: it asks
`https://localhost:27500/<name>?sha256=<hash>`, follows a redirect to the peer, downloads and
verifies the checksum.

`/`, `/favicon.ico` and `/style.css` are served to loopback clients only (403 to everybody
else). ubique's index page lists its items; the richer status page is on the control port.

### Observed differences from the written description

Black-box probing of the packaged daemon (`tests/e2e/probe.sh`, scenario E2) showed:

* unknown query keys and malformed pairs are ignored, not rejected;
* a repeated `sha256` is rejected with 400, a repeated `localhost` is not;
* `localhost` is validated before the hash format;
* the upstream daemon does answer `Range` requests (206 with `Content-Range`) but does not
  send `Accept-Ranges`, so clients must not depend on that header;
* the per-client cooldown of the upstream daemon is long: more than 40 seconds for the same
  client and hash, after which requests are still refused. ubique's default is 2 seconds
  (`daemon.cooldown_secs`);
* the `Server` header is `passim libsoup/<version>`; ubique sends `ubique/<version>`.

## ubique additions (compatible)

* `HEAD` returns the headers of the corresponding GET without a body and does not count as a
  share. The upstream daemon answers 403, which ubique treats as "no".
* `Range: bytes=a-b` (single range) returns 206, 416 for unsatisfiable ranges. Resumed
  requests (a range starting after byte 0) are exempt from the cooldown. ubique's client uses
  ranges to resume an interrupted download. If a peer answers a range request with 200 and the
  full body (a peer without range support), the client discards what it had and starts over.
* A request header `Ubique-Peer: 1` marks a request from another ubique node's fetch logic.
  Such a request never triggers a LAN search or a redirect, even from a loopback address; an
  absent item is a plain 404. This keeps several daemons on one machine from redirecting each
  other in circles.
* `503` with `Retry-After` when the concurrent upload limit is reached or sharing is paused.
* A share is counted when a response reaches the last byte of the item, not when it starts.

## Local control API

Not part of the peer protocol. A loopback-only HTTP listener (default `127.0.0.1:27502`) serves
the status page, `/metrics` and `/api/v1/...`. Reading is open to local clients (the `Host`
header must name the loopback address, which blocks DNS rebinding). Changing state requires
`Authorization: Bearer <token>`, where the token is the content of `control.token` in the state
directory, created at start with owner-only permissions. See `docs/security.md`.
