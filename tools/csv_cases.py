"""Runs random statements on tables of the engine CSV, as cases for the tests of crate `csv`.

Usage: csv_cases.py OUTPUT PREFIX...   (PREFIX runs a command where the server is, e.g. docker exec -i CONTAINER; the server: see mysql_connection.py)

`T`: the types of the columns c0 (a number that names the row), c1, …. `I`: INSERT of values, in hexadecimal. `U`: UPDATE of column c1 of the rows whose
c0 has this rest modulo 5, to this value. `D`: DELETE of the rows with this rest. `F`: the files .CSV and .CSM after FLUSH TABLES, in
hexadecimal. `R`: the rows of a scan by c0.
"""

import random
import subprocess
import sys

from mysql_connection import Connection

VALUES = {
    "varchar(20) character set utf8mb4": ["", "a", 'say "x"', "a,b", "back\\slash", "line\nend", "cr\r", '"', '","', "\\", "ä,ß", "\\n", 'x"'],
    "text character set latin1": ["", "two\n\nlines", 'q"', ",", "tail\\"], "int": ["0", "-5", "70000"], "decimal(9,3)": ["0.000", "-1.500"],
    "double": ["0.25", "1e100"], "datetime": ["2024-02-29 01:02:03"],
    "enum('x','a\"b','z,')": ["x", 'a"b', "z,"],
    "char(5) character set latin1": ["ab", "", ' "'], "bit(5)": ["\x01", "\x1f"], "varbinary(9)": ["\x00\x01\x7f", "a\r\nb"],
}  # fmt: skip
SEED = 2
TABLES = 25


def literal(sql_type: str, value: str) -> str:
    """The value of a column: bytes, or a text."""
    return ("" if sql_type.startswith(("bit", "varbinary")) else "_utf8mb4 ") + f"x'{value.encode().hex()}'"


def main() -> None:
    """All tables."""
    rng = random.Random(SEED)
    connection = Connection()
    connection.run("CREATE DATABASE IF NOT EXISTS core", "USE core", "SET NAMES utf8mb4", "SET sql_mode='', sql_log_bin=0")
    lines = []
    for _ in range(TABLES):
        types = rng.sample(list(VALUES), rng.randint(1, 5))
        connection.run("DROP TABLE IF EXISTS v")
        columns = "".join(f", c{i + 1} {t} NOT NULL" for i, t in enumerate(types))
        connection.run(f"CREATE TABLE v(c0 INT NOT NULL{columns}) ENGINE=CSV")
        lines.append("\t".join(["T", "int not null", *(f"{t} not null" for t in types)]))
        number = 0
        for _ in range(rng.randint(3, 25)):
            chosen = rng.random()
            if chosen < 0.7:
                values = [str(number), *(rng.choice(VALUES[t]) for t in types)]
                literals = ",".join(literal(t, v) for t, v in zip(["", *types], values))
                connection.run(f"INSERT INTO v VALUES ({literals})")
                lines.append("\t".join(["I", *(v.encode().hex() for v in values)]))
                number += 1
            elif chosen < 0.85:
                rest, value = rng.randint(0, 4), rng.choice(VALUES[types[0]])
                connection.run(f"UPDATE v SET c1={literal(types[0], value)} WHERE c0 % 5 = {rest}")
                lines.append(f"U\t{rest}\t{value.encode().hex()}")
            else:
                rest = rng.randint(0, 4)
                connection.run(f"DELETE FROM v WHERE c0 % 5 = {rest}")
                lines.append(f"D\t{rest}")
        lines.append("R\t" + ",".join((row[0] or b"").decode() for row in connection.values("SELECT c0 FROM v")))
        connection.run("FLUSH TABLES v")
        files = [subprocess.run([*sys.argv[2:], "cat", f"/var/lib/mysql/core/v.{e}"], capture_output=True, check=True).stdout.hex() for e in ("CSV", "CSM")]
        lines.append("\t".join(["F", *files]))
    connection.run("DROP TABLE v")
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        out.write("\n".join(lines) + "\n")
    print(len(lines), "lines")


if __name__ == "__main__":
    main()
