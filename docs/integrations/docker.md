# Docker (Docker Engine, Docker Desktop)

Docker's `registry-mirrors` setting makes the engine ask a mirror first. **dockerd only
consults mirrors for Docker Hub (`docker.io`)**. Images from other registries (ghcr.io,
quay.io, a private registry) bypass the mirror and are downloaded directly. For those, use
containerd, Podman, CRI-O or llmman, which can mirror any registry.

Newer engines (observed with 29.x) also ask the registry directly for signature "referrers"
after a pull, so an engine that is completely offline fails that step even when every layer came
from the LAN. The layers themselves do come from the mirror.

## Linux (Docker Engine)

Automatic:

```sh
ubique setup docker --dry-run     # prints the change as a diff
sudo ubique setup docker          # merges into /etc/docker/daemon.json, keeps daemon.json.ubique-backup
sudo systemctl restart docker     # or use live-restore and reload
ubique setup docker --undo        # removes only ubique's entry
```

Manual: add the mirror to `/etc/docker/daemon.json` (merge with what is there):

```json
{ "registry-mirrors": ["http://127.0.0.1:27501"] }
```

The daemon treats loopback addresses as insecure registries automatically, so plain HTTP on
127.0.0.1 needs no further setting. Rootless Docker uses `~/.config/docker/daemon.json`
(`ubique setup docker --user`).

If the mirror is not on loopback (a separate container, another machine), the engine needs the
mirror listed under `insecure-registries` too, because the mirror speaks plain HTTP:

```json
{ "registry-mirrors": ["http://ubique:27501"], "insecure-registries": ["ubique:27501"] }
```

## macOS and Windows (Docker Desktop)

The engine runs in a virtual machine, so `127.0.0.1` inside it is the VM, not your computer.
The engine has to reach the mirror through the host name Docker Desktop provides,
`host.docker.internal`, and ubique has to listen on an address the VM can reach:

1. In `ubique.toml` (see `docs/configuration.md` for its location) set
   `[mirror] listen = "0.0.0.0:27501"`. **Risk:** this makes the mirror reachable from your
   network, not only from the VM. ubique still only serves private-network clients and only
   caches what registries serve anonymously, but any machine on your LAN can then use your
   computer as a pull-through cache. If you can, bind the address of Docker Desktop's virtual
   network interface instead of `0.0.0.0` and use a firewall.
2. Run `ubique setup docker --desktop` (it edits `~/.docker/daemon.json`, adding
   `http://host.docker.internal:27501` to `registry-mirrors` and `host.docker.internal:27501`
   to `insecure-registries`), or paste the same two entries into Settings, Docker Engine, then
   Apply and restart.

The Desktop steps follow Docker's documented behaviour; they have not been run by the ubique
project (see `docs/STATUS.md`).
