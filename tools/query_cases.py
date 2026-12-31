#!/usr/bin/env python3
"""Writes random queries over MEMORY tables with MySQL's answers.

Usage: tools/query_cases.py GROUP OUT.tsv [SEED]

A line is a letter and its values, parted by tabs: `T` name, columns, keys (the columns parted by `;`): a table begins; `R` its name and a row;
`F` all rows are there; `Q` a query; then what it gives: `C` cost and Handler_read_% (first, key, last, next, prev, rnd, rnd_next),
`E` the error, `A` a row, `W` a warning, `X` a line of EXPLAIN FORMAT=TRADITIONAL, `Y` the
one of FORMAT=TREE. NULL is written `\\N`."""

import random
import sys

from mysql_connection import Connection

VALUES = {
    "int": ["0", "1", "2", "3", "4", "5", "7", "-1", "100"],
    "int not null": ["0", "1", "2", "3", "4", "5", "7", "9", "12"],
    "bigint unsigned": ["0", "1", "2", "3", "18446744073709551615", "5"],
    "varchar(10)": ["", "a", "A", "b", "ab", "abc", "1", "2x", "B ", "zz"],
    "char(4) not null": ["", "a", "b", "bc", "1", "3", "zz"],
    "decimal(6,2)": ["0", "1", "1.50", "2", "3", "-7.25", "100"],
    "double": ["0", "1", "1.5", "2", "3", "-7.25"],
    "date": ["2020-01-01", "2020-01-02", "2021-12-31", "1999-05-05"],
    "datetime": ["2020-01-01 00:00:00", "2020-01-02 10:00:00", "2021-12-31 23:59:59"],
    "enum('x','y','z')": ["x", "y", "z"],
}
NUMBERS = ("int", "bigint", "decimal", "double")
READS = "Handler_read_first Handler_read_key Handler_read_last Handler_read_next Handler_read_prev Handler_read_rnd Handler_read_rnd_next".split()


def shown(value: bytes | None) -> str:
    """A value in the file."""
    return "\\N" if value is None else value.decode(errors="replace").replace("\\", "\\\\").replace("\n", "\\n").replace("\t", "\\t")


class Case:
    """Some tables, and queries over them."""

    def __init__(self, connection: Connection, rng: random.Random, group: str) -> None:
        self.connection, self.rng, self.group = connection, rng, group
        self.lines: list[str] = []
        self.tables: dict[str, list[str]] = {}
        for number in range(1, 2 if group in ("scan", "group", "range") else 4):
            self.make_table(f"t{number}")
        self.lines.append("F")

    def make_table(self, name: str) -> None:
        """CREATE TABLE and INSERT"""
        rng = self.rng
        types = ["int not null", *(rng.choice(list(VALUES)) for _ in range(rng.randint(2, 4)))]
        keys = []
        unique = rng.random() < 0.6
        if unique:
            keys.append(f"PRIMARY c0{rng.choice(['', ' USING BTREE'])}")
        for number in range(rng.randint(0, 3)):
            parts = ",".join(f"c{i}" for i in rng.sample(range(len(types)), rng.choice([1, 1, 2])))
            keys.append(f"KEY k{number} {parts} USING {rng.choice(['HASH', 'BTREE', 'BTREE'])}")
        create = [f"c{i} {t}" for i, t in enumerate(types)]
        for key in keys:
            kind, rest = key.split(" ", 1)
            head = "PRIMARY KEY" if kind == "PRIMARY" else f"KEY {rest.split(' ')[0]}"
            rest = rest if kind == "PRIMARY" else rest.split(" ", 1)[1]
            columns, *using = rest.split(" USING ")
            create.append(f"{head} ({columns}){''.join(' USING ' + u for u in using)}")
        self.connection.run(f"DROP TABLE IF EXISTS {name}", f"CREATE TABLE {name} ({', '.join(create)}) ENGINE=MEMORY")
        self.lines.append("\t".join(["T", name, ";".join(types), ";".join(keys)]))
        self.tables[name] = types
        count = rng.choice([0, 1, 3, 8, 20, 40, 150] if self.group in ("scan", "group") else [0, 1, 2, 5, 9, 9, 15, 30])
        for number in range(count):
            row = [str(number if unique else rng.randint(0, 12))]
            for column in types[1:]:
                row.append("\\N" if "not null" not in column and rng.random() < 0.15 else rng.choice(VALUES[column]))
            self.connection.run(f"INSERT INTO {name} VALUES ({','.join('NULL' if v == chr(92) + 'N' else repr(v) for v in row)})")
            self.lines.append("\t".join(["R", name, *row]))

    def column(self, tables: list[str]) -> tuple[str, str]:
        """A column and its type."""
        table = self.rng.choice(tables)
        number = self.rng.randrange(len(self.tables[table]))
        return f"{table}.c{number}", self.tables[table][number]

    def constant(self, column_type: str) -> str:
        """A literal for a comparison with such a column."""
        value = self.rng.choice(VALUES[column_type])
        return value if column_type.startswith(NUMBERS) else repr(value)

    def operand(self, tables: list[str]) -> str:
        """Something of a select list."""
        column, column_type = self.column(tables)
        if column_type.startswith(NUMBERS) and self.rng.random() < 0.3:
            return f"{column}{self.rng.choice(['+1', '*2', '-' + column])}"
        return column

    def condition(self, tables: list[str], depth: int = 0) -> str:
        """A condition over these tables."""
        rng = self.rng
        chosen = rng.random()
        if depth < 2 and chosen < 0.45:
            operator = " AND " if rng.random() < 0.7 else " OR "
            return "(" + operator.join(self.condition(tables, depth + 1) for _ in range(rng.choice([2, 2, 3]))) + ")"
        column, column_type = self.column(tables)
        if chosen < 0.55 and len(tables) > 1:
            other, _ = self.column(tables)
            return f"{column} = {other}"
        if chosen < 0.62:
            return f"{column} IS {rng.choice(['', 'NOT '])}NULL"
        if chosen < 0.68:
            return f"{column} BETWEEN {self.constant(column_type)} AND {self.constant(column_type)}"
        if chosen < 0.74:
            return f"{column} IN ({', '.join(self.constant(column_type) for _ in range(rng.randint(1, 3)))})"
        if chosen < 0.77:
            return f"NOT {column} {rng.choice(['=', '<'])} {self.constant(column_type)}"
        if chosen < 0.8:
            other, _ = self.column(tables)
            return f"{column} {rng.choice(['<', '<=>', '<>'])} {other}"
        return f"{column} {rng.choice(['=', '=', '=', '<', '>', '<=', '>=', '<>'])} {self.constant(column_type)}"

    def aggregate(self, tables: list[str]) -> str:
        """An aggregate function."""
        operand = self.operand(tables)
        name = self.rng.choice(["COUNT(*)", "COUNT", "SUM", "MIN", "MAX", "AVG", "COUNT(DISTINCT"])
        return name if name.endswith("*)") else f"{name} {operand})" if "(" in name else f"{name}({operand})"

    def limit(self) -> str:
        """LIMIT, sometimes."""
        return self.rng.choice(["", "", "", " LIMIT 3", " LIMIT 2,4", " LIMIT 0", " LIMIT 1"])

    def scan(self) -> str:
        """One table without GROUP BY and ORDER BY."""
        where = f" WHERE {self.condition(['t1'])}" if self.rng.random() < 0.7 else ""
        if self.rng.random() < 0.5:
            having = f" HAVING COUNT(*) > {self.rng.randint(0, 3)}" if self.rng.random() < 0.2 else ""
            items = [self.aggregate(["t1"]) for _ in range(self.rng.randint(1, 3))]
            if self.rng.random() < 0.3:
                items.append(self.operand(["t1"]))
            return f"SELECT {', '.join(items)} FROM t1{where}{having}{self.limit()}"
        items = ["*"] if self.rng.random() < 0.3 else [self.operand(["t1"]) for _ in range(self.rng.randint(1, 3))]
        return f"SELECT {', '.join(items)} FROM t1{where}{self.limit()}"

    def tail(self, tables: list[str]) -> str:
        """A select list, and what stands behind WHERE: the head, `FROM` and the tail, parted by a tab."""
        rng = self.rng
        order = ""
        grouped = rng.random() < 0.5
        if grouped:
            keys = [self.operand(tables) for _ in range(rng.choice([1, 1, 2]))]
            items = [*keys, *(self.aggregate(tables) for _ in range(rng.randint(0, 2)))]
            having = f" HAVING COUNT(*) > {rng.randint(0, 3)}" if rng.random() < 0.2 else ""
            group = f" GROUP BY {', '.join(keys)}{having}"
        else:
            items, group = [self.operand(tables) for _ in range(rng.randint(1, 3))], ""
        if rng.random() < 0.6:
            order = " ORDER BY " + ", ".join(f"{o}{rng.choice(['', ' DESC'])}" for o in rng.sample(items, rng.randint(1, min(2, len(items)))))
        distinct = "DISTINCT " if rng.random() < 0.25 else ""
        return f"SELECT {distinct}{', '.join(items)}\t{group}{order}{self.limit()}"

    def grouped(self) -> str:
        """One table with GROUP BY, ORDER BY, DISTINCT."""
        where = f" WHERE {self.condition(['t1'])}" if self.rng.random() < 0.5 else ""
        return self.tail(["t1"]).replace("\t", f" FROM t1{where}")

    def join(self, plain: bool) -> str:
        """Two or three tables; `plain`: without GROUP BY and ORDER BY."""
        rng = self.rng
        tables = rng.sample(["t1", "t2", "t3"], rng.choice([2, 2, 3]))
        text = tables[0]
        kinds = rng.choice([[", ", " JOIN "], [" JOIN ", " LEFT JOIN "]])
        for i, table in enumerate(tables[1:], 1):
            kind = rng.choice(kinds)
            text += f"{kind}{table}"
            if kind == ", ":
                continue
            (left, _), (right, _) = self.column(tables[:i]), self.column([table])
            more = f" AND {self.condition(tables[:i + 1], 1)}" if rng.random() < 0.3 else ""
            text += f" ON {left} = {right}{more}"
        where = f" WHERE {self.condition(tables)}" if rng.random() < 0.6 else ""
        if plain:
            items = [self.operand(tables) for _ in range(rng.randint(1, 3))]
            if rng.random() < 0.2:
                items = [self.aggregate(tables)]
            return f"SELECT {', '.join(items)} FROM {text}{where}{self.limit()}"
        return self.tail(tables).replace("\t", f" FROM {text}{where}")

    def subquery(self) -> str:
        """IN, ANY, ALL, EXISTS or a scalar subquery in WHERE or in the select list."""
        rng = self.rng
        (left, _), (inner, _) = self.column(["t1"]), self.column(["t2"])
        inner_where = f" WHERE {self.condition(['t2', 't1'] if rng.random() < 0.3 else ['t2'], 1)}" if rng.random() < 0.7 else ""
        comparison = rng.choice(["=", "<", ">", "<=", ">=", "<>"])
        predicate = rng.choice([
            f"{left} IN (SELECT {inner} FROM t2{inner_where})",
            f"{left} NOT IN (SELECT {inner} FROM t2{inner_where})",
            f"{left} {comparison} ANY (SELECT {inner} FROM t2{inner_where})",
            f"{left} {comparison} ALL (SELECT {inner} FROM t2{inner_where})",
            f"{rng.choice(['', 'NOT '])}EXISTS (SELECT 1 FROM t2{inner_where})",
            f"{left} {comparison} (SELECT {rng.choice(['MIN', 'MAX', 'COUNT'])}({inner}) FROM t2{inner_where})",
        ])
        items = f"t1.c0, {self.operand(['t1'])}"
        if rng.random() < 0.3:
            return f"SELECT {items}, {predicate} FROM t1"
        more = f" AND {self.condition(['t1'], 1)}" if rng.random() < 0.3 else ""
        return f"SELECT {items} FROM t1 WHERE {predicate}{more}"

    def union(self) -> str:
        """A set operation, a derived table, or one in the other."""
        rng = self.rng
        width = rng.randint(1, 3)

        def select(table: str) -> str:
            where = f" WHERE {self.condition([table], 1)}" if rng.random() < 0.5 else ""
            return f"SELECT {', '.join(self.operand([table]) + f' AS x{i}' for i in range(width))} FROM {table}{where}"

        text = select(rng.choice(["t1", "t2", "t3"]))
        for _ in range(rng.choice([0, 1, 1, 2])):
            operation = rng.choice(["UNION", "UNION", "UNION ALL", "UNION ALL", "INTERSECT", "EXCEPT"])
            text += f" {operation} {select(rng.choice(['t1', 't2', 't3']))}"
        order = f" ORDER BY {', '.join(f'x{i}' for i in range(width))}" if rng.random() < 0.6 else ""
        if rng.random() < 0.5:
            return f"{text}{order}{self.limit()}"
        where = f" WHERE d.x0 {rng.choice(['IS NOT NULL', '> 1', '= 2'])}" if rng.random() < 0.4 else ""
        if rng.random() < 0.3:
            return f"SELECT COUNT(*), MIN(d.x0) FROM ({text}) AS d{where}"
        join = " JOIN t1 ON d.x0 = t1.c0" if rng.random() < 0.3 else ""
        return f"SELECT d.* FROM ({text}) AS d{join}{where}{order.replace('x', 'd.x')}"

    def query(self) -> str:
        """A query of the group."""
        if self.group == "union":
            return self.union()
        if self.group == "subquery":
            return self.subquery()
        if self.group == "scan":
            return self.scan()
        if self.group == "group":
            return self.grouped()
        return self.join(self.group == "join")

    def ask(self, sql: str) -> None:
        """The query and its answer."""
        connection = self.connection
        connection.run("FLUSH STATUS")
        result = connection.query(sql)
        warnings = [] if result.error else connection.values("SHOW WARNINGS")
        status = {(r[0] or b"").decode(): (r[1] or b"").decode() for r in connection.values("SHOW STATUS")
                  if (r[0] or b"").startswith((b"Handler_read", b"Last_query_cost"))}
        self.lines.append(f"Q\t{sql}")
        self.lines.append("\t".join(["C", status["Last_query_cost"], *(status[name] for name in READS)]))
        if result.error:
            self.lines.append(f"E\t{result.error}")
            return
        for row in result.rows:
            self.lines.append("\t".join(["A", *map(shown, values(row))]))
        for warning in warnings:
            self.lines.append("\t".join(["W", *map(shown, warning)]))
        for letter, style in (("X", "TRADITIONAL"), ("Y", "TREE")):
            for row in connection.values(f"EXPLAIN FORMAT={style} {sql}"):
                self.lines.append("\t".join([letter, *map(shown, row)]))


def values(packet: bytes) -> list[bytes | None]:
    """The values of a row."""
    found: list[bytes | None] = []
    at = 0
    while at < len(packet):
        length = packet[at]
        at += 1
        if length == 251:
            found.append(None)
            continue
        if length >= 252:
            size = {252: 2, 253: 3, 254: 8}[length]
            length = int.from_bytes(packet[at:at + size], "little")
            at += size
        found.append(packet[at:at + length])
        at += length
    return found


def main() -> None:
    """All cases of a group."""
    group, out = sys.argv[1:3]
    rng = random.Random(int(sys.argv[3]) if len(sys.argv) > 3 else 1)
    connection = Connection()
    connection.run("CREATE DATABASE IF NOT EXISTS executor", "USE executor", "SET NAMES utf8mb4", "SET sql_mode='', time_zone='+00:00'")
    lines = []
    for _ in range(30 if group in ("scan", "group") else 45):
        case = Case(connection, rng, group)
        for _ in range(20):
            case.ask(case.query())
        lines += case.lines
    with open(out, "w", encoding="utf-8") as file:
        file.write("\n".join(lines) + "\n")
    print(len(lines), "lines")


if __name__ == "__main__":
    main()
