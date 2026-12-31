"""Asks a MySQL server what it stores in a column of each type, and writes the answers as cases for the tests of crate `handler`.

Usage: field_cases.py OUTPUT COMMAND...   (the command runs the client, e.g. mysql -uroot)
"""

import subprocess
import sys

INTEGERS = "tinyint smallint mediumint int bigint".split()
TYPES = (
    INTEGERS
    + [f"{t} unsigned" for t in INTEGERS]
    + "int(7) zerofill|float|double|float(7,2)|double(9,3) unsigned|decimal(10,3)|decimal(5,2) unsigned|decimal(65,30)".split("|")
    + "decimal(8,2) zerofill|year|date|time|time(3)|datetime|datetime(2)|timestamp|timestamp(6)".split("|")
    + "char(5) character set latin1|char(5) character set utf8mb4|varchar(5) character set utf8mb4".split("|")
    + "varchar(300) character set latin1|binary(5)|varbinary(5)|tinyblob|text character set utf8mb4|bit(5)|bit(12)|bit(64)".split("|")
    + "enum('a','bb','10') character set utf8mb4|set('a','bb','c') character set latin1".split("|")
)
STRINGS = (
    "|0|00|0000|1|-1|127|128|-129|255|256|32768|65536|-8388609|16777216|2147483648|4294967296|9223372036854775807|9223372036854775808"
    "|18446744073709551615|18446744073709551616|-9223372036854775809|1.5|2.5|-0.5|0.004|123.456|99999.995|1e3|1e400|abc|12abc| 7 |7 |7  x"
    "|69|70|1901|1900|2155|2156|2024-02-29|2023-02-29|2024-00-10|0000-00-00|2024-02-29 12:34:56.789999|20240229123456|2024/02/29|12:34"
    "|-12:34:56.7899|839:00:00|10:20:30.5+02:00|2024-01-01 10:20:30.5+02:00|2024-03-31 02:30:00|2038-01-19 03:14:08|1970-01-01 00:00:00"
    "|a|A|bb|bb,a|10|x,a|abcde|abcdef|abcde |é|éééééé|😀b"
).split("|")
OTHERS = (
    [("i", n) for n in "0 1 -1 70 100 128 -129 300 2024 65536 101112 20240229 20240229123456 9223372036854775807".split()]
    + [("i", n) for n in "18446744073709551615 -9223372036854775808 839000 4294967296".split()]
    + [("d", n) for n in "0.5 -0.5 1.45 2.500 128.4 99999.995 20240229123456.789 101112.55 -7.0 18446744073709551616.0".split()]
    + [("r", n) for n in "0e0 5e-1 -15e-1 25e-1 1.284e2 1e39 -1e39 1e300 2.0240229e7 9.3e18 1.9e19 1.23456789e5".split()]
    + [("D", "2024-02-29"), ("D", "0000-00-00"), ("T", "12:34:56.7899"), ("T", "-01:02:03"), ("X", "2024-02-29 12:34:56.789999")]
)
HEXES = (
    "|0000803F|0000803F00000040|0000803F0000004000004040|0000803F000000400000404000008040|0000803F00000040000040|010000000200000080000000"
    "|0000803F0000004000008080|0000C07F0000004000004040|000000000000807F00000000|0000803F000000400000C0FF|616263"
).split("|")
MODES = ["", "STRICT_ALL_TABLES", "STRICT_ALL_TABLES,NO_ZERO_DATE,NO_ZERO_IN_DATE", "TIME_TRUNCATE_FRACTIONAL,NO_ZERO_DATE", "STRICT_ALL_TABLES,IGNORE"]
WRITTEN = {"i": "{}", "d": "{}", "r": "{}", "s": "'{}'", "D": "DATE'{}'", "T": "TIME'{}'", "X": "TIMESTAMP'{}'", "h": "x'{}'"}


def main() -> None:
    """Runs all cases in one session. `IGNORE` among the modes means INSERT IGNORE."""
    sql = ["CREATE DATABASE IF NOT EXISTS core; USE core; SET NAMES utf8mb4; SET time_zone='+01:00'; SET timestamp=1709200000;"]
    cases = []
    for sql_type in [*TYPES, "vector(3)"]:
        is_vector = sql_type.startswith("vector")
        sql.append(f"SET sql_mode=''; DROP TABLE IF EXISTS f; CREATE TABLE f(c {sql_type} NOT NULL) ENGINE=MyISAM;")
        for mode in MODES:
            for kind, value in [("h", h) for h in HEXES] if is_vector else [("s", s) for s in STRINGS] + OTHERS:
                if mode in MODES[2:4] and not any(t in sql_type for t in ("date", "time", "year")):
                    continue
                if kind == "D" and value.startswith("0") and "NO_ZERO_DATE" in mode:
                    continue  # no such literal
                literal = WRITTEN[kind].format(value)
                numbers = "'-', '-', '-'" if is_vector else "c|0, c+0e0, CAST(c AS DECIMAL(65,30))"
                select = f"SELECT 'VALUE', HEX(CAST(c AS BINARY)), {numbers} FROM f"
                ignore = "IGNORE" if "IGNORE" in mode else ""
                sql.append(
                    f"SET sql_mode=''; SELECT 'CASE'; SET sql_mode='{mode.removesuffix(',IGNORE')}'; INSERT {ignore} INTO f VALUES({literal}); SHOW WARNINGS;"
                    f" SET sql_mode=''; {select}; TRUNCATE f;"
                )
                cases.append([sql_type, mode, kind, value])
    sql.append("DROP TABLE f;")
    command = [*sys.argv[2:], "-N", "--batch", "--force", "--default-character-set=utf8mb4"]
    done = subprocess.run(command, input="\n".join(sql).encode(), capture_output=True, check=False)
    answers = done.stdout.decode().split("CASE\n")[1:]
    assert len(answers) == len(cases), (len(answers), len(cases), done.stderr[-300:])
    with open(sys.argv[1], "w", encoding="utf-8") as out:
        for case, answer in zip(cases, answers):
            lines = [line.split("\t") for line in answer.splitlines()]
            warnings = " | ".join(" ".join(line) for line in lines if line[0] != "VALUE")
            values = next((line[1:] for line in lines if line[0] == "VALUE"), ["-"])
            values[-1] = values[-1].removesuffix("0" * 30).rstrip("0") if "." in values[-1] else values[-1]
            out.write("\t".join([*case, warnings, *values]) + "\n")
    print(len(cases), "cases")


if __name__ == "__main__":
    main()
