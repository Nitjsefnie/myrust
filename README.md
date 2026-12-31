# myrust

A MySQL 9.7 compatible database server in Rust, ported from the MySQL Community Server's source. The aim: stop MySQL, start myrust on the same data directory, and no client can tell,
except that it needs less time and memory.

**State: begun on 31 December 2026.** The score is the share of MySQL's own test suite (`mysql-test`) that passes, out of the tests that MySQL itself passes in the same setup; it will
stand here, by day, once statements run. What there is so far:

- The `mysql` client connects over TCP, the Unix socket and compressed, and logs in; every statement is still answered "not supported yet".
- All of MySQL's grammar is in the parser, with the same 5,867 states; it accepts and refuses statements, but makes no tree of them yet.
- InnoDB: tablespaces that MySQL wrote are read, row for row, through a buffer pool of its own; pages it writes are MySQL's, byte for byte.
- 182 of the 286 collations compare, sort and hash as MySQL's library does; decimals, dates and times and time zones do too.

## Licence

GPL-2.0-only, the licence of the MySQL Community Server this is ported from. See [LICENSE](LICENSE) and [NOTICE](NOTICE).

MySQL is a trademark of Oracle Corporation. This project is not made, endorsed or supported by Oracle.
