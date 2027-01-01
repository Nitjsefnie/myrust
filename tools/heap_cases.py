"""Runs random operations on MEMORY tables of a MySQL server, as cases for the tests of crate `heap`.

Usage: heap_cases.py OUTPUT   (the server: see mysql_connection.py)

A table begins with `C`, the types of its columns c0 (a number that names the row), c1, …, `K`, its keys, and `H`, max_heap_table_size. Then
come operations with the server's answer last: an error, or the numbers of the rows in their order. `I`: INSERT of these values. `U`: the
row, a column and its new value. `D`: DELETE of a row. `X`: DELETE by a key. `Q`: rows with the values of a key. `G`: rows of a range of the
first column of a key, or all, up or down. `P`: how many rows EXPLAIN guesses in a range. `S`: a scan of the table. `Z`: rows, bytes of
data, of indexes and of deleted rows, and the next AUTO_INCREMENT. `E`: DELETE of all rows. `F`: every value of every row.
"""

import random
import sys

from mysql_connection import Connection

VALUES = {
    "tinyint": "-3 -1 0 1 2 3 5 100", "smallint unsigned": "0 1 2 3 700 65535", "mediumint": "-70000 -1 0 1 2 70000",
    "int": "-9 -1 0 1 2 3 4 70000", "int unsigned": "0 1 2 3 4000000000", "bigint": "-5000000000 -1 0 1 2 9223372036854775807",
    "float": "-1.5 0 0.25 1 2.5", "double": "-1.5 0 0.25 1 1e100", "decimal(9,3)": "-1.5 0 0.125 1 200.75", "year": "1999 2000 2001 2024",
    "date": "2023-12-31 2024-01-01 2024-02-29", "time(3)": "-01:00:00 00:00:01 10:11:12.500", "datetime": "2024-01-01 2024-02-29",
    "char(3) character set latin1": "a A b ab abc B", "char(4) character set utf8mb4": "a A ä abcd b AB ß ss",
    "varchar(5) character set utf8mb4": "a A ä abcde abcd b AB ß ss", "varchar(300) character set latin1": "a A b abc abd ABC z",
    "varchar(6) character set utf8mb4 collate utf8mb4_bin": "a A ä abcde abcd", "varbinary(6)": "a A abc abd", "binary(3)": "aab AAB abc",
    "varchar(5) character set utf8mb3": "a b B abcde abcd ABCDE", "bit(5)": "\x01 \x02 \x1f", "enum('x','y','z')": "x y z", "set('p','q')": "p q p,q",
}  # fmt: skip
SEED = 7
TABLES = 60
OPERATIONS = 220


def quoted(value: str | None) -> str:
    """A literal."""
    return "NULL" if value is None else f"'{value}'"


class Case:
    """A table and what happens to it."""

    engine = "MEMORY"
    algorithms = ["HASH", "BTREE"]
    auto_keys = ["KEY a c1 USING HASH", "UNIQUE a c1 USING BTREE"]
    values = VALUES
    operations = OPERATIONS

    def __init__(self, connection: Connection, rng: random.Random) -> None:
        self.connection = connection
        self.rng = rng
        self.types = ["int not null", *rng.sample(list(self.values), rng.randint(2, 6))]
        self.nullable = [False, *(rng.random() < 0.5 for _ in self.types[1:])]
        self.auto = rng.random() < 0.3
        if self.auto:
            self.types[1], self.nullable[1] = rng.choice(["int", "smallint unsigned", "bigint", "tinyint"]), False
        self.keys = [self.random_key(i) for i in range(rng.randint(1, 3))]
        if self.auto:
            self.keys.append(rng.choice(self.auto_keys))
        self.heap_size = rng.choice([16384, 65536, 16777216])
        self.next_id = 0
        self.ids: list[int] = []
        self.lines: list[str] = []
        columns = [t if n or t.endswith("not null") else f"{t} not null" for t, n in zip(self.types, self.nullable)]
        if self.auto:
            columns[1] += " auto_increment"
        self.lines.append("\t".join(["C", *columns]))
        self.lines.append("\t".join(["K", *self.keys]))
        self.lines.append(f"H\t{self.heap_size}")
        parts = [f"c{i} {c}" for i, c in enumerate(columns)]
        for key in self.keys:
            kind, name, rest = key.split(" ", 2)
            parts.append(f"{'UNIQUE ' if kind == 'UNIQUE' else ''}KEY {name}({rest.replace(' USING', ') USING')}")
        connection.run(f"SET max_heap_table_size={self.heap_size}", "DROP TABLE IF EXISTS t")
        connection.run(f"CREATE TABLE t({','.join(parts)}) ENGINE={self.engine} {self.options()}")

    def options(self) -> str:
        """Options of the table, and the line that says so."""
        return ""

    def part(self, column: int) -> str:
        """A column in a key, now and then with a prefix."""
        return f"c{column}{'(2)' if 'char' in self.types[column] and self.rng.random() < 0.3 else ''}"

    def random_key(self, number: int) -> str:
        """One of one or two columns."""
        columns = self.rng.sample(range(1, len(self.types)), self.rng.randint(1, 2))
        parts = [self.part(c) for c in columns]
        kind = self.rng.choice(["UNIQUE", "KEY", "KEY"])
        return f"{kind} k{number} {','.join(parts)} USING {self.rng.choice(self.algorithms)}"

    def value(self, column: int) -> str | None:
        """A value that fits."""
        if self.nullable[column] and self.rng.random() < 0.2:
            return None
        if self.auto and column == 1:
            return self.rng.choice(["0", "0", "0", str(self.rng.randint(1, 120))])
        return self.rng.choice(self.values[self.types[column]].split(" "))

    def literal(self, column: int, value: str | None) -> str:
        """A value for a column: bits as a number, since the server compares them as numbers."""
        return str(ord(value)) if value and self.types[column].startswith("bit") else quoted(value)

    def numbers(self, sql: str) -> str:
        """The rows of a query by c0."""
        return ",".join((row[0] or b"").decode() for row in self.connection.values(sql))

    def key_condition(self, key: str) -> tuple[str, list[str | None]]:
        """Equality with values of all columns of a key."""
        columns = [int(part.split("(")[0][1:]) for part in key.split(" ")[2].split(",")]
        values = [self.value(c) for c in columns]
        return " AND ".join(f"c{c} <=> {self.literal(c, v)}" for c, v in zip(columns, values)), values

    def is_used(self, key: str, sql: str) -> str:
        """The guessed number of rows if the server reads by this key, or nothing."""
        plan = self.connection.values(f"EXPLAIN FORMAT=TRADITIONAL {sql}")[0]
        used = plan[6] == key.split(" ")[1].encode() and plan[4] != b"ALL"
        return (plan[9] or b"").decode() if used else ""

    def insert(self) -> None:
        """`I`"""
        row = [str(self.next_id), *(self.value(c) for c in range(1, len(self.types)))]
        answer = self.connection.query(f"INSERT INTO t VALUES({','.join(self.literal(c, v) for c, v in enumerate(row))})").error
        self.lines.append("\t".join(["I", "|".join("NULL" if v is None else v for v in row), answer]))
        if not answer:
            self.ids.append(self.next_id)
        self.next_id += 1

    def change(self) -> None:
        """`U` or `D`"""
        row = self.rng.choice(self.ids)
        if self.rng.random() < 0.6:
            column = self.rng.randrange(1, len(self.types))
            value = self.value(column)
            answer = self.connection.query(f"UPDATE t SET c{column}={self.literal(column, value)} WHERE c0={row}").error
            self.lines.append("\t".join(["U", str(row), str(column), "NULL" if value is None else value, answer]))
        else:
            answer = self.connection.query(f"DELETE FROM t WHERE c0={row}").error
            self.lines.append(f"D\t{row}\t{answer}")
            if answer:
                print(answer, self.lines[:3], self.lines[-3:])
            else:
                self.ids.remove(row)

    def by_key(self) -> None:
        """`Q` or `X`"""
        key = self.rng.choice(self.keys)
        name = key.split(" ")[1]
        condition, values = self.key_condition(key)
        query = f"SELECT c0 FROM t FORCE INDEX({name}) WHERE {condition}"
        if not self.is_used(key, query):
            return
        text = "|".join("NULL" if v is None else v for v in values)
        found = self.numbers(query)
        if self.rng.random() < 0.15 and "HASH" in key:
            self.connection.run(f"DELETE FROM t USING t FORCE INDEX({name}) WHERE {condition}")
            self.ids = [i for i in self.ids if str(i) not in found.split(",")]
            self.lines.append(f"X\t{name}\t{text}")
        else:
            self.lines.append(f"Q\t{name}\t{text}\t{found}")

    def ranges(self) -> None:
        """`G` and `P`"""
        key = self.rng.choice(self.keys)
        name, first = key.split(" ")[1], key.split(" ")[2].split(",")[0]
        if "BTREE" not in key or "(" in first:
            return
        value = self.value(int(first[1:])) or self.values[self.types[int(first[1:])]].split(" ", maxsplit=1)[0]
        # ENUM and SET are compared as text, which is not the order of the index.
        named = self.types[int(first[1:])].startswith(("enum", "set"))
        operator = "all" if named else self.rng.choice([">=", ">", "<=", "<", "all"])
        order = self.rng.choice(["", " DESC"])
        where = "" if operator == "all" else f"WHERE {first} {operator} {self.literal(int(first[1:]), value)}"
        query = f"SELECT c0 FROM t FORCE INDEX({name}) {where} ORDER BY {first}{order}"
        if self.is_used(key, query):
            self.lines.append(f"G\t{name}\t{value}\t{operator}\t{order.strip()}\t{self.numbers(query)}")
        unique = key.startswith("UNIQUE") and "," not in key and not self.nullable[int(first[1:])]
        if unique and operator in (">=", "<"):
            # Not FORCE INDEX: the server would not ask the engine.
            rows = self.is_used(key, f"SELECT * FROM t USE INDEX({name}) {where}")
            if rows:
                self.lines.append(f"P\t{name}\t{value}\t{operator}\t{rows}")

    def look(self) -> None:
        """`S` or `Z`"""
        self.lines.append(f"S\t{self.numbers('SELECT c0 FROM t IGNORE INDEX(' + ','.join(k.split(' ')[1] for k in self.keys) + ')')}")
        status = self.connection.values("SHOW TABLE STATUS LIKE 't'")[0]
        numbers = [(status[i] or b"-").decode() for i in (4, 6, 8, 9, 10)]
        self.lines.append(f"Z\t{' '.join(numbers)}")

    def run(self) -> list[str]:
        """All operations."""
        for _ in range(self.operations):
            chosen = self.rng.random()
            if chosen < 0.45 or not self.ids:
                self.insert()
            elif chosen < 0.7:
                self.change()
            elif chosen < 0.82:
                self.by_key()
            elif chosen < 0.93:
                self.ranges()
            elif chosen < 0.995:
                self.look()
            else:
                self.connection.run("DELETE FROM t")
                self.lines.append("E")
                self.ids = []
        rows = self.connection.values("SELECT * FROM t")
        self.lines.append("\t".join(["F", *("|".join((v or b"NULL").decode() if v != b"" else "" for v in row) for row in rows)]))
        return self.lines


def main() -> None:
    """All tables."""
    rng = random.Random(SEED)
    connection = Connection()
    connection.run("CREATE DATABASE IF NOT EXISTS core", "USE core", "SET NAMES utf8mb4", "SET sql_mode='', sql_log_bin=0", "SET time_zone='+01:00'")
    connection.run("SET information_schema_stats_expiry=0")
    lines = [line for _ in range(TABLES) for line in Case(connection, rng).run()]
    connection.run("DROP TABLE t")
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        out.write("\n".join(lines) + "\n")
    print(len(lines), "lines")


if __name__ == "__main__":
    main()
