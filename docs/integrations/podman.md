# Podman

Podman (through containers/image) reads mirror settings from `registries.conf` and its
`registries.conf.d` drop-in directory. ubique writes one drop-in.

## Linux

```sh
ubique setup podman --dry-run
sudo ubique setup podman               # /etc/containers/registries.conf.d/50-ubique.conf
ubique setup podman --user             # rootless: ~/.config/containers/registries.conf.d/50-ubique.conf
ubique setup podman --undo             # remove ubique's entries again
```

The drop-in has one `[[registry]]` block per registry (default: docker.io, ghcr.io, quay.io,
registry.k8s.io; choose others with `--registry`) containing

```toml
[[registry]]
location = "docker.io"
[[registry.mirror]]
location = "127.0.0.1:27501/docker.io"
insecure = true
```

The mirror's location carries the registry name as its first path component; ubique reads the
registry from there. `insecure = true` is required because the mirror speaks plain HTTP. No
restart is needed: Podman reads the file on every run. Existing registry entries, including
mirrors of your own, are kept.

Manual steps are the same: create or edit a drop-in with that content.

## macOS and Windows (Podman machine)

`podman machine` runs Podman in a Linux VM. Configure the drop-in inside the VM
(`podman machine ssh`), use `host.containers.internal:27501/<registry>` as the mirror location,
and make ubique listen on an address the VM can reach (`[mirror] listen` in `ubique.toml`; see
the risk note in `docs/integrations/docker.md`).
