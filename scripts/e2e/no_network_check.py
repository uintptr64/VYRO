#!/usr/bin/env python3
"""Refuse to run the Premium proof unless this namespace has no route out.

Run inside run_premium.sh's bwrap namespace before the app starts. The
namespace must contain only loopback and must not reach a public address.
"""
from __future__ import annotations

import errno
import socket
import sys
from pathlib import Path


def fail(message: str) -> None:
    print(f"premium sandbox check failed: {message}", file=sys.stderr, flush=True)
    raise SystemExit(1)


def main() -> int:
    try:
        route_lines = Path("/proc/net/route").read_text(encoding="ascii").splitlines()
    except OSError as error:
        fail(f"cannot read /proc/net/route: {error}")
    routes = [line for line in route_lines[1:] if line.strip()]
    if routes:
        fail(f"IPv4 routes exist: {routes[:3]!r}")

    try:
        dev_lines = Path("/proc/net/dev").read_text(encoding="ascii").splitlines()
    except OSError as error:
        fail(f"cannot read /proc/net/dev: {error}")
    devices = [line.split(":", 1)[0].strip() for line in dev_lines[2:] if line.strip()]
    if any(name != "lo" for name in devices):
        fail(f"non-loopback network devices exist: {devices!r}")

    for family, address in (
        (socket.AF_INET, ("1.1.1.1", 443)),
        (socket.AF_INET6, ("2606:4700:4700::1111", 443)),
    ):
        sock = socket.socket(family, socket.SOCK_STREAM)
        sock.setblocking(False)
        try:
            result = sock.connect_ex(address)
        except OSError as error:
            result = error.errno or errno.EIO
        finally:
            sock.close()
        if result not in (errno.ENETUNREACH, errno.EHOSTUNREACH, errno.ENETDOWN,
                          errno.EACCES, errno.EPERM):
            fail(f"route to {address[0]}: {errno.errorcode.get(result, result)}")

    # The fake API server needs loopback; make sure it works in this namespace.
    server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        server.bind(("127.0.0.1", 0))
        server.listen(1)
        port = server.getsockname()[1]
        client = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        client.settimeout(2.0)
        try:
            if client.connect_ex(("127.0.0.1", port)) != 0:
                fail("loopback connect failed")
        finally:
            client.close()
    except OSError as error:
        fail(f"loopback unavailable: {error}")
    finally:
        server.close()

    print("premium sandbox: no route out; loopback only", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
