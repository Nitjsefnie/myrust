"""Asks a MySQL server how much memory temporary tables of the engine TempTable take, as cases for the tests of crate `temptable`.

Usage: temptable_cases.py OUTPUT   (the server: see mysql_connection.py)

A line has the kind of the query (`G`: SELECT c0, …, COUNT(*) GROUP BY c0; `D`: SELECT DISTINCT of all columns), the number of rows, the least
tmp_table_size with which the table does not go to disk, and the types of the columns c1, …. c0 is an INT NOT NULL with the number of the row; the
other values follow from it: a text of `(row * 7 + column) % limit` letters x, a number that is the row, and NULL in every fifth row, if it can be.
"""

import random
import sys

from mysql_connection import Connection

TYPES = {
    "varchar(20) character set latin1": 21, "varchar(300) character set utf8mb4": 301, "blob": 900, "varbinary(9)": 10, "bigint": 0, "smallint": 0,
    "char(30) character set utf8mb4": 0, "double": 0,
}  # fmt: skip
CASES = 34


def value(sql_type: str, row: int, column: int, nullable: bool) -> str:
    """The value of a column in a row."""
    if nullable and row % 5 == 4:
        return "NULL"
    limit = TYPES[sql_type]
    return f"'{'x' * ((row * 7 + column) % limit)}'" if limit else str(row)


def goes_to_disk(connection: Connection, sql: str, size: int) -> bool:
    """Whether the query makes a table on disk with this limit."""
    connection.run(f"SET tmp_table_size={size}")
    before = connection.values("SHOW STATUS LIKE 'Created_tmp_disk_tables'")[0][1]
    connection.values(sql)
    return connection.values("SHOW STATUS LIKE 'Created_tmp_disk_tables'")[0][1] != before


def main() -> None:
    """All cases."""
    rng = random.Random(1)
    connection = Connection()
    connection.run("CREATE DATABASE IF NOT EXISTS core", "USE core", "SET sql_log_bin=0", "SET internal_tmp_mem_storage_engine=TempTable")
    lines = []
    for case in range(CASES):
        types = rng.sample(list(TYPES), rng.randint(0, 4))
        nullable = [rng.random() < 0.5 for _ in types]
        rows = [2, 7, 100, 1031, 1032, 2180, 5000][case % 7] if case < 14 else rng.randint(2, 3000)
        columns = "".join(f", c{i + 1} {t}{'' if n else ' NOT NULL'}" for i, (t, n) in enumerate(zip(types, nullable)))
        connection.run("DROP TABLE IF EXISTS r", f"CREATE TABLE r(c0 INT NOT NULL{columns}) ENGINE=MyISAM")
        values = [f"({','.join([str(r), *(value(t, r, i + 1, n) for i, (t, n) in enumerate(zip(types, nullable)))])})" for r in range(rows)]
        for start in range(0, rows, 1000):
            connection.run(f"INSERT INTO r VALUES {','.join(values[start:start + 1000])}")
        kind = "D" if case % 3 == 2 else "G"
        names = ",".join(f"c{i}" for i in range(len(types) + 1))
        if kind == "G":
            connection.run("SET sql_mode=''")
        sql = f"SELECT DISTINCT {names} FROM r" if kind == "D" else f"SELECT {names}, COUNT(*) FROM r GROUP BY c0"
        low, high = 1024, 1 << 26
        while low < high:
            middle = (low + high) // 2
            if goes_to_disk(connection, sql, middle):
                low = middle + 1
            else:
                high = middle
        lines.append("\t".join([kind, str(rows), str(low), *(f"{t}{'' if n else ' not null'}" for t, n in zip(types, nullable))]))
    connection.run("DROP TABLE r")
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        out.write("\n".join(lines) + "\n")
    print(len(lines), "lines")


if __name__ == "__main__":
    main()
