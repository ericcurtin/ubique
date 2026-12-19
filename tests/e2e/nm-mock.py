#!/usr/bin/python3
"""A minimal stand-in for NetworkManager on the system bus (test code for scenario E11).

It owns org.freedesktop.NetworkManager and exposes the property Metered (u) on
/org/freedesktop/NetworkManager, as the real service does. The value is read from the file
/run/nm-mock-metered at every request, so the scenario changes it with a plain `echo`:
0 unknown, 1 yes, 2 no, 3 guess yes, 4 guess no.
"""
import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

NAME = "org.freedesktop.NetworkManager"
PATH = "/org/freedesktop/NetworkManager"
VALUE_FILE = "/run/nm-mock-metered"


def metered():
    try:
        return int(open(VALUE_FILE).read().strip())
    except (OSError, ValueError):
        return 2


class NetworkManager(dbus.service.Object):
    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="ss", out_signature="v")
    def Get(self, interface, prop):
        if interface == NAME and prop == "Metered":
            return dbus.UInt32(metered())
        raise dbus.exceptions.DBusException("no such property", name="org.freedesktop.DBus.Error.UnknownProperty")

    @dbus.service.method("org.freedesktop.DBus.Properties", in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        return {"Metered": dbus.UInt32(metered())} if interface == NAME else {}


DBusGMainLoop(set_as_default=True)
bus = dbus.SystemBus()
name = dbus.service.BusName(NAME, bus)
NetworkManager(bus, PATH)
GLib.MainLoop().run()
