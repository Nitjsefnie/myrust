# myrust

A MySQL 9.7 compatible database server in Rust, ported from the MySQL Community Server's source. The aim: stop MySQL, start myrust on the same data directory, and no client can tell,
except that it needs less time and memory.

**State: just begun.** Nothing here runs yet. The score is the share of MySQL's own test suite (`mysql-test`) that passes, out of the tests that MySQL itself passes in the same setup; it will stand
here with every step.

## Licence

GPL-2.0-only, the licence of the MySQL Community Server this is ported from. See [LICENSE](LICENSE) and [NOTICE](NOTICE).

MySQL is a trademark of Oracle Corporation. This project is not made, endorsed or supported by Oracle.
