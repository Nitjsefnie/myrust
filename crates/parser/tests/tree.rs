// Copyright (c) 2026, Oracle and/or its affiliates.

//! The shape of the trees, and the errors that the actions of the grammar raise, with MySQL 9.7.4's own texts.

use parser::*;

fn select(text: &str) -> PtQueryExpression {
    match parse(text.as_bytes(), &ParserOptions::default()).unwrap().statement {
        Statement::Select(select) => match select.qe.into_inner().kind {
            QueryExpressionBodyKind::QueryExpression(expression) => expression,
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_select() {
    let query = select(
        "select distinct a.b x, 1+2*3 from t1 a join t2 join t3 on 1 where a and b and c order by 1 desc limit 5,6",
    );
    assert_eq!(query.order.unwrap().value[0].direction, EnumOrder::Desc);
    assert!(query.limit.unwrap().is_offset_first);
    let QueryExpressionBodyKind::QuerySpecification(block) = query.body.into_inner().kind else {
        panic!()
    };
    assert_eq!(block.options, SELECT_DISTINCT);
    // `1+2*3`, whose name is its text.
    let PtExprKind::ExprWithAlias { expr, expr_loc, alias } = &block.item_list.value[1].kind else {
        panic!()
    };
    assert_eq!((expr_loc.start, expr_loc.end, alias.is_none()), (23, 28, true));
    let PtExprKind::Func { class, args } = &expr.kind else {
        panic!()
    };
    assert_eq!(*class, FuncClass::ItemFuncPlus);
    assert!(matches!(
        args[1].kind,
        PtExprKind::Func {
            class: FuncClass::ItemFuncMul,
            ..
        }
    ));
    // One AND of three, and the cross join below the join with a condition.
    let PtExprKind::Func { class, args } = &block.opt_where_clause.as_ref().unwrap().kind else {
        panic!()
    };
    assert_eq!((*class, args.len()), (FuncClass::ItemCondAnd, 3));
    let TableReferenceKind::JoinedTable(join) = &block.from_clause[0].kind else {
        panic!()
    };
    assert!(matches!(join.condition, JoinCondition::On(_)));
    let TableReferenceKind::JoinedTable(cross) = &join.left.kind else {
        panic!()
    };
    assert!(matches!(cross.condition, JoinCondition::None));
}

/// Neither building nor freeing a deep tree needs a deep stack.
#[test]
fn a_long_sum() {
    let query = select(&format!("select 1{}", "+1".repeat(100_000)));
    drop(query);
}

#[test]
fn errors_of_actions() {
    for (text, error) in [
        ("", "1065 Query was empty"),
        (
            "select 1 = all (select 1) from (select 1)",
            "1248 Every derived table must have its own alias",
        ),
        ("select 1 <=> all (select 1)", "1064 near '<=> all (select 1)'"),
        (
            "select cast(1 as decimal(0,5))",
            "1427 For float(M,D), double(M,D) or decimal(M,D), M must be >= D (column '').",
        ),
        (
            "select cast(1 as decimal(66))",
            "1426 Too-big precision 66 specified for '1'. Maximum is 65.",
        ),
        (
            "select cast(1 as time(7))",
            "1426 Too-big precision 7 specified for 'CAST'. Maximum is 6.",
        ),
        ("select @@global.session.x", "1064 near 'session.x'"),
        ("select 1 collate nix", "1273 Unknown collation: 'nix'"),
        ("select convert(1 using nix)", "1115 Unknown character set: 'nix'"),
        (
            "select json_duality_object('a':1)",
            "6484 JSON_DUALITY_OBJECT() can only be used to define a JSON duality view.",
        ),
        ("set names = 1", "1064 near '= 1'"),
        (
            "set names latin1 collate utf8mb4_bin",
            "1253 COLLATION 'utf8mb4_bin' is not valid for CHARACTER SET 'latin1'",
        ),
        (
            "set password for 'a'@'b@c' = 'x'",
            "1105 Malformed hostname (illegal symbol: '@')",
        ),
        (
            "explain into @x select 1",
            "6006 EXPLAIN INTO does not support implicit FORMAT.",
        ),
        ("flush tables for export", "1064 No tables used near 'for export'"),
        ("commit and chain release", "1064 near 'release'"),
        ("show parse_tree select 1", "1064 near 'parse_tree select 1'"),
        ("drop database a like 'b'", "1064 near 'like 'b''"),
        ("create table t (a int enforced)", "1064 near ' enforced)'"),
        (
            "create table t (a char(1) collate utf8mb4_bin collate utf8mb4_bin)",
            "1064 Multiple COLLATE clauses near 'collate utf8mb4_bin)'",
        ),
        (
            "create table t (a int as (1) auto_increment)",
            "1221 Incorrect usage of AUTO_INCREMENT and generated column",
        ),
        (
            "create table t (a int) partition by range (a) (partition p, partition q)",
            "1064 Syntax error: RANGE PARTITIONING requires definition of VALUES LESS THAN for each partition near '(partition p, partition q)'",
        ),
        (
            "create table t (a int) partition by list (a) (partition p values in (maxvalue))",
            "1064 Cannot use MAXVALUE as value in VALUES IN near 'maxvalue))'",
        ),
        (
            "create table t (a int) partition by range columns (a) (partition p values less than (1,2))",
            "1653 Inconsistency in usage of column lists for partitioning",
        ),
        (
            "create table t (a int) partition by hash ((select 1))",
            "1064 near '(select 1))'",
        ),
        (
            "create table t (a int) partition by hash (rand())",
            "1064 Constant, random or timezone-dependent expressions in (sub)partitioning function are not allowed near 'rand())'",
        ),
        (
            "alter database d charset latin1 charset utf8mb4",
            "1302 Conflicting declarations",
        ),
    ] {
        let message = parse(text.as_bytes(), &ParserOptions::default()).unwrap_err().message;
        let said = String::from_utf8(message.to_text()).unwrap();
        let (code, wanted) = error.split_once(' ').unwrap_or((error, ""));
        assert!(
            message.code.to_string() == code && said.contains(wanted),
            "{text}: {} {said}",
            message.code
        );
    }
}

fn statement(text: &str) -> Statement {
    match parse(text.as_bytes(), &ParserOptions::default()) {
        Ok(parsed) => parsed.statement,
        Err(e) => panic!("{text}: {}", String::from_utf8_lossy(&e.message.to_text())),
    }
}

/// Each statement, and a part of what its node looks like.
#[test]
fn nodes_of_statements() {
    for (text, part) in [
        (
            "set global a=1, b.c=default, @@session.d=2",
            "type_: Some(Global), value: ScopedSystemVariable",
        ),
        ("set names latin1 collate latin1_bin", "Names { opt_charset: Some("),
        (
            "set password for ' a '@'EXAMPLE.org' to random",
            "user: Some(\"a\"), host: Some(\"example.org\")",
        ),
        (
            "set default role all to r1@h, r2",
            "users: [LexUser { user: Some(\"r1\"), host: Some(\"h\")",
        ),
        (
            "set transaction read only, isolation level repeatable read",
            "read_only: Some(true), isolation: Some(RepeatableRead)",
        ),
        (
            "show columns from a.t from b like 'x%'",
            "TableIdent { db: Some(\"b\"), table: \"t\" }",
        ),
        (
            "show relaylog events from 7 for channel 'CH'",
            "pos: 7, opt_limit_clause: None, opt_channel_name: Some(\"ch\")",
        ),
        (
            "explain analyze format=json into @x select 1",
            "explain_into_variable_name: Some(\"x\")",
        ),
        ("explain for connection 5", "ForConnection { thread_id: 5 }"),
        (
            "insert into t set a=1 as n(x) on duplicate key update a=n.x",
            "opt_values_column_list: [\"x\"]",
        ),
        ("replace delayed into t() values (), (1)", "lock_option: WriteDefault"),
        (
            "delete quick from t1, t2.* using t1 join t2",
            "opt_delete_options: 1, tables: Multi",
        ),
        (
            "load data infile 'f' into table t (a, @b) set c = @b + 1",
            "set_expr_strs: [\"= @b + 1\"]",
        ),
        (
            "xa commit x'61', 'b', 3 one phase",
            "xid: Xid { format_id: 3, gtrid: \"a\", bqual: \"b\" }, option: OnePhase",
        ),
        (
            "start transaction read only, with consistent snapshot",
            "start_transaction_opt: 3",
        ),
        (
            "reset replica all, binary logs and gtids to 5",
            "type_: 192, replica_all: true",
        ),
        ("reset persist if exists a.b", "if_exists: true, name: Some(\"a.b\")"),
        ("flush tables t1, t2 for export", "type_: 1048580"),
        ("execute s using @a, @b", "params: [\"a\", \"b\"]"),
    ] {
        let shown = format!("{:?}", statement(text));
        assert!(shown.contains(part), "{text}: {shown}");
    }
}

#[test]
fn nothing_at_the_start_of_the_server() {
    let mut options = ParserOptions::default();
    assert_eq!(parse(b" ", &options).unwrap_err().message.code, errors::ER_EMPTY_QUERY);
    options.bootstrap_system_thread = true;
    assert!(matches!(parse(b" ", &options).unwrap().statement, Statement::Empty));
}

#[test]
fn nodes_of_ddl() {
    for (text, part) in [
        (
            "create temporary table if not exists d.t (a int not null default 1 unique, key k using hash (a desc, (a+1)))",
            "Constraint(InlineIndex(",
        ),
        (
            "create table t (a int check (a > 1) not enforced)",
            "is_enforced: false",
        ),
        (
            "create table t (a varchar(3) collate utf8mb4_bin as (1) stored comment 'x')",
            "is_stored: true }), attrs: [PtColumnAttr",
        ),
        (
            "create table t (a int, foreign key f (a) references b.u (x) on delete set null)",
            "ref_list: [\"x\"], fk_match_option: Undef, fk_update_opt: Undef, fk_delete_opt: SetNull",
        ),
        (
            "create table t engine=innodb row_format=dynamic, max_rows 5 ignore select 1 a",
            "opt_create_table_options: [Engine(\"innodb\"), RowFormat(Dynamic), MaxRows(5)], opt_partitioning: None, on_duplicate: IgnoreDup",
        ),
        (
            "create table t like a.b",
            "definition: Like(TableIdent { db: Some(\"a\"), table: \"b\" })",
        ),
        (
            "create table t (a int) partition by range (a) subpartition by key (a) (partition p values less than maxvalue (subpartition s1 comment 'x'))",
            "values: LessThan(None)",
        ),
        (
            "alter table t add a int first, drop primary key, algorithm=inplace, lock none, rename to u, comment 'c'",
            "flags: AlterFlags { algo: Some(Inplace), lock: Some(None), validation: None }",
        ),
        (
            "alter table t convert to character set default",
            "ConvertToCharset { charset: None, collation: None }",
        ),
        (
            "alter table t check partition p1, p2 quick for upgrade",
            "options: MiFlags { flags: 32768, sql_flags: 2 }",
        ),
        (
            "alter table t algorithm copy, add partition partitions 3",
            "AddPartitionNum { no_write_to_binlog: false, num_parts: 3 }",
        ),
        (
            "create or replace algorithm=merge definer=a@b sql security invoker view v (x) as select 1 with local check option",
            "mode: CreateOrReplace, algorithm: Merge, materialization: false, suid: Invoker",
        ),
        (
            "create database d collate latin1_bin encryption 'y'",
            "used_default_collate: true, encrypt_type: Some(\"y\")",
        ),
        ("alter database read only 1", "name: None, options: DatabaseOptions"),
        (
            "create fulltext index i on t (a(5)) with parser p lock=shared",
            "options: [FulltextIndexParserName(\"p\")], flags: AlterFlags { algo: None, lock: Some(Shared)",
        ),
        (
            "analyze local table t update histogram on a, b with 7 buckets auto update",
            "Buckets { num_buckets: 7, auto_update: true }",
        ),
        (
            "load index into cache t partition (all) key (primary) ignore leaves",
            "partition: All",
        ),
        ("rename table a to b.c, d to e", "RenameTable([(TableIdent"),
    ] {
        let shown = format!("{:?}", statement(text));
        assert!(shown.contains(part), "{text}: {shown}");
    }
}

#[test]
fn nodes_of_accounts_and_the_server() {
    for (text, part) in [
        (
            "create user if not exists a@b identified with p as 'x' and identified by 'y' default role r require subject 's' and issuer 'i' with max_user_connections 5 password expire interval 3 day account lock comment 'c'",
            "ssl_type: Specified, x509_subject: Some(\"s\"), x509_issuer: Some(\"i\"), ssl_cipher: None",
        ),
        (
            "alter user user() identified by 'a' replace 'b' retain current password",
            "current_auth: Some(\"b\"), retain_current_password: true",
        ),
        ("alter user a drop 2 factor drop 3 factor", "nth_factor: 3"),
        (
            "alter user a default role all",
            "AlterUserDefaultRole { if_exists: false",
        ),
        (
            "grant select (a, b), update (A), my_dynamic, delete on d.* to u with grant option as r with role all except x",
            "privileges: Privileges { all_privileges: false, grant: 1032, columns: [(\"a\", 5), (\"b\", 1)], grant_tot_col: 5, dynamic_privileges: [\"MY_DYNAMIC\"]",
        ),
        (
            "grant r@h, s to u with admin option",
            "GrantRoles { roles: [LexUser { user: Some(\"r\"), host: Some(\"h\")",
        ),
        (
            "revoke if exists all privileges, grant option from a ignore unknown user",
            "RevokeOptions { if_exists: true, ignore_unknown_user: true }",
        ),
        (
            "change replication source to source_host='h', source_port=1, source_heartbeat_period=2.5, ignore_server_ids=(1,2), privilege_checks_user=null, source_log_pos=1 for channel 'C'",
            "heartbeat_period: Some(2.5), repl_ignore_server_ids: Some([1, 2])",
        ),
        (
            "change replication filter replicate_do_table=(a.b), replicate_rewrite_db=((a,b),(c,d))",
            "[DoTable([\"a.b\"]), RewriteDb([(\"a\", \"b\"), (\"c\", \"d\")])]",
        ),
        (
            "start replica sql_thread until relay_log_file='f', relay_log_pos=2",
            "relay_log_pos: Some(4)",
        ),
        (
            "create tablespace t add datafile 'f' use logfile group g initial_size 5M wait",
            "options: [InitialSize(5242880), WaitUntilCompleted(true)]",
        ),
        (
            "create server s foreign data wrapper w options (host 'h', port 5)",
            "scheme: Some(\"w\"), username: None, host: Some(\"h\")",
        ),
        (
            "create resource group g type = user vcpu 1-3, 5 thread_priority -5 disable",
            "cpu_list: [(1, 3), (5, 5)], priority: Some(-5), enabled: Some(false)",
        ),
        ("handler t read i <= (1, 2) where a limit 3", "mode: ReadKeyOrPrev"),
        (
            "install component 'a', 'b' set persist x.y = on",
            "opt_prefix: Some(\"x\"), name: \"y\", expr: PtExpr",
        ),
        (
            "clone instance from u@h:3306 identified by 'p' require no ssl",
            "port: 3306, data_dir: None, ssl_type: None",
        ),
    ] {
        let shown = format!("{:?}", statement(text));
        assert!(shown.contains(part), "{text}: {shown}");
    }
}
