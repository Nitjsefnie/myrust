// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc (my_long_early_options, my_long_options).

//! The options of the program that are no system variables, or give one its value in a way of their own
//! (`--character-set-server`, `--autocommit`). `OPT` has their values.

use crate::sys_vars::ArgType::{NoArg, OptArg, ReqArg};
use crate::sys_vars::kinds::KindType;
use crate::sys_vars::*;
use crate::sys_vars_def::TX_ISOLATION_NAMES;
use std::borrow::Cow;

pub static CHECK_TABLE_FUN_MODE_NAMES: Names = &["WARN", "ABORT"];
pub static TC_HEURISTIC_RECOVER_NAMES: Names = &["OFF", "COMMIT", "ROLLBACK"];
pub static UPGRADE_MODE_NAMES: Names = &["NONE", "MINIMAL", "AUTO", "FORCE"];

macro_rules! options {
    ($($g:ident: $gk:ident($($ga:expr),*) = $gd:expr, $gp:expr, $gc:expr;)*) => {
        pub struct MysqldOptions {
            $(pub $g: <kinds::$gk as KindType>::Cell,)*
        }

        pub static OPT: MysqldOptions = MysqldOptions { $($g: kinds::$gk::cell($gd),)* };

        pub static MYSQLD_OPTIONS: &[SysVar] = &[
            $(SysVar {
                name: stringify!($g), comment: Cow::Borrowed($gc), kind: Kind::$gk($($ga),*),
                default: kinds::$gk::value($gd), props: $gp.scope(GLOBAL_SCOPE), alias_of: None,
                access: Access::Global {
                    get: || Field::get(&OPT.$g.get()),
                    put: |x| {
                        let mut v = OPT.$g.get();
                        Field::put(&mut v, x);
                        OPT.$g.set(v);
                    },
                },
            },)*
        ];
    };
}

options! {
    daemonize: Bool() = false, P.cmd(NoArg).early().short(b'D'),
        "Run mysqld as sysv daemon";
    skip_grant_tables: Bool() = false, P.cmd(NoArg).early(),
        "Start without grant tables. This gives all users FULL ACCESS to all tables.";
    check_table_functions: Enum(CHECK_TABLE_FUN_MODE_NAMES) = 1, P.cmd(ReqArg).early(),
        "On upgrade, the server attempts to open tables with SQL functions in their DEFAULT, INDEX, and PARTITION clauses, virtual columns, and CONSTRAINTs. WARN runs the test but proceeds even if potential issues are found; ABORT (default) stops the server if potential issues are found.";
    help: Bool() = false, P.cmd(NoArg).early().short(b'?'),
        "Display this help and exit.";
    verbose: Bool() = false, P.cmd(NoArg).early().short(b'v'),
        "Used with --help option for detailed help.";
    version: NoValue() = false, P.cmd(NoArg).early().short(b'V').no_value(),
        "Output version information and exit.";
    version_with_update: NoValue() = false, P.cmd(NoArg).early().no_value(),
        "Output version information including the update component and exit.";
    initialize: Bool() = false, P.cmd(NoArg).early().short(b'I'),
        "Create the default database and exit. Create a super user with a random expired password and store it into the log.";
    initialize_insecure: Bool() = false, P.cmd(NoArg).early(),
        "Create the default database and exit. Create a super user with empty password.";
    keyring_migration_source: Str() = None, P.cmd(ReqArg).early(),
        "Keyring plugin from where the keys needs to be migrated to. This option must be specified along with --keyring-migration-destination.";
    keyring_migration_destination: Str() = None, P.cmd(ReqArg).early(),
        "Keyring plugin or component to which the keys are migrated to.";
    keyring_migration_user: Str() = None, P.cmd(ReqArg).early(),
        "User to login to server.";
    keyring_migration_host: Str() = None, P.cmd(ReqArg).early(),
        "Connect to host.";
    keyring_migration_password: Str() = None, P.cmd(OptArg).early().short(b'p').no_value(),
        "Password to use when connecting to server during keyring migration. If password value is not specified then it will be asked from the tty.";
    keyring_migration_socket: Str() = None, P.cmd(ReqArg).early(),
        "The socket file to use for connection.";
    keyring_migration_port: Ulong(0, 0, 1) = 0, P.cmd(ReqArg).early(),
        "Port number to use for connection.";
    keyring_migration_to_component: Bool() = false, P.cmd(NoArg).early(),
        "Migrate from keyring plugin to keyring component.";
    keyring_migration_from_component: Bool() = false, P.cmd(NoArg).early(),
        "Migrate from keyring component to keyring plugin.";
    validate_config: Bool() = false, P.cmd(NoArg).early(),
        "Validate the server configuration specified by the user.";
    allow_suspicious_udfs: Bool() = false, P.cmd(NoArg),
        "Allows use of UDFs consisting of only one symbol xxx() without corresponding xxx_init() or xxx_deinit(). That also means that one can load any function from any library, for example exit() from libc.so";
    ansi: NoValue() = false, P.cmd(NoArg).short(b'a').no_value(),
        "Use ANSI SQL syntax instead of MySQL syntax. This mode will also set transaction isolation level 'serializable'.";
    autocommit: Bool() = true, P.cmd(OptArg),
        "Set default value for autocommit (0 or 1)";
    binlog_do_db: Str() = None, P.cmd(ReqArg).no_value(),
        "Include only updates to the specified database when writing the binary log.";
    binlog_ignore_db: Str() = None, P.cmd(ReqArg).no_value(),
        "Exclude updates to the specified database when writing the binary log.";
    character_set_filesystem: Str() = Some("binary"), P.cmd(ReqArg),
        "Set the filesystem character set.";
    character_set_server: Str() = Some("utf8mb4"), P.cmd(ReqArg).short(b'C'),
        "Set the default character set.";
    chroot: Str() = None, P.cmd(ReqArg).short(b'r'),
        "Chroot mysqld daemon during startup.";
    collation_server: Str() = Some("utf8mb4_0900_ai_ci"), P.cmd(ReqArg),
        "Set the default collation.";
    console: Bool() = false, P.cmd(NoArg),
        "Write error output on screen; don't remove the console window on windows.";
    core_file: NoValue() = false, P.cmd(NoArg).no_value(),
        "Write core on errors.";
    default_storage_engine: Str() = Some("InnoDB"), P.cmd(ReqArg),
        "The default storage engine for new tables";
    default_tmp_storage_engine: Str() = Some("InnoDB"), P.cmd(ReqArg),
        "The default storage engine for new explicit temporary tables";
    default_time_zone: Str() = None, P.cmd(ReqArg),
        "Set the default time zone.";
    exit_info: Long(0, 0, 1) = 0, P.cmd(OptArg).short(b'T').no_value(),
        "Used for debugging. Use at your own risk.";
    external_locking: Bool() = false, P.cmd(NoArg),
        "Use system (external) locking (disabled by default).  With this option enabled you can run myisamchk to test (not repair) tables while the MySQL server is running. Disable with --skip-external-locking.";
    gdb: Bool() = false, P.cmd(NoArg),
        "Set up signals usable for debugging.";
    super_large_pages: Bool() = false, P.cmd(OptArg),
        "Enable support for super large pages.";
    lc_messages: Str() = Some("en_US"), P.cmd(ReqArg),
        "Set the language used for the error messages.";
    lc_time_names: Str() = Some("en_US"), P.cmd(ReqArg),
        "Set the language used for the month names and the days of the week.";
    log_bin: Str() = Some("binlog"), P.cmd(OptArg),
        "Configures the name prefix to use for binary log files. If the --log-bin option is not supplied, the name prefix defaults to \"binlog\". If the --log-bin option is supplied without argument, the name prefix defaults to \"HOSTNAME-bin\", where HOSTNAME is the machine's hostname. To set a different name prefix for binary log files, use --log-bin=name. To disable binary logging, use the --skip-log-bin or --disable-log-bin option.";
    log_bin_index: Str() = None, P.cmd(ReqArg),
        "File that holds the names for binary log files.";
    relay_log_index: Str() = None, P.cmd(ReqArg),
        "File that holds the names for relay log files.";
    log_isam: Str() = Some("myisam.log"), P.cmd(OptArg),
        "Log all MyISAM changes to file.";
    log_short_format: Bool() = false, P.cmd(NoArg),
        "Don't log extra information to update and slow-query logs.";
    log_tc: Str() = Some("tc.log"), P.cmd(ReqArg),
        "Path to transaction coordinator log (used for transactions that affect more than one storage engine, when binary log is disabled).";
    log_tc_size: Ulong(6 * 4096, u64::MAX, 4096) = 6 * 4096, P.cmd(ReqArg),
        "Size of transaction coordinator log.";
    master_retry_count: Ulong(0, 0, 1) = 10, P.cmd(ReqArg),
        "The number of times this replica will attempt to connect to a source before giving up. This option is deprecated and will be removed in a future version. Use 'CHANGE REPLICATION SOURCE TO SOURCE_RETRY_COUNT = <num>' instead.";
    max_binlog_dump_events: Int(0, 0, 1) = 0, P.cmd(ReqArg),
        "Option used by mysql-test for debugging and testing of replication.";
    memlock: Bool() = false, P.cmd(NoArg),
        "Lock mysqld in memory.";
    port_open_timeout: Uint(0, 0, 1) = 0, P.cmd(ReqArg),
        "Maximum time in seconds to wait for the port to become free. (Default: No wait).";
    replicate_do_db: Str() = None, P.cmd(ReqArg).no_value(),
        "Make replication applier threads apply only changes to the specified database. To specify more than one database, use the directive multiple times, once for each database. Note that this will only work if you do not use cross-database queries such as UPDATE some_db.some_table SET foo='bar' while having selected a different or no database. If you need cross database updates to work, make sure you have 3.23.28 or later, and use replicate-wild-do-table=db_name.%.";
    replicate_do_table: Str() = None, P.cmd(ReqArg).no_value(),
        "Make replication applier threads apply only changes to the specified table. To specify more than one table, use the directive multiple times, once for each table. This will work for cross-database updates, in contrast to replicate-do-db.";
    replicate_ignore_db: Str() = None, P.cmd(ReqArg).no_value(),
        "Make replication applier threads skip changes to the specified database. To specify more than one database to ignore, use this option multiple times, once for each database. If there are statements that update multiple databases, this will work correctly only when the source server uses binlog_format=ROW.";
    replicate_ignore_table: Str() = None, P.cmd(ReqArg).no_value(),
        "Make replication applier threads skip changes to the specified table.To ignore more than one table, use the option multiple times, once for each table. If there are statements that update multiple tables, this will work correctly only when the source server uses binlog_format=ROW.";
    replicate_rewrite_db: Str() = None, P.cmd(ReqArg).no_value(),
        "Make replication applier threads rename a database, so changes in one database on the source will be applied in another database on this replica. Example: replicate-rewrite-db=source_db_name->replica_db_name.";
    replicate_same_server_id: Bool() = false, P.cmd(NoArg),
        "In replication, if set to 1, do not skip events having our server id. Default value is 0 (to break infinite loops in circular replication). Can't be set to 1 if --log-replica-updates is used.";
    replicate_wild_do_table: Str() = None, P.cmd(ReqArg).no_value(),
        "Make replication applier threads apply changes only in tables that match the specified wildcard pattern. To specify more than one pattern, use the option multiple times, once for each pattern. If there are statements that update both tables that are included and excluded by the pattern, this will only work correctly when the source server uses binlog_format=ROW. Example: replicate-wild-do-table=foo%.bar% will replicate only updates to tables in all databases that start with foo and whose table names start with bar.";
    replicate_wild_ignore_table: Str() = None, P.cmd(ReqArg).no_value(),
        "Make replication applier threads skip changes to tables that match the specified wildcard pattern. To specify more than one pattern, use the option multiple times, once for each pattern. If there are statements that update both tables that are included and tables that are excluded by the pattern, this will only work correctly when the source server uses binlog_format=ROW. Example: when using replicate-wild-ignore-table=foo%.bar%, the applier thread will not apply updates to tables in databases that start with foo and whose table names start with bar.";
    safe_user_create: Bool() = false, P.cmd(NoArg),
        "Don't allow new user creation by the user who has no write privileges to the mysql.user table.";
    show_replica_auth_info: Bool() = false, P.cmd(NoArg),
        "Include user and password in SHOW REPLICAS statements.";
    show_slave_auth_info: Bool() = false, P.cmd(NoArg),
        "This option is deprecated and will be removed in a future version. Use show-replica-auth-info instead.";
    skip_new: NoValue() = false, P.cmd(NoArg).no_value(),
        "Don't use new, possibly wrong routines.";
    skip_stack_trace: NoValue() = false, P.cmd(NoArg).no_value(),
        "Don't print a stack trace on failure.";
    sporadic_binlog_dump_fail: Bool() = false, P.cmd(NoArg),
        "Option used by mysql-test for debugging and testing of replication.";
    symbolic_links: Bool() = false, P.cmd(NoArg).short(b's'),
        "Enable symbolic link support (deprecated and will be removed in a future  release).";
    sysdate_is_now: Bool() = false, P.cmd(NoArg),
        "Non-default option to alias SYSDATE() to NOW() to make it safe-replicable. Since 5.0, SYSDATE() returns a `dynamic' value different for different invocations, even within the same statement.";
    tc_heuristic_recover: Enum(TC_HEURISTIC_RECOVER_NAMES) = 0, P.cmd(ReqArg),
        "Decision to use in heuristic recover process. Possible values are OFF, COMMIT or ROLLBACK.";
    transaction_isolation: Enum(TX_ISOLATION_NAMES) = 2, P.cmd(ReqArg),
        "Default transaction isolation level.";
    transaction_read_only: Bool() = false, P.cmd(OptArg),
        "Default transaction access mode. True if transactions are read-only.";
    user: Str() = None, P.cmd(ReqArg).short(b'u').no_value(),
        "Run mysqld daemon as user.";
    early_plugin_load: Str() = None, P.cmd(ReqArg).no_value(),
        "Optional semicolon-separated list of plugins to load before storage engine initialization, where each plugin is identified as name=library, where name is the plugin name and library is the plugin library in plugin_dir.";
    plugin_load: Str() = None, P.cmd(ReqArg).no_value(),
        "Optional semicolon-separated list of plugins to load, where each plugin is identified as name=library, where name is the plugin name and library is the plugin library in plugin_dir.";
    plugin_load_add: Str() = None, P.cmd(ReqArg).no_value(),
        "Optional semicolon-separated list of plugins to load, where each plugin is identified as name=library, where name is the plugin name and library is the plugin library in plugin_dir. This option adds to the list specified by --plugin-load in an incremental way. Multiple --plugin-load-add are supported.";
    upgrade: Enum(UPGRADE_MODE_NAMES) = 2, P.cmd(ReqArg),
        "Set server upgrade mode. NONE to abort server if automatic upgrade of the server is needed; MINIMAL to start the server, but skip upgrade steps that are not absolutely necessary; AUTO (default) to upgrade the server if required; FORCE to force upgrade server.";

}
