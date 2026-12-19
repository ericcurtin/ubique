# Configuration

ubique reads one TOML file. Every key is optional; an unknown key is an error, so a typo is
noticed instead of silently ignored. `ubique config show` prints the effective configuration
(file plus environment overrides), `ubique config path` prints where the file is looked for.

## Locations

The mode is *system* when the process runs as root on Unix (or when `UBIQUE_MODE=system`), and
*user* otherwise (`UBIQUE_MODE=user`, or the global `--user` / `--system` options override).

| | Configuration file | State directory (items, cache, certificate, token) |
|---|---|---|
| Linux, system | `/etc/ubique/ubique.toml` | `/var/lib/ubique` |
| Linux, user | `$XDG_CONFIG_HOME/ubique/ubique.toml` (`~/.config/ubique/ubique.toml`) | `$XDG_DATA_HOME/ubique` (`~/.local/share/ubique`) |
| macOS, system | `/Library/Application Support/ubique/ubique.toml` | `/Library/Application Support/ubique/state` |
| macOS, user | `~/Library/Application Support/ubique/ubique.toml` | `~/Library/Application Support/ubique/state` |
| Windows, system | `%ProgramData%\ubique\ubique.toml` | `%ProgramData%\ubique\state` |
| Windows, user | `%APPDATA%\ubique\ubique.toml` | `%LOCALAPPDATA%\ubique` |

`UBIQUE_CONFIG` or `--config FILE` selects a different file. `daemon.state_dir` or
`UBIQUE_STATE_DIR` moves the state directory.

## Keys

### `[daemon]`

| Key | Default | Meaning |
|---|---|---|
| `port` | `27500` | HTTPS port of the peer protocol. `0` picks a free port (testing). |
| `bind` | `"0.0.0.0"` | Address the peer listener binds to. |
| `ipv6` | `false` | Also listen on the IPv6 wildcard. |
| `state_dir` | platform default | Directory for items, cache, certificate, key, token. |
| `name` | random `Ubique-XXXX` | mDNS instance name. |
| `max_item_size` | `0` (no limit) | Largest item to publish or store, in bytes (`"2GiB"` also accepted). |
| `cooldown_secs` | `2` | Seconds a non-loopback client must wait before it is served the same hash again (resumed range requests are exempt). `0` disables. |
| `carbon_cost` | `0.0` | Kilograms of CO2e attributed to each gigabyte not downloaded, for the D-Bus `CarbonSaving` property. |
| `default_max_age` | `86400` | Max-age given to published items that do not set one. `4294967295` never expires. |
| `default_share_limit` | `5` | Share limit given to published items that do not set one. `0` is unlimited. |

### `[limits]`

| Key | Default | Meaning |
|---|---|---|
| `max_uploads` | `16` | Simultaneous uploads to peers. More get `503`. |
| `upload_rate` | `0` (unlimited) | Total upload rate in bytes per second, shared by all uploads. |
| `header_timeout_secs` | `10` | Time a client has to complete the TLS handshake and send its request head (slow-loris defence). |
| `max_request_bytes` | `16384` | Largest accepted request head. |
| `serve_public` | `false` | Serve clients on public addresses too. By default only private, link-local and loopback clients are served. |
| `peer_connect_timeout_ms` | `5000` | Time allowed to connect to a peer. |
| `peer_stall_timeout_ms` | `30000` | A peer that sends nothing for this long is abandoned and the next one is tried. |

### `[cache]`

| Key | Default | Meaning |
|---|---|---|
| `max_size` | `"20GiB"` | Size bound of the pull-through cache area. Least recently used entries are evicted. |

### `[discovery]`

| Key | Default | Meaning |
|---|---|---|
| `mdns` | `true` | Find peers and be found with multicast DNS. |
| `static_peers` | `[]` | Peers as `"host:port"`. They are asked directly over the peer protocol; use them where multicast does not work (VMs, containers, CI, some Wi-Fi). |
| `negative_ttl_secs` | `30` | How long "nobody has it" is remembered. |
| `peer_cooldown_secs` | `60` | How long a peer that failed or sent wrong bytes is skipped. |
| `lookup_timeout_ms` | `1500` | How long to wait for mDNS answers. |
| `mdns_port` | `5353` | UDP port for mDNS. Only change it for testing. |

### `[[static]]` (repeatable)

Shares a directory in place, with no expiry. **Read the privacy warning in the README before
using this**: everything in the directory becomes available to every machine on the network.

| Key | Default | Meaning |
|---|---|---|
| `path` | required | Directory to share. |
| `layout` | `"flat"` | `"flat"`: any files, hashed once with a persistent checksum cache. `"oci-blobs"`: file names are sha256 digests (a containerd content store `.../io.containerd.content.v1.content/blobs/sha256`, or an OCI layout's `blobs/sha256`); files are verified lazily before the first time they are served. |

Example:

```toml
[[static]]
path = "/var/lib/containerd/io.containerd.content.v1.content/blobs/sha256"
layout = "oci-blobs"
```

### `[mirror]`

The OCI registry mirror (plain HTTP).

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `true` | Run the mirror. |
| `listen` | `"127.0.0.1:27501"` | Listen address. Loopback by default. Binding a LAN address (needed for Docker Desktop's VM, see `docs/integrations/docker.md`) makes the mirror reachable by other machines, which can then use it as an anonymous pull-through cache; ubique still only serves private-network clients unless `limits.serve_public` is set. |
| `default_registry` | `"docker.io"` | Registry used when a request names none. |
| `stale_tags` | `true` | When the registry cannot be reached (network error, not a 4xx), answer a tag request from the last remembered tag-to-digest mapping. Default on: it only applies when the alternative is failing, and the digest is still verified against the content. |
| `stale_tag_max_age_secs` | `86400` | Oldest remembered mapping that may be used that way. |
| `allow_registries`, `deny_registries` | `[]` | Registry host globs (`*` matches anything). A non-empty allow list excludes everything else. |
| `allow_repositories`, `deny_repositories` | `[]` | Repository globs, matched against `repo` and `registry/repo`. |
| `http_registries` | `[]` | Registries reached over plain HTTP (a local test registry). |

A request the mirror declines (denied by policy, or the registry wants credentials) is answered
`404` so that clients fall back to the registry themselves.

### `[control]`

| Key | Default | Meaning |
|---|---|---|
| `listen` | `"127.0.0.1:27502"` | Loopback listener for the status page, `/metrics` and the control API. Keep it on loopback. |

### `[metering]`

| Key | Default | Meaning |
|---|---|---|
| `respect_metered` | `true` | On Linux, stop advertising and serving while NetworkManager reports a metered connection. Has no effect on other platforms, where `ubique pause` is the manual switch. |

## Environment overrides

| Variable | Overrides |
|---|---|
| `UBIQUE_CONFIG` | configuration file path |
| `UBIQUE_MODE` | `system` or `user` |
| `UBIQUE_PORT`, `UBIQUE_BIND` | `daemon.port`, `daemon.bind` |
| `UBIQUE_STATE_DIR` | `daemon.state_dir` |
| `UBIQUE_NAME` | `daemon.name` |
| `UBIQUE_MAX_ITEM_SIZE` | `daemon.max_item_size` |
| `UBIQUE_COOLDOWN` | `daemon.cooldown_secs` |
| `UBIQUE_UPLOAD_RATE` | `limits.upload_rate` (bytes per second, `"3MB"` also accepted) |
| `UBIQUE_CACHE_MAX_SIZE` | `cache.max_size` |
| `UBIQUE_MDNS` | `discovery.mdns` (`1`/`0`) |
| `UBIQUE_STATIC_PEERS` | `discovery.static_peers` (comma separated) |
| `UBIQUE_MIRROR`, `UBIQUE_MIRROR_LISTEN` | `mirror.enabled`, `mirror.listen` |
| `UBIQUE_HTTP_REGISTRIES` | `mirror.http_registries` (comma separated) |
| `UBIQUE_CONTROL_LISTEN` | `control.listen` |
| `UBIQUE_LOG=debug` | extra diagnostics on standard error |
| `UBIQUE_DBUS_BUS=session` | Linux: serve the D-Bus interface on the session bus (development) |
| `SSL_CERT_FILE` | extra trusted roots (PEM) for upstream registries |

## Pausing

`ubique pause` stops advertising over mDNS and makes the peer port answer other machines with
`503`. Fetching from peers and the local mirror keep working. `ubique resume` undoes it. On
Linux with NetworkManager the daemon pauses by itself while the active connection is metered:
it reads NetworkManager's `Metered` property when it starts and then every 30 seconds, treats
`yes` (1) and `guess-yes` (3) as metered and everything else (0, 2, 4) as not metered, and
resumes by itself, at most one check (about 30 seconds) after the value goes back to not
metered. `ubique status` shows `sharing  paused: metered connection`, and `/metrics` reports
`ubique_paused 1`. If NetworkManager is not on the system bus nothing is detected and the daemon
keeps sharing (`ubique doctor` says so); `ubique pause` is the manual switch.
