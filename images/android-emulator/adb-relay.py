#!/usr/bin/python3
"""Relays adb clients to the emulator's own adb port, authorizing for them.

    adb-relay LISTEN_PORT DEVICE_PORT

A Google Play system image is a release build: its adb asks every client to
sign a token and trusts only the key in ~/.android, which belongs to this
container. The relay signs the token with that key, so an agent runs a plain
`adb connect` with its own adb and key. Handing out the container's adb server
instead, as the TV image does, would end `adb reverse` and `adb forward` in
the container rather than on the agent's machine.

Whoever reaches LISTEN_PORT controls the device, as with an image whose adb
asks for no authorization.
"""

import os
import socket
import struct
import subprocess
import sys
import threading

HEADER = struct.Struct("<6I")  # command, arg0, arg1, length, checksum, magic
CNXN = 0x4E584E43
AUTH = 0x48545541
AUTH_TOKEN = 1
AUTH_SIGNATURE = 2
# The packets of a handshake are far smaller; a longer one is not adb.
MAX_HANDSHAKE_DATA = 256 * 1024
HANDSHAKE_SECONDS = 20
KEY = os.path.expanduser("~/.android/adbkey")


def receive(sock, size):
    data = b""
    while len(data) < size:
        part = sock.recv(size - len(data))
        if not part:
            raise ConnectionError("closed during the handshake")
        data += part
    return data


def read_packet(sock):
    header = receive(sock, HEADER.size)
    command, arg0, _, length, _, magic = HEADER.unpack(header)
    if magic != command ^ 0xFFFFFFFF or length > MAX_HANDSHAKE_DATA:
        raise ConnectionError("not an adb packet")
    data = receive(sock, length)
    return command, arg0, data, header + data


def sign(token):
    """The token is signed as if it were a SHA-1 digest (PKCS #1 v1.5)."""
    return subprocess.run(
        ["openssl", "pkeyutl", "-sign", "-inkey", KEY, "-pkeyopt", "digest:sha1"],
        input=token,
        stdout=subprocess.PIPE,
        check=True,
        timeout=HANDSHAKE_SECONDS,
    ).stdout


def handshake(client, device):
    command, _, _, hello = read_packet(client)
    if command != CNXN:
        raise ConnectionError("the client did not open with CNXN")
    device.sendall(hello)
    command, arg0, data, reply = read_packet(device)
    if command == AUTH and arg0 == AUTH_TOKEN:
        signature = sign(data)
        header = HEADER.pack(
            AUTH, AUTH_SIGNATURE, 0, len(signature), sum(signature), AUTH ^ 0xFFFFFFFF
        )
        device.sendall(header + signature)
        command, _, _, reply = read_packet(device)
    if command != CNXN:
        raise ConnectionError("the device refused the container's key")
    client.sendall(reply)


def pump(source, target):
    try:
        while data := source.recv(256 * 1024):
            target.sendall(data)
    except OSError:
        pass
    # Either side gone ends both directions.
    for sock in (source, target):
        try:
            sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass


def serve(client, device_port):
    try:
        with client, socket.create_connection(("127.0.0.1", device_port)) as device:
            for sock in (client, device):
                sock.settimeout(HANDSHAKE_SECONDS)
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            handshake(client, device)
            for sock in (client, device):
                sock.settimeout(None)
                # An agent that vanishes must not hold its connection forever.
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_KEEPALIVE, 1)
            back = threading.Thread(target=pump, args=(device, client), daemon=True)
            back.start()
            pump(client, device)
            back.join()
    except (OSError, subprocess.SubprocessError) as error:
        print(f"adb relay: {error}", file=sys.stderr, flush=True)


def main():
    listen_port, device_port = int(sys.argv[1]), int(sys.argv[2])
    with socket.create_server(("", listen_port)) as listener:
        while True:
            client, _ = listener.accept()
            threading.Thread(target=serve, args=(client, device_port), daemon=True).start()


if __name__ == "__main__":
    main()
