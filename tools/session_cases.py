#!/usr/bin/env python3
"""Runs statements of several sessions on MySQL and writes how each ended, in place: crates/mysqld/tests/{innodb,privileges}.tsv and,
from a server whose log may be reset, binlog.tsv.

Usage: session_cases.py FILE
The server is that of mysql_connection.py. A line of FILE has a step and, after a tab, its answer, which is written anew:
  == TEXT    a new case: new sessions, in the database `innodb_s`, with InnoDB as the default engine
  N: SQL     session N runs the statement
  N> SQL     session N begins it: the answer, or that it waits
  N?         whether it still waits
  N<         the answer of what waited
  N@USER     session N is a new one of USER, who has no password, without a database
  N=USER DB  session N changes its user by COM_CHANGE_USER, with an empty password, and its database, which may be left out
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
        patience = 0.5 if kind in ">?" else 60
        if not select.select([connection.socket], [], [], patience)[0]:
            return WAITS
        text = re.sub(r"(@'?)172\.[\d.]+", r"\1localhost", answer(connection))
        return NUMBERS.sub("", text).replace(self.uuid, "UUID")

    def close(self) -> None:
        """They all go."""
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
