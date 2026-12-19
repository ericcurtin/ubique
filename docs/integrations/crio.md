# CRI-O

CRI-O uses the same containers/image configuration as Podman: `registries.conf` and drop-ins in
`/etc/containers/registries.conf.d/`. It always reads the system location.

```sh
ubique setup crio --dry-run
sudo ubique setup crio
sudo systemctl restart crio           # CRI-O reads the files at start
```

The result is the same drop-in as for Podman (`50-ubique.conf`, a mirror at
`127.0.0.1:27501/<registry>` per registry, `insecure = true`). On a Kubernetes node, run ubique on
every node (or point the mirror location at a node-local address) so that the kubelet's pulls
find the LAN cache. Test with `crictl pull docker.io/library/alpine:3.21`.

Undo with `sudo ubique setup crio --undo` and restart CRI-O.
