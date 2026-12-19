# llmman

[llmman](https://github.com/llmmanorg/llmman) stores models as OCI images and can try registry
mirrors before the registry. ubique's mirror serves the model layers, so a model pulled once on
a network is fetched over the LAN by the other machines.

## Configure

```sh
ubique setup llmman --dry-run
ubique setup llmman --user           # ~/.config/llmman/llmman.conf
sudo ubique setup llmman             # /etc/llmman/llmman.conf
```

This adds the mirror in front of any existing ones:

```toml
[registries."docker.io"]
mirrors = "http://127.0.0.1:27501"
```

Registries covered by default: docker.io, ghcr.io, quay.io, registry.k8s.io (`--registry` to
choose). The mirror list is a comma separated string. llmman asks a mirror for the same
repository path and sends the registry as `?ns=<registry>`; ubique uses that to pick the
upstream.

Things worth knowing, from llmman's documentation:

* A mirror that does not have a blob answers 404, and llmman moves on to the next mirror and
  then the registry. A stopped or stale ubique therefore never blocks a pull.
* A per-user `llmman.conf` value for a registry replaces the system file's value; it does not
  merge.
* `LLMMAN_REGISTRY_MIRRORS` overrides the `docker.io` list for one process and covers Docker
  Hub only.
* Restart the llmman daemon (`llmman serve`) after changing the file.

Models that need credentials (private or gated repositories) are never cached by ubique; the
mirror answers 404 and llmman uses the registry with its own credentials.
