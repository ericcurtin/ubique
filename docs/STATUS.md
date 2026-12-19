# Verification status

What has actually been built and run, and the exact command that shows it. Each row carries
exactly one of:

* **BUILT AND RUN HERE**: built and executed (tests or scenario) on the machine used to develop
  ubique, with the command given;
* **BUILT HERE**: compiled, not executed;
* **TYPE-CHECKED HERE ONLY**: only `cargo check` style checking;
* **NOT VERIFIED**: not run by the project's developers; it may well work, but nobody has
  watched it. CI (`.github/workflows/ci.yml`) is set up to run what can run on GitHub's runners.

"Here" is a Linux x86_64 machine with Docker. Evidence logs of the end-to-end scenarios are
produced by `tests/e2e/run.sh OUTDIR` (one log per scenario).

## Platforms

| Platform | Status | Command |
|---|---|---|
| Linux x86_64: unit and loopback integration tests (44 unit, 6 protocol, 9 LAN, 8 mirror, 1 scale) | BUILT AND RUN HERE | `cargo test` |
| Linux x86_64: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` | BUILT AND RUN HERE | the two commands |
| Linux x86_64: licences, bans, sources | BUILT AND RUN HERE | `cargo deny check licenses bans sources` |
| Linux x86_64: static musl binary and image | BUILT AND RUN HERE | `docker build -t ubique .` |
| Linux aarch64 | TYPE-CHECKED HERE ONLY | `docker build -f tests/cross/Dockerfile.linux-arm64 tests/cross` then the `docker run` in that file: `cargo check --all-targets` for aarch64-unknown-linux-gnu with every crate compiled for the target; linking an executable was not achieved in that image |
| macOS aarch64 and x86_64 | NOT VERIFIED | a cross check needs the Apple SDK, which is not available on the development machine; the macOS code paths (boot time via `sysctl`, launchd plist, `launchctl` commands) are unexercised |
| Windows x86_64 (GNU ABI) | BUILT HERE | `docker build -f tests/cross/Dockerfile.windows tests/cross` then the `docker run` in that file: produces `ubique.exe` with the MinGW-w64 toolchain, including the Windows service entry point. The executable has not been run |
| Windows x86_64 (MSVC), aarch64 | NOT VERIFIED | built by the release workflow on a Windows runner |
| Windows service (`ubique service install`, SCM entry point) | BUILT HERE | same cross build; not installed or started |

## Integrations (end-to-end, in docker networks)

Each scenario starts two nodes on an `--internal` docker network, so the second node cannot reach
the internet. Node A pulls from the internet through its ubique, node B then pulls the same
content by digest through its own ubique. The scenario prints the counters that prove where the
bytes came from.

| Integration | Scenario | Status | Command | Evidence |
|---|---|---|---|---|
| Real multicast DNS between two ubique nodes; CLI fetch and daemon redirect | E1 | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E1` | `E1.log` |
| Upstream passim daemon (Fedora package passim 0.1.13) as peer, both directions, redirects both ways, identical status codes for 25 probes | E2 | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E2` | `E2.log`, `E2-probe-passim.txt`, `E2-probe-ubique.txt`, `E2-probe.diff` (empty) |
| Docker Engine 29.x (docker-in-docker), `alpine:3.21`, 3.7 MB: B's mirror took 3722003 bytes from A, 0 from the registry | E3 | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E3` | `E3.log` |
| containerd (Alpine package), `ubique setup containerd`, 3656037 bytes from A | E4 | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E4` | `E4.log` |
| CRI-O (Fedora package, `crictl pull`), 3636263 bytes from A | E5 | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E5` | `E5.log` |
| Podman (Fedora package, rootful, vfs storage), 3636263 bytes from A | E6 | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E6` | `E6.log` |
| llmman v0.1.847 pulling `ai/smollm2:135M-Q4_K_M` (105 MB): B took 105469128 bytes from A, 0 from the registry | E7 | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E7` | `E7.log` |
| fwupd 2.1.9 (unmodified) publishes refreshed LVFS metadata to ubique over D-Bus; a second node's fwupd obtains it through its local ubique from the first (2017756 bytes) | E8 | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E8` | `E8.log` |
| Service installation on Linux, for real: a container whose PID 1 is systemd; `ubique service install` as root leaves an enabled, active unit; `ubique status` answers; the daemon returns after `systemctl restart` (new MainPID, published item kept) and after `kill -KILL` (`Restart=on-failure`, NRestarts 1); `ubique service status` reports it; `ubique service uninstall` stops it and leaves no unit file, no enablement link and no daemon. The per-user variant (`ubique service install --user`, a user systemd instance created with `loginctl enable-linger`) went through the same steps | E9 | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E9` | `E9.log` |
| Coexistence with the upstream passim daemon (Fedora package 0.1.13 running, owning `org.freedesktop.Passim` and TCP 27500): a system `ubique daemon` prints a message naming the D-Bus name and its current holder (process `passimd`) and exits with status 1; a per-user daemon exits with status 1 because port 27500 is taken; `ubique doctor` reports both conflicts; passim keeps its pid, its item list and answers afterwards | E10 | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E10` | `E10.log` |
| Metered connections on Linux against a mock of `org.freedesktop.NetworkManager` (a Python D-Bus service in the test image, not the real NetworkManager): `Metered` = 1 and = 3 pause ubique (`ubique status` says `paused: metered connection`, the peer port answers other machines 503, a second node's search and fetch fail); `Metered` = 2 resumes it by itself within the 30 s check interval (28 s in both recorded flips, no command given), and the second node then fetches the item | E11 | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E11` | `E11.log` |
| Docker Desktop on macOS and Windows (mirror reachable from the VM through `host.docker.internal`) | none | NOT VERIFIED | steps are in `docs/integrations/docker.md` | none |
| Podman machine on macOS and Windows | none | NOT VERIFIED | `docs/integrations/podman.md` | none |

Remarks on the scenarios:

* E3 gives each engine two containers (engine, ubique) joined by the network; the engine may
  reach the internet (Docker 29 asks the registry directly for signature referrers after a pull),
  node B's ubique may not. The proof is B's ubique counters: peer hits, `bytes_from_peers`
  equal to A's `bytes_served`, `bytes_from_upstream` 0.
* E4 to E7 give the whole node (client and ubique) no internet route on B.
* E9 needs a privileged container (systemd as PID 1) and E11 a Python D-Bus library in the test
  image; both are built by the scenario from `tests/e2e/Dockerfile.systemd`.
* E8: node B needs the internet only for the small `.jcat` signature file; the metadata file
  itself is shown by A's transfer log to have been uploaded to B.

## Features

| Feature | Status | Command |
|---|---|---|
| Store: publish, expiry, share limit, flags, static `flat` and `oci-blobs`, LRU cache, atomic ingest, crash safety | BUILT AND RUN HERE | `cargo test --lib store` |
| Invariant: unverified bytes never become addressable | BUILT AND RUN HERE | `cargo test` (`store::tests::ingest_rejects_wrong_content`, `tests/lan.rs`, `tests/mirror.rs`) |
| Peer protocol conformance, every status code, ranges, HEAD, limits | BUILT AND RUN HERE | `cargo test --test protocol` |
| Several in-process daemons over loopback, corrupt, slow, flaky and range-less peers | BUILT AND RUN HERE | `cargo test --test lan` |
| Registry mirror against a mock registry (token auth, redirects, ranges, private repo, shared downloads, lying registry, stale tags, allow/deny) | BUILT AND RUN HERE | `cargo test --test mirror` |
| mDNS responder: 50,000 hashes, no extra periodic traffic, lookup well under 2 s | BUILT AND RUN HERE | `cargo test --test scale -- --nocapture` |
| mDNS on real multicast inside docker networks (E1, E2) | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E1 E2` |
| mDNS on real multicast in a Rust test (opt-in) | BUILT HERE | `UBIQUE_REAL_MDNS=1 cargo test --test real_mdns` (it compiles and skips without the variable; CI runs it enabled) |
| `ubique setup` merge, dry-run diff, backup, undo, for all six integrations against fixture trees | BUILT AND RUN HERE | `cargo test --lib setup` |
| `ubique setup` on real clients | BUILT AND RUN HERE | E3 to E8 |
| `ubique doctor` | BUILT AND RUN HERE | `ubique doctor --offline` against a loopback daemon on the development machine; every check printed a sensible finding |
| Status page, `/metrics`, control API with token, Host-header check | BUILT AND RUN HERE | `ubique daemon` then browse `http://127.0.0.1:27502/`; the page was driven by headless Chrome during the demo recording; token and Host checks: `curl` against the control port |
| D-Bus service `org.freedesktop.Passim` against real fwupd | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E8` |
| Refusing to start while the upstream passim daemon holds the D-Bus name or port (exit status 1, message, `ubique doctor` findings, passim undisturbed) | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E10` |
| Metered detection (NetworkManager `Metered` property), read path | BUILT AND RUN HERE | `ubique doctor` prints the value on a machine with NetworkManager |
| Metered detection when the connection is metered, the automatic pause and the automatic resume, with a mock NetworkManager | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E11` |
| Metered detection against the real NetworkManager reporting a metered connection | NOT VERIFIED | the real service was only read (row above), never set to metered |
| `ubique pause` / `resume` | BUILT AND RUN HERE | `ubique pause; ubique status; ubique resume` on a loopback daemon; the refusal of LAN clients is in `cargo test --test protocol` |
| `ubique service install` systemd unit, launchd plist, Windows `sc.exe` commands: generated and printed | BUILT AND RUN HERE | `ubique service install --dry-run` |
| `ubique service install` / `status` / `uninstall` with systemd (system and per-user), restart and crash recovery | BUILT AND RUN HERE | `tests/e2e/run.sh OUT E9` |
| `ubique service install` actually installing and starting a launchd job or a Windows service | NOT VERIFIED | none |
| CI and release workflows | TYPE-CHECKED HERE ONLY | `actionlint` (no errors); never run on GitHub |
| Demo video of the status page during E3-style pull | BUILT AND RUN HERE | recorded with headless Chrome and ffmpeg against node B's status page |
