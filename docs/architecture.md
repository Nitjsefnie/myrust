# Architecture

What myrust is made of, and why. A decision here holds until this file says otherwise. The source it is ported from is
MySQL Community Server 9.7.4; a path such as `sql/item.cc` means that source tree.

## The rules the rest follows from

1. **A port.** Each Rust module names the C++ file it comes from and keeps its names: `Item_func_abs` is `ItemFuncAbs`,
   `fix_fields` stays `fix_fields`. What MySQL does by accident, a client can see, so it is ported too.
2. **Pointers become numbers.** MySQL's parser, resolver and optimizer work on a graph of objects that point at each other
   and are changed in place. Here every such object lies in an arena that its statement owns, and is named by an index
   (`ItemId`, `TableId`, `QueryBlockId`). Sharing, identity and change in place work as in MySQL, one drop frees the
   whole statement, and none of it needs `unsafe` or a lifetime. *Not taken:* references with a lifetime into an arena
   (a prepared statement would point into itself), and `Rc<RefCell<…>>` (cycles leak, and a borrow error is a crash).
3. **An error is a `Result`.** `my_error()` writes the error into the session's diagnostics area and returns a `Reported`,
   a value of no size that only it can make. A function that MySQL lets return `true` returns `Result<T, Reported>`, so
   an error can neither be lost nor be returned without having been reported. A storage engine returns `HaError`, as
   `HA_ERR_…`.
4. **`unsafe` stands in small modules** that say why: page frames of the buffer pool, memory-mapped files, system calls.

## Crates

Lower ones know nothing of higher ones. A new crate is made where a border is, not where a file gets long.

| Crate | From | What it holds |
|---|---|---|
| `errors` | `share/messages_to_*.txt`, `include/my_base.h` | every error number, SQLSTATE and message, made from MySQL's own files by its build script |
| `error_log` | `sql/log.cc` (the error log), `sql/server_component/log_*.cc` | `log_err!`, MySQL's `LogErr`: filter, buffer until the options are read, the file |
| `mysys` | `mysys/`, `strings/decimal.cc`, `strings/dtoa.cc`, `sql-common/my_time.cc` | decimal, dates and times, number formatting, byte order, checksums, hashes |
| `strings` | `strings/ctype-*.cc` | character sets and collations |
| `json` | `sql-common/json_*.cc` | JSON values, the binary format, paths, schema |
| `gis` | `sql/gis/` | geometries and reference systems |
| `parser` | `sql/sql_yacc.yy`, `sql/sql_lex.cc` (the scanner), `sql/lex.h`, `sql/parse_tree_*.h` | text to parse tree (`PT_*`), no knowledge of tables or sessions |
| `psi` | `include/mysql/psi/`, `storage/perfschema/pfs*.cc` | what the server measures of itself: instruments, what is to be measured, threads, their events and sums; every crate with something to measure is above it |
| `session` | `sql/sql_class.h`, `sql/sql_error.cc`, `sql/sys_vars.cc`, `sql/tztime.cc` | `Thd`, diagnostics area, system and status variables, time zones |
| `auth` | `sql/auth/sql_auth_cache.cc`, `sql/auth/sql_authorization.cc` (the checks), `sql/auth/roles.cc` | accounts, privileges and roles in memory, and the checks that `query`, `item` and `sql` ask |
| `handler` | `sql/field.cc`, `sql/table.h`, `sql/key.cc`, `sql/handler.h`, `sql/sql_tmp_table.cc` | `Field`, the record format, temporary tables without their items, `TableShare`, `Table`, the traits a storage engine implements |
| `filesort` | `sql/filesort.cc`, `sql/uniques.cc` | sorting rows and collecting row positions, in memory and with files; who sorts gives the values |
| `protocol` | `sql/protocol_classic.cc`, `sql-common/net_serv.cc` | packets, result sets, and the trait `Dispatcher`, through which the program hands a statement to the crates above |
| `x509` | OpenSSL, `crypto/x509/x509_vfy.c`, `v3_purp.c` | whether a certificate is good, as OpenSSL says it; under the Apache License 2.0, apart from the rest, as MySQL links OpenSSL |
| `tls` | `sql/ssl_*.cc`, `vio/viossl*.cc`, `sql/auth/sql_authentication.cc` (certificates, RSA) | TLS on a connection of either protocol and on the one from a replica to its source, and the keys and certificates that the server makes |
| `item` | `sql/item*.cc` | `Item`, functions, aggregates |
| `dd` | `sql/dd/` | the data dictionary: objects, cache, SDI, storage in `mysql.ibd` |
| `query` | `sql/sql_resolver.cc`, `sql/sql_optimizer.cc`, `sql/range_optimizer/`, `sql/join_optimizer/`, `sql/iterators/`, `sql/opt_explain*.cc` | from parse tree to resolved query, plan and rows |
| `sql` | the other files of `sql/` | statements: DDL, DML, SHOW, stored programs, accounts, prepared statements, locks on names (MDL) |
| `innodb` | `storage/innobase/` | InnoDB |
| `heap`, `temptable`, `myisam`, `csv`, `archive`, `blackhole` | `storage/…` | the small engines, one crate each |
| `perfschema` | `storage/perfschema/`, `sql/sql_show.cc` (`schema_tables`) | `performance_schema`, and the tables of `information_schema` that are no views |
| `binlog` | `sql/binlog*.cc`, `sql/log_event.cc`, `sql/rpl_*.cc` | binary log, GTIDs, replication |
| `components` | `components/`, `plugin/{connection_control,password_validation}`, `sql/server_component/dynamic_loader*.cc` | the components and plugins that INSTALL brings: they are part of the program and only woken |
| `mysqld` | `sql/mysqld.cc`, `sql/conn_handler/`, `vio/`, `sql/auth/sql_authentication.cc` | the program: options, connections, authentication, logs |

## Sessions, threads, memory

- One thread per connection, as MySQL's default. `performance_schema.threads`, `KILL`, `GET_LOCK` and lock waits are
  defined by it, and a blocked statement needs no scheduler. The cost of an idle connection is its stack. A
  thread gets 16 times `thread_stack`, because a level of an expression takes more of it here than in MySQL; only what was
  used takes memory, and `session::stack_overrun` counts in MySQL's measure. What a statement needs is freed with it. *Not taken:* an async runtime, whose gain is idle
  connections and whose price is every blocking path in the server.
- `Thd` is owned by its thread and passed as `&mut Thd`; what other threads may see of it (state, statement, kill flag,
  `SHOW PROCESSLIST`) stands in a shared part of its own behind an `Arc`.
- Memory follows ownership: a statement's arenas, a table share's `Arc`, the buffer pool's frames. The buffer pool is
  given to the operating system page by page as it fills, so that a server with a large pool and little data is small.
- Performance schema instruments cost memory only once they are used.

## Grammar

`crates/parser/src/sql_yacc.yy` is MySQL's grammar: the same tokens with the same numbers, the same rules in the same order,
the same precedence. Only the actions are Rust. The build script (`build.rs`) is a small LALR(1) generator that resolves
conflicts as Bison does and refuses a grammar whose number of conflicts is not the declared one. Each rule becomes a
typed function, `%type` names Rust types, and a wrong action does not compile. The result is compared with Bison's own
on MySQL's file: the same grammar has the same states. *Not taken:* writing the parser by hand (a syntax error's
position and text follow from the tables), generators that want another grammar form, and linking Bison's C output.

The actions build parse tree nodes and nothing else. MySQL's `contextualize()` and `itemize()`, which make items and query
blocks from the nodes, are the first step of `query`.

## Items

An `Item` is `ItemBase` (type, length, collation, name, tables used) and an `ItemKind`: an enum of the classes that the resolver and the optimizer
tell apart (column, reference, condition, subquery, aggregate, literal, …). A function is `ItemKind::Func` with its arguments and a value of its own
type behind `dyn FuncImpl`: MySQL's `Item_func_length` is `ItemFuncLength`, and it touches its own file and one line of the name table. It names the
class it derives from (`Base::Int` for `Item_int_func`) and implements the operation of that class; the values of the other types follow from that in
`func.rs`. So the set that other code matches on is closed, and the set of functions is open. MySQL's processors (`walk`, `transform`, `compile`) are
functions over the arena that match on the kind.

A value is asked for by type (`val_int`, `val_real`, `val_decimal`, `val_str`, `get_date`, `get_time`, `val_json`), as in MySQL: which of
them is called decides warnings and rounding. It comes back as `Result<Option<_>, Reported>`: `None` is NULL. Resolving works on `&mut Items`,
evaluating on `&Items` and an `EvalContext` (session, open tables, and the services of higher crates: subqueries, stored functions). What an
item remembers between rows lies in cells of its own.

Later, a hot expression is compiled from the resolved items into a flat program with typed registers. That replaces
no semantics: the items stay the definition, and the program is checked against them.

## Rows

A row in the server is MySQL's record buffer: null bits, then every field at its offset. Keys, sort keys, temporary tables, join buffers,
partitioning and `EXPLAIN`'s `key_len` are defined on it, so it is kept. A blob has its length there; where MySQL puts a pointer the bytes stay
zero, and the value lies beside the buffer (`Record::blobs`). `Field` holds offsets, not pointers, so it belongs to the `TableShare` and a
table opened by a hundred sessions has its fields once; its type is an enum (`FieldKind`), since the set of types is closed and a `match` can
be inlined. InnoDB fills only the columns the statement reads.

An engine is a `Handlerton` and, for each opening of a table, a `Handler`. A call gets a `HaContext`: the session, the share and the column
sets, which `handler` finds through its `table` pointer in MySQL.

## Queries

The plan is the tree of `AccessPath`s of MySQL 8 and later, and each path becomes a `RowIterator` (`init`, `read`). Both optimizers are ported: the old one
(`JOIN::optimize`, greedy search, the range optimizer) first, since every expected `EXPLAIN` comes from it, then the hypergraph one. The cost
model and its constants are MySQL's, because plans are visible.

## InnoDB

The files are InnoDB's own: pages, records, redo log, undo log, doublewrite, system tablespace. It is built from the bottom,
and every layer is held against files that MySQL wrote and against MySQL's `innochecksum` and `ibd2sdi`, in this order, in which
nothing is thrown away:

1. Page and record formats, checksums, tablespace files; reading a table that MySQL wrote.
2. Buffer pool, mini-transactions with real redo records, the B-tree: insert, delete, split, merge; `ha_innobase` on it.
3. Transactions: undo, read views, record and gap locks, purge.
4. Recovery from the redo log, MySQL's and our own; then the rest (full text, spatial, compression, encryption, clone, online DDL).

Page latches are ours (shared, shared-exclusive, exclusive, as InnoDB's `rw_lock_t`), since the standard library has no such lock.

## Foreign keys

The server checks them, not InnoDB: `check_all_parent_fk_ref` and `check_all_child_fk_ref` of `sql/sql_foreign_key_constraint.cc`, which `write_record`
(`sql/sql_insert.cc`), `Sql_cmd_update` (`sql/sql_update.cc`) and `sql/sql_delete.cc` call for each row, with the cascades as reads and changes through the
handler. `innodb_native_foreign_keys`, OFF by default, gives the work back to InnoDB: `is_sql_fk_checks_enabled` (`sql/sql_class.h`) is the switch,
and `row0ins.cc` and `row0upd.cc` do nothing of it while it is on the server's side. So `innodb` has no foreign keys, and the server's file is ported
(`sql::sql_foreign_key_constraint`); the switch changes nothing here.

## DDL and crashes

The dictionary commits in a transaction of its own when a statement ends. InnoDB's DDL log (`mysql.innodb_ddl_log`) makes the files follow it: a record
that a new or renamed file goes back is written before the file is touched and taken back in the dictionary's transaction (`Handlerton::ddl_commits`); what is
to be deleted is written in that transaction. What the log still has is done after the statement (`Handlerton::post_ddl`) or at the next start.

`ALTER TABLE` asks the engine (`Handlerton::check_if_supported_inplace_alter`). INSTANT changes the dictionary alone, INPLACE makes and drops indexes; what
MySQL rebuilds in place the server copies, under the exclusive lock on the name. *Not yet:* other sessions that write meanwhile (`row0log.cc`).

## Data dictionary

The objects of `sql/dd` (`Schema`, `Table`, `Column`, …) with MySQL's serialized form (SDI), and MySQL's dictionary tables in `mysql.ibd` as their
storage. Those tables are made by MySQL's own statements (`dd::tables::TABLES`), and their places in the file are the same in every server, so
that they can be read before there is a dictionary. A row is described once for both directions (`dd::raw_table::Exchange`). The changes of a session are
written when it commits, in one transaction of the dictionary's own, with the SDI in the tablespaces of the tables. `information_schema`
consists of views on the dictionary tables, as in MySQL. Tests without InnoDB keep the dictionary as SDI files (`SdiFiles`).

## Metadata: `information_schema` and SHOW

As in MySQL, `information_schema` is made of views on the tables of the dictionary, and SHOW is rewritten into a query on these views, a derived
table with the LIKE or WHERE of the statement around it. So privileges, sorting, collations and warnings come from one place, and a view that a
user writes on `information_schema` works like any other. The definitions of the tables and views are taken from MySQL's sources by a tool, as statements.

The views read the tables of the dictionary in `mysql.ibd` as any statement reads a table of InnoDB, so they see what is committed. *Not
taken:* answering SHOW from the objects directly (every column of `information_schema` would be written twice, and the two would differ).

What is no part of the dictionary is computed when a statement reads it, by the engine in `perfschema`: the tables of `information_schema` that
MySQL fills itself (PROCESSLIST, ENGINES, …) and those of `performance_schema`. Their definitions are generated from MySQL's sources, and the crate
that has the state registers a function that gives the rows. Every key is an order of these rows. `--initialize` puts all of them into the dictionary.

## Accounts

The tables of accounts in `mysql` are the truth, and `auth::AclCaches` is what they hold, behind one lock. A statement about accounts changes rows
only; then the rows of the accounts it touched are read again, and both become true when its transaction commits. *Not taken:* changing the rows and
the memory side by side as MySQL does, where the two can come apart. A session has its own privileges in `SecurityContext`; the checks take that.

## Character sets and collations

Tables and weights are generated from MySQL's own source files into compact binary form by a tool, and checked in. Behaviour (padding, contractions, `LIKE`, case)
is ported from the `ctype-*.cc` files. Text inside the server is bytes with a collation, never `str`.

## Binary log and replication

Events are written in MySQL's format through one `Log_event` type for writing and applying. The log is a participant in
commit from the first engine with transactions on, so that adding it does not reorder anything: engines commit through the
same two phases as in `MYSQL_BIN_LOG::ordered_commit`.

Replication stands in crate `replication`, above `sql`, which reaches it only through the trait `sql::rpl_replica::Replication`, because the applier runs
statements itself. `client` is the connection to the source. One thread receives and one applies, in the order of the log, whatever
`replica_parallel_workers` says; what the applier tells of itself it tells as worker 1. Its position commits with the transaction it applies. `BINLOG` takes the same way
as the applier, in the session of the client.

## Dependencies

A crate from outside needs a reason that a port or the standard library cannot meet: cryptography (`sha2`, `rsa`, `aes`, TLS through
`rustls`), system calls (`libc`), locks without poisoning (`parking_lot`), compression formats. None may link a C or C++ library where
a sound Rust one exists. New key exchanges and signatures are post-quantum or hybrid; old ones stand where MySQL's protocol asks for them.

## The score

`score/score.py` runs MySQL's own test suite, unchanged, with MySQL's own test runner, in the container of `score/image`. What MySQL
9.7.4 itself passes there is the denominator (`score/reference.tsv`); what it does not pass is listed with the reason (`score/left-out.tsv`);
`score/history.tsv` has the score by day, commit and suite. No code knows a test's name, table or text.

## What others taught

- **pgrust** (PostgreSQL in Rust): a file-by-file port keeps faith where a rewrite invents; one crate for every C file makes a workspace nobody can
  overlook and links slowly, so crates here follow borders; instruction counts, not times, tell whether something got faster; comparing with
  the original statement by statement finds what a test suite does not.
- **rusql**: milestones named after statements ("`UPDATE` works") were reached with a small subset of each, and every later feature had to
  reopen them. Here a file is ported whole.
- **my-sqweel**: a new engine behind MySQL's protocol is quick to build and can never open MySQL's files or answer as it does.
