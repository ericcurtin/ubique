#!/bin/sh
# Start the upstream passim daemon with the services it depends on (D-Bus, Avahi) inside a
# container that has no init system.
mkdir -p /run/dbus && rm -f /run/dbus/pid
dbus-daemon --system --fork
avahi-daemon -D
mkdir -p /var/lib/passim/data /var/log/passim
chown -R passim /var/lib/passim /var/log/passim 2>/dev/null
# D-Bus activation starts passimd on first use; ask for its status to trigger it
for i in 1 2 3 4 5 6 7 8 9 10; do
  passim status >/dev/null 2>&1 && exit 0
  sleep 1
done
exit 1
