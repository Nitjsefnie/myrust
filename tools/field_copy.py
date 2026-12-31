"""Asks a MySQL server what becomes of values that go from a column to one of another type, as cases for the tests of crate `handler`.

Usage: field_copy.py OUTPUT   (the server: see mysql_connection.py)

`P`: the two types, whether each may be NULL (0, 1), and the values, which INSERT IGNORE puts into the first, by `|` (`NULL` is one). Then twice the
warnings, by ` | `, or the error, and the values as they came out, in hexadecimal: `A` by ALTER TABLE … ALGORITHM=COPY, which goes through
`Copy_field`, and `I` by INSERT … SELECT, which goes through `field_conv`. All with an SQL mode without checks, or `S` with a strict one.
"""

import random
import sys

from field_cases import STRINGS, TYPES
from mysql_connection import Connection

MORE = (
    "varchar(3) character set utf8mb4|varchar(300) character set utf8mb4|char(3) character set utf8mb4|char(8) character set utf8mb4"
    "|char(3) character set latin1|char(8) character set latin1|binary(3)|binary(8)|varchar(3) character set latin1|blob|decimal(12,3)"
    "|enum('bb','a','c','10') character set utf8mb4|enum('a','bb','10') character set latin1|set('a','bb') character set latin1"
    "|datetime(6)|time(6)|text character set latin1|mediumtext character set utf8mb4|tinytext character set utf8mb4|bit(16)"
).split("|")
PAIRS = 1200


def warnings(connection: Connection) -> str:
    """SHOW WARNINGS in one line."""
    found = [[(v or b"").decode() for v in row] for row in connection.values("SHOW WARNINGS")]
    # The new type itself may be deprecated.
    return " | ".join(" ".join(row) for row in found if row[1] != "1681")


def values(connection: Connection) -> str:
    """The values of a table in the order of its rows."""
    rows = connection.values("SELECT HEX(CAST(c AS BINARY)) FROM f2 ORDER BY id")
    return "|".join("NULL" if row[0] is None else row[0].decode() for row in rows)


def main() -> None:
    """Runs all pairs in one session."""
    rng = random.Random(5)
    connection = Connection()
    connection.run("CREATE DATABASE IF NOT EXISTS core", "USE core", "SET NAMES utf8mb4", "SET time_zone='+01:00'", "SET timestamp=1709200000")
    connection.run("SET sql_log_bin=0")
    lines = []
    types = TYPES + MORE
    for number in range(PAIRS):
        source = types[number % len(types)]
        # Every third pair is of one kind, where most ways to copy are.
        near = [t for t in types if t.split("(")[0].split(" ")[0][-4:] == source.split("(")[0].split(" ")[0][-4:]]
        target = rng.choice(near if number % 3 == 0 else types)
        nullable = [rng.random() < 0.5, rng.random() < 0.5]
        strict = rng.random() < 0.2
        inserted: list[str | None] = rng.sample([s for s in STRINGS if "|" not in s], 6)
        if nullable[0]:
            inserted[rng.randrange(6)] = None
        null = ["NULL" if n else "NOT NULL" for n in nullable]
        connection.run("SET sql_mode=''", "DROP TABLE IF EXISTS f1", "DROP TABLE IF EXISTS f2")
        connection.run(f"CREATE TABLE f1(id INT, c {source} {null[0]}) ENGINE=MyISAM", f"CREATE TABLE f2(id INT, c {target} {null[1]}) ENGINE=MyISAM")
        rows = ",".join(f"({i},{'NULL' if v is None else repr(v)})" for i, v in enumerate(inserted))
        connection.run(f"INSERT IGNORE INTO f1 VALUES {rows}")
        lines.append("\t".join(["P", source, target, *(str(int(n)) for n in nullable), "|".join("NULL" if v is None else v for v in inserted)]))
        if strict:
            connection.run("SET sql_mode='STRICT_ALL_TABLES'")
        kind = "S" if strict else ""
        answer = connection.query("INSERT INTO f2 SELECT * FROM f1")
        lines.append("\t".join(["I" + kind, warnings(connection), "" if answer.error else values(connection)]))
        connection.run("DROP TABLE f2", "RENAME TABLE f1 TO f2")
        answer = connection.query(f"ALTER TABLE f2 MODIFY c {target} {null[1]}, ALGORITHM=COPY")
        lines.append("\t".join(["A" + kind, warnings(connection), "" if answer.error else values(connection)]))
    connection.run("SET sql_mode=''", "DROP TABLE f2")
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        out.write("\n".join(lines) + "\n")
    print(len(lines), "lines")


if __name__ == "__main__":
    main()
