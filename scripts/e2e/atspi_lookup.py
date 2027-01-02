#!/usr/bin/env python3
"""Best-effort AT-SPI control lookup by accessible name.

AccessKit on Linux exposes egui controls through the same AT-SPI tree when the
app enables accessibility, so this helper is tried before coordinate clicks.
When the AT-SPI typelib or a11y bus is unavailable it reports that honestly and
the driver falls back to window-relative coordinates.
"""
import json
import sys


def unavailable(reason: str) -> None:
    print(json.dumps({"available": False, "found": False, "reason": reason}))


def main() -> int:
    try:
        import gi
        gi.require_version("Atspi", "2.0")
        from gi.repository import Atspi
    except Exception as error:  # noqa: BLE001 - any import/typelib failure means fallback
        unavailable(f"AT-SPI unavailable: {error}")
        return 0

    name = None
    role_filter = None
    if "--probe" not in sys.argv:
        if "--name" in sys.argv:
            name = sys.argv[sys.argv.index("--name") + 1]
        if "--role" in sys.argv:
            role_filter = sys.argv[sys.argv.index("--role") + 1]

    try:
        desktop = Atspi.get_desktop(0)
    except Exception as error:  # noqa: BLE001
        unavailable(f"AT-SPI desktop unavailable: {error}")
        return 0

    if "--probe" in sys.argv:
        print(json.dumps({"available": True, "found": False, "reason": "AT-SPI desktop reachable"}))
        return 0

    match = None

    def visit(node, depth: int = 0):
        nonlocal match
        if match is not None or depth > 12:
            return
        try:
            node_name = node.get_name() or ""
            node_role = node.get_role_name() or ""
        except Exception:  # noqa: BLE001
            return
        if name and name.lower() in node_name.lower() and (
            not role_filter or role_filter.lower() in node_role.lower()
        ):
            try:
                ext = node.get_extents(Atspi.CoordType.SCREEN)
                if ext.width > 0 and ext.height > 0:
                    match = {
                        "name": node_name,
                        "role": node_role,
                        "x": ext.x,
                        "y": ext.y,
                        "width": ext.width,
                        "height": ext.height,
                    }
                    return
            except Exception:  # noqa: BLE001
                pass
        try:
            count = node.get_child_count()
        except Exception:  # noqa: BLE001
            return
        for index in range(min(count, 200)):
            try:
                child = node.get_child_at_index(index)
            except Exception:  # noqa: BLE001
                continue
            if child is not None:
                visit(child, depth + 1)

    for i in range(desktop.get_child_count()):
        try:
            app = desktop.get_child_at_index(i)
        except Exception:  # noqa: BLE001
            continue
        if app is not None:
            visit(app)

    print(json.dumps({"available": True, "found": match is not None, "match": match}))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
