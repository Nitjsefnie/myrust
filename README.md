# myrust

A MySQL 9.7 compatible database server in Rust, ported from the MySQL Community Server's source. The aim: stop MySQL, start myrust on the same data directory, and no client can tell,
except that it needs less time and memory.

**State: begun on 31 December 2026.** The score is the share of MySQL's own test suite (`mysql-test`) that passes, unchanged, out of the tests that MySQL itself passes in the same setup.
It is measured every day:

<!-- score -->
No test runs yet: MySQL's test runner first makes a data directory, which needs `CREATE TABLE`.
<!-- /score -->

What there is so far:

- The `mysql` client connects over TCP, the Unix socket and compressed, logs in, and runs `SELECT` and `DO` without tables; the names, types and lengths of the columns, warnings and errors are MySQL's.
- All of MySQL's grammar is in the parser, with the same 5,867 states; of the 236,229 statements of `mysql-test` it answers all but 166 as MySQL does. `SELECT` and `DO` become a tree, the others not yet.
- InnoDB: tablespaces that MySQL wrote are read, row for row; after a crash MySQL and myrust recover each other's redo log to the same pages. No table can be written yet.
- 182 of the 286 collations compare, sort and hash as MySQL's library does; decimals, dates and times, time zones and the values of columns do too.

## Licence

GPL-2.0-only, the licence of the MySQL Community Server this is ported from. See [LICENSE](LICENSE) and [NOTICE](NOTICE).

MySQL is a trademark of Oracle Corporation. This project is not made, endorsed or supported by Oracle.
