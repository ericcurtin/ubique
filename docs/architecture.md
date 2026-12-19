# Architecture

ubique is one binary. The same crate is a library (everything testable without a network,
root or a display) and the command line program that wraps it.

```
                 +--------------------------- one machine ----------------------------+
 docker, podman  |                                                                      |
 containerd,     |  OCI mirror   +----------+   hit    +---------+                      |
 CRI-O, llmman --+-> :27501 ---> | mirror   |--------> |  store  |<-- publish (CLI,     |
                 |  (HTTP)       | (F4)     |   miss   | by sha  |    D-Bus, fwupd)     |
                 |               +----+-----+          +----+----+                      |
 fwupd ----------+-> D-Bus /          |  verified bytes     | index                     |
 (Linux)         |   :27500 -------+  v                     v                           |
                 |   (HTTPS)       | peer fetch        mDNS responder (on demand)       |
                 |                 +--+-------+                                         |
                 +--------------------|--------------------------------------------------+
                                      | HTTPS, sha256 verified      mDNS _cache._tcp
                                      v
                          other ubique or passim machines on the LAN
                                      |
                                      +--> (only if nobody has it) upstream registry, anonymously
```

## Modules

| Module | Role |
|---|---|
| `store` | The content store and the single place bytes become addressable (`Ingest`). |
| `peer` | HTTPS peer protocol server (`docs/protocol.md`). |
| `peer_client` | Peer protocol client: request, resumable download, peer fallback loop. |
| `discovery` | Static peers plus mDNS, negative cache, bad-peer cooldown, random choice. |
| `dns`, `mdns` | DNS wire codec and the multicast DNS responder and browser. |
| `registry` | Upstream registry client: anonymous token flow, redirects, tag resolution, tag memory. |
| `mirror` | The OCI pull-through mirror and the shared-download machinery. |
| `control` | Status page, metrics and the local control API. |
| `dbus` | `org.freedesktop.Passim` service (Linux). |
| `metering` | NetworkManager metered detection (Linux). |
| `setup`, `doctor`, `service` | Client configuration merging, diagnostics, OS service files. |
| `config` | The TOML configuration, defaults and environment overrides. |
| `node` | Wires the above into a running daemon; `daemon` is the foreground runner. |

## The store

Entries live in one index keyed by sha256 and come in three kinds:

* **Published items** (`items/<hash>` plus `items/<hash>.json`): created by `ubique publish`,
  D-Bus `Publish` or the control API. They carry max-age, share-limit, share-count, flags,
  size, ctime, file name and the publishing command line. Metadata is a small JSON file, so
  nothing depends on extended attributes. Expiry and share limits delete the item.
* **Cache entries** (`cache/<hash>`): bytes obtained from peers or registries on behalf of
  the mirror. The area is bounded (`cache.max_size`) and evicts the least recently used.
* **Static sources** (configured directories shared in place). `flat` directories can hold any
  files; they are hashed once and the result is kept in `checksums.json` keyed by path, size
  and modification time. `oci-blobs` directories (a containerd content store, or an OCI
  layout's `blobs/sha256`) are indexed by file name without reading the files; each file is
  verified once, lazily, before it is first served, and again if it changes on disk.

Writes are atomic: data goes to `tmp/`, is hashed while it is written, and is renamed into
place only after verification. A crash leaves only files in `tmp/`, which are never
addressable; part files younger than a day are kept so interrupted downloads can resume.

### The invariant

No byte obtained from a peer or a registry is stored as addressable or served onward unless
the full content hashed to the sha256 that was asked for. The only way to put externally
supplied bytes in the store is `Ingest::begin(store, expected_hash, target)`; `finish()`
compares the digest and otherwise deletes everything. Locally published files use a separate
constructor whose address is computed from the content, never supplied by a remote party.
`store::tests::ingest_rejects_wrong_content`, `tests/lan.rs` (corrupt peers) and
`tests/mirror.rs` (lying registry) exercise it.

## Finding content (mirror and fetch)

For a blob or a manifest requested by digest:

1. the local store (static entries are verified first);
2. LAN peers: `discovery.find(hash)` returns mDNS answers (random order) followed by static
   peers (random order), minus peers on cooldown and peers that recently said "no". Each is
   tried in turn; a failure or a hash mismatch puts the peer on cooldown and moves on;
3. the upstream registry, anonymously.

If nobody has the item, that fact is remembered for a short time (`discovery.negative_ttl_secs`).

Concurrent requests for one digest share one download. The first request starts a transfer
that writes a partial file; every request, including the first, streams from that partial file
as it grows. The last byte of a response is held back until the content has been verified, so
a client never receives a complete response made of unverified data: when verification fails
the connection is aborted instead.

## Multicast DNS at scale

The responder keeps one registration (service type, instance, SRV, empty TXT, A records) and
sends it when it starts and every 90 seconds. A query for a subtype is answered by asking the
store whether any shareable hash begins with the 60 characters in the label. The index is an
ordered map, so that is a range lookup. Known-answer suppression avoids repeating answers a
querier already has. See `tests/scale.rs`.

## Platforms

Platform code sits behind `cfg`: the D-Bus service and NetworkManager detection are Linux
only; the Windows service entry point (`winsvc`) is Windows only; boot detection for the
next-reboot flag uses the boot id on Linux, `kern.boottime` on macOS and the tick count on
Windows. Everything else is shared code.
