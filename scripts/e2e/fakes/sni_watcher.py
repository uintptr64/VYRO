#!/usr/bin/env python3
"""Small fake StatusNotifierWatcher + host for the E2E session bus.

Writes every registration and the current state to the JSON file in argv[1].
"""
import json
import sys
import time

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib  # noqa: E402

STATE_PATH = sys.argv[1]
items = []
host_registered = False

XML = """<node>
<interface name="org.kde.StatusNotifierWatcher">
  <method name="RegisterStatusNotifierItem"><arg direction="in" type="s"/></method>
  <method name="RegisterStatusNotifierHost"><arg direction="in" type="s"/></method>
  <property name="RegisteredStatusNotifierItems" type="as" access="read"/>
  <property name="IsStatusNotifierHostRegistered" type="b" access="read"/>
  <property name="ProtocolVersion" type="i" access="read"/>
  <signal name="StatusNotifierItemRegistered"><arg type="s"/></signal>
  <signal name="StatusNotifierItemUnregistered"><arg type="s"/></signal>
  <signal name="StatusNotifierHostRegistered"/>
</interface>
</node>"""


def write_state(event=None, extra=None):
    payload = {
        "items": list(items),
        "host_registered": host_registered,
        "last_event": event,
        "updated_at": time.time(),
    }
    if extra:
        payload.update(extra)
    with open(STATE_PATH, "w", encoding="utf-8") as handle:
        json.dump(payload, handle)


def on_method(conn, sender, path, iface, method, params, inv):
    global host_registered
    args = params.unpack() if params is not None else ()
    value = args[0] if args else ""
    if method == "RegisterStatusNotifierItem":
        entry = value if isinstance(value, str) else sender
        if entry not in items:
            items.append(entry)
        write_state("RegisterStatusNotifierItem", {"sender": sender, "value": value})
        try:
            conn.emit_signal(None, "/StatusNotifierWatcher", "org.kde.StatusNotifierWatcher",
                             "StatusNotifierItemRegistered", GLib.Variant("(s)", (entry,)))
        except Exception:  # noqa: BLE001
            pass
    elif method == "RegisterStatusNotifierHost":
        host_registered = True
        write_state("RegisterStatusNotifierHost", {"sender": sender, "value": value})
        try:
            conn.emit_signal(None, "/StatusNotifierWatcher", "org.kde.StatusNotifierWatcher",
                             "StatusNotifierHostRegistered", None)
        except Exception:  # noqa: BLE001
            pass
    inv.return_value(None)


def on_get_property(conn, sender, path, iface, prop):
    if prop == "RegisteredStatusNotifierItems":
        return GLib.Variant("as", items if items else [conn.get_unique_name()])
    if prop == "IsStatusNotifierHostRegistered":
        return GLib.Variant("b", host_registered or True)
    if prop == "ProtocolVersion":
        return GLib.Variant("i", 0)
    return None


def main():
    # A real host registers itself with the watcher; this fake is both.
    global host_registered
    host_registered = True
    write_state("start")
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    node = Gio.DBusNodeInfo.new_for_xml(XML)
    bus.register_object("/StatusNotifierWatcher", node.interfaces[0], on_method, on_get_property, None)
    loop = GLib.MainLoop()

    def acquired(conn, name):
        write_state("name_acquired", {"bus_name": name})
        try:
            conn.emit_signal(None, "/StatusNotifierWatcher", "org.kde.StatusNotifierWatcher",
                             "StatusNotifierHostRegistered", None)
        except Exception:  # noqa: BLE001
            pass

    Gio.bus_own_name_on_connection(bus, "org.kde.StatusNotifierWatcher", 0, acquired, None)
    loop.run()


if __name__ == "__main__":
    main()
