#!/usr/bin/env python3
"""Runs a file of statements on MySQL and writes how each ended: crates/sql/tests/ddl.tsv.

Usage: ddl_cases.py STATEMENTS OUTPUT DATADIR IBD2SDI_COMMAND
DATADIR is the server's data directory here, IBD2SDI_COMMAND (one word or more, quoted) reads the files in it. The server is that of
mysql_connection.py. A line of STATEMENTS is a statement, `#` and a remark, or `sdi DB TABLE`, which asks for the table's description.
A line of OUTPUT has the statement, `OK` or its error, and its conditions; for `sdi` the description. Statements see an empty server, but for
the databases of MySQL itself.
"""
import json
import pathlib
import re
import shlex
import subprocess
import sys

from mysql_connection import Connection


def filename(name: str) -> str:
    """`tablename_to_filename`, for ASCII."""
    return re.sub(r"[^A-Za-z0-9_]", lambda m: f"@{ord(m[0]):04x}", name)


def description(connection: Connection, datadir: pathlib.Path, ibd2sdi: str, schema: str, table: str) -> str:
    """The SDI of a table, which has a file of its own unless it is one of InnoDB."""
    place = datadir / filename(schema)
    if not (place / f"{filename(table)}.ibd").exists():
        files = list(place.glob(f"{table}_*.sdi"))
        if not files:
            return "not there"
        [found] = files
        return json.dumps(json.loads(found.read_text(encoding="utf-8")), ensure_ascii=False, separators=(",", ":"))
    # Without this the file has not got its pages yet.
    connection.run(f"FLUSH TABLES `{schema}`.`{table}` FOR EXPORT", "UNLOCK TABLES")
    command = [*shlex.split(ibd2sdi), "--skip-pretty", "--type=1", f"{place.name}/{filename(table)}.ibd"]
    text = subprocess.run(command, stdout=subprocess.PIPE, check=True).stdout.decode()
    [stored] = re.findall(r'^\s*(\{"mysqld_version_id".*\})\s*$', text, flags=re.M)
    return stored


def main() -> None:
    """Runs all statements in one session."""
    statements, output, datadir, ibd2sdi = sys.argv[1:]
    connection = Connection()
    for [name] in connection.values("SHOW DATABASES"):
        if name and name not in (b"mysql", b"sys", b"information_schema", b"performance_schema"):
            connection.run(f"DROP DATABASE `{name.decode()}`")
    connection.run("SET time_zone = '+00:00'")
    count = 0
    with open(output, "w", encoding="utf-8") as out:
        for line in pathlib.Path(statements).read_text(encoding="utf-8").splitlines():
            if not line or line.startswith("#"):
                continue
            count += 1
            if line.startswith("sdi "):
                _, schema, table = line.split(" ")
                print(line, description(connection, pathlib.Path(datadir), ibd2sdi, schema, table), sep="\t", file=out)
                continue
            error = connection.query(line).error
            conditions = [[(value or b"").decode() for value in row] for row in connection.values("SHOW WARNINGS")]
            print(line, error or "OK", json.dumps(conditions, ensure_ascii=False), sep="\t", file=out)
    print(f"{count} statements")


if __name__ == "__main__":
    main()
