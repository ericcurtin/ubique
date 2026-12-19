# containerd

containerd reads per-registry mirror settings from `certs.d/<registry>/hosts.toml`. The special
directory `_default` applies to every registry that has no directory of its own, and
containerd sends the registry it is pulling from as `?ns=<registry>`, which is how ubique
knows where to fetch from. One entry in `_default` therefore mirrors every registry.

## Linux

Automatic:

```sh
ubique setup containerd --dry-run
sudo ubique setup containerd           # _default; add --registry docker.io --registry ghcr.io for per-registry directories
sudo systemctl restart containerd      # only needed when config.toml changed
```

This writes `/etc/containerd/certs.d/_default/hosts.toml` and, if `config.toml` does not set it,
the `config_path` for the CRI plugin (`io.containerd.grpc.v1.cri` for config version 2,
`io.containerd.cri.v1.images` for version 3). Existing `hosts.toml` content is merged, not
replaced, and a backup (`.ubique-backup`) is kept.

Manual equivalent:

```toml
# /etc/containerd/certs.d/_default/hosts.toml
[host."http://127.0.0.1:27501"]
  capabilities = ["pull", "resolve"]
```

```toml
# /etc/containerd/config.toml (version 2)
[plugins."io.containerd.grpc.v1.cri".registry]
  config_path = "/etc/containerd/certs.d"
```

For a specific registry create `certs.d/docker.io/hosts.toml` with
`server = "https://registry-1.docker.io"` above the `[host...]` table.

`hosts.toml` files are read on every pull. The CRI plugin (Kubernetes) needs `config_path`;
`ctr` and `nerdctl` take the directory with `--hosts-dir /etc/containerd/certs.d`.

## Sharing containerd's own content store

containerd's content store is a directory of files named by digest. It can be shared in place:

```toml
[[static]]
path = "/var/lib/containerd/io.containerd.content.v1.content/blobs/sha256"
layout = "oci-blobs"
```

Read the privacy warning in the README first: everything containerd has pulled, with or without
credentials, becomes available to your network.

## macOS and Windows

containerd as used by Docker Desktop or Rancher Desktop lives in a VM; configure it inside the
VM and make the mirror reachable from there as described in `docs/integrations/docker.md`.
