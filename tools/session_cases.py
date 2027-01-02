#!/usr/bin/env python3
"""Runs statements of several sessions on MySQL and writes how each ended, in place: crates/mysqld/tests/{innodb,privileges}.tsv and,
from a server whose log may be reset, binlog.tsv, or whose components may go, components.tsv.

Usage: session_cases.py FILE
The server is that of mysql_connection.py. A line of FILE has a step and, after a tab, its answer, which is written anew:
  == TEXT    a new case: new sessions, in the database `innodb_s`, with InnoDB as the default engine
  N: SQL     session N runs the statement
  N> SQL     session N begins it: the answer, or that it waits
  N?         whether it still waits
  N<         the answer of what waited
  N@USER     session N is a new one of USER, who has no password, without a database
  N=USER DB  session N changes its user by COM_CHANGE_USER, with an empty password, and its database, which may be left out
  N% SQL     session N prepares the statement and executes it with the wish for a cursor: that it has one, or the rows
  N# P,P SQL session N prepares the statement and executes it with parameters, each the type and the value of the protocol in hexadecimal
             digits: the rows
  N+ ID K    session N fetches K rows of statement ID, counted from 1: the rows in hexadecimal digits, and whether there are more
  N- ID      session N resets statement ID
  N! ID      session N closes statement ID, which has no answer
`$N` in a statement is the number of session N's connection; the host of a client is `localhost` in every answer.
The file of a LOAD DATA LOCAL INFILE holds its own name; it is sent in pieces of three bytes.
What an answer looks like is told in dml_cases.py.
"""
import pathlib
import re
import select
import sys

from mysql_connection import Connection, length_encoded, text_values

WAITS = "waits"
NUMBERS = re.compile(r"(?<=xid=)\d+|(?<=table_id: )\d+")
"""What no two servers have the same; their UUIDs are written `UUID`."""


def escaped(value: bytes | None) -> str:
    """A value without what parts lines and columns."""
    if value is None:
        return "NULL"
    text = value.decode(errors="replace").replace("\\", "\\\\").replace("\t", "\\t").replace("\n", "\\n")
    return f"'{text}'"


def answer(connection: Connection) -> str:
    """How the server answers, as text."""
    first = connection.read()
    if not first:
        return "gone"
    if first[0] == 251:
        number = 1
        for part in (*(first[at:at + 3] for at in range(1, len(first), 3)), b""):
            number += 1
            connection.write(part, number % 256)
        return answer(connection)
    if first[0] == 255:
        return f"{int.from_bytes(first[1:3], 'little')} {escaped(first[9:])}"
    if first[0] == 0:
        changed, at = length_encoded(first, 1)
        insert_id, at = length_encoded(first, at)
        warnings = int.from_bytes(first[at + 2:at + 4], "little")
        text = text_values(first[at + 4:]) or [b""]
        return f"OK {changed} {insert_id} {warnings} {escaped(text[0])}"
    connection.packets()
    rows = connection.packets()
    if rows and rows[-1][0] == 255:
        failed = rows.pop()
        return f"{int.from_bytes(failed[1:3], 'little')} {escaped(failed[9:])}"
    return "".join(f"({','.join(map(escaped, text_values(row)))})" for row in rows) or "no rows"


def binary_rows(connection: Connection) -> str:
    """The rows of the binary protocol, and whether a cursor has more of them."""
    rows = connection.packets()
    if rows and rows[-1][0] == 255:
        return f"{int.from_bytes(rows[-1][1:3], 'little')} {escaped(rows[-1][9:])}"
    return "".join(row.hex() + " " for row in rows) + ("end" if connection.last_eof[3] & 128 else "more")


def execute(connection: Connection, sql: str, *, cursor: bool, params: list[bytes]) -> str:
    """COM_STMT_PREPARE, and COM_STMT_EXECUTE that asks for a cursor or has parameters, each a type and a value."""
    connection.write(b"\x16" + sql.encode())
    first = connection.read()
    if first[0] == 0:
        for at in (5, 7):
            if first[at:at + 2] != b"\0\0":
                connection.packets()
        packet = b"\x17" + first[1:5] + bytes([cursor]) + (1).to_bytes(4, "little")
        if params:
            packet += bytes((len(params) + 7) // 8) + b"\1"
            packet += b"".join(bytes([p[0], 0]) for p in params) + b"".join(p[1:] for p in params)
        connection.write(packet)
        first = connection.read()
        if first[0] == 0:
            return "OK"
    if first[0] != 255:
        columns = connection.packets()
        if not columns or columns[-1][0] != 255:
            return "cursor" if connection.last_eof[3] & 64 else binary_rows(connection)
        first = columns[-1]
    return f"{int.from_bytes(first[1:3], 'little')} {escaped(first[9:])}"


class Sessions:
    """The sessions of a case, each made when it is named first."""

    def __init__(self) -> None:
        self.open: dict[str, tuple[Connection, str]] = {}
        self.uuid = (Connection().values("SELECT @@server_uuid")[0][0] or b"").decode()

    def get(self, name: str) -> tuple[Connection, str]:
        """A session and the number of its connection."""
        if name not in self.open:
            connection = Connection()
            number = (connection.values("SELECT CONNECTION_ID()")[0][0] or b"").decode()
            connection.run("USE innodb_s", "SET SESSION default_storage_engine = InnoDB")
            self.open[name] = (connection, number)
        return self.open[name]

    def step(self, line: str) -> str:
        """Takes a step and says what came of it."""
        kind, sql = line[1], line[2:].strip()
        if kind == "@":
            self.open[line[0]] = Connection(sql), ""
            return "connected"
        connection, _ = self.get(line[0])
        if kind in ":>":
            sql = re.sub(r"\$(\d)", lambda found: self.get(found[1])[1], sql)
            connection.write(b"\x03" + sql.encode())
        if kind == "=":
            user, _, database = sql.partition(" ")
            connection.change_user(user, database)
        if kind == "%":
            return execute(connection, sql, cursor=True, params=[])
        if kind == "#":
            params, _, sql = sql.partition(" ")
            return execute(connection, sql, cursor=False, params=[bytes.fromhex(p) for p in params.split(",")])
        if kind in "+-!":
            command = {"+": 28, "-": 26, "!": 25}[kind]
            connection.write(bytes([command]) + b"".join(int(n).to_bytes(4, "little") for n in sql.split()))
            if kind == "!":
                return "closed"
            if kind == "+":
                return binary_rows(connection)
        patience = 0.5 if kind in ">?" else 60
        if not select.select([connection.socket], [], [], patience)[0]:
            return WAITS
        text = re.sub(r"(@'?)172\.[\d.]+", r"\1localhost", answer(connection))
        return NUMBERS.sub("", text).replace(self.uuid, "UUID")

    def close(self) -> None:
        """All go."""
        for connection, _ in self.open.values():
            connection.socket.close()
        self.open.clear()


def main() -> None:
    """Every case of the file."""
    path = pathlib.Path(sys.argv[1])
    Connection().run("DROP DATABASE IF EXISTS innodb_s", "CREATE DATABASE innodb_s")
    sessions = Sessions()
    done = []
    for line in path.read_text(encoding="utf-8").splitlines():
        step = line.split("\t")[0]
        if step.startswith("=="):
            sessions.close()
            done.append(step)
        else:
            done.append(f"{step}\t{sessions.step(step)}")
            assert step[1] in ">?" or not done[-1].endswith(WAITS), (len(done), step)
    sessions.close()
    Connection().run("DROP DATABASE innodb_s")
    path.write_text("".join(line + "\n" for line in done), encoding="utf-8")


if __name__ == "__main__":
    main()
