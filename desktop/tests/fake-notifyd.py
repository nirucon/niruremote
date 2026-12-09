#!/usr/bin/env python3
"""A notification server for tests: records every Notify call as one line
(summary, then body) in the file given as argv[1], on the session bus."""
import sys

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

DBusGMainLoop(set_as_default=True)
OUT = sys.argv[1]


class Server(dbus.service.Object):
    @dbus.service.method("org.freedesktop.Notifications", in_signature="susssasa{sv}i", out_signature="u")
    def Notify(self, app, replaces, icon, summary, body, actions, hints, timeout):
        with open(OUT, "a") as f:
            f.write(f"{app}|{summary}|{body}\n")
        return 1


bus = dbus.SessionBus()
name = dbus.service.BusName("org.freedesktop.Notifications", bus)
Server(bus, "/org/freedesktop/Notifications")
GLib.MainLoop().run()
