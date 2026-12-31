#!/usr/bin/env python3
"""Compares SET and @@ of crates/session with a running MySQL: every variable, both scopes, values of every kind.

Usage: compare_set.py [--only REGEX] [--strict] RUST_PROGRAM MYSQL_CLIENT_COMMAND...
RUST_PROGRAM is the built example `set_cases` of the crate. The server's global settings are changed and put back to their defaults:
give it one of your own, started with --no-defaults. A difference is printed with both answers: conditions, then the value.
What the machine or the start decides is no difference as long as it stays the same.
"""
import re
import subprocess
import sys

# Nobody has that much memory.
HUGE = re.compile("innodb_(buffer_pool_size|log_buffer_size|redo_log_capacity|ddl_buffer_size)|key_.*|table_.*|mandatory_roles")


def literals(kind, low, high, default):
    """The values to try for a variable of this type."""
    yield from ("NULL", "0", "1", "-1", "7", "'x'", "'ON'", "'off'", "''", "1.5", "1.5e0", "TRUE", "18446744073709551615", "'1'")
    if kind in ("Integer", "Numeric") and low and high:
        yield from (low, str(int(low) + 1), str(int(low) - 1), high, str(int(high) + 1), str(int(high) - 1))
        yield from ("1025", "123457", "9223372036854775808")
    elif default:
        quoted = "'" + default.replace("\\", "\\\\").replace("'", "\\'") + "'"
        yield from (quoted, quoted.lower(), quoted[:-1] + ",'", "2", "3")
    yield "DEFAULT"


def ask(command, text):
    """What the program prints for this input."""
    done = subprocess.run(command, input=text.encode(), capture_output=True, check=False)
    if b"panicked" in done.stderr:
        sys.exit(done.stderr.decode())
    return done.stdout.decode(errors="replace")


def main():
    """Makes the cases, asks both, prints what differs."""
    args = sys.argv[1:]
    only, mode = re.compile(""), "STRICT_TRANS_TABLES"
    if args[0] == "--only":
        only, args = re.compile(args[1]), args[2:]
    if args[0] == "--strict":
        mode, args = "STRICT_ALL_TABLES", args[1:]
    mysql = [*args[1:], "--force", "-N", "-B", "--comments"]
    rows = ask(mysql, "SELECT variable_name, variable_scope, data_type, min_value, max_value, "
                      "(SELECT variable_value FROM performance_schema.session_variables s WHERE s.variable_name = m.variable_name) "
                      "FROM performance_schema.variables_metadata m ORDER BY 1")
    cases = []
    for name, _, kind, low, high, default in (row.split("\t") for row in rows.splitlines()):
        if not only.fullmatch(name) and only.pattern:
            continue
        for scope in ("SESSION", "GLOBAL"):
            values = literals(kind, low, high, default)
            cases += [(scope, name, v) for v in values if not (HUGE.fullmatch(name) and v.isdigit() and int(v) > 1 << 30)]
    setup = f"SET sql_mode = '{mode}', optimizer_switch = DEFAULT;\n"
    same = "CAST(CONCAT(@@{0}.{1}) AS BINARY) <=> CAST(@before AS BINARY)"
    one = ("SELECT '#';\nSET @before = CONCAT(@@{0}.{1});\nSET {0} {1} = {2};\nSHOW WARNINGS;\n"
           f"SELECT 'v', IF({same}, '(unchanged)', @@{{0}}.{{1}});\nSET {{0}} {{1}} = DEFAULT;\nSET sql_mode = '{mode}';\n")
    sql = "".join(one.format(*case) for case in cases)
    theirs = ask(mysql, setup + sql).split("#\n")[1:]
    ours = ask([args[0], mode], "".join("\t".join(c) + "\n" for c in cases)).split("#\n")[1:]
    if not len(ours) == len(theirs) == len(cases):
        sys.exit(f"{len(ours)} and {len(theirs)} answers to {len(cases)} cases")
    wrong = [(c, a, b) for c, a, b in zip(cases, ours, theirs) if a != b]
    for (scope, name, value), our, their in wrong:
        print(f"SET {scope} {name} = {value}\n  ours:  {our.strip()!r}\n  MySQL: {their.strip()!r}")
    print(f"{len(wrong)} of {len(cases)} differ, of {len({c[1] for c, _, _ in wrong})} variables")


if __name__ == "__main__":
    main()
