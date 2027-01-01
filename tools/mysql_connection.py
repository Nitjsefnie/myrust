"""A small client of a MySQL server that shows the packets themselves, for the scripts that make cases.

The server is at 127.0.0.1, port MYRUST_MYSQL_PORT (33970); root has no password.
"""

import os
import socket
from typing import NamedTuple


class Result(NamedTuple):
    """What a statement answered: the packets of a result set, or how it ended."""

    columns: list[bytes]
    rows: list[bytes]
    error: str
    """`1062 text`, or nothing."""
    warnings: int


def length_encoded(packet: bytes, at: int) -> tuple[int | None, int]:
    """A length and where it ends; `None` is NULL."""
    first = packet[at]
    if first < 251:
        return first, at + 1
    if first == 251:
        return None, at + 1
    size = {252: 2, 253: 3, 254: 8}[first]
    return int.from_bytes(packet[at + 1:at + 1 + size], "little"), at + 1 + size


def text_values(packet: bytes) -> list[bytes | None]:
    """The values of a row of the text protocol."""
    values: list[bytes | None] = []
    at = 0
    while at < len(packet):
        size, at = length_encoded(packet, at)
        values.append(None if size is None else packet[at:at + size])
        at += size or 0
    return values


class Connection:
    """A session without a default database, of an account that has no password."""

    def __init__(self, user: str = "root") -> None:
        self.socket = socket.create_connection(("127.0.0.1", int(os.environ.get("MYRUST_MYSQL_PORT", "33970"))))
        self.input = self.socket.makefile("rb")
        self.last_eof = b""
        self.read()
        # LONG_PASSWORD, LONG_FLAG, LOCAL_FILES, PROTOCOL_41, TRANSACTIONS, SECURE_CONNECTION, PLUGIN_AUTH
        flags = 1 | 4 | 0x80 | 0x200 | 0x2000 | 0x8000 | 0x80000
        hello = flags.to_bytes(4, "little") + (1 << 30).to_bytes(4, "little") + bytes([255]) + bytes(23)
        self.write(hello + user.encode() + b"\0\0" + b"caching_sha2_password\0", 1)
        answer = self.read()
        while answer[0] not in (0, 255):
            answer = self.read()
        assert answer[0] == 0, answer

    def change_user(self, user: str, database: str) -> None:
        """COM_CHANGE_USER to an account that has no password. Its answer is not read."""
        names = user.encode() + b"\0\0" + database.encode() + b"\0"
        self.write(b"\x11" + names + (255).to_bytes(2, "little") + b"caching_sha2_password\0")
        request = self.read()
        assert request[0] == 254, request
        self.write(b"", 2)

    def read(self) -> bytes:
        """A packet."""
        packet = b""
        while True:
            head = self.input.read(4)
            size = int.from_bytes(head[:3], "little")
            packet += self.input.read(size)
            if size < 0xFFFFFF:
                return packet

    def write(self, packet: bytes, number: int = 0) -> None:
        """Sends a packet."""
        self.socket.sendall(len(packet).to_bytes(3, "little") + bytes([number]) + packet)

    def packets(self) -> list[bytes]:
        """The packets up to the next EOF."""
        found = []
        while True:
            packet = self.read()
            if packet[0] == 254 and len(packet) < 9:
                self.last_eof = packet
                return found
            found.append(packet)
            if packet[0] == 255:
                return found

    def answer(self) -> Result:
        """Reads what comes back of a statement."""
        first = self.read()
        if first[0] == 255:
            return Result([], [], f"{int.from_bytes(first[1:3], 'little')} {first[9:].decode(errors='replace')}", 0)
        if first[0] == 0:
            _, at = length_encoded(first, 1)
            _, at = length_encoded(first, at)
            return Result([], [], "", int.from_bytes(first[at + 2:at + 4], "little"))
        columns = self.packets()
        rows = self.packets()
        error = ""
        if rows and rows[-1][0] == 255:
            failed = rows.pop()
            error = f"{int.from_bytes(failed[1:3], 'little')} {failed[9:].decode(errors='replace')}"
        return Result(columns, rows, error, int.from_bytes(self.last_eof[1:3], "little"))

    def query(self, sql: str) -> Result:
        """COM_QUERY"""
        self.write(b"\x03" + sql.encode())
        return self.answer()

    def run(self, *statements: str) -> None:
        """Statements that have to succeed."""
        for sql in statements:
            result = self.query(sql)
            assert not result.error, (result.error, sql[:200])

    def values(self, sql: str) -> list[list[bytes | None]]:
        """The rows of a query."""
        result = self.query(sql)
        assert not result.error, (result.error, sql[:200])
        return [text_values(row) for row in result.rows]

    def prepared(self, sql: str) -> Result:
        """The statement by COM_STMT_PREPARE and COM_STMT_EXECUTE, without parameters."""
        self.write(b"\x16" + sql.encode())
        answer = self.read()
        assert answer[0] == 0, answer
        if int.from_bytes(answer[5:7], "little"):
            self.packets()
        self.write(b"\x17" + answer[1:5] + b"\0" + (1).to_bytes(4, "little"))
        result = self.answer()
        self.write(b"\x19" + answer[1:5])
        return result
