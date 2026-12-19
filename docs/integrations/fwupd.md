# fwupd (LVFS firmware)

ubique is a drop-in for the passim daemon, which is what fwupd uses to share firmware metadata
and payloads on a network.

## What fwupd does

When fwupd is built with passim support it publishes the metadata it downloaded and the
firmware payloads to the `org.freedesktop.Passim` D-Bus service. Before downloading anything it
first asks `https://localhost:27500/<name>?sha256=<hash>` (certificate checks off) and falls back to
the real server when that fails. ubique answers the same requests and the same D-Bus calls, so
**nothing needs to be configured in fwupd**.

## Linux setup

```sh
ubique setup fwupd --dry-run
sudo ubique setup fwupd              # installs /etc/dbus-1/system.d/org.freedesktop.Passim.conf
sudo ubique service install          # runs the daemon as root at boot
```

The daemon must run as root (system mode) to own the D-Bus name. The policy file lets root own
the name and everybody call it; the service itself refuses `Publish` and `Unpublish` from callers
that are not root, and `GetItems` is open.

**Upstream passim.** ubique does not fight for the name or the port. What happens when the
upstream passim daemon is already running (it owns `org.freedesktop.Passim` and TCP 27500):

* `ubique daemon` as root (system mode) checks the bus name first. It prints a message that
  names the D-Bus name, its current holder and, when the bus can tell, the process (`passimd`) and exits
  with status 1 without starting any listener. Nothing is sent to passim.
* `ubique daemon` in per-user mode does not use D-Bus. It tries to listen on port 27500, fails
  with `cannot listen on 0.0.0.0:27500: Address in use`, adds a line that names passim as the
  likely cause and exits with status 1. (A per-user daemon on another port, `UBIQUE_PORT`, is
  not a conflict.)
* `ubique doctor` on such a machine reports a failure for the port (it names the program that
  answers, from the `Server` header, and says when that is passim) and a failure for the D-Bus
  name (holder, process and pid).
* passim keeps running and serving; the refusal does not touch it.

Stop and disable passim first:

```sh
sudo systemctl disable --now passim
```

`ubique setup fwupd` refuses to overwrite a policy file
it did not write.

On a machine that is not Linux there is no fwupd and no D-Bus service; the peer protocol still
works there (for example to serve LVFS files to Linux machines).

## Network

Machines find each other over mDNS (`_cache._tcp`), so ubique and passim machines see each
other. Open TCP 27500 from your LAN in the host firewall.
