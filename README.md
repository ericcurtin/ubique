# ubique

*Latin for "everywhere".* ubique is a cache that machines on one network share with each other.
If one machine already has a file, its neighbours get it from there instead of everybody
downloading the same bytes from the internet. Files are found by multicast DNS and are
addressed and verified by their sha256, so a neighbour can never hand you the wrong content.

It is one program, written in Rust, for Linux, macOS and Windows, and it works with:

| Client | What is shared | How it connects |
|---|---|---|
| Docker (Engine, Desktop) | image layers (Docker Hub) | registry mirror |
| Podman | image layers | registry mirror (`registries.conf.d`) |
| containerd | image layers | `hosts.toml` mirror |
| CRI-O | image layers | registry mirror (`registries.conf.d`) |
| llmman | AI model layers (models are OCI images) | registry mirror |
| fwupd / LVFS | firmware metadata and payloads | drop-in for passim (D-Bus, Linux) |

```
   machine A                                machine B
 +--------------------+                   +--------------------+
 | docker / podman /  |                   | docker / podman /  |
 | containerd / CRI-O |                   | containerd / CRI-O |
 | llmman / fwupd     |                   | llmman / fwupd     |
 |        |           |                   |        |           |
 |   mirror :27501    |   "who has        |   mirror :27501    |
 |        v           |    sha256 ab12?"  |        v           |
 |  +-----------+  mDNS (multicast)       |  +-----------+     |
 |  |  ubique   |<----------------------->|  |  ubique   |     |
 |  | store by  |  HTTPS :27500, bytes    |  | store by  |     |
 |  |  sha256   |====verified by hash====>|  |  sha256   |     |
 |  +-----------+                         |  +-----------+     |
 +---------|----------+                   +--------------------+
           | only if nobody on the LAN has it
           v
     the registry (anonymously)
```

## See it work

[![Node B's status page while it pulls an image from node A](https://github.com/ericcurtin/ubique/releases/download/docs-assets/ubique-status-after.png)](https://github.com/ericcurtin/ubique/releases/download/docs-assets/ubique-demo.mp4)

Node B's status page (video, 88 seconds, click the picture): B pulls an image whose layers
node A already holds. The peer appears, "fetched from peers" climbs to 43 MiB and "fetched from
registries" stays at 0 B. Before the pull:
[ubique-status-before.png](https://github.com/ericcurtin/ubique/releases/download/docs-assets/ubique-status-before.png).

## Why

Container images, model weights and firmware are large and widely shared. A team, a classroom,
a lab or a fleet of CI machines on one network pulls the same layers over and over. A
pull-through cache solves that but needs a server somebody has to run; ubique needs none: every
machine is both client and cache.

## How it relates to passim

[passim](https://github.com/hughsie/passim) by Richard Hughes is a Linux daemon that does this
for fwupd and LVFS. The idea and the wire protocol are passim's, and ubique credits it as their
origin. ubique is a separate implementation (Rust, Apache-2.0) that

* is wire compatible: ubique and passim machines on one network are peers of each other in both
  directions (mDNS `_cache._tcp` with per-hash subtypes, HTTPS on port 27500, the same status
  codes). Run `tests/e2e/run.sh OUT E2` to see it against the packaged passim daemon;
* on Linux claims the `org.freedesktop.Passim` D-Bus name, so an unmodified fwupd uses it;
* works on macOS and Windows too;
* adds range requests and resumable downloads, an OCI registry mirror for container images and
  models, a status page and a configuration tool for each client.

See `docs/protocol.md` for the protocol and the differences found by testing the real daemon.

## Privacy warning

**Whatever you share, everybody on your network can download, and they can see that you have
it.** ubique only shares content you publish, content it cached for you from a registry that
served it anonymously, and directories you explicitly configure as static sources. Never
configure a directory with private files as a static source, and be aware that a container
store may contain images pulled with credentials. Only share on networks you trust: a peer is
not authenticated, although every byte is verified against its hash. Which public images and
models your machine holds is visible to the network. Details: `docs/security.md`.

## Install

The way that always works is to build it from source. You need a stable Rust toolchain
(https://rustup.rs) and a C compiler (for the `ring` crate):

```sh
cargo install --locked --git https://github.com/ericcurtin/ubique    # installs ubique into ~/.cargo/bin
```

or, in a checkout of the repository:

```sh
cargo build --release          # binary in target/release/ubique
cargo install --locked --path .   # or install it into ~/.cargo/bin
```

Tagged releases carry prebuilt binaries (Linux x86_64 and aarch64 as static musl builds, macOS
aarch64 and x86_64, Windows x86_64 and aarch64) with a `SHA256SUMS` file, and a multi-architecture
container image; the release workflow (`.github/workflows/release.yml`) builds and publishes
them when a version tag is pushed. Look at the repository's releases to see whether a version has
been published yet.

The quick starts below assume that a `ubique` binary is on your `PATH`. With `cargo install` it
is in `~/.cargo/bin`; for a system service copy it somewhere root can run it from, for example
`sudo install -m 0755 "$(command -v ubique)" /usr/local/bin/`.

### Quick start: Linux

```sh
sudo install -m 0755 "$(command -v ubique)" /usr/local/bin/
sudo ubique service install          # systemd unit, starts now
sudo ubique setup docker             # or containerd, podman, crio, llmman, fwupd (see below)
sudo systemctl restart docker
ubique doctor                        # checks the integrations and the network
```

Open TCP 27500 to your LAN in the host firewall (and UDP 5353 for multicast DNS, normally open).
Status page: http://127.0.0.1:27502/ (this computer only).

### Quick start: macOS

```sh
sudo install -m 0755 "$(command -v ubique)" /usr/local/bin/
sudo ubique service install          # launchd daemon; or `ubique service install --user` for a login agent
ubique setup docker --desktop --dry-run
```

Docker Desktop's engine runs in a VM, so extra steps apply (listen address for the mirror): read
`docs/integrations/docker.md` before you enable it. The macOS firewall asks to allow incoming
connections the first time.

### Quick start: Windows

In an elevated PowerShell:

```powershell
ubique service install               # registers and starts the "ubique" Windows service
ubique setup docker --desktop --dry-run
```

Allow TCP 27500 in the Windows firewall for private networks.

### The service on Linux

`ubique service install` writes `/etc/systemd/system/ubique.service`, enables it and starts it.
The unit restarts the daemon five seconds after a crash (`Restart=on-failure`) and the daemon
keeps its items across restarts. `ubique service status` shows `systemctl status`, and
`ubique service uninstall` stops and disables the unit and removes the file. `ubique service
install --user` does the same for the user systemd instance (`~/.config/systemd/user`); it needs
a running user manager, which on a server means `loginctl enable-linger USER`. Both variants are
exercised by scenario E9 (`docs/STATUS.md`).

### Without a service

`ubique daemon` runs in the foreground (per-user mode when not root: configuration in your home
directory, state under your data directory; see `docs/configuration.md`).

## Using it

```sh
ubique publish FILE [MAX-AGE [SHARE-LIMIT]]   # share a file for MAX-AGE seconds, at most SHARE-LIMIT downloads
ubique dump                                   # list what is held (alias: list)
ubique unpublish HASH
ubique fetch SHA256 -o FILE                   # get a blob from the LAN, verified
ubique status                                 # counters, peers, per-integration health
ubique pause / ubique resume                  # stop/start advertising (metered links)
ubique doctor                                 # diagnose
ubique config show                            # effective configuration
```

Add `--json` to any command for machine-readable output. Commands that change state need
administrator rights (they read a token file only the service account can read).

The status page shows items, peers seen, bytes served to peers, bytes fetched from peers instead
of the internet, recent transfers and per-integration health, and updates live. `/metrics`
serves Prometheus text. Both are on `127.0.0.1:27502`.

## Integrations

Each has a page under `docs/integrations/` with the manual steps for every operating system.
`ubique setup <name> --dry-run` shows the exact change as a diff, `ubique setup <name>` merges it
into the existing configuration (never replacing a file, keeping a `.ubique-backup`) and tells
you what to restart, `ubique setup <name> --undo` removes ubique's entries again.

* **Docker**: `registry-mirrors` in `daemon.json`. dockerd only mirrors Docker Hub. Docker
  Desktop needs the mirror reachable from its VM. `docs/integrations/docker.md`
* **containerd**: `certs.d/_default/hosts.toml` (mirrors every registry) and `config_path`.
  `docs/integrations/containerd.md`
* **Podman** and **CRI-O**: a `registries.conf.d` drop-in with a `[[registry.mirror]]` per
  registry. `docs/integrations/podman.md`, `docs/integrations/crio.md`
* **llmman**: `registries.<host>.mirrors` in `llmman.conf`. `docs/integrations/llmman.md`
* **fwupd** (Linux): nothing to configure for downloads; ubique owns the
  `org.freedesktop.Passim` name and refuses to start if the upstream passim daemon is running.
  `docs/integrations/fwupd.md`

How the mirror treats credentials: only content a registry serves to anonymous clients is ever
cached or shared. If a registry asks for credentials, the mirror answers 404 and the client
falls back to the registry itself. Authorization headers are never stored, forwarded or logged.

## Documentation

* `docs/architecture.md`: how it works, the store, the central safety invariant
* `docs/protocol.md`: the wire protocol and ubique's compatible additions
* `docs/configuration.md`: every configuration key, locations, environment variables
* `docs/security.md`: threat model and privacy
* `docs/STATUS.md`: what has been built and run, per platform and integration, with the command
  that shows it

## Building

```sh
cargo build --release          # binary in target/release/ubique
cargo test                     # unit and loopback integration tests: no network, no root
docker build -t ubique .       # static musl image
tests/e2e/run.sh out E1 E2     # end-to-end scenarios in docker networks (needs docker)
```

No C library has to be installed at runtime: multicast DNS is implemented in Rust, TLS uses
rustls with the `ring` provider, and the D-Bus client is pure Rust. Building needs a C compiler
for `ring` only on some targets.

## Licence

Apache-2.0. See `LICENSE` and `NOTICE`. Contributions: `CONTRIBUTING.md`. Security reports:
`SECURITY.md`.
