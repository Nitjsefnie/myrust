# myrust

A MySQL 9.7 compatible database server in Rust, ported from the MySQL Community Server's source. The aim: stop MySQL, start myrust on the same data directory, and no client can tell,
except that it needs less time and memory.

**State: begun on 31 December 2026.** The score is the share of MySQL's own test suite (`mysql-test`) that passes, unchanged, out of the tests that MySQL itself passes in the same setup.
It is measured every day:

<!-- score -->
**3,381 of 6,976** tests pass (48.5%), of the suite `main` 557 of 1,263 (44.1%), on 2027-01-02.

![The score by day](score/chart.svg)
<!-- /score -->

What there is so far:

- The `mysql` client connects over TCP, the Unix socket and compressed, and logs in; the names, types and lengths of the columns, warnings and errors are MySQL's.
- `CREATE`, `ALTER`, `DROP`, `RENAME` and `TRUNCATE` of databases and tables work, with the engines InnoDB, MyISAM, MEMORY, CSV and BLACKHOLE. `INSERT`, `REPLACE`, `LOAD DATA`, `UPDATE` and `DELETE` change them, of several tables too and through views; prepared statements work, in SQL and in the binary protocol.
- InnoDB tables live in MySQL's own files, with the dictionary in `mysql.ibd`. Transactions, savepoints and recovery after a crash work, and MySQL 9.7.4 starts on a data directory that myrust made. Run myrust only on a copy of a directory that matters: [some cases](https://github.com/Nitjsefnie/myrust/issues?q=is%3Aissue+is%3Aopen+label%3Abug) still lose or damage data. Foreign keys, partitions and spatial keys work, these not yet on the globe; full-text keys are missing.
- `SELECT` reads tables with joins, `GROUP BY`, `ORDER BY`, `DISTINCT`, `ROLLUP`, window functions, subqueries, derived tables, `UNION`, recursive `WITH` and `JSON_TABLE`, by plans that are chosen with MySQL's costs; `EXPLAIN` shows them, and those of `UPDATE` and `DELETE`, as a table, a tree or JSON, and `EXPLAIN ANALYZE` measures them. Optimizer hints (`/*+ INDEX(t a) SET_VAR(sort_buffer_size=1M) */`) change them. Views, `SHOW` and `information_schema` are there.
- Stored procedures and functions, cursors, handlers, triggers and events.
- The binary log, with GTIDs. Replication works from and to MySQL 9.7.4, with TLS and without; `mysqlbinlog` reads the log from the file or over a connection, and its output can be applied. Semisynchronous and group replication are missing.
- Accounts, roles and passwords are kept and checked at the login. **Most statements do not check privileges yet: whoever can log in can read and change nearly everything.**
- The type JSON with its functions.
- The spatial types and functions, in the plane and partly on the globe (SRID 4326). `ST_Buffer`, `ST_Transform` and SPATIAL indexes on the globe are missing.
- More than 300 functions, user variables and `SET` of all system variables.
- All of MySQL's grammar is in the parser, with the same 5,867 states; of the 236,229 statements of `mysql-test` it answers all but 7 as MySQL does.
- All of MySQL's character sets are there, and its 286 collations compare, sort and hash as MySQL's library does; decimals, dates and times, time zones and the values of columns do too.

## Licence

GPL-2.0-only, the licence of the MySQL Community Server this is ported from. The crate `x509`, ported from OpenSSL, is under the Apache License 2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).

MySQL is a trademark of Oracle Corporation. This project is not made, endorsed or supported by Oracle.
