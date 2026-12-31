#!/usr/bin/env python3
"""Writes crates/session/tests/sql_time.tsv: what a running MySQL makes of values cast to DATETIME, DATE and TIME.

Usage: sql_time_cases.py OUTPUT MYSQL_CLIENT_COMMAND...
A line is SQL mode (its place in MODES), type and text of the value, type wanted, result, warnings ("level code text", behind each other
with " | "). A string is written as character set and bytes in hexadecimal.
"""
import itertools
import subprocess
import sys

MODES = ("", "NO_ZERO_DATE,NO_ZERO_IN_DATE", "ALLOW_INVALID_DATES,TIME_TRUNCATE_FRACTIONAL")
TARGETS = ("DATETIME(6)", "DATE", "TIME(6)")
STRINGS = (
    "", " ", "abc", "0", "10", "101", "20010203", "010203", "20010203040506", "20010203040506.1234567", "2001-02-03",
    "2001-2-3 4:5:6", "2001-02-03 04:05:06.999999999", "9999-12-31 23:59:59.9999999", "2001-02-29", "2001-02-31 10:00:00",
    "2001-00-10", "2001-10-00", "0000-00-00", "0000-00-00 00:00:00", "0000-01-01", "2001-13-01", "2001-12-32", "69-01-01",
    "70-01-01", "2001-02-03 24:00:00", "2001-02-03 10:60:00", "2001-02-03T04:05:06", "2001/02/03", "2001.02.03 04-05-06",
    "2001-02-03\t04:05:06", "2001-02-03  04:05:06", " 2001-02-03", "2001-02-03 ", "2001-02-03@04:05:06", "2001-02-03 04:05:06 x",
    "2001-02-03x", "2001-02-03 04:05:06+02:00", "2001-02-03 04:05:06.5-14:00", "2001-02-03 04:05:06+15:00",
    "2001-00-03 04:05:06+02:00", "0000-01-01 00:00:00+14:00", "9999-12-31 23:00:00-05:00", "10:20:30", "-10:20:30.5", "1 10:20:30",
    "838:59:59", "838:59:59.5", "839:00:00", "-839:00:00", "10:60:00", "10:20", "10:20:30.1234567", "10:20:30 ", "10:20:30x",
    "1:2:3", "-0:0:0", "-", "-20010203040506", "102030", "106030", "1e5", "99999999999", "4294967296", "12.34", "2001-02-03 04:05:06a\n",
)
CHARSETS = (
    ("utf8mb4", "2001-02-03 é€😀"), ("latin1", "10:20:30 é"), ("ucs2", "2001-02-03"), ("utf16le", "10:20:30.5"), ("utf32", "2001-02-03 10:11:12 x"),
    ("binary", "2001-02-03 é"), ("utf8mb4", "é"), ("ucs2", "x"),
)
NUMBERS = (
    "0", "1", "100", "101", "691231", "700101", "991231", "991232", "1000101", "20010203", "20010229", "20010200", "20011301",
    "20010203040506", "20010203246060", "99991231235959", "100000000000000", "-1", "-20010203", "102030", "8385959", "8386000",
    "-8385959", "-8390000", "106000", "1060", "9223372036854775807",
)
FRACTIONS = (".0", ".5", ".123456789", ".9999999")
TIMES = ("00:00:00", "10:20:30.5", "24:00:00", "-01:00:00.25", "838:59:59", "-838:59:59")
SETUP = "SET NAMES utf8mb4, time_zone = '+05:30', timestamp = 1700000000.654321;\n"


def values():
    """(type, text for the file, SQL) of every value."""
    for text in STRINGS:
        yield "utf8mb4", text.encode().hex(), f"_utf8mb4 x'{text.encode().hex()}'"
    codecs = {"utf8mb4": "utf-8", "binary": "utf-8", "ucs2": "utf-16-be", "utf16le": "utf-16-le", "utf32": "utf-32-be"}
    for charset, text in CHARSETS:
        data = text.encode(codecs.get(charset, charset)).hex()
        yield charset, data, f"_{charset} x'{data}'"
    for i, text in enumerate(NUMBERS):
        yield "int", text, text
        fraction = text + FRACTIONS[i % 4]
        yield "decimal", fraction, fraction
        yield "double", fraction, fraction + "e0"
    for text in TIMES:
        yield "time", text, f"TIME'{text}'"


def main():
    """Asks MySQL and writes the file."""
    cases = list(itertools.product(range(len(MODES)), values(), TARGETS))
    cases = [c for c in cases if c[1][0] != "time" or (c[0] == 0 and c[2] != TARGETS[2])]
    sql = [SETUP]
    for number, (mode, value, target) in enumerate(cases):
        sql.append(f"SET sql_mode = '{MODES[mode]}'; SELECT '#{number}'; SELECT 'v', CAST({value[2]} AS {target}); SHOW WARNINGS;\n")
    answer = subprocess.run(
        [*sys.argv[2:], "-N", "-B", "--force"], input="".join(sql).encode(), stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, check=False
    ).stdout.decode()
    blocks = [b.splitlines() for b in answer.split("#")[1:]]
    if len(blocks) != len(cases):
        sys.exit(f"{len(blocks)} answers to {len(cases)} questions")
    first = {}
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        for (mode, value, target), (_, *lines) in zip(cases, blocks):
            result = "error"
            if lines and lines[0].startswith("v\t"):
                result = lines.pop(0)[2:]
            warnings = " | ".join(w.replace("\t", " ") for w in lines if "\t1287\t" not in w)  # deprecated character set
            if first.setdefault((value, target), (result, warnings)) == (result, warnings) and mode:
                continue
            print(mode, value[0], value[1], target, result, warnings, sep="\t", file=out)
    print(f"{len(cases)} cases")


if __name__ == "__main__":
    main()
