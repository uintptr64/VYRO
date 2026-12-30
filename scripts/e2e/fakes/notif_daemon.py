#!/usr/bin/env python3
"""Fake org.freedesktop.Notifications daemon; appends Notify calls to argv[1]."""
import json
import sys
import time

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib  # noqa: E402

EVENTS_PATH = sys.argv[1]
next_id = 1

XML = """<node>
<interface name="org.freedesktop.Notifications">
  <method name="Notify">
    <arg direction="in" type="s"/><arg direction="in" type="u"/>
    <arg direction="in" type="s"/><arg direction="in" type="s"/>
    <arg direction="in" type="s"/><arg direction="in" type="as"/>
    <arg direction="in" type="a{sv}"/><arg direction="in" type="i"/>
    <arg direction="out" type="u"/>
  </method>
  <method name="CloseNotification"><arg direction="in" type="u"/></method>
  <method name="GetCapabilities"><arg direction="out" type="as"/></method>
  <method name="GetServerInformation">
    <arg direction="out" type="s"/><arg direction="out" type="s"/>
    <arg direction="out" type="s"/><arg direction="out" type="s"/>
  </method>
  <signal name="NotificationClosed"><arg type="u"/><arg type="u"/></signal>
  <signal name="ActionInvoked"><arg type="u"/><arg type="s"/></signal>
</interface>
</node>"""


def append_event(payload):
    with open(EVENTS_PATH, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(payload) + "\n")


def unpack_hints(hints):
    out = {}
    for key, value in hints.items():
        try:
            out[key] = value.unpack()
        except Exception:  # noqa: BLE001
            out[key] = repr(value)
    return out


def on_method(conn, sender, path, iface, method, params, inv):
    global next_id
    args = params.unpack() if params is not None else ()
    if method == "Notify":
        app_name, replaces_id, app_icon, summary, body, actions, hints, expire_timeout = args
        notif_id = next_id
        next_id += 1
        append_event({
            "event": "Notify",
            "id": notif_id,
            "app_name": app_name,
            "replaces_id": replaces_id,
            "app_icon": app_icon,
            "summary": summary,
            "body": body,
            "actions": list(actions),
            "hints": unpack_hints(hints),
            "expire_timeout": expire_timeout,
            "unix_ms": int(time.time() * 1000),
        })
        inv.return_value(GLib.Variant("(u)", (notif_id,)))
    elif method == "CloseNotification":
        append_event({"event": "CloseNotification", "id": args[0] if args else 0})
        inv.return_value(None)
    elif method == "GetCapabilities":
        inv.return_value(GLib.Variant("(as)", (["body", "icon-static", "actions"],)))
    elif method == "GetServerInformation":
        inv.return_value(GLib.Variant("(ssss)", ("fake-notif", "ytm-e2e", "1.0", "1.2")))
    else:
        inv.return_value(None)


def main():
    open(EVENTS_PATH, "w", encoding="utf-8").close()
    bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    node = Gio.DBusNodeInfo.new_for_xml(XML)
    bus.register_object("/org/freedesktop/Notifications", node.interfaces[0], on_method, None, None)
    Gio.bus_own_name_on_connection(bus, "org.freedesktop.Notifications", 0, None, None)
    GLib.MainLoop().run()


if __name__ == "__main__":
    main()
