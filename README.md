# myrust

A MySQL 9.7 compatible database server in Rust, ported from the MySQL Community Server's source. The aim: stop MySQL, start myrust on the same data directory, and no client can tell,
except that it needs less time and memory.

**State: begun on 31 December 2026.** The score is the share of MySQL's own test suite (`mysql-test`) that passes, unchanged, out of the tests that MySQL itself passes in the same setup.
It is measured every day:

<!-- score -->
No test runs yet: MySQL's test runner first makes a data directory, which needs `CREATE TABLE`.
<!-- /score -->

What there is so far:

- The `mysql` client connects over TCP, the Unix socket and compressed, and logs in; the names, types and lengths of the columns, warnings and errors are MySQL's.
- `CREATE`, `ALTER`, `DROP`, `RENAME` and `TRUNCATE` of databases and tables work, with the engines MEMORY, CSV and BLACKHOLE. `INSERT`, `REPLACE`, `LOAD DATA`, `UPDATE` and `DELETE` change them, of several tables too; prepared statements work, in SQL and in the binary protocol.
- `SELECT` reads tables with joins, `GROUP BY`, `ORDER BY`, `DISTINCT`, subqueries, derived tables and `UNION`, by plans that are chosen with MySQL's costs. Views, `SHOW` and `information_schema` are there; window functions are missing.
- More than 300 functions, user variables and `SET` of all system variables.
- All of MySQL's grammar is in the parser, with the same 5,867 states; of the 236,229 statements of `mysql-test` it answers all but 65 as MySQL does.
- InnoDB: tablespaces that MySQL wrote are read, row for row, and MySQL accepts the trees that myrust writes; after a crash each recovers the other's redo log to the same pages. SQL does not reach it yet.
- 182 of the 286 collations compare, sort and hash as MySQL's library does; decimals, dates and times, time zones and the values of columns do too.

## Licence

GPL-2.0-only, the licence of the MySQL Community Server this is ported from. See [LICENSE](LICENSE) and [NOTICE](NOTICE).

MySQL is a trademark of Oracle Corporation. This project is not made, endorsed or supported by Oracle.
