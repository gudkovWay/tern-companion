#!/usr/bin/env python3
"""Open a one-time grant on the running broker; no bearer or code on disk."""
import os
from pathlib import Path
import secrets
import socket
import stat
import struct
import sys


def main():
    if len(sys.argv) != 1:
        raise SystemExit('Usage: scripts/pair-open.py')
    output = os.fstat(sys.stdout.fileno())
    if os.getenv('JOURNAL_STREAM') == f'{output.st_dev}:{output.st_ino}' or stat.S_ISSOCK(output.st_mode):
        raise SystemExit('Refusing to print a pairing code to a logging socket')
    path = Path.home() / '.config/tern-companion/control.sock'
    for node, kind, mode in [(path.parent, stat.S_ISDIR, 0o700), (path, stat.S_ISSOCK, 0o600)]:
        meta = node.lstat()
        if not kind(meta.st_mode) or meta.st_uid != os.getuid() or stat.S_IMODE(meta.st_mode) != mode:
            raise SystemExit('Unsafe companion control socket or directory')
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(4)
        conn.connect(str(path))
        creds = conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize('iII'))
        if struct.unpack('iII', creds)[1] != os.getuid():
            raise SystemExit('Unexpected companion UID')
        code = f'{secrets.randbelow(1_000_000):06d}'
        conn.sendall(f'PAIR {code}\n'.encode('ascii'))
        conn.shutdown(socket.SHUT_WR)
        with conn.makefile('rb') as reply:
            if reply.read(4) != b'OK\n':
                raise SystemExit('Pairing request rejected')
    print(f'Pair code: {code[:3]}-{code[3:]}')
    print(f'Pair link: tern://cockpit-pair?code={code}')


if __name__ == '__main__':
    try:
        main()
    except OSError as exc:
        raise SystemExit(f'Companion control unavailable: {exc}') from None
