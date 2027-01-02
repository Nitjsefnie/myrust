// Copyright (c) 2000, 2026, Oracle and/or its affiliates.

//! The registry against what a MySQL 9.7.4 server says of its variables.

use session::set_var::{
    SetValue, SetVar, SetVarBase, SysVarType, SystemVariableRef, VarType, set_variable, sql_set_variables,
};
use session::status_vars::{SessionStatus, com_index, show_status};
use session::system_variables::{enumerate_sys_vars, find_sys_var};
use session::{MODE_STRICT_ALL_TABLES, SecurityContext, Thd, Value};

/// Set by the reference server's configuration or its machine, or computed at its start.
const NOT_COMPILED_IN: &[&str] = &[
    "back_log",
    "basedir",
    "build_id",
    "character_sets_dir",
    "datadir",
    "general_log_file",
    "gtid_executed",
    "gtid_purged",
    "host_cache_size",
    "hostname",
    "innodb_buffer_pool_instances",
    "innodb_buffer_pool_size",
    "innodb_ddl_buffer_size",
    "innodb_ddl_threads",
    "innodb_doublewrite_files",
    "innodb_flush_method",
    "innodb_io_capacity_max",
    "innodb_log_writer_threads",
    "innodb_open_files",
    "innodb_page_cleaners",
    "innodb_parallel_read_threads",
    "innodb_purge_threads",
    "innodb_read_io_threads",
    "innodb_redo_log_capacity",
    "innodb_log_buffer_size",
    "innodb_temp_tablespaces_dir",
    "large_page_size",
    "lc_messages_dir",
    "log_bin_basename",
    "log_bin_index",
    "log_error",
    "open_files_limit",
    "pid_file",
    "plugin_dir",
    "port",
    "pseudo_thread_id",
    "relay_log",
    "relay_log_basename",
    "relay_log_index",
    "replica_load_tmpdir",
    "report_port",
    "secure_file_priv",
    "server_uuid",
    "skip_name_resolve",
    "slave_load_tmpdir",
    "slow_query_log_file",
    "socket",
    "server_memory",
    "ssl_ca",
    "ssl_cert",
    "ssl_key",
    "statement_id",
    "table_definition_cache",
    "temptable_max_ram",
    "thread_cache_size",
    "timestamp",
    "tmpdir",
    "caching_sha2_password_private_key_path",
    "innodb_data_home_dir",
    "ft_stopword_file",
    "innodb_buffer_pool_in_core_file",
    "innodb_log_group_home_dir",
    "innodb_undo_directory",
    "mysqlx_socket",
    "replica_skip_errors",
    "slave_skip_errors",
    "performance_schema_digests_size",
    "performance_schema_events_stages_history_long_size",
    "performance_schema_events_stages_history_size",
    "performance_schema_events_statements_history_long_size",
    "performance_schema_events_statements_history_size",
    "performance_schema_events_transactions_history_long_size",
    "performance_schema_events_transactions_history_size",
    "performance_schema_events_waits_history_long_size",
    "performance_schema_events_waits_history_size",
    "performance_schema_session_connect_attrs_size",
];

/// One after the other: the global values are the process's.
#[test]
fn variables() {
    the_registry_is_mysqls();
    set_answers_as_mysql();
    global_values_scopes_and_privileges();
    references_and_whole_statements();
    status_variables_are_mysqls();
}

fn the_registry_is_mysqls() {
    let reference: Vec<Vec<&str>> = include_str!("variables.tsv")
        .lines()
        .skip(1)
        .map(|l| l.split('\t').collect())
        .collect();
    // The reference is a build without libnuma, which has no such variable.
    let vars = || enumerate_sys_vars(false).filter(|v| v.name != "innodb_numa_interleave");
    let names: Vec<&str> = vars().map(|v| v.name).collect();
    let wanted: Vec<&str> = reference.iter().map(|r| r[0]).collect();
    let only = |a: &[&str], b: &[&str]| {
        a.iter()
            .filter(|n| !b.contains(n))
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!((only(&names, &wanted), only(&wanted, &names)), (vec![], vec![]));
    assert_eq!(names, wanted);
    assert_eq!(enumerate_sys_vars(true).count(), 633);

    let mut thd = Thd::new(1);
    let mut wrong = Vec::new();
    for (var, r) in vars().zip(&reference) {
        let scope = match (var.is_global(), var.is_session_only()) {
            (true, _) => "GLOBAL",
            (_, true) => "SESSION_ONLY",
            _ => "SESSION",
        };
        let kind = format!("{:?}", var.data_type());
        let text = |v: Value| String::from_utf8(var.to_text(v)).unwrap();
        let (min, max) = var.range_text().unwrap_or_default();
        let value = if var.is_session_only() {
            var.session_value(&mut thd)
        } else {
            var.global_value(&mut thd)
        };
        let mut ours = [scope, &kind, &min, &max, &text(value)].map(str::to_string);
        let mut theirs = [1, 2, 3, 4, 5].map(|i| r[i].to_string());
        // That of the machine has a test of its own.
        if NOT_COMPILED_IN.contains(&r[0]) || r[0] == "system_time_zone" {
            (ours[4], theirs[4]) = Default::default();
        }
        if ours != theirs {
            wrong.push(format!("{}: {ours:?} is not {theirs:?}", r[0]));
        }
    }
    assert!(wrong.is_empty(), "{} differ:\n{}", wrong.len(), wrong.join("\n"));
}

/// Every statement and its answer were run on MySQL 9.7.4, in this order in one session.
fn set_answers_as_mysql() {
    use SetValue::*;
    let mut thd = Thd::new(1);
    let s = |t: &str| Str(t.into());
    type Case = (&'static str, SetValue, u32, &'static str, &'static str);
    let cases: Vec<Case> = vec![
        ("time_zone", s("-00:00"), 0, "", "+00:00"),
        ("time_zone", s("+5:3"), 0, "", "+05:03"),
        ("time_zone", s("+14:00"), 0, "", "+14:00"),
        (
            "time_zone",
            s("-14:00"),
            1298,
            "Unknown or incorrect time zone: '-14:00'",
            "+14:00",
        ),
        ("time_zone", s("-13:59"), 0, "", "-13:59"),
        ("time_zone", s("system"), 0, "", "SYSTEM"),
        (
            "time_zone",
            Null,
            1231,
            "Variable 'time_zone' can't be set to the value of 'NULL'",
            "SYSTEM",
        ),
        (
            "max_connections",
            Int(5),
            1229,
            "Variable 'max_connections' is a GLOBAL variable and should be set with SET GLOBAL",
            "151",
        ),
        (
            "max_error_count",
            Int(70000),
            1292,
            "Truncated incorrect max_error_count value: '70000'",
            "65535",
        ),
        (
            "max_error_count",
            s("5"),
            1232,
            "Incorrect argument type to variable 'max_error_count'",
            "65535",
        ),
        (
            "max_error_count",
            Decimal(5.5),
            1232,
            "Incorrect argument type to variable 'max_error_count'",
            "65535",
        ),
        (
            "max_error_count",
            Null,
            1232,
            "Incorrect argument type to variable 'max_error_count'",
            "65535",
        ),
        (
            "sql_mode",
            s("traditional"),
            0,
            "",
            "STRICT_TRANS_TABLES,STRICT_ALL_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,TRADITIONAL,NO_ENGINE_SUBSTITUTION",
        ),
        (
            "max_error_count",
            Int(70000),
            1231,
            "Variable 'max_error_count' can't be set to the value of '70000'",
            "65535",
        ),
        (
            "sql_mode",
            s("nix,ansi"),
            1231,
            "Variable 'sql_mode' can't be set to the value of 'nix'",
            "*",
        ),
        ("sql_mode", s(""), 0, "", ""),
        (
            "optimizer_switch",
            s("index_merge=off,nix=on"),
            1231,
            "Variable 'optimizer_switch' can't be set to the value of 'nix=on'",
            "*",
        ),
        (
            "character_set_client",
            s("ucs2"),
            1231,
            "Variable 'character_set_client' can't be set to the value of 'ucs2'",
            "*",
        ),
        ("character_set_results", Null, 0, "", ""),
        (
            "character_set_client",
            Int(33),
            1287,
            "'utf8mb3' is deprecated and will be removed in a future release. Please use utf8mb4 instead",
            "utf8mb3",
        ),
        ("lc_messages", s("xx"), 1649, "Unknown locale: 'xx'", "en_US"),
        ("lc_time_names", s("de_de"), 0, "", "de_DE"),
        ("default_storage_engine", s("myisam"), 0, "", "MyISAM"),
        (
            "default_storage_engine",
            s("nix"),
            1286,
            "Unknown storage engine 'nix'",
            "MyISAM",
        ),
        (
            "default_storage_engine",
            Null,
            1231,
            "Variable 'default_storage_engine' can't be set to the value of 'NULL'",
            "MyISAM",
        ),
        (
            "completion_type",
            Int(5),
            1231,
            "Variable 'completion_type' can't be set to the value of '5'",
            "NO_CHAIN",
        ),
        ("completion_type", s("chain"), 0, "", "CHAIN"),
        (
            "completion_type",
            s("cha"),
            1231,
            "Variable 'completion_type' can't be set to the value of 'cha'",
            "CHAIN",
        ),
        (
            "autocommit",
            s("true"),
            1231,
            "Variable 'autocommit' can't be set to the value of 'true'",
            "ON",
        ),
        (
            "autocommit",
            Int(2),
            1231,
            "Variable 'autocommit' can't be set to the value of '2'",
            "ON",
        ),
        ("autocommit", s("off"), 0, "", "OFF"),
        (
            "version",
            s("x"),
            1238,
            "Variable 'version' is a read only variable",
            "9.7.4",
        ),
        (
            "read_buffer_size",
            Int(8193),
            1292,
            "Truncated incorrect read_buffer_size value: '8193'",
            "8192",
        ),
        (
            "max_allowed_packet",
            Int(2048),
            1621,
            "SESSION variable 'max_allowed_packet' is read-only. Use SET GLOBAL to assign the value",
            "*",
        ),
        (
            "insert_id",
            Default,
            1230,
            "Variable 'insert_id' doesn't have a default value",
            "0",
        ),
        ("timestamp", Decimal(1.5), 0, "", "1.500000"),
        (
            "session_track_gtids",
            s("nix"),
            1231,
            "Variable 'session_track_gtids' can't be set to the value of 'nix'",
            "OFF",
        ),
        (
            "default_collation_for_utf8mb4",
            s("latin1_bin"),
            3721,
            "Invalid default collation latin1_bin: utf8mb4_0900_ai_ci or utf8mb4_general_ci expected",
            "*",
        ),
        ("max_delayed_threads", Int(5), 1231, "*", "20"),
        (
            "innodb_table_locks",
            s("x"),
            1231,
            "Variable 'innodb_table_locks' can't be set to the value of 'x'",
            "ON",
        ),
        ("max_error_count", Default, 0, "", "1024"),
        ("foreign_key_checks", Int(0), 0, "", "OFF"),
    ];
    for (name, value, code, message, after) in cases {
        let what = format!("SET {name} = {value:?}");
        thd.da().reset_status();
        thd.da().reset_conditions();
        let failed = set_variable(&mut thd, VarType::Session, name.as_bytes(), value).is_err();
        assert_eq!(failed, thd.da().is_error(), "{what}");
        // The deprecation of a variable stands first.
        let last = thd.da().conditions.last().map_or((0, String::new()), |c| {
            (c.mysql_errno, String::from_utf8(c.message_text.clone()).unwrap())
        });
        assert_eq!(last.0, code, "{what}: {}", last.1);
        assert!(message == "*" || last.1 == message, "{what}: {}", last.1);
        let var = find_sys_var(name.as_bytes()).unwrap();
        let now = var.session_value(&mut thd);
        assert!(
            after == "*" || var.to_text(now.clone()) == after.as_bytes(),
            "{what}: {now:?}"
        );
    }
    let refused = set_variable(&mut thd, VarType::Session, b"foo", Int(1));
    assert!(refused.is_err());
    assert_eq!(
        thd.da().conditions.last().unwrap().message_text,
        b"Unknown system variable 'foo'"
    );
}

fn global_values_scopes_and_privileges() {
    let mut thd = Thd::new(1);
    let set = |thd: &mut Thd, t, name: &str, v| {
        thd.da().reset_status();
        let _ = set_variable(thd, t, name.as_bytes(), v);
        thd.da().error().map_or(0, |e| e.mysql_errno)
    };
    assert_eq!(set(&mut thd, VarType::Global, "timestamp", SetValue::Int(5)), 1228);
    // An old name is the same variable; a new session takes the global value, this one keeps its own.
    assert_eq!(set(&mut thd, VarType::Global, "SLAVE_NET_TIMEOUT", SetValue::Int(7)), 0);
    assert_eq!(session::GLOBAL.replica_net_timeout.get(), 7);
    assert_eq!(
        set(&mut thd, VarType::Global, "lock_wait_timeout", SetValue::Int(77)),
        0
    );
    assert_eq!(
        (thd.variables.lock_wait_timeout, Thd::new(2).variables.lock_wait_timeout),
        (31536000, 77)
    );
    assert_eq!(
        set(&mut thd, VarType::Session, "lock_wait_timeout", SetValue::Default),
        0
    );
    assert_eq!(thd.variables.lock_wait_timeout, 77);
    // As an account without a privilege.
    thd.security_ctx = SecurityContext::nobody();
    assert_eq!(
        set(&mut thd, VarType::Global, "lock_wait_timeout", SetValue::Default),
        1227
    );
    assert_eq!(set(&mut thd, VarType::Session, "sql_log_bin", SetValue::Int(0)), 1227);
    let mut map = session::security_ctx::AclMap::default();
    map.dynamic_privileges.insert("SYSTEM_VARIABLES_ADMIN".into(), false);
    thd.security_ctx.acl_map = Some(std::sync::Arc::new(map));
    assert_eq!(
        set(&mut thd, VarType::Global, "lock_wait_timeout", SetValue::Default),
        0
    );
    assert_eq!(set(&mut thd, VarType::PersistOnly, "back_log", SetValue::Int(80)), 3630);
    thd.variables.sql_mode = MODE_STRICT_ALL_TABLES;
    assert_eq!(
        set(&mut thd, VarType::Session, "sort_buffer_size", SetValue::Int(1)),
        1231
    );
}

/// `@@x`, assignments that belong together, and a key cache with a name; the answers are MySQL 9.7.4's.
fn references_and_whole_statements() {
    let mut thd = Thd::new(1);
    let last = |thd: &mut Thd| {
        let c = thd.da().conditions.last().cloned();
        thd.da().reset_status();
        thd.da().reset_conditions();
        c.map_or((0, String::new()), |c| {
            (c.mysql_errno, String::from_utf8(c.message_text).unwrap())
        })
    };
    let of = |thd: &mut Thd, scope, name: &str| SystemVariableRef::new(thd, scope, name.as_bytes());
    assert!(of(&mut thd, VarType::Global, "timestamp").is_err());
    let text = "Variable 'timestamp' is a SESSION variable";
    assert_eq!(last(&mut thd), (1238, text.into()));
    assert!(of(&mut thd, VarType::Session, "max_connections").is_err());
    assert_eq!(last(&mut thd).1, "Variable 'max_connections' is a GLOBAL variable");
    assert!(of(&mut thd, VarType::Default, "hot.max_connections").is_err());
    assert_eq!(last(&mut thd).1, "Unknown system variable 'hot.max_connections'");
    let var = of(&mut thd, VarType::Default, "Sql_Mode").unwrap();
    assert_eq!((var.sql_type(), var.global), (SysVarType::Text, false));
    let var = of(&mut thd, VarType::Default, "long_query_time").unwrap();
    assert_eq!(
        (var.sql_type(), var.read(&mut thd)),
        (SysVarType::Double, Value::Double(10.0))
    );

    // One wrong value keeps the others from being set.
    let make = |thd: &mut Thd, name: &str, value| -> Box<dyn SetVarBase> {
        Box::new(SetVar::new(thd, VarType::Session, name.as_bytes(), value).unwrap())
    };
    let mut list = vec![
        make(&mut thd, "sort_buffer_size", SetValue::Int(65536)),
        make(&mut thd, "autocommit", SetValue::Int(7)),
    ];
    let before = thd.variables.sort_buffer_size;
    assert!(sql_set_variables(&mut thd, &mut list).is_err());
    assert_eq!((last(&mut thd).0, thd.variables.sort_buffer_size), (1231, before));
    list.truncate(1);
    sql_set_variables(&mut thd, &mut list).unwrap();
    assert_eq!(thd.variables.sort_buffer_size, 65536);

    set_variable(&mut thd, VarType::Global, b"hot.key_buffer_size", SetValue::Int(8192)).unwrap();
    let text = "hot.key_buffer_size syntax is deprecated and will be removed in a future release";
    assert_eq!(last(&mut thd), (1287, text.into()));
    let var = of(&mut thd, VarType::Global, "hot.key_buffer_size").unwrap();
    assert_eq!(var.read(&mut thd), Value::Uint(8192));
    assert_eq!(session::GLOBAL.key_buffer_size.get(), 8 * 1024 * 1024);
    last(&mut thd);
}

fn status_variables_are_mysqls() {
    let wanted = |s: &'static str| s.lines().map(str::to_string).collect::<Vec<String>>();
    let mut thd = Thd::new(3);
    let names = |rows: Vec<(String, Value)>| rows.into_iter().map(|r| r.0).collect::<Vec<_>>();
    let all = wanted(include_str!("status.txt"));
    let ours = names(show_status(&mut thd, None));
    let first = ours.iter().zip(&all).find(|(a, b)| a != b);
    assert_eq!((first, ours.len()), (None, all.len()));
    let session_only = [
        "Compression",
        "Compression_algorithm",
        "Compression_level",
        "Last_query_cost",
        "Last_query_partial_plans",
        "Tls_sni_server_name",
    ];
    let sum = SessionStatus::new();
    thd.shared.status.com[com_index("select")].add(2);
    thd.shared.status.questions.add(3);
    thd.shared.status.add_to(&sum);
    thd.shared.status.add_to(&sum);
    let rows = show_status(&mut thd, Some(&sum));
    let of = |n: &str| rows.iter().find(|r| r.0 == n).unwrap().1.clone();
    assert_eq!((of("Com_select"), of("Questions")), (Value::Uint(4), Value::Uint(6)));
    let global: Vec<String> = all
        .into_iter()
        .filter(|n| !session_only.contains(&n.as_str()))
        .collect();
    assert_eq!(names(rows), global);
}
