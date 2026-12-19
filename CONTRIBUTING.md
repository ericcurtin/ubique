# Contributing

Thanks for helping. This page tells you how to build, test and change ubique.

## Build and test

You need a stable Rust toolchain.

```sh
cargo build
cargo test                                  # needs no network, no root, no display
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo deny check licenses                   # https://github.com/EmbarkStudios/cargo-deny
```

`cargo test` runs unit tests and integration tests (`tests/`): the peer protocol conformance
tests, several in-process daemons talking over loopback with static peers, a mock registry, a
corrupt-peer and a slow-peer case, configuration merging against fixture trees, and the
50,000-hash scale test for the mDNS responder. They use loopback and ephemeral ports only and
never send multicast to a real network.

Real multicast tests are opt-in: they are run by the end-to-end harness inside docker networks.

## End-to-end tests

`tests/e2e/run.sh OUTDIR [SCENARIO ...]` builds the image from the `Dockerfile`, creates docker
networks and containers, runs the scenarios (E1 to E11, see `docs/STATUS.md`) and writes one
evidence log per scenario to `OUTDIR`. Docker is the only requirement. Everything the harness
creates is labelled `ubique-test=1` and named `ubique-*`, and is removed again. Podman and CRI-O
appear only as the clients under test, inside containers.

## Rules for changes

* Keep the logic in library modules that need no network, root or display; platform code goes
  behind `cfg` and must really work (no stubs that pretend).
* Do not copy code, text or data from the upstream passim or fwupd projects (they are
  LGPL-licensed; ubique is Apache-2.0). Implement from the protocol description in
  `docs/protocol.md` and from observing the running daemon.
* Dependencies must have permissive licences; `deny.toml` is enforced in CI.
* Anything that makes a claim about behaviour needs a test or an e2e scenario; `docs/STATUS.md`
  records what has actually been run.
* Update the documentation with the change. Write prose without em dashes.
* The one invariant that must never break: bytes from a peer or registry are not stored as
  addressable or served unless their sha256 matched. All such writes go through
  `store::Ingest`.

## Commit messages

A short imperative subject (under 72 characters), a blank line, a body wrapped at about 72
columns explaining why.
