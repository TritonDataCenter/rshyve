#!/usr/bin/env python3
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.

"""Drive firehyve's snapshot verbs over its vsock host socket.

  firehyve-snapshot.py SOCKET verb pause|resume|release|status
  firehyve-snapshot.py SOCKET save DIR [hold|resume|exit]

`save` creates DIR, opens the three files there, sends them with the
`snapshot` line, and on OK renames the manifest into place and syncs
the directory. That rename is the commit: a DIR without manifest.json
is an unfinished save. The node agent does the same steps; this is the
reference and the lab tool.
"""

import os
import socket
import sys

FILES = ("memory.img", "state.json", "manifest.json")


def session(path):
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.connect(path)
    sock.sendall(b"CONTROL\n")
    banner = read_line(sock)
    if banner != "OK control":
        sys.exit(f"no control session: {banner}")
    return sock


def read_line(sock):
    out = bytearray()
    while True:
        b = sock.recv(1)
        if not b:
            raise SystemExit("connection closed")
        if b == b"\n":
            return out.decode()
        out += b


def verb(path, word):
    sock = session(path)
    sock.sendall(word.encode() + b"\n")
    print(read_line(sock))


def save(path, directory, then):
    os.mkdir(directory, 0o700)
    flags = os.O_RDWR | os.O_CREAT | os.O_EXCL
    names = [os.path.join(directory, n) for n in FILES]
    names[2] += ".tmp"
    fds = [os.open(n, flags, 0o600) for n in names]
    try:
        sock = session(path)
        line = f"snapshot {then}\n".encode()
        socket.send_fds(sock, [line], fds)
        answer = read_line(sock)
    finally:
        for fd in fds:
            os.close(fd)
    print(answer)
    if not answer.startswith("OK"):
        sys.exit(1)
    os.rename(names[2], os.path.join(directory, FILES[2]))
    dfd = os.open(directory, os.O_RDONLY)
    try:
        os.fsync(dfd)
    finally:
        os.close(dfd)


def main(argv):
    if len(argv) >= 4 and argv[2] == "verb":
        verb(argv[1], argv[3])
    elif len(argv) in (4, 5) and argv[2] == "save":
        save(argv[1], argv[3], argv[4] if len(argv) == 5 else "hold")
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv)
