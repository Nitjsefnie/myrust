#!/usr/bin/env python3
"""Asks a running MySQL what INSERT ... SELECT leaves in a column of each type: crates/item/tests/save.tsv.

Usage: save_cases.py COLUMNS OUTPUT MYSQL_CLIENT_COMMAND...
COLUMNS is the table that is selected from, as for expression_cases.py. A line is type of the target, SQL mode (MODES), expression, row, errors and
warnings, and the value as text in hexadecimal, `-` where no row was stored.
"""
import subprocess
import sys

from expression_cases import make_table

TARGETS = (
    "tinyint|int unsigned|int not null|bigint|bigint unsigned|decimal(5,2)|decimal(10,2)|decimal(12,1) unsigned|float|double|double not null|year|date"
    "|date not null|time|time(2)|datetime|datetime(3) not null|timestamp|timestamp not null|char(5) character set latin1|varchar(20) character set utf8mb4"
    "|varchar(2) character set utf8mb4|varchar(20) character set latin1 not null|binary(4)|varbinary(10)|text character set utf8mb4"
    "|text character set latin1 not null|bit(9)|bit(4)|enum('a','bb','10') character set utf8mb4|enum('bb','a') character set utf8mb4 not null"
    "|set('a','bb','c') character set latin1|set('c','bb') character set utf8mb4"
).split("|")
EXPRESSIONS = (
    "NULL|0x35|0x414243|x'ffffffffffffffffff'|b''|DEFAULT(dc)|1.255|-1e0|'5'|DATE'2021-02-03'|TIME'25:01:02.345'|TIMESTAMP'2021-02-03 04:05:06.789'|TRUE"
).split("|")
OF_ROWS = "nn + 1|COALESCE(vc)|COALESCE(da)|COALESCE(tm)|COALESCE(dt)|COALESCE(ts, dt)|IFNULL(st, en)|-dc|db / 3|NULLIF(yr, 0)|CAST(vc AS SIGNED)".split("|")
MODES = {"": "", "strict": "STRICT_ALL_TABLES,NO_ZERO_DATE,NO_ZERO_IN_DATE"}


def main():
    """Runs all cases in one session."""
    setup, rows = make_table(sys.argv[1])
    with open(sys.argv[1], encoding="utf-8") as file:
        columns = [line.split("\t")[0] for line in file]
    sources = [(e, row + 1) for e in columns + OF_ROWS for row in range(rows)] + [(e, 1) for e in EXPRESSIONS]
    cases = []
    sql = ["SET NAMES utf8mb4, time_zone = '+00:00', timestamp = 1600000000;", setup]
    for target in TARGETS:
        sql.append(f"SET sql_mode = ''; DROP TABLE IF EXISTS saved; CREATE TABLE saved (c {target}) ENGINE = MyISAM;")
        for name, mode in MODES.items():
            for expression, row in sources:
                sql.append(
                    f"SELECT 'CASE'; SET sql_mode = '{mode}'; INSERT INTO saved SELECT {expression} FROM columns_table WHERE id + 0 = {row}; SHOW WARNINGS;"
                    " SET sql_mode = ''; SELECT 'VALUE', HEX(CAST(c AS BINARY)) FROM saved; TRUNCATE saved;"
                )
                cases.append((target, name, expression, str(row)))
    sql.append("DROP TABLE saved;")
    done = subprocess.run([*sys.argv[3:], "-N", "--batch", "--force"], input="\n".join(sql).encode(), capture_output=True, check=False)
    answers = done.stdout.decode().split("CASE\n")[1:]
    if len(answers) != len(cases):
        sys.exit(f"{len(answers)} answers to {len(cases)} questions")
    with open(sys.argv[2], "w", encoding="utf-8") as out:
        for case, answer in zip(cases, answers):
            lines = [line.split("\t") for line in answer.splitlines()]
            warnings = " | ".join(" ".join(line) for line in lines if line[0] != "VALUE")
            value = next((line[1] for line in lines if line[0] == "VALUE"), "-")
            print(*case, warnings, value, sep="\t", file=out)
    print(f"{len(cases)} cases")


if __name__ == "__main__":
    main()
