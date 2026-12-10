#!/usr/bin/env python3
"""Relais jetable : 127.0.0.1:<port>/vscode/* -> socket Unix de code-server.

Retire le préfixe /vscode, conserve Host et Origin, laisse passer les WebSocket.
Aucune authentification : essai local seulement (dsd/sandbox/vscode.md, FR-5).

Usage : relay.py <port> <socket-unix>
"""

import asyncio
import sys

PREFIX = b"/vscode"


async def pipe(reader, writer):
    try:
        while data := await reader.read(65536):
            writer.write(data)
            await writer.drain()
    except (ConnectionError, OSError):
        pass
    finally:
        writer.close()


async def handle(sock, reader, writer):
    try:
        head = await reader.readuntil(b"\r\n\r\n")
    except (asyncio.IncompleteReadError, ConnectionError):
        writer.close()
        return
    lines = head.split(b"\r\n")
    method, target, version = lines[0].split(b" ", 2)
    if not target.startswith(PREFIX + b"/"):
        writer.write(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        await writer.drain()
        writer.close()
        return
    lines[0] = b" ".join([method, target[len(PREFIX):], version])
    # Une requête par connexion hors upgrade : seule la première ligne est réécrite.
    if not any(l.lower().startswith(b"upgrade:") for l in lines):
        lines = [l for l in lines if not l.lower().startswith(b"connection:")]
        lines.insert(1, b"Connection: close")
    up_reader, up_writer = await asyncio.open_unix_connection(sock)
    up_writer.write(b"\r\n".join(lines))
    await asyncio.gather(pipe(reader, up_writer), pipe(up_reader, writer))


async def main():
    port, sock = int(sys.argv[1]), sys.argv[2]
    server = await asyncio.start_server(lambda r, w: handle(sock, r, w), "127.0.0.1", port)
    async with server:
        await server.serve_forever()


asyncio.run(main())
