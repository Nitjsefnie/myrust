#!/usr/bin/env python3
"""Writes the instruments that a MySQL server with default options registers, crates/psi/src/*.tsv, and for how many rows its tables have
room, crates/perfschema/src/row_counts.tsv.

The server of mysql_connection.py is asked. NULL is `\\N`.
"""

import pathlib

from mysql_connection import Connection

OUTPUT = pathlib.Path(__file__).resolve().parent.parent / "crates/psi/src"
TABLES = {
    "instruments": "name, enabled, timed, properties, flags, volatility, documentation from performance_schema.setup_instruments",
    "threads": "name, enabled, history, properties, volatility, documentation from performance_schema.setup_threads",
    "loggers": "name, level, description from performance_schema.setup_loggers",
    "meters": "name, frequency, enabled, description from performance_schema.setup_meters",
    "metrics": "name, meter, metric_type, num_type, unit, description from performance_schema.setup_metrics",
}


def main() -> None:
    server = Connection()
    for name, query in TABLES.items():
        rows = server.values(f"select {query}")
        lines = ["\t".join("\\N" if value is None else value.decode() for value in row) + "\n" for row in rows]
        (OUTPUT / f"{name}.tsv").write_text("".join(lines), encoding="utf-8")
    counts = []
    for table, in server.values("select table_name from information_schema.tables where table_schema = 'performance_schema' order by 1"):
        name = (table or b"").decode()
        rows = server.values(f"explain format=traditional select * from performance_schema.{name}")[0][9]
        counts.append(f"{name}\t{(rows or b'0').decode()}\n")
    (OUTPUT.parents[1] / "perfschema/src/row_counts.tsv").write_text("".join(counts), encoding="utf-8")


if __name__ == "__main__":
    main()
