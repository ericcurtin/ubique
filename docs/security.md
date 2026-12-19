# Security

This page describes what ubique protects, from whom, and what it does not protect.

## What is exposed

* **The peer port** (TCP 27500, HTTPS) answers anybody who can reach it, subject to the limits
  below. It serves exactly the content the machine has chosen to share, to clients addressed
  by sha256.
* **mDNS** announces that the machine runs a cache and, on request, whether it holds a given
  hash prefix.
* **The mirror** (TCP 27501, plain HTTP) is on loopback by default.
* **The control port** (TCP 27502, plain HTTP) is on loopback.

## Privacy: what you advertise and what you ask for

* Anyone on the network who can send a multicast query or an HTTPS request can learn whether
  your machine holds a particular sha256, and can download it. Hashes of container layers and
  model files are public information, so this reveals nothing about them, but it does reveal
  *which* public images and models a machine holds. Do not share (publish, or configure as a
  static source) anything that is private or confidential, and be aware that the set of shared
  items is visible on the network.
* Static sources are opt-in and expose every file in the directory. Sharing a directory of
  private files, or a store that contains images pulled with credentials, publishes them.
* **Credentials.** The mirror only ever fetches from a registry what the registry hands out to an
  anonymous client. If a registry asks for credentials, the mirror answers `404` and the client
  talks to the registry itself. The mirror never stores, forwards or logs a client's
  `Authorization` header (a test sends one and checks the mock registry never sees it), and the
  only credential it uses is the anonymous token it obtains itself, kept in memory.
* What you ask for is visible to the peers you ask (their logs show the hash and your address)
  and, for a miss, to the multicast group. Asking for a hash reveals that you are about to pull
  that image or model.

## Threat model

### Hostile peer on the LAN

* *Serves wrong bytes.* Every transfer is verified against the sha256 that was requested before
  it is stored or served onward (`docs/architecture.md`, "The invariant"). A mismatch discards
  the data, puts the peer on a cooldown list and the next peer is tried. A mirror response in
  progress is aborted rather than completed. Covered by `store` unit tests, `tests/lan.rs`.
* *Stalls or drips bytes.* A peer that sends nothing for `limits.peer_stall_timeout_ms` is
  abandoned; connect and header phases have their own timeouts.
* *Lies about holding a hash.* It costs one failed request; the peer is skipped afterwards.
* *Floods us with requests.* Clients on public addresses are refused by default; the number of
  concurrent uploads, the upload rate, the request head size and the time allowed to send it
  are limited; a client asking for the same hash again inside the cooldown is refused. These
  limits reduce abuse; they are not a substitute for a firewall.
* *Poisons mDNS.* A forged answer can only point us at a machine that then has to deliver bytes
  with the right hash; the worst case is a wasted request.
* *Uses our daemon to probe the network.* Only loopback clients can make the daemon search the
  LAN or follow it; a LAN client asking for something we lack gets `403`.
* The certificate is self-signed and not verified by clients, by design of the protocol, so a
  peer's TLS identity means nothing. Confidentiality of the transfer from passive observers
  holds; authentication of the peer does not, and does not need to.

### Hostile local user

* *Reading or changing what is shared.* Publishing, unpublishing, pausing and resuming need the
  control token, a file in the state directory readable only by the service account (root on
  Unix, SYSTEM and Administrators on Windows via an access list set when the file is written).
  Reading the status page does not need it.
* *Web pages in the user's browser* attacking the loopback ports: the control port checks that
  the `Host` header names the loopback address, which defeats DNS rebinding, and sends no CORS
  headers.
* *D-Bus (Linux):* `Publish` and `Unpublish` are refused to every caller whose uid is not 0;
  `GetItems` and the properties are open to all users.
* *The state directory* holds the TLS key (mode 0600), the token (mode 0600) and the store. Do
  not make it world-writable.
* The mirror on loopback is open to every local user: anything a local user pulls through it
  becomes shareable. The mirror only caches what the registry serves anonymously.

### What the registry or its CDN can do

Registries can serve any bytes for a digest they like; the digest check makes that harmless. A
registry can refuse service; the mirror then answers an error and the client falls back to the
registry itself.

## What ubique does not do

* It does not authenticate peers or authorise who may download shared content.
* It does not hide the existence or the hash of what you share.
* It does not cache private images (by design) and so gives no speed-up for them.
* It does not verify image signatures or provenance; use the client's own policy for that.

## Reporting

See `SECURITY.md`.
