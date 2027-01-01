#!/usr/bin/env python3
"""Runs files of statements on MySQL and writes how each ended: crates/sql/tests/dml.tsv, groups.tsv, subqueries.tsv.

Usage: dml_cases.py OUTPUT STATEMENTS...
The server is that of mysql_connection.py. The statements of a file end with `;` and see a session of their own, without the binary log, as
in the test: with it DELETE takes the rows one by one, which orders a MEMORY table in another way.
A line of OUTPUT has the statement and its answer: the error, the rows, or what an OK packet tells, which is rows changed, insert id,
warnings and text.
"""
import pathlib
import re
import sys

from mysql_connection import Connection, length_encoded, text_values


def statements(text: str) -> list[str]:
    """Splits at each `;` that is in no string."""
    found = re.findall(r"""(?:[^;'"`]|'(?:[^'\\]|\\.|'')*'|"(?:[^"\\]|\\.|"")*"|`[^`]*`)+""", text)
    return [one for one in (" ".join(part.split()) for part in found) if one]


def escaped(value: bytes | None) -> str:
    """A value without what parts lines and columns."""
    if value is None:
        return "NULL"
    text = value.decode(errors="replace").replace("\\", "\\\\").replace("\t", "\\t").replace("\n", "\\n")
    return f"'{text}'"


def answer(connection: Connection, statement: str) -> str:
    """How the server answers, as text."""
    connection.write(b"\x03" + statement.encode())
    first = connection.read()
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


def main() -> None:
    """Every file in a session."""
    output, *files = sys.argv[1:]
    with open(output, "w", encoding="utf-8") as out:
        for name in files:
            connection = Connection()
            connection.write(b"\x03SET sql_log_bin = 0")
            connection.read()
            print("-- new session", "", sep="\t", file=out)
            for statement in statements(pathlib.Path(name).read_text(encoding="utf-8")):
                print(statement, answer(connection, statement), sep="\t", file=out)


main()
