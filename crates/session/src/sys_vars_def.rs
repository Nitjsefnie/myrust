// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sys_vars.cc, sql/ssl_init_callback.cc, sql/auth/sha2_password.cc,
// sql/auth/sql_authentication.cc, storage/innobase/handler/ha_innodb.cc, storage/myisam/ha_myisam.cc,
// storage/ndb/plugin/ha_ndbcluster.cc, storage/ndb/plugin/ha_ndbinfo.cc, plugin/x/src/variables/system_variables.cc,
// plugin/fulltext/ngram_parser/plugin_ngram.cc.

//! Every system variable: name, class with its limits, default, properties, comment.

use crate::charset::{BINARY, UTF8MB4_0900_AI_CI};
use crate::query_options::*;
use crate::sql_mode::*;
use crate::sys_vars::ArgType::{NoArg, OptArg, ReqArg};
use crate::sys_vars::kinds::KindType;
use crate::sys_vars::*;
use std::borrow::Cow;

pub static BINLOG_FORMAT_NAMES: Names = &["MIXED", "STATEMENT", "ROW"];
pub static RBR_EXEC_MODE_NAMES: Names = &["STRICT", "IDEMPOTENT"];
pub static BINLOG_ROW_IMAGE_NAMES: Names = &["MINIMAL", "NOBLOB", "FULL"];
pub static BINLOG_ROW_METADATA_NAMES: Names = &["MINIMAL", "FULL"];
pub static SESSION_TRACK_GTIDS_NAMES: Names = &["OFF", "OWN_GTID", "ALL_GTIDS"];
pub static COMPLETION_TYPE_NAMES: Names = &["NO_CHAIN", "CHAIN", "RELEASE"];
pub static CONCURRENT_INSERT_NAMES: Names = &["NEVER", "AUTO", "ALWAYS"];
pub static DELAY_KEY_WRITE_NAMES: Names = &["OFF", "ON", "ALL"];
pub static EVENT_SCHEDULER_NAMES: Names = &["OFF", "ON", "DISABLED"];
pub static BINLOG_ERROR_ACTION_LIST_NAMES: Names = &["IGNORE_ERROR", "ABORT_SERVER"];
pub static TIMESTAMP_TYPE_NAMES: Names = &["UTC", "SYSTEM"];
pub static OPTIMIZER_SWITCH_NAMES: Names = &["index_merge", "index_merge_union", "index_merge_sort_union", "index_merge_intersection", "engine_condition_pushdown", "index_condition_pushdown", "mrr", "mrr_cost_based", "block_nested_loop", "batched_key_access", "materialization", "semijoin", "loosescan", "firstmatch", "duplicateweedout", "subquery_materialization_cost_based", "use_index_extensions", "condition_fanout_filter", "derived_merge", "use_invisible_indexes", "skip_scan", "hash_join", "subquery_to_derived", "prefer_ordering_index", "hypergraph_optimizer", "derived_condition_pushdown", "hash_set_operations", "default"];
pub static FLAG_NAMES: Names = &["enabled", "one_line", "default"];
pub static FEATURE_NAMES: Names = &["greedy_search", "range_optimizer", "dynamic_range", "repeated_subselect", "default"];
pub static THREAD_HANDLING_NAMES: Names = &["one-thread-per-connection", "no-threads", "loaded-dynamically"];
pub static REPLICA_EXEC_MODE_NAMES: Names = &["STRICT", "IDEMPOTENT"];
pub static REPLICA_TYPE_CONVERSIONS_NAME_NAMES: Names = &["ALL_LOSSY", "ALL_NON_LOSSY", "ALL_UNSIGNED", "ALL_SIGNED"];
pub static BINLOG_CHECKSUM_TYPE_NAMES: Names = &["NONE", "CRC32"];
pub static SQL_MODE_NAMES: Names = &["REAL_AS_FLOAT", "PIPES_AS_CONCAT", "ANSI_QUOTES", "IGNORE_SPACE", "NOT_USED", "ONLY_FULL_GROUP_BY", "NO_UNSIGNED_SUBTRACTION", "NO_DIR_IN_CREATE", "NOT_USED_9", "NOT_USED_10", "NOT_USED_11", "NOT_USED_12", "NOT_USED_13", "NOT_USED_14", "NOT_USED_15", "NOT_USED_16", "NOT_USED_17", "NOT_USED_18", "ANSI", "NO_AUTO_VALUE_ON_ZERO", "NO_BACKSLASH_ESCAPES", "STRICT_TRANS_TABLES", "STRICT_ALL_TABLES", "NO_ZERO_IN_DATE", "NO_ZERO_DATE", "ALLOW_INVALID_DATES", "ERROR_FOR_DIVISION_BY_ZERO", "TRADITIONAL", "NOT_USED_29", "HIGH_NOT_PRECEDENCE", "NO_ENGINE_SUBSTITUTION", "PAD_CHAR_TO_FULL_LENGTH", "TIME_TRUNCATE_FRACTIONAL", "INTERPRET_UTF8_AS_UTF8MB4"];
pub static SSL_FIPS_MODE_NAMES: Names = &["OFF", "ON", "STRICT"];
pub static UPDATABLE_VIEWS_WITH_LIMIT_NAMES: Names = &["NO", "YES"];
pub static TX_ISOLATION_NAMES: Names = &["READ-UNCOMMITTED", "READ-COMMITTED", "REPEATABLE-READ", "SERIALIZABLE"];
pub static INTERNAL_TMP_MEM_STORAGE_ENGINE_NAMES: Names = &["MEMORY", "TempTable"];
pub static LOG_OUTPUT_NAMES: Names = &["NONE", "FILE", "TABLE"];
pub static NAMES: Names = &["OFF", "OFF_PERMISSIVE", "ON_PERMISSIVE", "ON"];
pub static MY_AES_OPMODE_NAMES: Names = &["aes-128-ecb", "aes-192-ecb", "aes-256-ecb", "aes-128-cbc", "aes-192-cbc", "aes-256-cbc", "aes-128-cfb1", "aes-192-cfb1", "aes-256-cfb1", "aes-128-cfb8", "aes-192-cfb8", "aes-256-cfb8", "aes-128-cfb128", "aes-192-cfb128", "aes-256-cfb128", "aes-128-ofb", "aes-192-ofb", "aes-256-ofb"];
pub static SESSION_TRACK_TRANSACTION_INFO_NAMES: Names = &["OFF", "STATE", "CHARACTERISTICS"];
pub static RESULTSET_METADATA_NAMES: Names = &["NONE", "FULL"];
pub static BINLOG_ROW_VALUE_OPTIONS_NAMES: Names = &["PARTIAL_JSON"];
pub static USE_SECONDARY_ENGINE_VALUES_NAMES: Names = &["OFF", "ON", "FORCED"];
pub static GROUP_REPLICATION_CONSISTENCY_NAMES: Names = &["EVENTUAL", "BEFORE_ON_PRIMARY_FAILOVER", "BEFORE", "AFTER", "BEFORE_AND_AFTER"];
pub static TERMINOLOGY_USE_PREVIOUS_NAMES: Names = &["NONE", "BEFORE_8_0_26", "BEFORE_8_2_0"];
pub static EXPLAIN_FORMAT_NAMES: Names = &["TRADITIONAL", "TRADITIONAL_STRICT", "TREE", "JSON"];
pub static INNODB_CHECKSUM_ALGORITHM_NAMES: Names = &["crc32", "strict_crc32", "innodb", "strict_innodb", "none", "strict_none"];
pub static INNODB_FLUSH_METHOD_NAMES: Names = &["fsync", "O_DSYNC", "littlesync", "nosync", "O_DIRECT", "O_DIRECT_NO_FSYNC"];
pub static INNODB_DOUBLEWRITE_NAMES: Names = &["OFF", "ON", "DETECT_ONLY", "DETECT_AND_RECOVER", "FALSE", "TRUE"];
pub static BOOL_NAMES: Names = &["OFF", "ON"];
pub static INNODB_CHANGE_BUFFERING_NAMES: Names = &["none", "inserts", "deletes", "changes", "purges", "all"];
pub static INNODB_STATS_METHOD_NAMES: Names = &["nulls_equal", "nulls_unequal", "nulls_ignored"];
pub static INNODB_DEFAULT_ROW_FORMAT_NAMES: Names = &["redundant", "compact", "dynamic"];
pub static MYISAM_RECOVER_NAMES: Names = &["DEFAULT", "BACKUP", "FORCE", "QUICK", "OFF"];
pub static MYISAM_STATS_METHOD_NAMES: Names = &["nulls_unequal", "nulls_equal", "nulls_ignored"];
pub static DEFAULT_COLUMN_FORMAT_NAMES: Names = &["FIXED", "DYNAMIC"];
pub static DISTRIBUTION_NAMES: Names = &["KEYHASH", "LINHASH"];
pub static MGM_TLS_NAMES: Names = &["relaxed", "strict"];
pub static SLAVE_CONFLICT_ROLE_NAMES: Names = &["NONE", "SECONDARY", "PRIMARY", "PASS"];
pub static CACHING_SHA2_STORAGE_FORMAT_NAMES: Names = &["CRYPT5", "PBKDF2_SHA512"];
pub static MYSQLX_COMPRESSION_ALGORITHMS_NAMES: Names = &["DEFLATE_STREAM", "LZ4_MESSAGE", "ZSTD_STREAM"];
pub static ENFORCE_GTID_CONSISTENCY_NAMES: Names = &["OFF", "ON", "WARN"];

sys_vars! {
    session {
        auto_increment_increment: Ulong(1, 65535, 1) = 1, P.hint().cmd(OptArg).binlog(),
            "Auto-increment columns are incremented by this";
        auto_increment_offset: Ulong(1, 65535, 1) = 1, P.hint().cmd(OptArg).binlog(),
            "Offset added to Auto-increment columns. Used when auto-increment-increment != 1";
        windowing_use_high_precision: Bool() = true, P.hint().cmd(OptArg),
            "For SQL window functions, determines whether to enable inversion optimization for moving window frames \
            also for floating values.";
        cte_max_recursion_depth: Uint(0, u32::MAX as _, 1) = 1000, P.hint().cmd(ReqArg),
            "Abort a recursive common table expression if it does more than this number of iterations.";
        binlog_format: Enum(BINLOG_FORMAT_NAMES) = 2,
            P.cmd(ReqArg).check("binlog_format_check").update("fix_binlog_format_after_update").deprecated(""),
            "The format used when writing the binary log. ROW writes each changed row in a binary format. STATEMENT \
            writes SQL statements. MIXED writes SQL statements for most statements, and row format for statements \
            that cannot be replayed in a deterministic manner using SQL. If NDBCLUSTER is enabled and binlog-format \
            is MIXED, the format switches to row-based and back implicitly for each query accessing an NDBCLUSTER \
            table. This option is deprecated and will be removed in a future version.";
        rbr_exec_mode: Enum(RBR_EXEC_MODE_NAMES) = 0, P.check("prevent_global_rbr_exec_mode_idempotent"),
            "Modes for how row events should be executed. Legal values are STRICT (default) and IDEMPOTENT. In \
            IDEMPOTENT mode, the server will not throw errors for operations that are idempotent. In STRICT mode, \
            server will throw errors for the operations that cause a conflict.";
        binlog_row_image: Enum(BINLOG_ROW_IMAGE_NAMES) = 2, P.cmd(ReqArg).check("check_binlog_row_image"),
            "Controls whether rows should be logged in 'FULL', 'NOBLOB' or 'MINIMAL' formats. 'FULL', means that all \
            columns in the before and after image are logged. 'NOBLOB', means that mysqld avoids logging blob \
            columns whenever possible (e.g. blob column was not changed or is not part of primary key). 'MINIMAL', \
            means that a PK equivalent (PK columns or full row if there is no PK in the table) is logged in the \
            before image, and only changed columns are logged in the after image. (Default: FULL).";
        binlog_transaction_compression: Bool() = false, P.cmd(OptArg).check("check_binlog_trx_compression"),
            "Whether to compress transactions or not. Transactions are compressed using the ZSTD compression \
            algorythm.";
        binlog_transaction_compression_level_zstd: Uint(1, 22, 1) = 3,
            P.cmd(ReqArg).check("check_binlog_trx_compression"),
            "Specifies the transaction compression level for ZSTD transaction compression in the binary log.";
        session_track_gtids: Enum(SESSION_TRACK_GTIDS_NAMES) = 0,
            P.cmd(ReqArg).check("check_outside_trx").update("on_session_track_gtids_update"),
            "Controls the amount of global transaction ids to be included in the response packet sent by the \
            server.(Default: OFF).";
        binlog_direct_non_transactional_updates: Bool() = false, P.cmd(OptArg).check("binlog_direct_check"),
            "Causes updates to non-transactional engines using statement format to be written directly to binary \
            log, after executing them and before committing the transaction. Before using this option make sure \
            that there are no dependencies between transactional and non-transactional tables such as in the \
            statement INSERT INTO t_myisam SELECT * FROM t_innodb; otherwise, replicas may diverge.";
        explicit_defaults_for_timestamp: Bool() = true, P.cmd(OptArg).check("check_explicit_defaults_for_timestamp"),
            "This option causes CREATE TABLE to create all TIMESTAMP columns as NULL with DEFAULT NULL attribute, \
            Without this option, TIMESTAMP columns are NOT NULL and have implicit DEFAULT clauses. The old behavior \
            is deprecated. The variable can only be set by users having the SUPER privilege.";
        binlog_rows_query_log_events: Bool() = false, P.cmd(OptArg).check("check_session_admin"),
            "Allow writing of Rows_query_log events into binary log.";
        bulk_insert_buffer_size: Ulong(0, u64::MAX, 1) = 8192 * 1024, P.hint().cmd(ReqArg).check("check_session_admin"),
            "Size of tree cache used in bulk insert optimisation. Note that this is a limit per thread!";
        select_into_buffer_size: Ulong(IO_SIZE * 2, 2147483647, IO_SIZE) = 128 * 1024,
            P.hint().cmd(OptArg).check("check_session_admin_no_super"),
            "Buffer size for SELECT INTO OUTFILE/DUMPFILE.";
        select_into_disk_sync: Bool() = false, P.hint().cmd(OptArg),
            "Synchronize flushed buffer with disk for SELECT INTO OUTFILE/DUMPFILE.";
        select_into_disk_sync_delay: Uint(0, LONG_TIMEOUT, 1) = 0,
            P.hint().cmd(OptArg).check("check_session_admin_no_super"),
            "The delay in milliseconds after each buffer sync for SELECT INTO OUTFILE/DUMPFILE. Requires \
            select_into_sync_disk = ON.";
        completion_type: Enum(COMPLETION_TYPE_NAMES) = 0, P.cmd(ReqArg),
            "The transaction completion type, one of NO_CHAIN, CHAIN, RELEASE";
        information_schema_stats_expiry: Ulong(0, LONG_TIMEOUT, 1) = 24 * 60 * 60, P.cmd(ReqArg),
            "The number of seconds after which mysqld server will fetch data from storage engine and replace the \
            data in cache.";
        interactive_timeout: Ulong(1, LONG_TIMEOUT, 1) = 28800, P.cmd(ReqArg),
            "The number of seconds the server waits for activity on an interactive connection before closing it";
        join_buffer_size: Ulong(128, u64::MAX, 128) = 256 * 1024, P.hint().cmd(ReqArg),
            "The size of the buffer that is used for full joins";
        lock_wait_timeout: Ulong(1, LONG_TIMEOUT, 1) = LONG_TIMEOUT, P.hint().cmd(ReqArg),
            "Timeout in seconds to wait for a lock before returning an error.";
        long_query_time: Double(0.0, LONG_TIMEOUT as f64) = 10.0, P.cmd(ReqArg).update("update_cached_long_query_time"),
            "Log all queries that have taken more than long_query_time seconds to execute to file. The argument will \
            be treated as a decimal value with microsecond precision";
        low_priority_updates: Bool() = false,
            P.cmd(OptArg).check("check_session_admin_no_super").update("fix_low_prio_updates"),
            "INSERT/DELETE/UPDATE has lower priority than selects";
        max_allowed_packet: Ulong(1024, 1024 * 1024 * 1024, 1024) = 64 * 1024 * 1024,
            P.cmd(ReqArg).check("check_max_allowed_packet"),
            "Max packet length to send to or receive from the server";
        max_delayed_threads: Ulong(0, 16384, 1) = 20, P.cmd(ReqArg).check("check_max_delayed_threads").deprecated(""),
            "Don't start more than this number of threads to handle INSERT DELAYED statements. If set to zero INSERT \
            DELAYED will be not used. This variable is deprecated along with INSERT DELAYED.";
        max_error_count: Ulong(0, 65535, 1) = 1024, P.hint().cmd(ReqArg).check("check_session_admin_no_super"),
            "Max number of errors/warnings to store for a statement";
        max_heap_table_size: Ulonglong(16384, u64::MAX, 1024) = 16 * 1024 * 1024, P.hint().cmd(ReqArg),
            "Don't allow creation of heap tables bigger than this";
        pseudo_thread_id: Uint(0, u32::MAX as _, 1) = 0, P.session_only().binlog().check("check_session_admin"),
            "This variable is for internal server use";
        max_join_size: Ulonglong(1, HA_POS_ERROR, 1) = HA_POS_ERROR, P.hint().cmd(ReqArg).update("fix_max_join_size"),
            "Joins that are probably going to read more than max_join_size records return an error";
        max_seeks_for_key: Ulong(1, u64::MAX, 1) = u64::MAX, P.hint().cmd(ReqArg),
            "Limit assumed max number of seeks when looking up rows based on a key";
        max_length_for_sort_data: Ulong(4, 8192 * 1024, 1) = 4096, P.hint().cmd(ReqArg).deprecated(""),
            "This variable is deprecated and will be removed in a future release.";
        max_points_in_geometry: Ulong(3, 1024 * 1024, 1) = 64 * 1024, P.hint().cmd(OptArg),
            "Maximum number of points in a geometry";
        max_sort_length: Ulong(4, 8192 * 1024, 1) = 1024, P.hint().cmd(ReqArg),
            "The number of bytes to use when sorting long values with PAD SPACE collations (only the first \
            max_sort_length bytes of each value are used; the rest are ignored)";
        max_sp_recursion_depth: Ulong(0, 255, 1) = 0, P.cmd(OptArg),
            "Maximum stored procedure recursion depth";
        max_user_connections: Uint(0, u32::MAX as _, 1) = 0, P.cmd(ReqArg).check("session_readonly"),
            "The maximum number of active connections for a single user (0 = no limit)";
        min_examined_row_limit: Ulong(0, u64::MAX, 1) = 0, P.cmd(ReqArg).check("check_session_admin_no_super"),
            "Don't write queries to slow log that examine fewer rows than that";
        net_buffer_length: Ulong(1024, 1024 * 1024, 1024) = 16384, P.cmd(ReqArg).check("check_net_buffer_length"),
            "Buffer length for TCP/IP and socket communication";
        net_read_timeout: Ulong(1, LONG_TIMEOUT, 1) = 30, P.cmd(ReqArg).update("fix_net_read_timeout"),
            "Number of seconds to wait for more data from a connection before aborting the read";
        net_write_timeout: Ulong(1, LONG_TIMEOUT, 1) = 60, P.cmd(ReqArg).update("fix_net_write_timeout"),
            "Number of seconds to wait for a block to be written to a connection before aborting the write";
        net_retry_count: Ulong(1, u64::MAX, 1) = 10, P.cmd(ReqArg).update("fix_net_retry_count"),
            "If a read on a communication port is interrupted, retry this many times before giving up";
        old_alter_table: Bool() = false, P.cmd(OptArg),
            "Use old, non-optimized alter table";
        optimizer_prune_level: Ulong(0, 1, 1) = 1, P.hint().cmd(ReqArg),
            "Controls the heuristic(s) applied during query optimization to prune less-promising partial plans from \
            the optimizer search space. Meaning: 0 - do not apply any heuristic, thus perform exhaustive search; 1 \
            - prune plans based on number of retrieved rows";
        optimizer_search_depth: Ulong(0, 62, 1) = 62, P.hint().cmd(ReqArg),
            "Maximum depth of search performed by the query optimizer. Values larger than the number of relations in \
            a query result in better query plans, but take longer to compile a query. Values smaller than the \
            number of tables in a relation result in faster optimization, but may produce very bad query plans. If \
            set to 0, the system will automatically pick a reasonable value";
        optimizer_max_subgraph_pairs: Ulong(1, 2147483647, 1) = 100000, P.hint().cmd(ReqArg),
            "Maximum depth of subgraph pairs a query can have before the hypergraph join optimizer starts reducing \
            the search space heuristically. Larger values may result in better query plans for large queries, but \
            also more time and memory spent during planning. Increasing this larger than the actual number of \
            subgraph pairs in the query will have no further effect. Ignored by the old (non-hypergraph) join \
            optimizer";
        range_optimizer_max_mem_size: Ulong(0, u64::MAX, 1) = 8388608, P.hint().cmd(ReqArg),
            "Maximum amount of memory used by the range optimizer to allocate predicates during range analysis. The \
            larger the number, more memory may be consumed during range analysis. If the value is too low to \
            completed range optimization of a query, index range scan will not be considered for this query. A \
            value of 0 means range optimizer does not have any cap on memory. ";
        histogram_generation_max_mem_size: Ulonglong(1000000, u64::MAX, 1) = 20000000,
            P.cmd(ReqArg).check("check_session_admin"),
            "Maximum amount of memory available for generating histograms";
        parser_max_mem_size: Ulonglong(10 * 1000 * 1000, u64::MAX, 1) = u64::MAX,
            P.cmd(ReqArg).check("limit_parser_max_mem_size"),
            "Maximum amount of memory available to the parser";
        optimizer_switch: Flagset(OPTIMIZER_SWITCH_NAMES) = 1 << 0 | 1 << 1 | 1 << 2 | 1 << 3 | 1 << 4 | 1 << 5 | 1 << 6 | 1 << 7 | 1 << 8 | 1 << 10 | 1 << 11 | 1 << 12 | 1 << 13 | 1 << 14 | 1 << 15 | 1 << 16 | 1 << 17 | 1 << 18 | 1 << 20 | 1 << 21 | 1 << 23 | 1 << 25 | 1 << 26,
            P.hint().cmd(ReqArg).check("check_optimizer_switch"),
            "optimizer_switch=option=val[,option=val...], where option is one of {index_merge, index_merge_union, \
            index_merge_sort_union, index_merge_intersection, engine_condition_pushdown, index_condition_pushdown, \
            mrr, mrr_cost_based, materialization, semijoin, loosescan, firstmatch, duplicateweedout, \
            subquery_materialization_cost_based, skip_scan, block_nested_loop, batched_key_access, \
            use_index_extensions, condition_fanout_filter, derived_merge, hash_join, subquery_to_derived, \
            prefer_ordering_index, derived_condition_pushdown, hash_set_operations} and val is one of {on, off, \
            default}";
        connection_memory_limit: Ulonglong(1024 * 1024 * 2, u64::MAX, 1) = u64::MAX,
            P.cmd(ReqArg).check("check_session_admin"),
            "Maximum amount of memory connection can consume";
        connection_memory_chunk_size: Ulong(1, 1024 * 1024 * 512, 1) = 8192, P.cmd(ReqArg).check("check_session_admin"),
            "Chunk size regulating frequency of updating the global memory counter";
        global_connection_memory_tracking: Bool() = false, P.cmd(OptArg).check("check_session_admin"),
            "Enable updating the global memory counter and checking the global connection memory limit exceeding";
        end_markers_in_json: Bool() = false, P.hint().cmd(OptArg),
            "In JSON output (\"EXPLAIN FORMAT=JSON\" and optimizer trace), if variable is set to 1, repeats the \
            structure's key (if it has one) near the closing bracket";
        optimizer_trace: Flagset(FLAG_NAMES) = 0, P.cmd(ReqArg),
            "Controls tracing of the Optimizer: optimizer_trace=option=val[,option=val...], where option is one of \
            {enabled, one_line} and val is one of {on, default}";
        optimizer_trace_features: Flagset(FEATURE_NAMES) = 1 << 0 | 1 << 1 | 1 << 2 | 1 << 3, P.cmd(ReqArg),
            "Enables/disables tracing of selected features of the Optimizer: \
            optimizer_trace_features=option=val[,option=val...], where option is one of {greedy_search, \
            range_optimizer, dynamic_range, repeated_subselect} and val is one of {on, off, default}";
        optimizer_trace_offset: Long(i64::MIN, i64::MAX, 1) = -1, P.cmd(ReqArg).update("optimizer_trace_update"),
            "Offset of first optimizer trace to show; see manual";
        optimizer_trace_limit: Long(0, i64::MAX, 1) = 1, P.cmd(ReqArg).update("optimizer_trace_update"),
            "Maximum number of shown optimizer traces";
        optimizer_trace_max_mem_size: Ulong(0, u64::MAX, 1) = 1024 * 1024, P.cmd(ReqArg),
            "Maximum allowed cumulated size of stored optimizer traces";
        preload_buffer_size: Ulong(1024, 1024 * 1024 * 1024, 1) = 32768,
            P.cmd(ReqArg).check("check_session_admin_no_super"),
            "The size of the buffer that is allocated when preloading indexes";
        read_buffer_size: Ulong(IO_SIZE * 2, 2147483647, IO_SIZE) = 128 * 1024, P.hint().cmd(ReqArg),
            "Each thread that does a sequential scan allocates a buffer of this size for each table it scans. If you \
            do many sequential scans, you may want to increase this value";
        read_rnd_buffer_size: Ulong(1, 2147483647, 1) = 256 * 1024, P.hint().cmd(ReqArg),
            "When reading rows in sorted order after a sort, the rows are read through this buffer to avoid a disk \
            seeks";
        div_precision_increment: Ulong(0, 30, 1) = 4, P.hint().cmd(ReqArg),
            "Precision of the result of '/' operator will be increased on that value";
        eq_range_index_dive_limit: Uint(0, u32::MAX as _, 1) = 200, P.hint().cmd(ReqArg),
            "The optimizer will use existing index statistics instead of doing index dives for equality ranges if \
            the number of equality ranges for the index is larger than or equal to this number. If set to 0, index \
            dives are always used.";
        range_alloc_block_size: Ulong(4 * 1024, u32::MAX as _, 1024) = 4 * 1024, P.hint().cmd(ReqArg),
            "Allocation block size for storing ranges during optimization";
        query_alloc_block_size: Ulong(1024, u32::MAX as _, 1024) = 8 * 1024, P.cmd(ReqArg).update("fix_thd_mem_root"),
            "Allocation block size for query parsing and execution";
        query_prealloc_size: Ulong(8 * 1024, u64::MAX, 1024) = 8 * 1024, P.cmd(ReqArg).deprecated(""),
            "Persistent buffer for query parsing and execution";
        transaction_alloc_block_size: Ulong(1024, 128 * 1024, 1024) = 8 * 1024,
            P.cmd(ReqArg).update("fix_trans_mem_root"),
            "Allocation block size for transactions to be stored in binary log";
        transaction_prealloc_size: Ulong(1024, 128 * 1024, 1024) = 4 * 1024, P.cmd(ReqArg).deprecated(""),
            "Persistent buffer for transactions to be stored in binary log";
        sort_buffer_size: Ulong(32 * 1024, u64::MAX, 1) = 256 * 1024, P.hint().cmd(ReqArg),
            "Each thread that needs to do a sort allocates a buffer of this size";
        sql_mode: Set(SQL_MODE_NAMES) = MODE_ONLY_FULL_GROUP_BY
            | MODE_STRICT_TRANS_TABLES
            | MODE_NO_ZERO_IN_DATE
            | MODE_NO_ZERO_DATE
            | MODE_ERROR_FOR_DIVISION_BY_ZERO
            | MODE_NO_ENGINE_SUBSTITUTION,
            P.hint().cmd(ReqArg).check("check_sql_mode").update("fix_sql_mode"),
            "Syntax: sql-mode=mode[,mode[,mode...]]. See the manual for the complete list of valid sql modes";
        max_execution_time: Ulong(0, u64::MAX, 1) = 0, P.hint().cmd(ReqArg),
            "Kill SELECT statement that takes over the specified number of milliseconds";
        updatable_views_with_limit: Enum(UPDATABLE_VIEWS_WITH_LIMIT_NAMES) = 1, P.hint().cmd(ReqArg),
            "YES = Don't issue an error message (warning only) if a VIEW without presence of a key of the underlying \
            table is used in queries with a LIMIT clause for updating. NO = Prohibit update of a VIEW, which does \
            not contain a key of the underlying table and the query uses a LIMIT clause (usually get from GUI tools)";
        transaction_isolation: Enum(TX_ISOLATION_NAMES) = 2, P.trilevel().check("check_transaction_isolation"),
            "Default transaction isolation level";
        transaction_read_only: Bool() = false, P.trilevel().check("check_transaction_read_only"),
            "Set default transaction access mode to read only.";
        tmp_table_size: Ulonglong(1024, u64::MAX, 1) = 16 * 1024 * 1024, P.hint().cmd(ReqArg),
            "If an internal in-memory temporary table in the MEMORY or TempTable storage engine exceeds this size, \
            MySQL will automatically convert it to an on-disk table ";
        wait_timeout: Ulong(1, LONG_TIMEOUT, 1) = 28800, P.cmd(ReqArg),
            "The number of seconds the server waits for activity on a connection before closing it";
        internal_tmp_mem_storage_engine: Enum(INTERNAL_TMP_MEM_STORAGE_ENGINE_NAMES) = 1,
            P.hint().cmd(ReqArg).check("check_session_admin_no_super"),
            "The default storage engine for in-memory internal temporary tables.";
        external_table_storage_engine: Str() = None, P.cmd(ReqArg).check("check_external_table_storage_engine"),
            "Default storage engine for external tables";
        external_table_secondary_storage_engine: Str() = None, P.cmd(ReqArg),
            "Default secondary storage engine for external tables";
        big_tables: Bool() = false, P.hint().cmd(OptArg),
            "Allow big result sets by saving all temporary sets on file (Solves most 'table full' errors)";
        sql_log_bin: Bool() = true, P.session_only().check("check_sql_log_bin").update("fix_sql_log_bin_after_update"),
            "Controls whether logging to the binary log is done";
        profiling_history_size: Ulong(0, 100, 1) = 15, P.cmd(ReqArg).deprecated(""),
            "Limit of query profiling memory";
        sql_select_limit: Ulonglong(0, HA_POS_ERROR, 1) = HA_POS_ERROR, P.hint(),
            "The maximum number of rows to return from SELECT statements";
        default_week_format: Ulong(0, 7, 1) = 0, P.cmd(ReqArg),
            "The default week format used by WEEK() functions";
        group_concat_max_len: Ulong(4, u64::MAX, 1) = 1024, P.hint().cmd(ReqArg),
            "The maximum length of the result of function  GROUP_CONCAT()";
        keep_files_on_create: Bool() = false, P.cmd(OptArg),
            "Don't overwrite stale .MYD and .MYI even if no directory is specified";
        original_commit_timestamp: Ulonglong(0, 33554432 * 1024 * 1024 * 1024, 1) = 33554432 * 1024 * 1024 * 1024,
            P.session_only().binlog().check("check_session_admin_or_replication_applier"),
            "The time when the current transaction was committed on the originating source, measured in microseconds \
            since 1970 (the \"epoch\").";
        pseudo_replica_mode: Bool() = false, P.session_only().check("check_pseudo_replica_mode"),
            "Internal variable that will be enabled while applying a Format_description_log_event encoded in a \
            BINLOG statement printed by mysqlbinlog.";
        block_encryption_mode: Enum(MY_AES_OPMODE_NAMES) = 0, P.cmd(ReqArg),
            "mode for AES_ENCRYPT/AES_DECRYPT";
        session_track_system_variables: Str() = Some("time_zone,autocommit,character_set_client,character_set_results,character_set_connection"),
            P.cmd(ReqArg).os_charset().check("check_track_session_sys_vars").update("update_track_session_sys_vars"),
            "Track changes in registered system variables.";
        session_track_schema: Bool() = true, P.cmd(OptArg).update("update_session_track_schema"),
            "Track changes to the 'default schema'.";
        session_track_transaction_info: Enum(SESSION_TRACK_TRANSACTION_INFO_NAMES) = 0,
            P.cmd(ReqArg).update("update_session_track_tx_info"),
            "Track changes to the transaction attributes. OFF to disable; STATE to track just transaction state (Is \
            there an active transaction? Does it have any data? etc.); CHARACTERISTICS to track transaction state \
            and report all statements needed to start a transaction with the same characteristics (isolation level, \
            read only/read write, snapshot - but not any work done / data modified within the transaction).";
        session_track_state_change: Bool() = false, P.cmd(OptArg).update("update_session_track_state_change"),
            "Track changes to the 'session state'.";
        resultset_metadata: Enum(RESULTSET_METADATA_NAMES) = 1, P.session_only().check("check_resultset_metadata"),
            "Controls what meatadata the server will send to the client: either FULL (default) for all metadata, \
            NONE for no metadata.";
        binlog_row_value_options: Set(BINLOG_ROW_VALUE_OPTIONS_NAMES) = 0,
            P.cmd(ReqArg).check("check_binlog_row_value_options"),
            "When set to PARTIAL_JSON, this option enables a space-efficient row-based binary log format for UPDATE \
            statements that modify a JSON value using only the functions JSON_SET, JSON_REPLACE, and JSON_REMOVE. \
            For such updates, only the modified parts of the JSON document are included in the binary log, so small \
            changes of big documents may need significantly less space.";
        show_create_table_verbosity: Bool() = false, P.cmd(OptArg),
            "When this option is enabled, it increases the verbosity of 'SHOW CREATE TABLE'.";
        use_secondary_engine: Enum(USE_SECONDARY_ENGINE_VALUES_NAMES) = 1, P.session_only().hint(),
            "Controls preparation of SELECT statements against secondary storage engine. Valid values: \
            OFF/ON/FORCED. OFF = Prepare only against primary storage engine. ON = First prepare against secondary \
            storage engine, reprepare against primary storage engine if error. FORCED = Prepare all SELECT \
            statements referencing one or more base tables only against secondary storage engine.";
        enable_secondary_engine_statistics: Bool() = true, P.hint().cmd(OptArg),
            "When this option is enabled, the hypergraph query optimizer may fetchstatistics from the secondary \
            engine, if available";
        secondary_engine_cost_threshold: Double(0.0, 1.7976931348623157e+308) = 100000.0, P.hint().cmd(OptArg),
            "Controls which statements to consider for execution in a secondary storage engine. Only statements that \
            have a cost estimate higher than this value will be attempted executed in a secondary storage engine.";
        sql_require_primary_key: Bool() = false, P.hint().cmd(OptArg).binlog().check("check_session_admin"),
            "When set, tables must be created with a primary key, and an existing primary key cannot be removed with \
            'ALTER TABLE'. Attempts to do so will result in an error.";
        sql_generate_invisible_primary_key: Bool() = false, P.cmd(OptArg).check("check_session_admin"),
            "When set, if a table is created without a primary key then server generates invisible auto-increment \
            column as a primary key for the table.";
        show_gipk_in_create_table_and_information_schema: Bool() = true, P.cmd(OptArg),
            "When set, if a primary key is generated for a table then SHOW commands and INFORMATION_SCHEMA tables \
            shows generated invisible primary key definition.";
        group_replication_consistency: Enum(GROUP_REPLICATION_CONSISTENCY_NAMES) = 1,
            P.cmd(OptArg).check("check_group_replication_consistency"),
            "Transaction consistency guarantee, possible values: EVENTUAL, BEFORE_ON_PRIMARY_FAILOVER, BEFORE, \
            AFTER, BEFORE_AND_AFTER";
        original_server_version: Uint(0, 999999, 1) = 999999,
            P.session_only().binlog().check("check_session_admin_or_replication_applier"),
            "The version of the server where the transaction was originally executed";
        immediate_server_version: Uint(0, 999999, 1) = 999999,
            P.session_only().binlog().check("check_session_admin_or_replication_applier"),
            "The server version of the immediate server in the replication topology";
        default_table_encryption: Bool() = false,
            P.hint().cmd(OptArg).binlog().check("check_set_default_table_encryption_access"),
            "Database and tablespace are created with this default encryption property unless the user specifies an \
            explicit encryption property.";
        print_identified_with_as_hex: Bool() = false, P.cmd(OptArg),
            "SHOW CREATE USER will print the AS clause as HEX if it contains non-prinable characters";
        show_create_table_skip_secondary_engine: Bool() = false, P.session_only(),
            "SHOW CREATE TABLE will skip SECONDARY_ENGINE when printing the table definition";
        generated_random_password_length: Uint(5, 255, 1) = 20, P.cmd(ReqArg).binlog(),
            "Determines the length randomly generated passwords in CREATE USER-,SET PASSWORD- or ALTER USER \
            statements";
        require_row_format: Bool() = false, P.session_only().check("check_set_require_row_format"),
            "Limit the application of queries to row based events and DDLs with the exception of temporary table \
            creation/deletion.";
        terminology_use_previous: Enum(TERMINOLOGY_USE_PREVIOUS_NAMES) = 0, P.cmd(ReqArg).deprecated(""),
            "Make monitoring tables and statements use the identifiers that were in use before they were changed in \
            a given release. That includes names for mutexes, read/write locks, condition variables, memory \
            allocations, thread names, thread stages, and thread commands. When the session option is set to \
            BEFORE_8_0_26, the session uses the names that were in use until 8.0.25, when it selects from \
            performance_schema tables, or selects from INFORMATION_SCHEMA.PROCESSLIST, or issues SHOW PROCESSLIST \
            or SHOW REPLICA STATUS. When the global option is set to BEFORE_8_0_26, new sessions use BEFORE_8_0_26 \
            as default for the session option, and in addition the thread commands that were in use until 8.0.25 \
            are written to the slow query log. If set to BEFORE_8_2_0 or less the command SHOW CREATE EVENT will \
            show how the event would have been created in a server of a version lower than 8.2.0. SHOW EVENTS and \
            queries into information_schema.events will also output the old terminology for the event status field.";
        xa_detach_on_prepare: Bool() = true,
            P.hint().cmd(OptArg).binlog().check("check_session_admin_outside_trx_outside_sf"),
            "When set, XA transactions will be detached (AKA dissociated or disconnected) from connection as part of \
            XA PREPARE. This means that the XA transaction can be committed/rolled back by any connection, even if \
            the starting connection has not terminated, and the starting connection can start new transactions. As \
            a side effect, temporary tables cannot be used inside XA transactions. When disabled, XA transactions \
            are associated with the same connection until the session disconnects. ON is the only safe choice for \
            replication.";
        explain_format: Enum(EXPLAIN_FORMAT_NAMES) = 2, P.cmd(OptArg),
            "The default format in which the EXPLAIN statement displays information. Valid values are TRADITIONAL, \
            TREE (default), JSON and TRADITIONAL_STRICT. TRADITIONAL_STRICT is only used internally by the mtr test \
            suite, and is not meant to be used anywhere else.";
        explain_json_format_version: Uint(1, 2, 1) = 2, P.cmd(ReqArg),
            "The JSON format version for EXPLAIN FORMAT=JSON queries with the old (non-hypergraph) join optimizer. \
            Valid values are 1 and 2.";
        set_operations_buffer_size: Ulonglong(16384, u64::MAX, 1024) = 256 * 1024, P.hint().cmd(ReqArg),
            "The maximum size of the buffer used for hash based set operations ";
        restrict_fk_on_non_standard_key: Bool() = true,
            P.non_persist().cmd(OptArg).check("restrict_fk_on_non_standard_key_check"),
            "Disallow the creation of foreign keys referencing non-unique key or partial key";
        enable_cascade_triggers: Bool() = false, P.cmd(OptArg).binlog().check("enable_cascade_triggers_check"),
            "Execute trigger on child tables during foreign key cascade operations for SQL Engine foreign key \
            handling(i.e. innodb_native_foreign_keys = OFF).";
        innodb_table_locks: Bool() = true, P.plugin("InnoDB").cmd(OptArg),
            "Enable InnoDB locking in LOCK TABLES";
        innodb_strict_mode: Bool() = true, P.plugin("InnoDB").cmd(OptArg).check("innodb_check_session_admin"),
            "Use strict mode when evaluating create options.";
        innodb_ft_enable_stopword: Bool() = true, P.plugin("InnoDB").cmd(OptArg),
            "Create FTS index with stopword.";
        innodb_lock_wait_timeout: Ulong(1, 1024 * 1024 * 1024, 1) = 50, P.plugin("InnoDB").cmd(ReqArg),
            "Timeout in seconds an InnoDB transaction may wait for a lock before being rolled back. Values above \
            100000000 disable the timeout.";
        innodb_ft_user_stopword_table: Str() = None,
            P.plugin("InnoDB").cmd(OptArg).check("innodb_stopword_table_validate"),
            "User supplied stopword table name, effective in the session level.";
        innodb_tmpdir: Str() = None, P.plugin("InnoDB").cmd(OptArg).check("innodb_tmpdir_validate"),
            "Directory for temporary non-tablespace files.";
        innodb_parallel_read_threads: Ulong(1, 256, 1) = 4, P.plugin("InnoDB").cmd(ReqArg),
            "Number of threads to do parallel read.";
        innodb_ddl_buffer_size: Ulong(65536, 4294967295, 1) = 1048576, P.plugin("InnoDB").cmd(ReqArg),
            "Maximum size of memory to use (in bytes) for DDL.";
        innodb_ddl_threads: Ulong(1, 64, 1) = 4, P.plugin("InnoDB").cmd(ReqArg),
            "Maximum number of threads to use for  DDL.";
        myisam_sort_buffer_size: Ulonglong(4 * 1024, u64::MAX, 1) = 8192 * 1024, P.plugin("MyISAM").cmd(ReqArg),
            "The buffer that is allocated when sorting the index when doing a REPAIR or when creating indexes with \
            CREATE INDEX or ALTER TABLE";
        myisam_stats_method: Enum(MYISAM_STATS_METHOD_NAMES) = 0, P.plugin("MyISAM").cmd(ReqArg),
            "Specifies how MyISAM index statistics collection code should treat NULLs. Possible values of name are \
            NULLS_UNEQUAL (default behavior for 4.1 and later), NULLS_EQUAL (emulate 4.0 behavior), and \
            NULLS_IGNORED";
        ndbinfo_max_rows: Uint(1, 256, 1) = 10, P.plugin("ndbinfo").cmd(ReqArg),
            "Specify max number of rows to fetch per roundtrip to cluster";
        ndbinfo_max_bytes: Uint(0, 65535, 1) = 0, P.plugin("ndbinfo").cmd(ReqArg),
            "Specify approx. max number of bytes to fetch per roundtrip to cluster";
        ndbinfo_show_hidden: Bool() = false, P.plugin("ndbinfo").cmd(ReqArg),
            "Control if tables should be visible or not";
        mysqlx_wait_timeout: Uint(1, 2147483, 1) = 28800,
            P.plugin("mysqlx").cmd(OptArg).update("mysqlx_timeout"),
            "Number or seconds that X Plugin must wait for activity on noninteractive connection";
        mysqlx_read_timeout: Uint(1, 2147483, 1) = 30,
            P.plugin("mysqlx").cmd(OptArg).update("mysqlx_timeout"),
            "Number or seconds that X Plugin must wait for blocking read operation to complete";
        mysqlx_write_timeout: Uint(1, 2147483, 1) = 60,
            P.plugin("mysqlx").cmd(OptArg).update("mysqlx_timeout"),
            "Number or seconds that X Plugin must wait for blocking write operation to complete";
        collation_server: Collation() = UTF8MB4_0900_AI_CI, P.binlog().check("check_collation_not_null"),
            "The server default collation";
        collation_database: Collation() = UTF8MB4_0900_AI_CI,
            P.binlog().check("check_collation_db").update("update_deprecated"),
            "The collation of the database character set";
        collation_connection: Collation() = UTF8MB4_0900_AI_CI,
            P.binlog().check("check_collation_not_null").update("fix_thd_charset"),
            "The collation of the connection character set";
        default_collation_for_utf8mb4: Collation() = UTF8MB4_0900_AI_CI,
            P.binlog().check("check_default_collation_for_utf8mb4").update("update_deprecated"),
            "Controls default collation for utf8mb4 while replicating implicit utf8mb4 collations.";
        character_set_client: Csname() = UTF8MB4_0900_AI_CI,
            P.binlog().check("check_cs_client").update("fix_thd_charset"),
            "The character set for statements that arrive from the client";
        character_set_results: Csname() = UTF8MB4_0900_AI_CI, P.check("check_charset"),
            "The character set used for returning query results to the client";
        character_set_filesystem: Csname() = BINARY, P.check("check_cs_filesystem").update("fix_thd_charset"),
            "The filesystem character set";
        lc_messages: Locale() = 0, P.check("check_locale"),
            "Set the language used for the error messages";
        lc_time_names: Locale() = 0, P.binlog().check("check_locale"),
            "Set the language used for the month names and the days of the week";
        time_zone: TimeZone() = Some("SYSTEM"), P.hint().binlog(),
            "time_zone";
        default_storage_engine: Engine() = Some("InnoDB"), P.check("check_storage_engine"),
            "The default storage engine for new tables";
        default_tmp_storage_engine: Engine() = Some("InnoDB"), P.hint().check("check_storage_engine"),
            "The default storage engine for new explicit temporary tables";
        gtid_next: Gtid() = Some("AUTOMATIC"), P.session_only().check("check_gtid_next"),
            "Specifies the Global Transaction Identifier for the following transaction.";
    }
    views {
        max_insert_delayed_threads @ max_delayed_threads: Ulong(0, 16384, 1) = 20,
            P.check("check_max_delayed_threads").deprecated(""),
            "Don't start more than this number of threads to handle INSERT DELAYED statements. If set to zero INSERT \
            DELAYED will be not used. This variable is deprecated along with INSERT DELAYED.";
        character_set_server @ collation_server: Csname() = UTF8MB4_0900_AI_CI,
            P.persist_read_only().binlog().check("check_charset_not_null"),
            "The default character set";
        character_set_database @ collation_database: Csname() = UTF8MB4_0900_AI_CI,
            P.binlog().check("check_charset_db").update("update_deprecated"),
            " The character set used by the default database";
        character_set_connection @ collation_connection: Csname() = UTF8MB4_0900_AI_CI,
            P.binlog().check("check_charset_not_null").update("fix_thd_charset"),
            "The character set used for literals that do not have a character set introducer and for \
            number-to-string conversion";
        autocommit @ option_bits: Bit(OPTION_AUTOCOMMIT, false) = true, P.update("fix_autocommit"),
            "autocommit";
        sql_big_selects @ option_bits: Bit(OPTION_BIG_SELECTS, false) = false, P.hint(),
            "sql_big_selects";
        sql_log_off @ option_bits: Bit(OPTION_LOG_OFF, false) = false, P.check("check_session_admin"),
            "sql_log_off";
        transaction_allow_batching @ option_bits: Bit(OPTION_ALLOW_BATCH, false) = false, P.session_only(),
            "transaction_allow_batching";
        sql_warnings @ option_bits: Bit(OPTION_WARNINGS, false) = false, P,
            "sql_warnings";
        sql_notes @ option_bits: Bit(OPTION_SQL_NOTES, false) = true, P,
            "sql_notes";
        sql_auto_is_null @ option_bits: Bit(OPTION_AUTO_IS_NULL, false) = false, P.hint().binlog(),
            "sql_auto_is_null";
        sql_safe_updates @ option_bits: Bit(OPTION_SAFE_UPDATES, false) = false, P.hint(),
            "sql_safe_updates";
        sql_buffer_result @ option_bits: Bit(OPTION_BUFFER_RESULT, false) = false, P.hint(),
            "sql_buffer_result";
        sql_quote_show_create @ option_bits: Bit(OPTION_QUOTE_SHOW_CREATE, false) = true, P,
            "sql_quote_show_create";
        foreign_key_checks @ option_bits: Bit(OPTION_NO_FOREIGN_KEY_CHECKS, true) = true, P.hint().binlog(),
            "foreign_key_checks";
        unique_checks @ option_bits: Bit(OPTION_RELAXED_UNIQUE_CHECKS, true) = true, P.hint().binlog(),
            "unique_checks";
        profiling @ option_bits: Bit(OPTION_PROFILING, false) = false, P.deprecated(""),
            "profiling";
    }
    extra {
        option_bits: u64 = OPTION_AUTOCOMMIT
            | OPTION_BIG_SELECTS
            | OPTION_BIN_LOG
            | OPTION_QUOTE_SHOW_CREATE
            | OPTION_SQL_NOTES;
        /// `long_query_time` in microseconds.
        long_query_time_us: u64 = 10_000_000;
        /// `--sysdate-is-now`
        sysdate_is_now: bool = false;
    }
    global {
        performance_schema: Bool() = true, P.read_only().cmd(OptArg).early(),
            "Enable the performance schema.";
        performance_schema_instrument: Str() = Some(""), P.read_only().invisible().cmd(OptArg).os_charset().early(),
            "Default startup value for a performance schema instrument.";
        performance_schema_meter: Str() = Some(""), P.read_only().invisible().cmd(OptArg).os_charset().early(),
            "Default startup value for a performance schema meter.";
        performance_schema_logger: Str() = Some(""), P.read_only().invisible().cmd(OptArg).os_charset().early(),
            "Default startup value for a performance schema logger.";
        performance_schema_show_processlist: Bool() = false,
            P.cmd(OptArg).update("performance_schema_show_processlist_update"),
            "Default startup value to enable SHOW PROCESSLIST in the performance schema.";
        performance_schema_consumer_events_stages_current: Bool() = false,
            P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the events_stages_current consumer.";
        performance_schema_consumer_events_stages_history: Bool() = false,
            P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the events_stages_history consumer.";
        performance_schema_consumer_events_stages_history_long: Bool() = false,
            P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the events_stages_history_long consumer.";
        performance_schema_consumer_events_statements_cpu: Bool() = false,
            P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the events_statements_cpu consumer.";
        performance_schema_consumer_events_statements_current: Bool() = true,
            P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the events_statements_current consumer.";
        performance_schema_consumer_events_statements_history: Bool() = true,
            P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the events_statements_history consumer.";
        performance_schema_consumer_events_statements_history_long: Bool() = false,
            P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the events_statements_history_long consumer.";
        performance_schema_consumer_events_transactions_current: Bool() = true,
            P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the events_transactions_current consumer.";
        performance_schema_consumer_events_transactions_history: Bool() = true,
            P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the events_transactions_history consumer.";
        performance_schema_consumer_events_transactions_history_long: Bool() = false,
            P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the events_transactions_history_long consumer.";
        performance_schema_consumer_events_waits_current: Bool() = false, P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the events_waits_current consumer.";
        performance_schema_consumer_events_waits_history: Bool() = false, P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the events_waits_history consumer.";
        performance_schema_consumer_events_waits_history_long: Bool() = false,
            P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the events_waits_history_long consumer.";
        performance_schema_consumer_global_instrumentation: Bool() = true,
            P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the global_instrumentation consumer.";
        performance_schema_consumer_thread_instrumentation: Bool() = true,
            P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the thread_instrumentation consumer.";
        performance_schema_consumer_statements_digest: Bool() = true, P.read_only().invisible().cmd(OptArg).early(),
            "Default startup value for the statements_digest consumer.";
        performance_schema_events_waits_history_long_size: Long(-1, 1024 * 1024, 1) = -1,
            P.read_only().cmd(ReqArg).early(),
            "Number of rows in EVENTS_WAITS_HISTORY_LONG. Use 0 to disable, -1 for automated sizing.";
        performance_schema_events_waits_history_size: Long(-1, 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Number of rows per thread in EVENTS_WAITS_HISTORY. Use 0 to disable, -1 for automated sizing.";
        performance_schema_max_cond_classes: Ulong(0, 1024, 1) = 150, P.read_only().cmd(ReqArg).early(),
            "Maximum number of condition instruments.";
        performance_schema_max_cond_instances: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of instrumented condition objects. Use 0 to disable, -1 for automated scaling.";
        performance_schema_max_program_instances: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of instrumented programs. Use 0 to disable, -1 for automated scaling.";
        performance_schema_max_prepared_statements_instances: Long(-1, 4 * 1024 * 1024, 1) = -1,
            P.read_only().cmd(ReqArg).early(),
            "Maximum number of instrumented prepared statements. Use 0 to disable, -1 for automated scaling.";
        performance_schema_max_file_classes: Ulong(0, 1024, 1) = 80, P.read_only().cmd(ReqArg).early(),
            "Maximum number of file instruments.";
        performance_schema_max_file_handles: Ulong(0, 1024 * 1024, 1) = 32 * 1024, P.read_only().cmd(ReqArg).early(),
            "Maximum number of opened instrumented files.";
        performance_schema_max_file_instances: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of instrumented files. Use 0 to disable, -1 for automated scaling.";
        performance_schema_max_socket_instances: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of opened instrumented sockets. Use 0 to disable, -1 for automated scaling.";
        performance_schema_max_socket_classes: Ulong(0, 1024, 1) = 10, P.read_only().cmd(ReqArg).early(),
            "Maximum number of socket instruments.";
        performance_schema_max_mutex_classes: Ulong(0, 1024, 1) = 350, P.read_only().cmd(ReqArg).early(),
            "Maximum number of mutex instruments.";
        performance_schema_max_mutex_instances: Long(-1, 100 * 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of instrumented MUTEX objects. Use 0 to disable, -1 for automated scaling.";
        performance_schema_max_rwlock_classes: Ulong(0, 1024, 1) = 100, P.read_only().cmd(ReqArg).early(),
            "Maximum number of rwlock instruments.";
        performance_schema_max_rwlock_instances: Long(-1, 100 * 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of instrumented RWLOCK objects. Use 0 to disable, -1 for automated scaling.";
        performance_schema_max_table_handles: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of opened instrumented tables. Use 0 to disable, -1 for automated scaling.";
        performance_schema_max_table_instances: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of instrumented tables. Use 0 to disable, -1 for automated scaling.";
        performance_schema_max_table_lock_stat: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of lock statistics for instrumented tables. Use 0 to disable, -1 for automated scaling.";
        performance_schema_max_index_stat: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of index statistics for instrumented tables. Use 0 to disable, -1 for automated scaling.";
        performance_schema_max_thread_classes: Ulong(0, 1024, 1) = 100, P.read_only().cmd(ReqArg).early(),
            "Maximum number of thread instruments.";
        performance_schema_max_thread_instances: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of instrumented threads. Use 0 to disable, -1 for automated scaling.";
        performance_schema_setup_actors_size: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of rows in SETUP_ACTORS. Use 0 to disable, -1 for automated scaling.";
        performance_schema_setup_objects_size: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of rows in SETUP_OBJECTS. Use 0 to disable, -1 for automated scaling.";
        performance_schema_accounts_size: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of instrumented user@host accounts. Use 0 to disable, -1 for automated scaling.";
        performance_schema_hosts_size: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of instrumented hosts. Use 0 to disable, -1 for automated scaling.";
        performance_schema_users_size: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of instrumented users. Use 0 to disable, -1 for automated scaling.";
        performance_schema_max_stage_classes: Ulong(0, 1024, 1) = 175, P.read_only().cmd(ReqArg).early(),
            "Maximum number of stage instruments.";
        performance_schema_events_stages_history_long_size: Long(-1, 1024 * 1024, 1) = -1,
            P.read_only().cmd(ReqArg).early(),
            "Number of rows in EVENTS_STAGES_HISTORY_LONG. Use 0 to disable, -1 for automated sizing.";
        performance_schema_events_stages_history_size: Long(-1, 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Number of rows per thread in EVENTS_STAGES_HISTORY. Use 0 to disable, -1 for automated sizing.";
        performance_schema_max_statement_classes: Ulong(0, 256, 1) = 234, P.read_only().cmd(ReqArg).early(),
            "Maximum number of statement instruments.";
        performance_schema_events_statements_history_long_size: Long(-1, 1024 * 1024, 1) = -1,
            P.read_only().cmd(ReqArg).early(),
            "Number of rows in EVENTS_STATEMENTS_HISTORY_LONG. Use 0 to disable, -1 for automated sizing.";
        performance_schema_events_statements_history_size: Long(-1, 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Number of rows per thread in EVENTS_STATEMENTS_HISTORY. Use 0 to disable, -1 for automated sizing.";
        performance_schema_max_statement_stack: Ulong(1, 256, 1) = 10, P.read_only().cmd(ReqArg).early(),
            "Number of rows per thread in EVENTS_STATEMENTS_CURRENT.";
        performance_schema_max_memory_classes: Ulong(0, 1024, 1) = 470, P.read_only().cmd(ReqArg).early(),
            "Maximum number of memory pool instruments.";
        performance_schema_max_meter_classes: Ulong(0, 64, 1) = 30, P.read_only().cmd(ReqArg).early(),
            "Maximum number of meter source instruments.";
        performance_schema_max_metric_classes: Ulong(0, 11000, 1) = 600, P.read_only().cmd(ReqArg).early(),
            "Maximum number of metric source instruments.";
        performance_schema_max_logger_classes: Ulong(0, 200, 1) = 80, P.read_only().cmd(ReqArg).early(),
            "Maximum number of logger source instruments.";
        performance_schema_digests_size: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Size of the statement digest. Use 0 to disable, -1 for automated sizing.";
        performance_schema_events_transactions_history_long_size: Long(-1, 1024 * 1024, 1) = -1,
            P.read_only().cmd(ReqArg).early(),
            "Number of rows in EVENTS_TRANSACTIONS_HISTORY_LONG. Use 0 to disable, -1 for automated sizing.";
        performance_schema_events_transactions_history_size: Long(-1, 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Number of rows per thread in EVENTS_TRANSACTIONS_HISTORY. Use 0 to disable, -1 for automated sizing.";
        performance_schema_max_digest_length: Long(0, 1024 * 1024, 1) = 1024, P.read_only().cmd(ReqArg).early(),
            "Maximum length considered for digest text, when stored in performance_schema tables.";
        performance_schema_max_digest_sample_age: Ulong(0, 1024 * 1024, 1) = 60, P.cmd(ReqArg).early(),
            "The time in seconds after which a previous query sample is considered old. When the value is 0, queries \
            are sampled once. When the value is greater than zero, queries are re sampled if the last sample is \
            more than performance_schema_max_digest_sample_age seconds old.";
        performance_schema_session_connect_attrs_size: Long(-1, 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Size of session attribute string buffer per thread. Use 0 to disable, -1 for automated sizing.";
        performance_schema_max_metadata_locks: Long(-1, 100 * 1024 * 1024, 1) = -1, P.read_only().cmd(ReqArg).early(),
            "Maximum number of metadata locks. Use 0 to disable, -1 for automated scaling.";
        performance_schema_max_sql_text_length: Long(0, 1024 * 1024, 1) = 1024, P.read_only().cmd(ReqArg).early(),
            "Maximum length of displayed sql text.";
        performance_schema_error_size: Long(0, 1024 * 1024, 1) = 5814, P.read_only().cmd(ReqArg).early(),
            "Number of server errors instrumented.";
        automatic_sp_privileges: Bool() = true, P.cmd(OptArg),
            "Creating and dropping stored procedures alters ACLs";
        back_log: Ulong(0, 65535, 1) = 10000, P.read_only().cmd(ReqArg),
            "The number of outstanding connection requests MySQL can have. This comes into play when the main MySQL \
            thread gets very many connection requests in a very short time";
        basedir: Str() = None, P.read_only().non_persist().cmd(ReqArg).short(b'b').os_charset(),
            "Path to installation directory. All paths are usually resolved relative to this";
        default_password_lifetime: Uint(0, 65535, 1) = 0, P.cmd(ReqArg),
            "The number of days after which the password will expire.";
        bind_address: Str() = Some("*"), P.read_only().non_persist().cmd(ReqArg).os_charset(),
            "IP address(es) to bind to. Syntax: address[,address]..., where address can be an IPv4 address, IPv6 \
            address, host name or one of the wildcard values *, ::, 0.0.0.0. In case more than one address is \
            specified in a comma-separated list, wildcard values are not allowed. Every address can have optional \
            network namespace separated by the delimiter / from the address value. E.g., the following value \
            192.168.1.1/red,172.16.1.1/green,193.168.1.1 specifies three IP addresses to listen for incoming TCP \
            connections two of that have to be placed in corresponding namespaces: the address 192.168.1.1 must be \
            placed into the namespace red and the address 172.16.1.1 must be placed into the namespace green. Using \
            of network namespace requires its support from underlying Operating System. Attempt to specify a \
            network namespace for a platform that doesn't support it results in error during socket creation.";
        admin_address: Str() = None, P.read_only().non_persist().cmd(ReqArg).os_charset(),
            "IP address to bind to for service connection. Address can be an IPv4 address, IPv6 address, or host \
            name. Wildcard values *, ::, 0.0.0.0 are not allowed. Address value can have following optional network \
            namespace separated by the delimiter / from the address value. E.g., the following value \
            192.168.1.1/red specifies IP addresses to listen for incoming TCP connections that have to be placed \
            into the namespace 'red'. Using of network namespace requires its support from underlying Operating \
            System. Attempt to specify a network namespace for a platform that doesn't support it results in error \
            during socket creation.";
        admin_port: Uint(0, 65535, 1) = 33062, P.read_only().non_persist().cmd(ReqArg),
            "Port number to use for service connection, built-in default (33062)";
        create_admin_listener_thread: Bool() = false, P.read_only().non_persist().cmd(OptArg),
            "Use a dedicated thread for listening incoming connections on admin interface";
        container_aware: Bool() = false, P.read_only().non_persist().cmd(OptArg),
            "Determines if server adheres to container's resource limits";
        server_memory: Ulonglong(0, u64::MAX, 1) = 0, P.read_only().non_persist().cmd(ReqArg),
            "Memory (in bytes) used by the MySQL Server when auto-tuning the default values of the configuration \
            parameters which depend on memory";
        password_require_current: Bool() = false, P.cmd(OptArg),
            "Current password is needed to be specified in order to change it";
        partial_revokes: Bool() = false,
            P.cmd(OptArg).binlog().check("check_partial_revokes").update("partial_revokes_update").early(),
            "Access of database objects can be restricted, even if user has global privileges granted.";
        binlog_cache_size: Ulong(IO_SIZE, u64::MAX, IO_SIZE) = 32768, P.cmd(ReqArg).update("fix_binlog_cache_size"),
            "The size of the transactional cache for updates to transactional engines for the binary log. If you \
            often use transactions containing many statements, you can increase this to get more performance";
        binlog_stmt_cache_size: Ulong(IO_SIZE, u64::MAX, IO_SIZE) = 32768,
            P.cmd(ReqArg).update("fix_binlog_stmt_cache_size"),
            "The size of the statement cache for updates to non-transactional engines for the binary log. If you \
            often use statements updating a great number of rows, you can increase this to get more performance";
        binlog_max_flush_queue_time: Uint(0, 100000, 1) = 0, P.cmd(ReqArg).deprecated(""),
            "The maximum time that the binary log group commit will keep reading transactions before it flush the \
            transactions to the binary log (and optionally sync, depending on the value of sync_binlog).";
        binlog_group_commit_sync_delay: Long(0, 1000000, 1) = 0, P.cmd(ReqArg),
            "The number of microseconds the server waits for the binary log group commit sync queue to fill before \
            continuing. Default: 0. Min: 0. Max: 1000000.";
        binlog_group_commit_sync_no_delay_count: Ulong(0, 100000, 1) = 0, P.cmd(ReqArg),
            "If there are this many transactions in the commit sync queue and the server is waiting for more \
            transactions to be enqueued (as set using --binlog-group-commit-sync-delay), the commit procedure \
            resumes.";
        binlog_row_metadata: Enum(BINLOG_ROW_METADATA_NAMES) = 0, P.cmd(ReqArg),
            "Controls how much type information is written to the binary log when using ROW format. FULL causes all \
            metadata to be logged. MINIMAL means that only metadata actually needed by replicas is logged.";
        binlog_order_commits: Bool() = true, P.cmd(OptArg),
            "Issue internal commit calls in the same order as transactions are written to the binary log. Default is \
            to order commits.";
        character_sets_dir: Str() = None, P.read_only().non_persist().cmd(ReqArg).os_charset(),
            "Directory where character sets are";
        concurrent_insert: Enum(CONCURRENT_INSERT_NAMES) = 1, P.cmd(OptArg),
            "Use concurrent insert with MyISAM. Possible values are NEVER, AUTO, ALWAYS";
        connect_timeout: Ulong(2, LONG_TIMEOUT, 1) = 10, P.cmd(ReqArg),
            "The number of seconds the mysqld server is waiting for a connect packet before responding with 'Bad \
            handshake'";
        datadir: Str() = Some(""), P.read_only().non_persist().cmd(ReqArg).short(b'h').os_charset(),
            "Path to the database root directory";
        delay_key_write: Enum(DELAY_KEY_WRITE_NAMES) = 1, P.cmd(OptArg).update("fix_delay_key_write"),
            "Type of DELAY_KEY_WRITE";
        delayed_insert_limit: Ulong(1, u64::MAX, 1) = 100, P.cmd(ReqArg).deprecated(""),
            "After inserting delayed_insert_limit rows, the INSERT DELAYED handler will check if there are any \
            SELECT statements pending. If so, it allows these to execute before continuing. This variable is \
            deprecated along with INSERT DELAYED.";
        delayed_insert_timeout: Ulong(1, LONG_TIMEOUT, 1) = 300, P.cmd(ReqArg).deprecated(""),
            "How long a INSERT DELAYED thread should wait for INSERT statements before terminating. This variable is \
            deprecated along with INSERT DELAYED.";
        delayed_queue_size: Ulong(1, u64::MAX, 1) = 1000, P.cmd(ReqArg).deprecated(""),
            "What size queue (in rows) should be allocated for handling INSERT DELAYED. If the queue becomes full, \
            any client that does INSERT DELAYED will wait until there is room in the queue again. This variable is \
            deprecated along with INSERT DELAYED.";
        event_scheduler: Enum(EVENT_SCHEDULER_NAMES) = 1,
            P.cmd(OptArg).check("event_scheduler_check").update("event_scheduler_update"),
            "Enable the event scheduler. Possible values are ON, OFF, and DISABLED (keep the event scheduler \
            completely deactivated, it cannot be activated run-time)";
        binlog_expire_logs_seconds: Ulong(0, 0xFFFFFFFF, 1) = 2592000, P.cmd(ReqArg).early(),
            "If non-zero, binary logs will be purged after binlog_expire_logs_seconds seconds; Purges happen at \
            startup and at binary log rotation.";
        binlog_expire_logs_auto_purge: Bool() = true, P.cmd(OptArg).early(),
            "Controls whether the server shall automatically purge binary log files or not. If this variable is set \
            to FALSE then the server will not purge binary log files automatically.";
        flush: Bool() = false, P.cmd(OptArg),
            "Flush MyISAM tables to disk between SQL commands";
        flush_time: Ulong(0, LONG_TIMEOUT, 1) = 0, P.cmd(ReqArg),
            "A dedicated thread is created to flush all tables at the given interval";
        ft_boolean_syntax: Str() = Some("+ -><()~*:\"\"&|"), P.cmd(ReqArg).check("check_ftb_syntax"),
            "List of operators for MATCH ... AGAINST ( ... IN BOOLEAN MODE)";
        ft_max_word_len: Ulong(10, 84, 1) = 84, P.read_only().cmd(ReqArg),
            "The maximum length of the word to be included in a FULLTEXT index. Note: FULLTEXT indexes must be \
            rebuilt after changing this variable";
        ft_min_word_len: Ulong(1, 84, 1) = 4, P.read_only().cmd(ReqArg),
            "The minimum length of the word to be included in a FULLTEXT index. Note: FULLTEXT indexes must be \
            rebuilt after changing this variable";
        ft_query_expansion_limit: Ulong(0, 1000, 1) = 20, P.read_only().cmd(ReqArg),
            "Number of best matches to use for query expansion";
        ft_stopword_file: Str() = None, P.read_only().non_persist().cmd(ReqArg).os_charset(),
            "Use stopwords from this file instead of built-in list";
        init_connect: Str() = Some(""), P.cmd(ReqArg).check("check_init_string"),
            "Command(s) that are executed for each new connection";
        init_file: Str() = None, P.read_only().non_persist().cmd(ReqArg).os_charset(),
            "Read SQL commands from this file at startup";
        init_replica: Str() = Some(""), P.cmd(ReqArg).check("check_init_string"),
            "Command(s) that are executed by the replication applier thread each time the applier threads start.";
        key_buffer_size: Ulonglong(0, u64::MAX, IO_SIZE) = 8 * 1024 * 1024, P.cmd(ReqArg).update("update_buffer_size"),
            "The size of the buffer used for index blocks for MyISAM tables. Increase this to get better index \
            handling (for all reads and multiple writes) to as much as you can afford";
        key_cache_block_size: Ulonglong(512, 1024 * 16, 512) = 1024, P.cmd(ReqArg).update("update_keycache_param"),
            "The default size of key cache blocks";
        key_cache_division_limit: Ulonglong(1, 100, 1) = 100, P.cmd(ReqArg).update("update_keycache_param"),
            "The minimum percentage of warm blocks in key cache";
        key_cache_age_threshold: Ulonglong(100, u64::MAX, 100) = 300, P.cmd(ReqArg).update("update_keycache_param"),
            "This characterizes the number of hits a hot block has to be untouched until it is considered aged \
            enough to be downgraded to a warm block. This specifies the percentage ratio of that number of hits to \
            the total number of blocks in key cache";
        large_files_support: Bool() = true, P.read_only().non_persist(),
            "Whether mysqld was compiled with options for large file support";
        large_page_size: Uint(0, u32::MAX as _, 1) = 0, P.read_only().non_persist(),
            "If large page support is enabled, this shows the size of memory pages";
        large_pages: Bool() = false, P.read_only().cmd(OptArg),
            "Enable support for large pages";
        lc_messages_dir: Str() = None, P.read_only().non_persist().cmd(ReqArg).os_charset(),
            "Directory where error messages are";
        local_infile: Bool() = false, P.cmd(OptArg),
            "Enable LOAD DATA LOCAL INFILE";
        locked_in_memory: Bool() = false, P.read_only().non_persist(),
            "Whether mysqld was locked in memory with --memlock";
        log_bin: Bool() = true, P.read_only().non_persist(),
            "Whether the binary log is enabled";
        rpl_stop_replica_timeout: Ulong(2, LONG_TIMEOUT, 1) = LONG_TIMEOUT, P.cmd(ReqArg),
            "Timeout in seconds to wait for replication threads to stop, before STOP REPLICA returns a warning.";
        binlog_error_action: Enum(BINLOG_ERROR_ACTION_LIST_NAMES) = 1, P.cmd(ReqArg),
            "When statements cannot be written to the binary log due to a fatal error, this option determines \
            whether the server ignores the error and closes the binary log, or aborts.";
        log_bin_trust_function_creators: Bool() = false, P.cmd(OptArg).deprecated(""),
            "If set to FALSE (the default), then when --log-bin is used, creation of a stored function (or trigger) \
            is allowed only to users having the SUPER privilege and only if this stored function (trigger) may not \
            break binary logging. Note that if ALL connections to this server ALWAYS use row-based binary logging, \
            the security issues do not exist and the binary logging cannot break, so you can safely set this to \
            TRUE. This variable is deprecated and will be removed in a future version.";
        check_proxy_users: Bool() = false, P.cmd(OptArg),
            "If set to FALSE (the default), then proxy user identity will not be mapped for authentication plugins \
            which support mapping from grant tables.  When set to TRUE, users associated with authentication \
            plugins which signal proxy user mapping should be done according to GRANT PROXY privilege definition.";
        sha256_password_proxy_users: Bool() = false, P.cmd(OptArg),
            "If set to FALSE (the default), then the sha256_password authentication plugin will not signal for \
            authenticated users to be checked for mapping to proxy users.  When set to TRUE, the plugin will flag \
            associated authenticated accounts to be mapped to proxy users when the server option check_proxy_users \
            is enabled.";
        log_error: Str() = Some(""), P.read_only().non_persist().cmd(OptArg).os_charset().early(),
            "Error log file";
        log_error_services: Str() = Some("log_filter_internal; log_sink_internal"),
            P.persist_read_only().cmd(ReqArg)
                .check("check_log_error_services").update("fix_log_error_services").early(),
            "Services that should be called when an error event is received";
        log_error_suppression_list: Str() = Some(""),
            P.persist_read_only().cmd(ReqArg)
                .check("check_log_error_suppression_list").update("fix_log_error_suppression_list"),
            "Comma-separated list of error-codes. Error messages corresponding to these codes will not be included \
            in the error log. Only events with a severity of Warning or Information can be suppressed; events with \
            System or Error severity will always be included. Requires the filter 'log_filter_internal' to be set \
            in @@global.log_error_services, which is the default.";
        log_queries_not_using_indexes: Bool() = false, P.cmd(OptArg),
            "Log queries that are executed without benefit of any index to the slow log if it is open";
        log_slow_admin_statements: Bool() = false, P.cmd(OptArg),
            "Log slow OPTIMIZE, ANALYZE, ALTER and other administrative statements to the slow log if it is open.";
        log_slow_replica_statements: Bool() = false, P.cmd(OptArg),
            "Log slow statements executed by the replication applier threads to the slow log if it is open.";
        log_throttle_queries_not_using_indexes: Ulong(0, u64::MAX, 1) = 0,
            P.cmd(ReqArg).update("update_log_throttle_queries_not_using_indexes"),
            "Log at most this many 'not using index' warnings per minute to the slow log. Any further warnings will \
            be condensed into a single summary line. A value of 0 disables throttling. Option has no effect unless \
            --log_queries_not_using_indexes is set.";
        log_error_verbosity: Ulong(1, 3, 1) = 2, P.persist_read_only().cmd(ReqArg).update("update_log_error_verbosity"),
            "How detailed the error log should be. 1, log errors only. 2, log errors and warnings. 3, log errors, \
            warnings, and notes. Messages sent to the client are unaffected by this setting.";
        log_timestamps: Enum(TIMESTAMP_TYPE_NAMES) = 0, P.cmd(ReqArg).early(),
            "UTC to timestamp log files in zulu time, for more concise timestamps and easier correlation of logs \
            from servers from multiple time zones, or SYSTEM to use the system's local time. This affects only log \
            files, not log tables, as the timestamp columns of the latter can be converted at will.";
        log_statements_unsafe_for_binlog: Bool() = true, P.cmd(OptArg).deprecated(""),
            "Log statements considered unsafe when using statement based binary logging. This variable is deprecated \
            and will be removed in a future version.";
        lower_case_file_system: Bool() = false, P.read_only().non_persist(),
            "Case sensitivity of file names on the file system where the data directory is located";
        lower_case_table_names: Uint(0, 2, 1) = 0, P.read_only().cmd(OptArg),
            "If set to 1 table names are stored in lowercase on disk and table names will be case-insensitive.  \
            Should be set to 2 if you are using a case insensitive file system";
        replica_max_allowed_packet: Ulong(1024, 1024 * 1024 * 1024, 1024) = 1024 * 1024 * 1024, P.cmd(ReqArg),
            "The maximum size of packets sent from an upstream source server to this server.";
        max_binlog_cache_size: Ulonglong(IO_SIZE, u64::MAX, IO_SIZE) = u64::MAX / IO_SIZE * IO_SIZE,
            P.cmd(ReqArg).update("fix_binlog_cache_size"),
            "Sets the total size of the transactional cache";
        max_binlog_stmt_cache_size: Ulonglong(IO_SIZE, u64::MAX, IO_SIZE) = u64::MAX / IO_SIZE * IO_SIZE,
            P.cmd(ReqArg).update("fix_binlog_stmt_cache_size"),
            "Sets the total size of the statement cache";
        max_binlog_size: Ulong(IO_SIZE, 1024 * 1024 * 1024, IO_SIZE) = 1024 * 1024 * 1024,
            P.cmd(ReqArg).update("fix_max_binlog_size"),
            "Binary log will be rotated automatically when the size exceeds this value. Will also apply to relay \
            logs if max_relay_log_size is 0";
        max_connections: Ulong(1, 100000, 1) = 151, P.cmd(ReqArg).early(),
            "The number of simultaneous clients allowed";
        max_connect_errors: Ulong(1, u64::MAX, 1) = 100, P.cmd(ReqArg),
            "If there is more than this number of interrupted connections from a host this host will be blocked from \
            further connections";
        max_digest_length: Long(0, 1024 * 1024, 1) = 1024, P.read_only().cmd(ReqArg),
            "Maximum length considered for digest text.";
        max_prepared_stmt_count: Ulong(0, 4 * 1024 * 1024, 1) = 16382, P.cmd(ReqArg).early(),
            "Maximum number of prepared statements in the server";
        max_relay_log_size: Ulong(0, 1024 * 1024 * 1024, IO_SIZE) = 0, P.cmd(ReqArg).update("fix_max_relay_log_size"),
            "If non-zero: relay log will be rotated automatically when the size exceeds this value; if zero: when \
            the size exceeds max_binlog_size";
        max_write_lock_count: Ulong(1, u64::MAX, 1) = u64::MAX, P.cmd(ReqArg),
            "After this many write locks, allow some read locks to run in between";
        open_files_limit: Ulong(0, u32::MAX as _, 1) = 0, P.read_only().cmd(ReqArg).early(),
            "If this is not 0, then mysqld will use this value to reserve file descriptors to use with setrlimit(). \
            If this value is 0 then mysqld will reserve max_connections*5 or max_connections + table_open_cache*2 \
            (whichever is larger) number of file descriptors";
        global_connection_memory_limit: Ulonglong(1024 * 1024 * 16, u64::MAX, 1) = u64::MAX, P.cmd(ReqArg),
            "Maximum amount of memory all connections can consume";
        global_connection_memory_status_limit: Ulonglong(1024 * 1024 * 16, u64::MAX, 1) = u64::MAX, P.cmd(ReqArg),
            "Global connection memory usage threshold for triggering status update";
        connection_memory_status_limit: Ulonglong(1024 * 1024 * 2, u64::MAX, 1) = u64::MAX, P.cmd(ReqArg),
            "Maximum amount of memory connection can consume before status update";
        pid_file: Str() = Some(""), P.read_only().non_persist().cmd(ReqArg).os_charset(),
            "Pid file used by safe_mysqld";
        plugin_dir: Str() = None, P.read_only().non_persist().cmd(ReqArg).os_charset(),
            "Directory for plugins";
        port: Uint(0, 65535, 1) = 0, P.read_only().non_persist().cmd(ReqArg).short(b'P'),
            "Port number to use for connection or 0 to default to, my.cnf, $MYSQL_TCP_PORT, /etc/services, built-in \
            default (3306), whatever comes first";
        protocol_version: Uint(0, u32::MAX as _, 1) = 10, P.read_only().non_persist(),
            "The version of the client/server protocol used by the MySQL server";
        require_secure_transport: Bool() = false, P.cmd(OptArg).check("check_require_secure_transport"),
            "When this option is enabled, connections attempted using insecure transport will be rejected.  Secure \
            transports are SSL/TLS, Unix socket or Shared Memory (on Windows).";
        read_only: Bool() = false, P.cmd(OptArg).check("check_read_only").update("fix_read_only"),
            "Make all non-temporary tables read-only, with the exception for replication applier threads and users \
            with the SUPER privilege.";
        super_read_only: Bool() = false, P.cmd(OptArg).update("fix_super_read_only"),
            "Make all non-temporary tables read-only, with the exception for replication applier threads.  Users \
            with the SUPER privilege are affected, unlike read_only.  Setting super_read_only to ON also sets \
            read_only to ON.";
        skip_external_locking: Bool() = true, P.read_only().non_persist(),
            "Don't use system (external) locking";
        skip_networking: Bool() = false, P.read_only().non_persist().cmd(OptArg),
            "Don't allow connection with TCP/IP";
        skip_name_resolve: Bool() = false, P.read_only().cmd(OptArg),
            "Don't resolve hostnames. All hostnames are IP's or 'localhost'.";
        skip_show_database: Bool() = false, P.read_only().cmd(OptArg),
            "Don't allow 'SHOW DATABASE' commands";
        socket: Str() = None, P.read_only().non_persist().cmd(ReqArg).os_charset(),
            "Socket file to use for connection";
        thread_stack: Ulong(128 * 1024, u64::MAX, 1024) = 1024 * 1024, P.read_only().cmd(ReqArg),
            "The stack size for each thread";
        tmpdir: Str() = None, P.read_only().non_persist().cmd(ReqArg).short(b't').os_charset(),
            "Path for temporary files. Several paths may be specified, separated by a colon (:), in this case they \
            are used in a round-robin fashion";
        thread_handling: Enum(THREAD_HANDLING_NAMES) = 0, P.read_only().cmd(ReqArg),
            "Define threads usage for handling queries, one of one-thread-per-connection, no-threads, \
            loaded-dynamically";
        secure_file_priv: Str() = Some("NULL"), P.read_only().non_persist().cmd(ReqArg).os_charset(),
            "Limit LOAD DATA, SELECT ... OUTFILE, and LOAD_FILE() to files within specified directory";
        server_id: Ulong(0, u32::MAX as _, 1) = 1, P.persist_read_only().cmd(ReqArg).update("fix_server_id"),
            "Uniquely identifies the server instance in the community of replication partners";
        server_uuid: Str() = Some(""), P.read_only().non_persist().os_charset(),
            "Uniquely identifies the server instance in the universe";
        build_id: Str() = Some(""), P.read_only().non_persist().os_charset(),
            "A unique Build ID generated by the linker, a 160 bit sha1 signature.";
        server_id_bits: Uint(0, 32, 1) = 32, P.cmd(ReqArg),
            "Set number of significant bits in server-id";
        regexp_time_limit: Uint(0, 2147483647, 1) = 32, P.cmd(ReqArg),
            "Timeout for regular expressions matches, in steps of the match engine, typically on the order of \
            milliseconds.";
        regexp_stack_limit: Uint(0, 2147483647, 1) = 8000000, P.cmd(ReqArg),
            "Stack size limit for regular expressions matches";
        replica_compressed_protocol: Bool() = false, P.cmd(OptArg),
            "Use compression in the source/replica protocol.";
        replica_exec_mode: Enum(REPLICA_EXEC_MODE_NAMES) = 0, P.cmd(ReqArg),
            "Modes for how replication events should be executed. Legal values are STRICT (default) and IDEMPOTENT. \
            In IDEMPOTENT mode, replication will ignore duplicate key errors and key not found errors. In STRICT \
            mode, replication will stop at those errors.";
        replica_type_conversions: Set(REPLICA_TYPE_CONVERSIONS_NAME_NAMES) = 0, P.cmd(ReqArg),
            "Set of type conversions that may be used by the replication applier thread for row events. Allowed \
            values are: ALL_LOSSY to enable lossy conversions, ALL_NON_LOSSY to enable non-lossy conversions, \
            ALL_UNSIGNED to treat all integer column type data to be unsigned values, and ALL_SIGNED to treat all \
            integer column type data to be signed values. Default treatment is ALL_SIGNED. If ALL_SIGNED and \
            ALL_UNSIGNED both are specified, ALL_SIGNED will take higher priority than ALL_UNSIGNED. If the \
            variable is assigned the empty set, no conversions are allowed and it is expected that the types match \
            exactly.";
        replica_sql_verify_checksum: Bool() = true, P.cmd(OptArg),
            "Force checksum verification of replication events after reading them from relay log. Note: The replica \
            always verifies checksums for events received from the network, if the event has a checksum at all, \
            before it writes the event to the relay log. Enabled by default.";
        binlog_transaction_dependency_history_size: Ulong(1, 100000000, 1) = 10000000, P.cmd(ReqArg),
            "Maximum number of rows to keep in the writeset history.";
        replica_preserve_commit_order: Bool() = true, P.persist_read_only().cmd(OptArg).check("check_slave_stopped"),
            "Force replication worker threads to commit in the same order as on the source. Enabled by default";
        binlog_checksum: Enum(BINLOG_CHECKSUM_TYPE_NAMES) = 1,
            P.cmd(ReqArg).persist_read_only().check("check_outside_trx").update("binlog_checksum_update"),
            "Type of BINLOG_CHECKSUM_ALG. Include checksum for log events in the binary log. Possible values are \
            NONE and CRC32; default is CRC32.";
        source_verify_checksum: Bool() = false, P.cmd(OptArg),
            "Force checksum verification of events in binary log before sending them to replicas or printing them in \
            output of SHOW BINLOG EVENTS. Disabled by default.";
        slow_launch_time: Ulong(0, LONG_TIMEOUT, 1) = 2, P.cmd(ReqArg),
            "If creating the thread takes longer than this value (in seconds), the Slow_launch_threads counter will \
            be incremented";
        ssl_fips_mode: Enum(SSL_FIPS_MODE_NAMES) = 0, P.read_only().cmd(ReqArg).deprecated("").early(),
            "SSL FIPS mode (applies only for OpenSSL); permitted values are: OFF, ON, STRICT";
        auto_generate_certs: Bool() = true, P.read_only().non_persist().cmd(OptArg),
            "Auto generate SSL certificates at server startup if none of the other SSL system variables are \
            specified and certificate/key files are not present in data directory.";
        table_definition_cache: Ulong(400, 512 * 1024, 1) = 400, P.cmd(ReqArg).early(),
            "The number of cached table definitions";
        schema_definition_cache: Ulong(256, 512 * 1024, 1) = 256, P.cmd(ReqArg),
            "The number of cached schema definitions";
        tablespace_definition_cache: Ulong(256, 512 * 1024, 1) = 256, P.cmd(ReqArg),
            "The number of cached tablespace definitions";
        stored_program_definition_cache: Ulong(256, 512 * 1024, 1) = 256, P.cmd(ReqArg),
            "The number of cached stored program definitions";
        table_open_cache: Ulong(1, 512 * 1024, 1) = 4000, P.cmd(ReqArg).update("fix_table_cache_size").early(),
            "The number of cached open tables (total for all table cache instances)";
        table_open_cache_instances: Ulong(1, 64, 1) = 16, P.read_only().cmd(ReqArg).early(),
            "The number of table cache instances";
        table_open_cache_triggers: Ulong(1, 512 * 1024, 1) = 512 * 1024,
            P.cmd(ReqArg).update("fix_table_cache_triggers").early(),
            "The number of cached open tables with fully loaded triggers";
        thread_cache_size: Ulong(0, 16384, 1) = 0, P.cmd(ReqArg).update("modify_thread_cache_size"),
            "How many threads we should keep in a cache for reuse";
        version: Str() = Some("9.7.4"), P.read_only().non_persist(),
            "Server version";
        version_with_update: Str() = Some("9.7.4.1"), P.read_only().non_persist(),
            "Full four-part server version including the update component";
        version_comment: Str() = Some("MySQL Community Server - GPL"), P.read_only().non_persist(),
            "version_comment";
        version_compile_machine: Str() = Some("x86_64"), P.read_only().non_persist(),
            "version_compile_machine";
        version_compile_os: Str() = Some("Linux"), P.read_only().non_persist(),
            "version_compile_os";
        version_compile_zlib: Str() = Some("1.3.2"), P.read_only().non_persist(),
            "version_compile_zlib";
        temptable_max_ram: Ulonglong(2 * 1024 * 1024, u64::MAX, 1) = 1024 * 1024 * 1024, P.cmd(ReqArg),
            "Maximum amount of memory (in bytes) the TempTable storage engine is allowed to allocate from the main \
            memory (RAM) before starting to store data on disk.";
        temptable_max_mmap: Ulonglong(0, u64::MAX, 1) = 0, P.cmd(ReqArg),
            "Maximum amount of memory (in bytes) the TempTable storage engine is allowed to allocate from \
            MMAP-backed files before starting to store data on disk.";
        hostname: Str() = Some(""), P.read_only().non_persist().os_charset(),
            "Server host name";
        report_host: Str() = None, P.read_only().cmd(ReqArg).os_charset(),
            "Hostname or IP that this replica will report to the source while initiating the replication connection. \
            Will appear in the output of SHOW REPLICAS. Leave this unset if you do not want the replica to register \
            itself with the source. Note that it is not sufficient for the source to simply read the IP of the \
            replica off the socket once the replica connects: in the presence of NAT other routing features, that \
            IP may not be valid for connecting to the replica from the source or other hosts.";
        report_user: Str() = None, P.read_only().cmd(ReqArg).os_charset(),
            "The account user name that this replica will report to the source while initiating the replication \
            connection.";
        report_password: Str() = None, P.read_only().cmd(ReqArg).os_charset(),
            "The account password that this replica will report to the source while initiating the replication \
            connection.";
        report_port: Uint(0, 65535, 1) = 0, P.read_only().cmd(ReqArg),
            "The port for connecting to the replica, which this replica will report to the source while initiating \
            the replication connection. Set it only if the replica is listening on a non-default port or if you \
            have a special tunnel from the source or other clients to this replica. If not sure, leave this option \
            unset.";
        license: Str() = Some("GPL"), P.read_only().non_persist(),
            "The type of license the server has";
        general_log_file: Str() = None,
            P.cmd(ReqArg).os_charset().check("check_log_path").update("fix_general_log_file"),
            "Log connections and queries to given file";
        slow_query_log_file: Str() = None,
            P.cmd(ReqArg).os_charset().check("check_log_path").update("fix_slow_log_file"),
            "Log slow queries to given log file. Defaults logging to hostname-slow.log. Must be enabled to activate \
            other slow log options";
        have_compress: Have() = 0, P.read_only().non_persist(),
            "have_compress";
        have_dynamic_loading: Have() = 0, P.read_only().non_persist(),
            "have_dynamic_loading";
        have_geometry: Have() = 0, P.read_only().non_persist(),
            "have_geometry";
        have_profiling: Have() = 0, P.read_only().non_persist().deprecated(""),
            "have_profiling";
        have_query_cache: Have() = 1, P.read_only().non_persist().deprecated(""),
            "have_query_cache. This variable is deprecated and will be removed in a future release.";
        have_rtree_keys: Have() = 0, P.read_only().non_persist(),
            "have_rtree_keys";
        have_symlink: Have() = 2, P.read_only().non_persist(),
            "have_symlink";
        have_statement_timeout: Have() = 0, P.read_only().non_persist(),
            "have_statement_timeout";
        general_log: Bool() = false, P.cmd(OptArg).update("fix_general_log_state"),
            "Log connections and queries to a table or log file. Defaults to logging to a file hostname.log, or if \
            --log-output=TABLE is used, to a table mysql.general_log.";
        log_raw: Bool() = false, P.cmd(OptArg),
            "Log to general log before any rewriting of the query. For use in debugging, not production as sensitive \
            information may be logged.";
        slow_query_log: Bool() = false, P.cmd(OptArg).update("fix_slow_log_state"),
            "Log slow queries to a table or log file. Defaults logging to a file hostname-slow.log or a table \
            mysql.slow_log if --log-output=TABLE is used. Must be enabled to activate other slow log options";
        log_slow_extra: Bool() = false, P.cmd(OptArg).check("check_slow_log_extra"),
            "Print more attributes to the slow query log file. Has no effect on logging to table.";
        log_output: Set(LOG_OUTPUT_NAMES) = 1 << 1, P.cmd(ReqArg).check("check_not_empty_set").update("fix_log_output"),
            "Syntax: log-output=value[,value...], where \"value\" could be TABLE, FILE or NONE";
        log_replica_updates: Bool() = true, P.read_only().cmd(OptArg),
            "If enabled, the replication applier threads will write to this server's binary log.";
        relay_log: Str() = None, P.read_only().non_persist().cmd(ReqArg).os_charset(),
            "The location and name to use for relay logs";
        relay_log_index: Str() = None, P.read_only().non_persist().os_charset(),
            "The location and name to use for the file that keeps a list of the last relay logs";
        log_bin_index: Str() = None, P.read_only().non_persist().os_charset(),
            "File that holds the names for last binary log files.";
        relay_log_basename: Str() = None, P.read_only().non_persist().os_charset(),
            "The full path of the relay log file names, excluding the extension.";
        log_bin_basename: Str() = None, P.read_only().non_persist().os_charset(),
            "The full path of the binary log file names, excluding the extension.";
        relay_log_purge: Bool() = true, P.cmd(OptArg),
            "if disabled - do not purge relay logs. if enabled - purge them as soon as they are no more needed";
        relay_log_recovery: Bool() = false, P.read_only().cmd(OptArg),
            "If enabled, existing relay logs will be skipped by the replication threads. The receiver will start a \
            new relay log and the applier will start reading from the beginning of that file. The receiver's \
            position relative to the source will be reset to the applier's position relative to the source; the \
            receiver uses this in case SOURCE_AUTO_POSITION=0.";
        rpl_read_size: Ulong(IO_SIZE * 2, u64::MAX, IO_SIZE) = IO_SIZE * 2, P.cmd(ReqArg),
            "The size for reads done from the binlog and relay log. It must be a multiple of 4kb. Making it larger \
            might help with IO stalls while reading these files when they are not in the OS buffer cache";
        replica_allow_batching: Bool() = true, P.cmd(OptArg),
            "Allow this replica to batch requests when using the NDB storage engine.";
        replica_load_tmpdir: Str() = None, P.read_only().non_persist().cmd(ReqArg).os_charset(),
            "The location where this replica will store temporary files when replicating a LOAD DATA INFILE command \
            from a source having binlog_format=STATEMENT.";
        replica_net_timeout: Uint(1, LONG_TIMEOUT, 1) = 60, P.cmd(ReqArg).update("fix_replica_net_timeout"),
            "Number of seconds to wait for more data from a replication connection before aborting the read.";
        sql_replica_skip_counter: Uint(0, u32::MAX as _, 1) = 0, P.check("check_slave_skip_counter"),
            "sql_replica_skip_counter";
        replica_skip_errors: Str() = None, P.read_only().cmd(ReqArg),
            "Comma-separated list of error numbers. If an applier thread on this replica encounters one of these \
            errors while applying a Query_log_event, it will ignore the error, rather than stop.";
        relay_log_space_limit: Ulonglong(0, u64::MAX, 1) = 0, P.read_only().cmd(ReqArg),
            "Maximum space to use for all relay logs";
        sync_relay_log: Uint(0, u32::MAX as _, 1) = 10000, P.cmd(ReqArg),
            "Synchronously flush relay log to disk after every #th event. Use 0 to disable synchronous flushing";
        sync_relay_log_info: Uint(0, u32::MAX as _, 1) = 10000, P.cmd(ReqArg).deprecated(""),
            "Synchronously flush relay log info to disk after every #th transaction. Use 0 to disable synchronous \
            flushing. This variable is deprecated and will be removed in a future version.";
        replica_checkpoint_period: Uint(1, u32::MAX as _, 1) = 300, P.cmd(ReqArg),
            "Applier worker threads progress status is updated periodically. This option specifies the maximum \
            number of milliseconds between updates.";
        replica_checkpoint_group: Uint(32, 524280, 8) = 512, P.cmd(ReqArg),
            "Applier worker threads progress status is updated periodically. This option specifies the maximum \
            number of committed transactions between updates.";
        sync_binlog: Uint(0, u32::MAX as _, 1) = 1, P.cmd(ReqArg),
            "Synchronously flush binary log to disk after every #th write to the file. Use 0 to disable synchronous \
            flushing";
        sync_source_info: Uint(0, u32::MAX as _, 1) = 10000, P.cmd(ReqArg),
            "Synchronize replication receiver positions to disk periodically, after the specified number of events. \
            Use 0 to disable periodic synchronization.";
        replica_transaction_retries: Ulong(0, u64::MAX, 1) = 10, P.cmd(ReqArg),
            "Number of times the replication applier will retry a transaction in case it failed with a deadlock or \
            other transient error, before it gives up and stops.";
        replica_parallel_workers: Ulong(1, 1024, 1) = 4, P.persist_read_only().cmd(ReqArg),
            "Number of worker threads applying changes in parallel ";
        replica_pending_jobs_size_max: Ulonglong(1024, u64::MAX, 1024) = 128 * 1024 * 1024, P.cmd(ReqArg),
            "Soft limit on the size, in bytes, of per-worker queues of events that have not yet been applied. The \
            queue size may exceed this limit in case a single event is bigger than the limit.";
        host_cache_size: Uint(0, 65536, 1) = 128, P.cmd(ReqArg).update("fix_host_cache_size"),
            "How many host names should be cached to avoid resolving.";
        binlog_gtid_simple_recovery: Bool() = true, P.read_only().cmd(OptArg),
            "If this option is enabled, the server does not open more than two binary logs when initializing \
            GTID_PURGED and GTID_EXECUTED, either during server restart or when binary logs are being purged. \
            Enabling this option is useful when the server has already generated many binary logs without GTID \
            events (e.g., having GTID_MODE = OFF). Note: If this option is enabled, GLOBAL.GTID_EXECUTED and \
            GLOBAL.GTID_PURGED may be initialized wrongly in two cases: (1) All binary logs were generated by MySQL \
            5.7.5 or older, and GTID_MODE was ON for some binary logs but OFF for the newest binary log. (2) The \
            oldest existing binary log was generated by MySQL 5.7.5 or older, and SET GTID_PURGED was issued after \
            the oldest binary log was generated. If a wrong set is computed in one of case (1) or case (2), it will \
            remain wrong even if the server is later restarted with this option disabled.";
        stored_program_cache: Ulong(16, 512 * 1024, 1) = 256, P.cmd(ReqArg),
            "The soft upper limit for number of cached stored routines for one connection.";
        gtid_mode: Enum(NAMES) = 3,
            P.persist_read_only().cmd(ReqArg).check("check_session_admin_outside_trx_outside_sf_outside_sp"),
            "Controls whether Global Transaction Identifiers (GTIDs) are enabled. Can be OFF, OFF_PERMISSIVE, \
            ON_PERMISSIVE, or ON. OFF means that no transaction has a GTID. OFF_PERMISSIVE means that new \
            transactions (committed in a client session using GTID_NEXT='AUTOMATIC') are not assigned any GTID, and \
            replicated transactions are allowed to have or not have a GTID. ON_PERMISSIVE means that new \
            transactions are assigned a GTID, and replicated transactions are allowed to have or not have a GTID. \
            ON means that all transactions have a GTID. ON is required on a source before any replica can use \
            SOURCE_AUTO_POSITION=1. To safely switch from OFF to ON, first set all servers to OFF_PERMISSIVE, then \
            set all servers to ON_PERMISSIVE, then wait for all transactions without a GTID to be replicated and \
            executed on all servers, and finally set all servers to GTID_MODE = ON.";
        gtid_executed_compression_period: Uint(0, u32::MAX as _, 1) = 0, P.cmd(OptArg),
            "Compress the mysql.gtid_executed table whenever this number of transactions have been added, by waking \
            up a foreground thread (compress_gtid_table). This compression method only operates when binary logging \
            is disabled on the replica; if binary logging is enabled, the table is compressed every time the binary \
            log is rotated, and this value is ignored. Before MySQL 8.0.23, the default is 1000, and from MySQL \
            8.0.23, the default is zero, which disables this compression method. This is because in releases from \
            MySQL 8.0.17, InnoDB transactions are written to the mysql.gtid_executed table by a separate process to \
            non-InnoDB transactions. If the server has a mix of InnoDB and non-InnoDB transactions, attempting to \
            compress the table with the compress_gtid_table thread can slow this process, so from MySQL 8.0.17 it \
            is recommended that you set gtid_executed_compression_period to 0.";
        disconnect_on_expired_password: Bool() = true, P.read_only().cmd(OptArg),
            "Give clients that don't signal password expiration support execution time error(s) instead of \
            connection error";
        validate_user_plugins: Bool() = true, P.read_only().invisible().cmd(OptArg),
            "Turns on additional validation of authentication plugins assigned to user accounts. ";
        offline_mode: Bool() = false, P.cmd(OptArg).check("check_offline_mode").update("handle_offline_mode"),
            "Make the server into offline mode";
        disabled_storage_engines: Str() = Some(""), P.read_only().cmd(ReqArg),
            "Limit CREATE TABLE for the storage engines listed";
        persisted_globals_load: Bool() = true, P.read_only().non_persist().cmd(OptArg),
            "When this option is enabled, config file mysqld-auto.cnf is read and applied to server, else this file is \
            ignored even if present.";
        persist_only_admin_x509_subject: Str() = Some(""), P.read_only().non_persist().cmd(OptArg),
            "The client peer certificate name required to enable setting all system variables via SET \
            PERSIST[_ONLY]";
        mandatory_roles: Str() = Some(""),
            P.cmd(ReqArg).check("sysvar_check_authid_string").update("sysvar_update_mandatory_roles"),
            "All the specified roles are always considered granted to every user and they can't be revoked. \
            Mandatory roles still require activation unless they are made into default roles. The granted roles \
            will not be visible in the mysql.role_edges table.";
        activate_all_roles_on_login: Bool() = false, P.cmd(OptArg),
            "Automatically set all granted roles as active after the user has authenticated successfully.";
        activate_mandatory_roles: Bool() = true, P.cmd(OptArg),
            "Automatically set all mandatory roles as active after the user has authenticated successfully.";
        password_history: Uint(0, u32::MAX as _, 1) = 0, P.cmd(ReqArg),
            "The number of old passwords to check in the history. Set to 0 (the default) to turn the checks off";
        password_reuse_interval: Uint(0, u32::MAX as _, 1) = 0, P.cmd(ReqArg),
            "The minimum number of days that need to pass before a password can be reused. Set to 0 (the default) to \
            turn the checks off";
        keyring_operations: Bool() = true, P.non_persist().check("check_keyring_access"),
            "This variable provides access to keyring service APIs. When this option is disabled calls to \
            keyring_key_generate(), keyring_key_store() and keyring_key_remove() will report error until this \
            variable is enabled.";
        binlog_row_event_max_size: Ulong(256, u64::MAX, 256) = 8192, P.read_only().cmd(ReqArg),
            "The maximum size of a row-based binary log event in bytes. Rows will be grouped into events smaller \
            than this size if possible. The value has to be a multiple of 256.";
        binlog_encryption: Bool() = false, P.cmd(OptArg).persist_read_only().check("check_binlog_encryption_admin"),
            "Enable/disable binary and relay logs encryption.";
        binlog_rotate_encryption_master_key_at_startup: Bool() = false, P.read_only().cmd(OptArg),
            "Force binlog encryption master key rotation at startup";
        table_encryption_privilege_check: Bool() = false,
            P.cmd(OptArg).check("check_set_table_encryption_privilege_access"),
            "Indicates if server enables privilege check when user tries to use non-default value for CREATE \
            DATABASE or CREATE TABLESPACE or when user tries to do CREATE TABLE with ENCRYPTION option which \
            deviates from per-database default.";
        protocol_compression_algorithms: Str() = Some("zlib,zstd,uncompressed"),
            P.cmd(ReqArg).os_charset().check("check_set_protocol_compression_algorithms"),
            "List of compression algorithms supported by server. Supported values are any combination of zlib, zstd, \
            uncompressed. Command line clients may use the --compression-algorithms flag to specify a set of \
            algorithms, and the connection will use an algorithm supported by both client and server. It picks zlib \
            if both client and server support it; otherwise it picks zstd if both support it; otherwise it picks \
            uncompressed if both support it; otherwise it fails.";
        replication_optimize_for_static_plugin_config: Bool() = false,
            P.cmd(OptArg).update("handle_plugin_lock_type_change"),
            "Optional flag that blocks plugin install/uninstall and allows skipping the acquisition of the lock to \
            read from the plugin list and the usage of read-optimized spin-locks. Use only when plugin hook \
            callback needs optimization (a lot of semi-sync replicas, for instance).";
        replication_sender_observe_commit_only: Bool() = false, P.cmd(OptArg),
            "Optional flag that allows for only calling back observer hooks at commit.";
        skip_replica_start: Bool() = false, P.read_only().cmd(OptArg),
            "Do not start replication threads automatically when the server starts.";
        replica_allow_higher_version_source: Bool() = true,
            P.cmd(OptArg).check("check_replica_allow_higher_version_source"),
            "If disabled - replica rejects any attempt to connect to a higher-version source server. If enabled - no \
            compatibility check.";
        authentication_policy: Str() = Some("*,,"),
            P.cmd(ReqArg).os_charset().check("check_authentication_policy").update("fix_authentication_policy"),
            "Defines policies around how user account can be configured with Multi Factor authentication methods \
            during CREATE/ALTER USER statement. This variable accepts at-most 3 comma separated list of \
            authentication factor descriptions. Allowed factor descriptions are: (empty) - factor is optional, any \
            authentication method is allowed. * - factor is mandatory, any authentication method is allowed. \
            <plugin> - <plugin> is mandatory authentication method. *:<plugin> - factor is mandatory, <plugin> is \
            default authentication method. The first factor cannot be optional and if neither mandatory nor default \
            method is specified, caching_sha2_password is assumed as default.";
        persist_sensitive_variables_in_plaintext: Bool() = true, P.read_only().non_persist().cmd(OptArg).early(),
            "If set to FALSE, server will refuse to persist SENSITIVE variables in plaintext and refuse to start if \
            encrypted part of persited file cannot be processed.";
        tls_certificates_enforced_validation: Bool() = false, P.read_only().non_persist().cmd(OptArg),
            "If set to TRUE, server stops execution at the start up in case of invalid certificates When ALTER \
            INSTANCE RELOAD TLS executed, new certficates will not be used if validation fails. ";
        innodb_native_foreign_keys: Bool() = false, P.read_only().persist_read_only().cmd(OptArg),
            "Use InnoDB foreign key checks and cascade operations instead of SQL level foreign key checks or cascade \
            operations";
        ssl_ca: Str() = None, P.persist_read_only().cmd(ReqArg).os_charset(),
            "CA file in PEM format (check OpenSSL docs)";
        ssl_capath: Str() = None, P.persist_read_only().cmd(ReqArg).os_charset(),
            "CA directory (check OpenSSL docs)";
        tls_version: Str() = Some("TLSv1.2,TLSv1.3"),
            P.persist_read_only().cmd(ReqArg).os_charset().check("check_tls_version"),
            "TLS version, permitted values are TLSv1.2, TLSv1.3";
        ssl_cert: Str() = None, P.persist_read_only().cmd(ReqArg).os_charset(),
            "X509 cert in PEM format";
        ssl_cipher: Str() = None, P.persist_read_only().cmd(ReqArg).os_charset().check("check_tls12_ciphers"),
            "SSL cipher to use";
        tls_ciphersuites: Str() = None, P.persist_read_only().cmd(ReqArg).os_charset().check("check_tls13_ciphers"),
            "TLS v1.3 ciphersuite to use";
        ssl_key: Str() = None, P.persist_read_only().cmd(ReqArg).os_charset(),
            "X509 key in PEM format";
        ssl_crl: Str() = None, P.persist_read_only().cmd(ReqArg).os_charset(),
            "CRL file in PEM format (check OpenSSL docs)";
        ssl_crlpath: Str() = None, P.persist_read_only().cmd(ReqArg).os_charset(),
            "CRL directory (check OpenSSL docs)";
        ssl_session_cache_mode: Bool() = true, P.persist_read_only().cmd(OptArg).early(),
            "Is TLS session cache enabled or not";
        ssl_session_cache_timeout: Long(0, 86400, 1) = 300, P.persist_read_only().cmd(ReqArg).early(),
            "The timeout to expire sessions in the TLS session cache";
        admin_ssl_ca: Str() = None, P.persist_read_only().cmd(ReqArg).os_charset().update("admin_tls_configured"),
            "CA file in PEM format (check OpenSSL docs) for --admin-port";
        admin_ssl_capath: Str() = None, P.persist_read_only().cmd(ReqArg).os_charset().update("admin_tls_configured"),
            "CA directory (check OpenSSL docs) for --admin-port";
        admin_tls_version: Str() = Some("TLSv1.2,TLSv1.3"),
            P.persist_read_only().cmd(ReqArg).os_charset()
                .check("check_admin_tls_version").update("admin_tls_configured"),
            "TLS version for --admin-port, permitted values are TLSv1.2, TLSv1.3";
        admin_ssl_cert: Str() = None, P.persist_read_only().cmd(ReqArg).os_charset().update("admin_tls_configured"),
            "X509 cert in PEM format for --admin-port";
        admin_ssl_cipher: Str() = None,
            P.persist_read_only().cmd(ReqArg).os_charset().check("check_tls12_ciphers").update("admin_tls_configured"),
            "SSL cipher to use for --admin-port";
        admin_tls_ciphersuites: Str() = None,
            P.persist_read_only().cmd(ReqArg).os_charset().check("check_tls13_ciphers").update("admin_tls_configured"),
            "TLS v1.3 ciphersuite to use for --admin-port";
        admin_ssl_key: Str() = None, P.persist_read_only().cmd(ReqArg).os_charset().update("admin_tls_configured"),
            "X509 key in PEM format for --admin-port";
        admin_ssl_crl: Str() = None, P.persist_read_only().cmd(ReqArg).os_charset().update("admin_tls_configured"),
            "CRL file in PEM format (check OpenSSL docs) for --admin-port";
        admin_ssl_crlpath: Str() = None, P.persist_read_only().cmd(ReqArg).os_charset().update("admin_tls_configured"),
            "CRL directory (check OpenSSL docs) for --admin-port";
        // InnoDB
        innodb_checksum_algorithm: Enum(INNODB_CHECKSUM_ALGORITHM_NAMES) = 0, P.plugin("InnoDB").cmd(ReqArg),
            "The algorithm InnoDB uses for page checksumming. Possible values are CRC32 (hardware accelerated if the \
            CPU supports it) write crc32, allow any of the other checksums to match when reading; STRICT_CRC32 \
            write crc32, do not allow other algorithms to match when reading; INNODB write a software calculated \
            checksum, allow any other checksums to match when reading; STRICT_INNODB write a software calculated \
            checksum, do not allow other algorithms to match when reading; NONE write a constant magic number, do \
            not do any checksum verification when reading; STRICT_NONE write a constant magic number, do not allow \
            values other than that magic number when reading; Files updated when this option is set to crc32 or \
            strict_crc32 will not be readable by MySQL versions older than 5.6.3";
        innodb_log_checksums: Bool() = true, P.plugin("InnoDB").cmd(ReqArg).update("innodb_log_checksums_update"),
            "Whether to compute and require checksums for InnoDB redo log blocks";
        innodb_data_home_dir: Str() = None, P.plugin("InnoDB").read_only().non_persist().cmd(ReqArg),
            "The common part for InnoDB table spaces.";
        innodb_stats_include_delete_marked: Bool() = false, P.plugin("InnoDB").cmd(OptArg),
            "Include delete marked records when calculating persistent statistics";
        innodb_io_capacity: Ulong(100, u32::MAX as _, 1) = 10000,
            P.plugin("InnoDB").cmd(ReqArg).update("innodb_io_capacity_update"),
            "Number of IOPs the server can do. Tunes the background IO rate";
        innodb_io_capacity_max: Ulong(100, u32::MAX as _, 1) = u32::MAX as _,
            P.plugin("InnoDB").cmd(ReqArg).update("innodb_io_capacity_max_update"),
            "Limit to which innodb_io_capacity can be inflated.";
        innodb_purge_batch_size: Ulong(1, 5000, 1) = 300, P.plugin("InnoDB").cmd(OptArg),
            "Number of UNDO log pages to purge in one batch from the history list.";
        innodb_purge_threads: Ulong(1, 32, 1) = 4, P.plugin("InnoDB").read_only().cmd(OptArg),
            "Purge threads can be from 1 to 32. Default is 1 if number of available CPUs is 16 or less, 4 otherwise.";
        innodb_sync_array_size: Ulong(1, 1024, 1) = 1, P.plugin("InnoDB").read_only().cmd(OptArg),
            "Size of the mutex/lock wait array.";
        innodb_fast_shutdown: Ulong(0, 2, 1) = 1, P.plugin("InnoDB").cmd(OptArg),
            "Speeds up the shutdown process of the InnoDB storage engine. Possible values are 0, 1 (faster) or 2 \
            (fastest - crash-like).";
        innodb_file_per_table: Bool() = true, P.plugin("InnoDB").cmd(NoArg),
            "Stores each InnoDB table to an .ibd file in the database dir.";
        innodb_ft_server_stopword_table: Str() = None,
            P.plugin("InnoDB").cmd(OptArg).check("innodb_stopword_table_validate"),
            "The user supplied stopword table name.";
        innodb_flush_log_at_timeout: Uint(0, 2700, 1) = 1, P.plugin("InnoDB").cmd(OptArg),
            "Write and flush logs every (n) second.";
        innodb_flush_log_at_trx_commit: Ulong(0, 2, 1) = 1, P.plugin("InnoDB").cmd(OptArg),
            "Set to 0 (write and flush once per second), 1 (write and flush at each commit), or 2 (write at commit, \
            flush once per second).";
        innodb_flush_method: Enum(INNODB_FLUSH_METHOD_NAMES) = 0, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "With which method to flush data";
        innodb_force_load_corrupted: Bool() = false, P.plugin("InnoDB").read_only().non_persist().cmd(NoArg),
            "Force InnoDB to load metadata of corrupted table.";
        innodb_log_group_home_dir: Str() = None, P.plugin("InnoDB").read_only().non_persist().cmd(ReqArg),
            "Path to InnoDB log files.";
        innodb_page_cleaners: Ulong(1, 64, 1) = 1, P.plugin("InnoDB").read_only().cmd(OptArg),
            "Page cleaner threads can be from 1 to 64. Default is number of buffer pool instances.";
        innodb_max_dirty_pages_pct: Double(0.0, 99.999) = 90.0,
            P.plugin("InnoDB").cmd(ReqArg).update("innodb_max_dirty_pages_pct_update"),
            "Percentage of dirty pages allowed in bufferpool.";
        innodb_max_dirty_pages_pct_lwm: Double(0.0, 99.999) = 10.0,
            P.plugin("InnoDB").cmd(ReqArg).update("innodb_max_dirty_pages_pct_lwm_update"),
            "Percentage of dirty pages at which flushing kicks in.";
        innodb_adaptive_flushing_lwm: Ulong(0, 70, 1) = 10, P.plugin("InnoDB").cmd(ReqArg),
            "Percentage of log capacity below which no adaptive flushing happens.";
        innodb_adaptive_flushing: Bool() = true, P.plugin("InnoDB").cmd(NoArg),
            "Attempt flushing dirty pages to avoid IO bursts at checkpoints.";
        innodb_flush_sync: Bool() = true, P.plugin("InnoDB").cmd(NoArg),
            "Allow IO bursts at the checkpoints ignoring io_capacity setting.";
        innodb_flushing_avg_loops: Ulong(1, 1000, 1) = 30, P.plugin("InnoDB").cmd(ReqArg),
            "Number of iterations over which the background flushing is averaged.";
        innodb_max_purge_lag: Ulong(0, u32::MAX as _, 1) = 0, P.plugin("InnoDB").cmd(ReqArg),
            "Desired maximum length of the purge queue (0 = no limit)";
        innodb_max_purge_lag_delay: Ulong(0, 10000000, 1) = 0, P.plugin("InnoDB").cmd(ReqArg),
            "Maximum delay of user threads in micro-seconds";
        innodb_rollback_on_timeout: Bool() = false, P.plugin("InnoDB").read_only().cmd(OptArg),
            "Roll back the complete transaction on lock wait timeout, for 4.x compatibility (disabled by default)";
        innodb_status_file: Bool() = false, P.plugin("InnoDB").no_sysvar().cmd(OptArg),
            "Enable SHOW ENGINE INNODB STATUS output in the innodb_status.<pid> file";
        innodb_stats_on_metadata: Bool() = false, P.plugin("InnoDB").cmd(OptArg),
            "Enable statistics gathering for metadata commands such as SHOW TABLE STATUS for tables that use \
            transient statistics (off by default)";
        innodb_stats_transient_sample_pages: Ulonglong(1, u64::MAX, 1) = 8, P.plugin("InnoDB").cmd(ReqArg),
            "The number of leaf index pages to sample when calculating transient statistics (if persistent \
            statistics are not used, default 8)";
        innodb_stats_persistent: Bool() = true, P.plugin("InnoDB").cmd(OptArg),
            "InnoDB persistent statistics enabled for all tables unless overridden at table level";
        innodb_stats_auto_recalc: Bool() = true, P.plugin("InnoDB").cmd(OptArg),
            "InnoDB automatic recalculation of persistent statistics enabled for all tables unless overridden at \
            table level (automatic recalculation is only done when InnoDB decides that the table has changed too \
            much and needs a new statistics)";
        innodb_stats_persistent_sample_pages: Ulonglong(1, u64::MAX, 1) = 20, P.plugin("InnoDB").cmd(ReqArg),
            "The number of leaf index pages to sample when calculating persistent statistics (by ANALYZE, default 20)";
        innodb_adaptive_hash_index: Bool() = false,
            P.plugin("InnoDB").cmd(OptArg).update("innodb_adaptive_hash_index_update"),
            "Enable InnoDB adaptive hash index (enabled by default).  Disable with --skip-innodb-adaptive-hash-index.";
        innodb_adaptive_hash_index_parts: Ulong(1, 512, 1) = 8, P.plugin("InnoDB").read_only().cmd(OptArg),
            "Number of InnoDB Adaptive Hash Index Partitions. (default = 8). ";
        innodb_replication_delay: Ulong(0, u32::MAX as _, 1) = 0, P.plugin("InnoDB").cmd(ReqArg),
            "Replication thread delay (ms) on the slave server if innodb_thread_concurrency is reached (0 by default)";
        innodb_compression_level: Uint(0, 9, 1) = 6, P.plugin("InnoDB").cmd(ReqArg),
            "Compression level used for compressed row format.  0 is no compression, 1 is fastest, 9 is best \
            compression and default is 6.";
        innodb_log_compressed_pages: Bool() = true, P.plugin("InnoDB").cmd(OptArg),
            "Enables/disables the logging of entire compressed page images. InnoDB logs the compressed pages to \
            prevent corruption if the zlib compression algorithm changes. When turned OFF, InnoDB will assume that \
            the zlib compression algorithm doesn't change.";
        innodb_autoextend_increment: Ulong(1, 1000, 1) = 64, P.plugin("InnoDB").cmd(ReqArg).update("innodb_autoextend_increment"),
            "Data file autoextend increment in megabytes";
        innodb_dedicated_server: Bool() = false, P.plugin("InnoDB").read_only().non_persist().cmd(ReqArg),
            "Automatically scale innodb_buffer_pool_size and innodb_redo_log_capacity based on system memory.";
        innodb_numa_interleave: Bool() = true, P.plugin("InnoDB").read_only().cmd(NoArg),
            "Use NUMA interleave memory policy to allocate InnoDB buffer pool.";
        innodb_segment_reserve_factor: Double(0.03, 40.0) = 12.5, P.plugin("InnoDB").cmd(OptArg),
            "The segment_reserve_factor is the ratio x/y expressed in percentage, where x is the number of free \
            pages in the segment, and y is the total number of pages in the segment.  The number of used pages in \
            the segment is given by (y-x). The number of free pages in the segment (x) will be maintained such that \
            the actual segment_reserve_factor will be >= the requested segment_reserve_factor, which is contained \
            in this variable.";
        innodb_buffer_pool_size: Longlong(5 * 1024 * 1024, 9223372036854775807, 1024 * 1024) = 128 * 1024 * 1024,
            P.plugin("InnoDB").persist_read_only().cmd(ReqArg).update("innodb_buffer_pool_size_update"),
            "The size of the memory buffer InnoDB uses to cache data and indexes of its tables.";
        innodb_buffer_pool_chunk_size: Ulonglong(1024 * 1024, 144115188075855871, 1) = 128 * 1024 * 1024,
            P.plugin("InnoDB").read_only().cmd(ReqArg),
            "Size of a single memory chunk within each buffer pool instance for resizing buffer pool. Online buffer \
            pool resizing happens at this granularity.";
        innodb_validate_tablespace_paths: Bool() = true, P.plugin("InnoDB").read_only().cmd(NoArg),
            "Enable validation of tablespace paths against the DD. (enabled by default). Disable with \
            --skip-innodb-validate-tablespace-paths.";
        innodb_use_fdatasync: Bool() = true, P.plugin("InnoDB").cmd(NoArg),
            "Use fdatasync() instead of the default fsync().";
        innodb_doublewrite: Enum(INNODB_DOUBLEWRITE_NAMES) = 1,
            P.plugin("InnoDB").non_persist().cmd(OptArg).update("doublewrite_update"),
            "Enable InnoDB doublewrite buffer (enabled by default). Disable with --skip-innodb-doublewrite.";
        innodb_extend_and_initialize: Bool() = true,
            P.plugin("InnoDB").cmd(NoArg).update("innodb_extend_and_initialize_update"),
            "Initialize the allocated space by writing zeros (enabled by default).";
        innodb_doublewrite_dir: Str() = None, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "Use a separate directory for the doublewrite buffer files, ";
        innodb_doublewrite_pages: Ulong(1, 512, 1) = 128, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "Number of double write pages per thread";
        innodb_doublewrite_files: Ulong(1, 256, 1) = 2, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "Number of double write files";
        innodb_doublewrite_batch_size: Ulong(0, 256, 1) = 0, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "Number of double write pages to write in a batch";
        innodb_buffer_pool_instances: Ulong(0, 64, 1) = 0, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "Number of buffer pool instances, set to higher value on high-end machines to increase scalability";
        innodb_buffer_pool_filename: Str() = Some("ib_buffer_pool"),
            P.plugin("InnoDB").cmd(ReqArg).check("innodb_srv_buf_dump_filename_validate"),
            "Filename to/from which to dump/load the InnoDB buffer pool";
        innodb_buffer_pool_dump_now: Bool() = false, P.plugin("InnoDB").cmd(ReqArg).update("buffer_pool_dump_now"),
            "Trigger an immediate dump of the buffer pool into a file named @@innodb_buffer_pool_filename";
        innodb_buffer_pool_dump_at_shutdown: Bool() = true, P.plugin("InnoDB").cmd(ReqArg),
            "Dump the buffer pool into a file named @@innodb_buffer_pool_filename";
        innodb_buffer_pool_in_core_file: Bool() = false,
            P.plugin("InnoDB").cmd(NoArg).update("innodb_srv_buffer_pool_in_core_file_update"),
            "This option has no effect if @@core_file is OFF. If @@core_file is ON, and this option is OFF, then the \
            core dump file will be generated only if it is possible to exclude buffer pool from it. As soon as it \
            will be determined that such exclusion is impossible a warning will be emitted and @@core_file will be \
            set to OFF to prevent generating a core dump. If this option is enabled then core dumping logic will \
            not be affected. This option is disabled by default if the platforms supports MADV_DONTDUMP, otherwise \
            it is enabled by default.";
        innodb_buffer_pool_dump_pct: Ulong(1, 100, 1) = 25, P.plugin("InnoDB").cmd(ReqArg),
            "Dump only the hottest N% of each buffer pool, defaults to 25";
        innodb_idle_flush_pct: Ulong(0, 100, 1) = 100, P.plugin("InnoDB").cmd(ReqArg),
            "Up to what percentage of dirty pages to be flushed when server is found idle.";
        innodb_buffer_pool_load_now: Bool() = false, P.plugin("InnoDB").cmd(ReqArg).update("buffer_pool_load_now"),
            "Trigger an immediate load of the buffer pool from a file named @@innodb_buffer_pool_filename";
        innodb_buffer_pool_load_abort: Bool() = false, P.plugin("InnoDB").cmd(ReqArg).update("buffer_pool_load_abort"),
            "Abort a currently running load of the buffer pool";
        innodb_buffer_pool_load_at_startup: Bool() = true, P.plugin("InnoDB").read_only().non_persist().cmd(ReqArg),
            "Load the buffer pool from a file named @@innodb_buffer_pool_filename";
        innodb_lru_scan_depth: Ulong(100, u32::MAX as _, 1) = 1024, P.plugin("InnoDB").cmd(ReqArg),
            "How deep to scan LRU to keep it clean";
        innodb_flush_neighbors: Ulong(0, 2, 1) = 0, P.plugin("InnoDB").cmd(OptArg),
            "Set to 0 (don't flush neighbors from buffer pool), 1 (flush contiguous neighbors from buffer pool) or 2 \
            (flush neighbors from buffer pool), when flushing a block";
        innodb_commit_concurrency: Ulong(0, 1000, 1) = 0,
            P.plugin("InnoDB").cmd(ReqArg).check("innobase_commit_concurrency_validate"),
            "Helps in performance tuning in heavily concurrent environments.";
        innodb_concurrency_tickets: Ulong(1, u32::MAX as _, 1) = 5000, P.plugin("InnoDB").cmd(ReqArg),
            "Number of times a thread is allowed to enter InnoDB within the same SQL query after it has once got the \
            ticket";
        innodb_deadlock_detect: Bool() = true, P.plugin("InnoDB").cmd(NoArg).update("innobase_deadlock_detect_update"),
            "Enable/disable InnoDB deadlock detector (default ON). if set to OFF, deadlock detection is skipped, and \
            we rely on innodb_lock_wait_timeout in case of deadlock.";
        innodb_fill_factor: Long(10, 100, 1) = 100, P.plugin("InnoDB").cmd(ReqArg),
            "Percentage of B-tree page filled during bulk insert";
        innodb_ft_enable_diag_print: Bool() = false, P.plugin("InnoDB").cmd(OptArg),
            "Whether to enable additional FTS diagnostic printout ";
        innodb_disable_sort_file_cache: Bool() = false, P.plugin("InnoDB").cmd(OptArg),
            "Whether to disable OS system file cache for sort I/O";
        innodb_ft_aux_table: Str() = None, P.plugin("InnoDB").cmd(NoArg).check("innodb_internal_table_validate"),
            "FTS internal auxiliary table to be checked";
        innodb_ft_cache_size: Ulong(1600000, 80000000, 1) = 8000000, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "InnoDB Fulltext search cache size in bytes";
        innodb_ft_total_cache_size: Ulong(32000000, 1600000000, 1) = 640000000,
            P.plugin("InnoDB").read_only().cmd(ReqArg),
            "Total memory allocated for InnoDB Fulltext Search cache";
        innodb_ft_result_cache_limit: Ulong(1000000, 4294967295, 1) = 2000000000, P.plugin("InnoDB").cmd(ReqArg),
            "InnoDB Fulltext search query result cache limit in bytes";
        innodb_ft_min_token_size: Ulong(0, 16, 1) = 3, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "InnoDB Fulltext search minimum token size in characters";
        innodb_ft_max_token_size: Ulong(10, 84, 1) = 84, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "InnoDB Fulltext search maximum token size in characters";
        innodb_ft_num_word_optimize: Ulong(1000, 10000, 1) = 2000, P.plugin("InnoDB").cmd(OptArg),
            "InnoDB Fulltext search number of words to optimize for each optimize table call ";
        innodb_ft_sort_pll_degree: Ulong(1, 16, 1) = 2, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "InnoDB Fulltext search parallel sort degree, will round up to nearest power of 2 number";
        innodb_sort_buffer_size: Ulong(65536, 64 * 1024 * 1024, 1) = 1048576,
            P.plugin("InnoDB").read_only().cmd(ReqArg),
            "Memory buffer size for index creation";
        innodb_online_alter_log_max_size: Ulonglong(65536, u64::MAX, 1) = 128 * 1024 * 1024, P.plugin("InnoDB").cmd(ReqArg),
            "Maximum modification log file size for online index creation";
        innodb_optimize_fulltext_only: Bool() = false, P.plugin("InnoDB").cmd(NoArg),
            "Only optimize the Fulltext index of the table";
        innodb_read_io_threads: Ulong(1, 64, 1) = 4, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "Number of background read I/O threads in InnoDB.";
        innodb_write_io_threads: Ulong(1, 64, 1) = 4, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "Number of background write I/O threads in InnoDB.";
        innodb_force_recovery: Ulong(0, 6, 1) = 0, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "Helps to save your data in case the disk image of the database becomes corrupt.";
        innodb_page_size: Ulong(4 * 1024, 64 * 1024, 1) = 16 * 1024,
            P.plugin("InnoDB").read_only().non_persist().cmd(OptArg),
            "Page size to use for all InnoDB tablespaces.";
        innodb_log_buffer_size: Ulong(256 * 1024, u32::MAX as _, 1024) = 64 * 1024 * 1024,
            P.plugin("InnoDB").cmd(ReqArg).update("innodb_log_buffer_size_update"),
            "The size of the buffer which InnoDB uses to write log to the log files on disk.";
        innodb_redo_log_capacity: Ulonglong(8 * 1024 * 1024, 512 * 1024 * 1024 * 1024, 1024 * 1024) = 100 * 1024 * 1024,
            P.plugin("InnoDB").persist_read_only().cmd(ReqArg).update("innodb_redo_log_capacity_update"),
            "Limitation for total size of redo log files on disk (expressed in bytes).";
        innodb_log_write_ahead_size: Ulong(512, 16 * 1024, 512) = 8 * 1024,
            P.plugin("InnoDB").cmd(ReqArg).update("innodb_log_write_ahead_size_update"),
            "Log write ahead unit size to avoid read-on-write, it should match the OS cache block IO size.";
        innodb_log_writer_threads: Enum(BOOL_NAMES) = 0,
            P.plugin("InnoDB").cmd(ReqArg).update("innodb_log_writer_threads_update"),
            "Whether the log writer threads should be activated (ON), or write/flush of the redo log should be done \
            by each thread individually (OFF).";
        innodb_log_spin_cpu_abs_lwm: Uint(0, u32::MAX as _, 1) = 80, P.plugin("InnoDB").cmd(ReqArg),
            "Minimum value of cpu time for which spin-delay is used. Expressed in percentage of single cpu core.";
        innodb_log_spin_cpu_pct_hwm: Uint(0, 100, 1) = 50, P.plugin("InnoDB").cmd(ReqArg),
            "Maximum value of cpu time for which spin-delay is used. Expressed in percentage of all cpu cores.";
        innodb_log_wait_for_flush_spin_hwm: Ulong(0, u32::MAX as _, 1) = 400, P.plugin("InnoDB").cmd(ReqArg),
            "Maximum value of average log flush time for which spin-delay is used. When flushing takes longer, user \
            threads no longer spin when waiting forflushed redo. Expressed in microseconds.";
        innodb_old_blocks_pct: Uint(5, 95, 1) = 100 * 3 / 8,
            P.plugin("InnoDB").cmd(ReqArg).update("innodb_old_blocks_pct_update"),
            "Percentage of the buffer pool to reserve for 'old' blocks.";
        innodb_old_blocks_time: Uint(0, u32::MAX as _, 1) = 1000, P.plugin("InnoDB").cmd(ReqArg),
            "Move blocks to the 'new' end of the buffer pool if the first access was at least this many milliseconds \
            ago. The timeout is disabled if 0.";
        innodb_open_files: Long(0, 2147483647, 1) = 0, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "How many files at the maximum InnoDB keeps open at the same time.";
        innodb_sync_spin_loops: Ulong(0, u32::MAX as _, 1) = 30, P.plugin("InnoDB").cmd(ReqArg),
            "Count of spin-loop rounds in InnoDB mutexes (30 by default)";
        innodb_spin_wait_delay: Ulong(0, 1000, 1) = 6, P.plugin("InnoDB").cmd(OptArg),
            "Maximum delay between polling for a spin lock (6 by default)";
        innodb_spin_wait_pause_multiplier: Ulong(0, 100, 1) = 50, P.plugin("InnoDB").cmd(ReqArg),
            "Controls how many times in a row to use a PAUSE instruction to achieve one unit of delay in a spin lock \
            (see @@innodb_spin_wait_delay), defaults to 50";
        innodb_fsync_threshold: Ulonglong(0, u64::MAX, 16 * 1024) = 0, P.plugin("InnoDB").cmd(ReqArg),
            "The value of this variable determines how often InnoDB calls fsync when creating a new file. Default is \
            zero which would make InnoDB flush the entire file at once before closing it.";
        innodb_thread_concurrency: Ulong(0, 1000, 1) = 0,
            P.plugin("InnoDB").cmd(ReqArg).update("innodb_thread_concurrency_update"),
            "Helps in performance tuning in heavily concurrent environments. Sets the maximum number of threads \
            allowed inside InnoDB. Value 0 will disable the thread throttling.";
        innodb_adaptive_max_sleep_delay: Ulong(0, 1000000, 1) = 150000, P.plugin("InnoDB").cmd(ReqArg),
            "The upper limit of the sleep delay in usec. Value of 0 disables it.";
        innodb_thread_sleep_delay: Ulong(0, 1000000, 1) = 10000, P.plugin("InnoDB").cmd(ReqArg),
            "Time of innodb thread sleeping before joining InnoDB queue (usec). Value 0 disable a sleep";
        innodb_data_file_path: Str() = Some("ibdata1:12M:autoextend"),
            P.plugin("InnoDB").read_only().non_persist().cmd(ReqArg),
            "Path to individual files and their sizes.";
        innodb_temp_data_file_path: Str() = Some("ibtmp1:12M:autoextend"),
            P.plugin("InnoDB").read_only().non_persist().cmd(ReqArg),
            "Path to files and their sizes making temp-tablespace.";
        innodb_undo_directory: Str() = None, P.plugin("InnoDB").read_only().non_persist().cmd(ReqArg),
            "Directory where undo tablespace files live, this path can be absolute.";
        innodb_temp_tablespaces_dir: Str() = None, P.plugin("InnoDB").read_only().non_persist().cmd(ReqArg),
            "Directory where temp tablespace files live, this path can be absolute.";
        innodb_max_undo_log_size: Ulonglong(10 * 1024 * 1024, u64::MAX, 1) = 1024 * 1024 * 1024,
            P.plugin("InnoDB").cmd(OptArg),
            "Maximum size of an UNDO tablespace in MB (If an UNDO tablespace grows beyond this size it will be \
            truncated in due course). ";
        innodb_purge_rseg_truncate_frequency: Ulong(1, 128, 1) = 128, P.plugin("InnoDB").cmd(OptArg),
            "Dictates rate at which UNDO records are purged. Value N means purge rollback segment(s) on every Nth \
            iteration of purge invocation";
        innodb_undo_log_truncate: Bool() = true, P.plugin("InnoDB").cmd(OptArg),
            "Enable or Disable Truncate of UNDO tablespace.";
        innodb_rollback_segments: Ulong(1, 128, 1) = 128,
            P.plugin("InnoDB").cmd(OptArg).update("innodb_rollback_segments_update"),
            "Number of rollback segments per tablespace. This applies to the system tablespace, the temporary \
            tablespace & any undo tablespace.";
        innodb_undo_log_encrypt: Bool() = false,
            P.plugin("InnoDB").cmd(OptArg).check("validate_innodb_undo_log_encrypt"),
            "Enable or disable Encrypt of UNDO tablespace.";
        innodb_autoinc_lock_mode: Long(0, 2, 1) = 2, P.plugin("InnoDB").read_only().cmd(ReqArg),
            "The AUTOINC lock modes supported by InnoDB: 0 => Old style AUTOINC locking (for backward \
            compatibility); 1 => New style AUTOINC locking; 2 => No AUTOINC locking (unsafe for SBR)";
        innodb_version: Str() = Some("9.7.4"), P.plugin("InnoDB").read_only().non_persist(),
            "InnoDB version";
        innodb_use_native_aio: Bool() = true, P.plugin("InnoDB").read_only().cmd(NoArg),
            "Use native AIO if supported on this platform.";
        innodb_api_enable_binlog: Bool() = false, P.plugin("InnoDB").read_only().cmd(NoArg),
            "Enable binlog for applications direct access InnoDB through InnoDB APIs";
        innodb_api_enable_mdl: Bool() = false, P.plugin("InnoDB").read_only().cmd(NoArg),
            "Enable MDL for applications direct access InnoDB through InnoDB APIs";
        innodb_api_disable_rowlock: Bool() = false, P.plugin("InnoDB").read_only().cmd(NoArg),
            "Disable row lock when direct access InnoDB through InnoDB APIs";
        innodb_api_trx_level: Ulong(0, 3, 1) = 0, P.plugin("InnoDB").cmd(OptArg),
            "InnoDB API transaction isolation level";
        innodb_api_bk_commit_interval: Ulong(1, 1024 * 1024 * 1024, 1) = 5, P.plugin("InnoDB").cmd(OptArg),
            "Background commit interval in seconds";
        innodb_change_buffering: Enum(INNODB_CHANGE_BUFFERING_NAMES) = 5, P.plugin("InnoDB").cmd(ReqArg),
            "Buffer changes to reduce random access: OFF (default), ON, inserting, deleting, changing, or purging.";
        innodb_change_buffer_max_size: Uint(0, 50, 1) = 5,
            P.plugin("InnoDB").cmd(ReqArg).update("innodb_change_buffer_max_size_update"),
            "Maximum on-disk size of change buffer in terms of percentage of the buffer pool.";
        innodb_stats_method: Enum(INNODB_STATS_METHOD_NAMES) = 0, P.plugin("InnoDB").cmd(ReqArg),
            "Specifies how InnoDB index statistics collection code should treat NULLs. Possible values are \
            NULLS_EQUAL (default), NULLS_UNEQUAL and NULLS_IGNORED";
        innodb_random_read_ahead: Bool() = false, P.plugin("InnoDB").cmd(NoArg),
            "Whether to use read ahead for random access within an extent.";
        innodb_read_ahead_threshold: Ulong(0, 64, 1) = 56, P.plugin("InnoDB").cmd(ReqArg),
            "Number of pages that must be accessed sequentially for InnoDB to trigger a readahead.";
        innodb_monitor_enable: Str() = None,
            P.plugin("InnoDB").cmd(ReqArg)
                .check("innodb_monitor_validate").update("innodb_enable_monitor_update"),
            "Turn on a monitor counter";
        innodb_monitor_disable: Str() = None,
            P.plugin("InnoDB").cmd(ReqArg)
                .check("innodb_monitor_validate").update("innodb_disable_monitor_update"),
            "Turn off a monitor counter";
        innodb_monitor_reset: Str() = None,
            P.plugin("InnoDB").cmd(ReqArg)
                .check("innodb_monitor_validate").update("innodb_reset_monitor_update"),
            "Reset a monitor counter";
        innodb_monitor_reset_all: Str() = None,
            P.plugin("InnoDB").cmd(ReqArg)
                .check("innodb_monitor_validate").update("innodb_reset_all_monitor_update"),
            "Reset all values for a monitor counter";
        innodb_status_output: Bool() = false, P.plugin("InnoDB").cmd(OptArg),
            "Enable InnoDB monitor output to the error log.";
        innodb_status_output_locks: Bool() = false, P.plugin("InnoDB").cmd(OptArg),
            "Enable InnoDB lock monitor output to the error log. Requires innodb_status_output=ON.";
        innodb_print_all_deadlocks: Bool() = false, P.plugin("InnoDB").cmd(OptArg),
            "Print all deadlocks to MySQL error log (off by default)";
        innodb_compression_failure_threshold_pct: Ulong(0, 100, 1) = 5, P.plugin("InnoDB").cmd(OptArg),
            "If the compression failure rate of a table is greater than this number more padding is added to the \
            pages to reduce the failures. A value of zero implies no padding";
        innodb_compression_pad_pct_max: Ulong(0, 75, 1) = 50, P.plugin("InnoDB").cmd(OptArg),
            "Percentage of empty space on a data page that can be reserved to make the page compressible.";
        innodb_read_only: Bool() = false, P.plugin("InnoDB").read_only().non_persist().cmd(OptArg),
            "Start InnoDB in read only mode (off by default)";
        innodb_cmp_per_index_enabled: Bool() = false,
            P.plugin("InnoDB").cmd(OptArg).update("innodb_cmp_per_index_update"),
            "Enable INFORMATION_SCHEMA.innodb_cmp_per_index, may have negative impact on performance (off by default)";
        innodb_default_row_format: Enum(INNODB_DEFAULT_ROW_FORMAT_NAMES) = 2, P.plugin("InnoDB").cmd(ReqArg),
            "The default ROW FORMAT for all innodb tables created without explicit ROW_FORMAT. Possible values are \
            REDUNDANT, COMPACT, and DYNAMIC. The ROW_FORMAT value COMPRESSED is not allowed";
        innodb_redo_log_archive_dirs: Str() = None,
            P.plugin("InnoDB").cmd(ReqArg).check("meb::validate_redo_log_archive_dirs"),
            "Limit the location of the redo log archive to the semicolon separated list of labeled directories";
        innodb_redo_log_encrypt: Bool() = false,
            P.plugin("InnoDB").cmd(OptArg).check("validate_innodb_redo_log_encrypt"),
            "Enable or disable Encryption of REDO tablespace.";
        innodb_print_ddl_logs: Bool() = false, P.plugin("InnoDB").cmd(OptArg),
            "Print all DDl logs to MySQL error log (off by default)";
        innodb_directories: Str() = None, P.plugin("InnoDB").read_only().non_persist().cmd(ReqArg),
            "List of directories 'dir1;dir2;..;dirN' to scan for tablespace files. Default is to scan \
            'innodb-data-home-dir;innodb-undo-directory;datadir'";
        // MyISAM
        myisam_block_size: Ulong(1024, 16 * 1024, 1024) = 1024, P.plugin("MyISAM").no_sysvar().cmd(ReqArg),
            "Block size to be used for MyISAM index pages";
        myisam_data_pointer_size: Ulong(2, 7, 1) = 6, P.plugin("MyISAM").cmd(ReqArg),
            "Default pointer size to be used for MyISAM tables";
        myisam_max_sort_file_size: Ulonglong(0, i64::MAX as u64, 1024 * 1024) = i64::MAX as u64 / (1024 * 1024) * (1024 * 1024),
            P.plugin("MyISAM").cmd(ReqArg),
            "Don't use the fast sort index method to created index if the temporary file would get bigger than this";
        myisam_recover_options: Set(MYISAM_RECOVER_NAMES) = 1 << 4, P.plugin("MyISAM").read_only().cmd(OptArg),
            "Syntax: myisam-recover-options[=option[,option...]], where option can be DEFAULT, BACKUP, FORCE, QUICK, \
            or OFF";
        myisam_use_mmap: Bool() = false, P.plugin("MyISAM").cmd(NoArg),
            "Use memory mapping for reading and writing MyISAM tables";
        myisam_mmap_size: Ulonglong(7, u64::MAX, 1) = u64::MAX, P.plugin("MyISAM").read_only().cmd(ReqArg),
            "Restricts the total memory used for memory mapping of MySQL tables";
        // ndbcluster
        ndb_default_column_format: Enum(DEFAULT_COLUMN_FORMAT_NAMES) = 0, P.plugin("ndbcluster").cmd(ReqArg),
            "Change COLUMN_FORMAT default value (fixed or dynamic) for backward compatibility. Also affects the \
            default value of ROW_FORMAT.";
        ndb_autoincrement_prefetch_sz: Uint(1, 65535, 1) = 512, P.plugin("ndbcluster").cmd(ReqArg),
            "Specify number of autoincrement values that are prefetched.";
        ndb_force_send: Bool() = true, P.plugin("ndbcluster").cmd(OptArg),
            "Force send of buffers to ndb immediately without waiting for other threads.";
        ndb_use_exact_count: Bool() = false, P.plugin("ndbcluster").cmd(OptArg),
            "Use exact records count during query planning and for fast select count(*), disable for faster queries.";
        ndb_use_transactions: Bool() = true, P.plugin("ndbcluster").cmd(OptArg),
            "Use transactions for large inserts, if enabled then large inserts will be split into several smaller \
            transactions";
        ndb_use_copying_alter_table: Bool() = false, P.plugin("ndbcluster").cmd(OptArg),
            "Force ndbcluster to always copy tables at alter table (should only be used if online alter table fails).";
        ndb_allow_copying_alter_table: Bool() = true, P.plugin("ndbcluster").cmd(OptArg),
            "Specifies if implicit copying alter table is allowed. Can be overridden by using ALGORITHM=COPY in the \
            alter table command.";
        ndb_optimized_node_selection: Uint(0, 3, 1) = 3, P.plugin("ndbcluster").cmd(OptArg),
            "Select nodes for transactions in a more optimal way.";
        ndb_batch_size: Ulong(0, 2 * 1024 * 1024 * 1024, 1) = 32768, P.plugin("ndbcluster").cmd(ReqArg),
            "Batch size in bytes.";
        ndb_optimization_delay: Ulong(0, 100000, 1) = 10, P.plugin("ndbcluster").cmd(ReqArg),
            "For optimize table, specifies the delay in milliseconds for each batch of rows sent.";
        ndb_index_stat_enable: Bool() = true, P.plugin("ndbcluster").cmd(OptArg),
            "Use ndb index statistics in query optimization.";
        ndb_table_no_logging: Bool() = false, P.plugin("ndbcluster").cmd(NoArg),
            "";
        ndb_table_temporary: Bool() = false, P.plugin("ndbcluster").cmd(NoArg),
            "";
        ndb_blob_read_batch_bytes: Uint(0, u32::MAX as _, 1) = 65536, P.plugin("ndbcluster").cmd(ReqArg),
            "Specifies the bytesize large Blob reads should be batched into.  0 == No limit.";
        ndb_blob_write_batch_bytes: Uint(0, u32::MAX as _, 1) = 65536, P.plugin("ndbcluster").cmd(ReqArg),
            "Specifies the bytesize large Blob writes should be batched into.  0 == No limit.";
        ndb_deferred_constraints: Uint(0, 1, 1) = 0, P.plugin("ndbcluster").cmd(ReqArg),
            "Specified that constraints should be checked deferred (when supported)";
        ndb_show_foreign_key_mock_tables: Bool() = false, P.plugin("ndbcluster").cmd(OptArg),
            "Show the mock tables which is used to support foreign_key_checks= 0. Extra info warnings are shown when \
            creating and dropping the tables. The real table name is show in SHOW CREATE TABLE";
        ndb_join_pushdown: Bool() = true, P.plugin("ndbcluster").cmd(OptArg),
            "Enable pushing down of join to datanodes";
        ndb_log_exclusive_reads: Bool() = false, P.plugin("ndbcluster").cmd(OptArg),
            "Log primary key reads with exclusive locks to allow conflict resolution based on read conflicts";
        ndb_version: Uint(0, 0, 1) = 0, P.plugin("ndbcluster").read_only().non_persist(),
            "Compile version for ndbcluster";
        ndb_version_string: Str() = None, P.plugin("ndbcluster").read_only().non_persist(),
            "Compile version string for ndbcluster";
        ndb_distribution: Enum(DISTRIBUTION_NAMES) = 0, P.plugin("ndbcluster").cmd(ReqArg),
            "Default distribution for new tables in NDB";
        ndb_extra_logging: Ulong(0, 0, 1) = 1, P.plugin("ndbcluster").cmd(OptArg),
            "Turn on more logging in the error log.";
        ndb_wait_connected: Ulong(0, 31536000, 1) = 120, P.plugin("ndbcluster").read_only().cmd(ReqArg),
            "Time (in seconds) to wait for connection to cluster.";
        ndb_wait_setup: Ulong(0, 31536000, 1) = 120, P.plugin("ndbcluster").read_only().cmd(ReqArg),
            "Time (in seconds) to wait for setup to complete (0 = no wait)";
        ndb_replica_batch_size: Ulong(0, 2 * 1024 * 1024 * 1024, 1) = 2 * 1024 * 1024,
            P.plugin("ndbcluster").cmd(OptArg),
            "Batch size in bytes for the replica applier.";
        ndb_replica_blob_write_batch_bytes: Uint(0, 2 * 1024 * 1024 * 1024, 1) = 2 * 1024 * 1024,
            P.plugin("ndbcluster").cmd(OptArg),
            "Specifies the byte size of batched blob writes for the replica applier. 0 == No limit.";
        ndb_cluster_connection_pool: Uint(1, 63, 1) = 1, P.plugin("ndbcluster").read_only().cmd(ReqArg),
            "Pool of cluster connections to be used by mysql server.";
        ndb_cluster_connection_pool_nodeids: Str() = None, P.plugin("ndbcluster").read_only().cmd(ReqArg),
            "Comma separated list of nodeids to use for the cluster connection pool. Overrides node id specified in \
            --ndb-connectstring. First nodeid must be equal to --ndb-nodeid(if specified).";
        ndb_tls_search_path: Str() = Some("$HOME/ndb-tls"), P.plugin("ndbcluster").read_only().cmd(ReqArg),
            "Directory containing NDB Cluster TLS Private Keys";
        ndb_mgm_tls: Enum(MGM_TLS_NAMES) = 0, P.plugin("ndbcluster").read_only().cmd(ReqArg),
            "MGM TLS Requirement level";
        ndb_recv_thread_activation_threshold: Uint(0, 16, 1) = 8,
            P.plugin("ndbcluster").cmd(ReqArg)
                .check("ndb_recv_thread_activation_threshold_check").update("ndb_recv_thread_activation_threshold_update"),
            "Activation threshold when receive thread takes over the polling of the cluster connection (measured in \
            concurrently active threads)";
        ndb_recv_thread_cpu_mask: Str() = None,
            P.plugin("ndbcluster").cmd(ReqArg).read_only()
                .check("ndb_recv_thread_cpu_mask_check").update("ndb_recv_thread_cpu_mask_update_func"),
            "CPU mask for locking receiver threads to specific CPU, specified  as hexadecimal as e.g. 0x33, one CPU \
            is used per receiver thread.";
        ndb_index_stat_option: Str() = Some("loop_enable=1000ms,loop_idle=1000ms,loop_busy=100ms,update_batch=1,read_batch=4,idle_batch=32,check_batch=8,check_delay=10m,delete_batch=8,clean_delay=1m,error_batch=4,error_delay=1m,evict_batch=8,evict_delay=1m,cache_limit=32M,cache_lowpct=90,zero_total=0"),
            P.plugin("ndbcluster").cmd(ReqArg).read_only()
                .check("ndb_index_stat_option_check").update("ndb_index_stat_option_update"),
            "Comma-separated tunable options for ndb index statistics";
        ndb_report_thresh_binlog_epoch_slip: Ulong(0, 256, 1) = 10, P.plugin("ndbcluster").cmd(ReqArg),
            "Threshold for Binlog injector thread consumption lag, before reporting the Event buffer status' message \
            with reason BUFFERED_EPOCHS_OVER_THRESHOLD. The lag is defined as the number of epochs completely \
            buffered in the event buffer, but not consumed by the Binlog injector thread yet.";
        ndb_report_thresh_binlog_mem_usage: Ulong(0, 100, 1) = 10, P.plugin("ndbcluster").cmd(ReqArg),
            "Threshold on percentage of free memory before reporting binlog status. E.g. 10 means that if amount of \
            available memory for receiving binlog data from the storage nodes goes below 10%, a status message will \
            be sent to the cluster log.";
        ndb_eventbuffer_max_alloc: Ulonglong(0, 9223372036854775807, 1) = 0, P.plugin("ndbcluster").cmd(ReqArg),
            "Maximum amount of memory (in bytes) that can be allocated for buffering events by the NdbApi.";
        ndb_eventbuffer_free_percent: Uint(1, 99, 1) = 20, P.plugin("ndbcluster").cmd(ReqArg),
            "Percentage of free memory that should be available in event buffer before resuming buffering after the \
            max_alloc limit is hit.";
        ndb_row_checksum: Ulong(0, 1, 1) = 1, P.plugin("ndbcluster").cmd(OptArg),
            "Create tables with a row checksum, this checks for HW issues at theexpense of performance";
        ndb_fully_replicated: Bool() = false, P.plugin("ndbcluster").cmd(OptArg),
            "Create tables that are fully replicated by default. This enables reading from any data node when using \
            ReadCommitted. This is great for read scalability but hampers write scalability";
        ndb_metadata_check: Bool() = true, P.plugin("ndbcluster").cmd(OptArg),
            "Enable the automatic detection of NDB metadata changes to be synchronized with the DD";
        ndb_metadata_check_interval: Ulong(0, 31536000, 1) = 60,
            P.plugin("ndbcluster").cmd(ReqArg).update("metadata_check_interval_update"),
            "Interval of time (in seconds) at which a check is done to see if there are NDB metadata changes to be \
            synchronized";
        ndb_metadata_sync: Bool() = false, P.plugin("ndbcluster").cmd(OptArg).update("metadata_sync_update"),
            "Triggers immediate synchronization of all changes between NDB Dictionary and MySQL server. Setting this \
            option results in the values of ndb_metadata_check and ndb_metadata_check_interval being ignored. \
            Automatically resets to false when the synchronization has completed";
        ndb_read_backup: Bool() = true, P.plugin("ndbcluster").cmd(OptArg),
            "Create tables with Read Backup flag set. Enables those tables to be read from backup replicas as well \
            as from primary replicas. Delays commit acknowledge of write transactions to accomplish this.";
        ndb_data_node_neighbour: Ulong(0, 256, 1) = 0,
            P.plugin("ndbcluster").cmd(OptArg).update("ndb_data_node_neighbour_update_func"),
            "My closest data node, if 0 no closest neighbour, used to select an appropriate data node to contact to \
            run a transaction at.";
        ndb_log_update_as_write: Bool() = true, P.plugin("ndbcluster").cmd(OptArg),
            "For efficiency log only after image as a write event. Ignore before image. This may cause compatibility \
            problems if replicating to other storage engines than ndbcluster.";
        ndb_log_update_minimal: Bool() = false, P.plugin("ndbcluster").cmd(OptArg),
            "For efficiency, log updates in a minimal formatLog only the primary key value(s) in the before image. \
            Log only the changed columns in the after image. This may cause compatibility problems if replicating \
            to other storage engines than ndbcluster.";
        ndb_log_updated_only: Bool() = true, P.plugin("ndbcluster").cmd(OptArg),
            "For efficiency log only updated columns. Columns are considered as \"updated\" even if they are updated \
            with the same value. This may cause compatibility problems if replicating to other storage engines than \
            ndbcluster.";
        ndb_log_empty_update: Bool() = false, P.plugin("ndbcluster").cmd(OptArg),
            "Normally empty updates are filtered away before they are logged. However, for read tracking in conflict \
            resolution a hidden pesudo attribute is set which will result in an empty update along with special \
            flags set. For this to work empty updates have to be allowed.";
        ndb_log_orig: Bool() = false, P.plugin("ndbcluster").cmd(OptArg).check("ndb_log_orig_check"),
            "Log originating server id and epoch in ndb_binlog_index. Each epoch may in this case have multiple rows \
            in ndb_binlog_index, one for each originating epoch.";
        ndb_log_bin: Bool() = false, P.plugin("ndbcluster").read_only().cmd(OptArg),
            "Log NDB tables in the binary log. Option only has meaning if the binary log has been turned on for the \
            server.";
        ndb_log_binlog_index: Bool() = true, P.plugin("ndbcluster").cmd(OptArg),
            "Insert mapping between epochs and binlog positions into the ndb_binlog_index table.";
        ndb_log_empty_epochs: Bool() = false, P.plugin("ndbcluster").cmd(OptArg),
            "";
        ndb_log_apply_status: Bool() = false, P.plugin("ndbcluster").cmd(OptArg).check("ndb_log_apply_status_check"),
            "Log ndb_apply_status updates from Master in the Binlog";
        ndb_log_transaction_id: Bool() = false, P.plugin("ndbcluster").cmd(OptArg),
            "Log Ndb transaction identities per row in the Binlog";
        ndb_log_transaction_compression: Bool() = false, P.plugin("ndbcluster").cmd(OptArg),
            "Compress the Ndb Binlog";
        ndb_log_transaction_compression_level_zstd: Uint(1, 22, 1) = 3, P.plugin("ndbcluster").cmd(OptArg),
            "Compression level for ZSTD transaction compression in the NDB Binlog.";
        ndb_log_purge_rate: Ulong(1, 1024 * 1024, 1) = 8192, P.plugin("ndbcluster").cmd(ReqArg),
            "Rate of rows to delete when purging rows from ndb_binlog_index.";
        ndb_log_cache_size: Ulong(IO_SIZE, u64::MAX, IO_SIZE) = 64 * 1024 * 1024,
            P.plugin("ndbcluster").cmd(ReqArg).update("fix_ndb_log_cache_size"),
            "Size of the binary log transaction cache used by NDB binlog";
        ndb_clear_apply_status: Bool() = true, P.plugin("ndbcluster").cmd(OptArg),
            "Whether RESET REPLICA will clear all entries in ndb_apply_status";
        ndb_applier_allow_skip_epoch: Bool() = false, P.plugin("ndbcluster").cmd(OptArg),
            "Should replication applier be allowed to skip epochs";
        ndb_schema_dist_upgrade_allowed: Bool() = true, P.plugin("ndbcluster").read_only().cmd(OptArg),
            "Allow schema distribution table upgrade when connecting to NDB. Use this variable to defer this change \
            until all MySQL Servers connected to the cluster have been upgrade to same version. NOTE! The schema \
            distribution functionality might be slightly degraded until the change has been performed.";
        ndb_schema_dist_timeout: Int(5, 1200, 1) = 120, P.plugin("ndbcluster").read_only().cmd(OptArg),
            "Controls how many seconds it takes before timeout is detected during schema distribution. Timeout might \
            indicate that activity on the other MySQL Server(s) are high or are somehow prevented from acquiring \
            the necessary resources at this time.";
        ndb_schema_dist_lock_wait_timeout: Ulong(0, 1200, 1) = 30, P.plugin("ndbcluster").cmd(ReqArg),
            "Time (in seconds) during schema distribution to wait for a lock before returning an error. This setting \
            allows avoiding that the binlog injector thread waits too long while handling schema operations.";
        ndb_connectstring: Str() = None, P.plugin("ndbcluster").read_only().cmd(ReqArg),
            "Connect string for ndbcluster.";
        ndb_log_fail_terminate: Bool() = false, P.plugin("ndbcluster").cmd(OptArg),
            "Terminate mysqld if complete logging of all found row events is not possible";
        ndb_log_transaction_dependency: Bool() = false, P.plugin("ndbcluster").read_only().cmd(OptArg),
            "Enable transaction dependency extraction for NDB changes written to the binlog.";
        ndb_log_row_slice_count: Uint(1, 256, 1) = 1, P.plugin("ndbcluster").read_only().cmd(OptArg),
            "Sets the slicing factor used by this Server when subscribing to NDB table change event streams used for \
            writing Binlogs.  If count > 1 then the stream of change events for a table is logically sliced into \
            1/count slices.  Each Binlogging MySQLD can subscribe to one slice, receiving 100/count percent of the \
            changes for each affected table. Max count value is 256.";
        ndb_log_row_slice_id: Uint(0, 255, 1) = 0, P.plugin("ndbcluster").read_only().cmd(OptArg),
            "Specifies the identity of the virtual slice of the NDB table change event streams this Server \
            subscribes to. Valid identities are 0 to ndb_log_row_slice_count - 1.";
        ndb_mgmd_host: Str() = None, P.plugin("ndbcluster").read_only().cmd(ReqArg),
            "Same as --ndb-connectstring";
        ndb_nodeid: Uint(0, 255, 1) = 0, P.plugin("ndbcluster").read_only().cmd(ReqArg),
            "Set nodeid for this node. Overrides node id specified in --ndb-connectstring.";
        ndb_slave_conflict_role: Enum(SLAVE_CONFLICT_ROLE_NAMES) = 0,
            P.plugin("ndbcluster").cmd(ReqArg)
                .check("slave_conflict_role_check_func").update("slave_conflict_role_update_func"),
            "Role for applier to play in asymmetric conflict algorithms. This variable is deprecated and will be \
            removed in a future release. Use ndb_applier_conflict_role instead";
        ndb_applier_conflict_role: Enum(SLAVE_CONFLICT_ROLE_NAMES) = 0,
            P.plugin("ndbcluster").cmd(ReqArg)
                .check("applier_conflict_role_check_func").update("applier_conflict_role_update_func"),
            "Role for applier to play in asymmetric conflict algorithms.";
        // ndbinfo
        ndbinfo_database: Str() = None, P.plugin("ndbinfo").read_only(),
            "Name of the database used by ndbinfo";
        ndbinfo_table_prefix: Str() = None, P.plugin("ndbinfo").read_only(),
            "Prefix used for all virtual tables loaded from NDB";
        ndbinfo_version: Uint(0, 0, 1) = 0, P.plugin("ndbinfo").read_only().non_persist(),
            "Compile version for ndbinfo";
        ndbinfo_offline: Bool() = false, P.plugin("ndbinfo").update("offline_update"),
            "Set ndbinfo in offline mode, tables and views can be opened even if they don't exist or have different \
            definition in NDB. No rows will be returned.";
        // caching_sha2_password
        caching_sha2_password_private_key_path: Str() = Some("private_key.pem"),
            P.plugin("caching_sha2_password").read_only().non_persist().cmd(ReqArg),
            "A fully qualified path to the private RSA key used for authentication.";
        caching_sha2_password_public_key_path: Str() = Some("public_key.pem"),
            P.plugin("caching_sha2_password").read_only().non_persist().cmd(ReqArg),
            "A fully qualified path to the public RSA key used for authentication.";
        caching_sha2_password_auto_generate_rsa_keys: Bool() = true,
            P.plugin("caching_sha2_password").read_only().non_persist().cmd(OptArg),
            "Auto generate RSA keys at server startup if corresponding system variables are not specified and key \
            files are not present at the default location.";
        caching_sha2_password_digest_rounds: Uint(5000, 4095000, 1) = 10000,
            P.plugin("caching_sha2_password").cmd(ReqArg)
                .check("caching_sha2_digest_round_check").update("caching_sha2_digest_update_update"),
            "Number of SHA2 rounds to be done when storing a password hash onto disk.";
        caching_sha2_password_storage_format: Enum(CACHING_SHA2_STORAGE_FORMAT_NAMES) = 0,
            P.plugin("caching_sha2_password").cmd(ReqArg).update("caching_sha2_storage_format_update"),
            "Storage format for credentials.";
        caching_sha2_password_proxy_users: Bool() = false, P.plugin("caching_sha2_password").cmd(OptArg),
            "If set to FALSE (the default), then the caching_sha2 authentication plugin will not signal for \
            authenticated users to be checked for mapping to proxy users. If set to TRUE, the plugin will flag \
            associated authenticated accounts to be mapped to proxy users when the server option check_proxy_users \
            is enabled.";
        caching_sha2_password_enforce_storage_format: Bool() = false,
            P.plugin("caching_sha2_password").cmd(OptArg)
                .check("caching_sha2_enforce_format_check").update("caching_sha2_enforce_format_update"),
            "Enforce storage format for credentials. If set to TRUE, then accounts that are using \
            caching_sha2_password and have password transformation stored in format other than what is specified by \
            --caching_sha2_password_storage_format, will be forced to change their password upon login.";
        // sha256_password
        sha256_password_private_key_path: Str() = Some("private_key.pem"),
            P.plugin("sha256_password").read_only().non_persist().cmd(ReqArg),
            "A fully qualified path to the private RSA key used for authentication";
        sha256_password_public_key_path: Str() = Some("public_key.pem"),
            P.plugin("sha256_password").read_only().non_persist().cmd(ReqArg),
            "A fully qualified path to the public RSA key used for authentication";
        sha256_password_auto_generate_rsa_keys: Bool() = true,
            P.plugin("sha256_password").read_only().non_persist().cmd(OptArg),
            "Auto generate RSA keys at server startup if corresponding system variables are not specified and key \
            files are not present at the default location.";
        // mysqlx
        mysqlx_port: Uint(1, 65535, 1) = 33060, P.plugin("mysqlx").read_only().cmd(OptArg),
            "Port on which X Plugin is going to accept incoming connections.";
        mysqlx_max_connections: Int(1, 65535, 1) = 100, P.plugin("mysqlx").cmd(OptArg),
            "Maximum number of concurrent X protocol connections. Actual number of connections is also affected by \
            the general max_connections.";
        mysqlx_min_worker_threads: Uint(1, 100, 1) = 2, P.plugin("mysqlx").cmd(OptArg).update("mysqlx_worker_threads"),
            "Minimal number of worker threads.";
        mysqlx_idle_worker_thread_timeout: Uint(0, 60 * 60, 1) = 60, P.plugin("mysqlx").cmd(OptArg).update("mysqlx_worker_threads"),
            "Time after which an idle worker thread is terminated (in seconds).";
        mysqlx_max_allowed_packet: Uint(512, 1024 * 1024 * 1024, 1) = 64 * 1024 * 1024, P.plugin("mysqlx").cmd(OptArg),
            "Size of largest message that client is going to handle.";
        mysqlx_connect_timeout: Uint(1, 1000000000, 1) = 30, P.plugin("mysqlx").cmd(OptArg),
            "Maximum allowed waiting time for connection to setup a session (in seconds).";
        mysqlx_ssl_key: Str() = None, P.plugin("mysqlx").read_only().cmd(ReqArg),
            "X509 key in PEM format.";
        mysqlx_ssl_ca: Str() = None, P.plugin("mysqlx").read_only().cmd(ReqArg),
            "CA file in PEM format.";
        mysqlx_ssl_capath: Str() = None, P.plugin("mysqlx").read_only().cmd(ReqArg),
            "CA directory.";
        mysqlx_ssl_cert: Str() = None, P.plugin("mysqlx").read_only().cmd(ReqArg),
            "X509 cert in PEM format.";
        mysqlx_ssl_cipher: Str() = None, P.plugin("mysqlx").read_only().cmd(ReqArg),
            "SSL cipher to use.";
        mysqlx_ssl_crl: Str() = None, P.plugin("mysqlx").read_only().cmd(ReqArg),
            "Certificate revocation list.";
        mysqlx_ssl_crlpath: Str() = None, P.plugin("mysqlx").read_only().cmd(ReqArg),
            "Certificate revocation list path.";
        mysqlx_socket: Str() = None, P.plugin("mysqlx").read_only().cmd(OptArg),
            "X Plugin's unix socket for local connection.";
        mysqlx_bind_address: Str() = Some("*"), P.plugin("mysqlx").read_only().cmd(OptArg),
            "Address to which X Plugin should bind the TCP socket optionally followed by a network namespace \
            delimited with /. E.g., the string value 127.0.0.1/red specifies to listen on IP address 127.0.0.1 from \
            the network namespace 'red'.";
        mysqlx_port_open_timeout: Uint(0, 120, 1) = 0, P.plugin("mysqlx").read_only().cmd(OptArg),
            "How long X Plugin is going to retry binding of server socket (in case of failure)";
        mysqlx_interactive_timeout: Uint(1, 2147483, 1) = 28800, P.plugin("mysqlx").cmd(OptArg),
            "Default value for \"mysqlx_wait_timeout\", when the connection is interactive. The value defines number \
            or seconds that X Plugin must wait for activity on interactive connection";
        mysqlx_document_id_unique_prefix: Uint(0, 65535, 1) = 0, P.plugin("mysqlx").cmd(OptArg),
            "Unique prefix is a value assigned by InnoDB cluster to the instance, which is meant to make document id \
            unique across all replicasets from the same cluster";
        mysqlx_enable_hello_notice: Bool() = true, P.plugin("mysqlx").cmd(OptArg),
            "Hello notice is a X Protocol message send by the server after connection establishment, using this \
            variable it can be disabled";
        mysqlx_compression_algorithms: Set(MYSQLX_COMPRESSION_ALGORITHMS_NAMES) = 7, P.plugin("mysqlx").cmd(OptArg),
            "Compression algorithms: where option can be DEFLATE_STREAM, LZ4_MESSAGE, ZSTD_STREAM";
        mysqlx_deflate_default_compression_level: Int(1, 9, 1) = 3,
            P.plugin("mysqlx").cmd(OptArg).check("check_compression_level_range"),
            "Default value of compression level for deflate algorithm";
        mysqlx_lz4_default_compression_level: Int(0, 16, 1) = 2,
            P.plugin("mysqlx").cmd(OptArg).check("check_compression_level_range"),
            "Default value of compression level for lz4 algorithm";
        mysqlx_zstd_default_compression_level: Int(4194176 * 1024, 22, 1) = 3,
            P.plugin("mysqlx").cmd(OptArg).check("check_compression_level_range"),
            "Default value of compression level for zstd algorithm";
        mysqlx_deflate_max_client_compression_level: Int(1, 9, 1) = 5,
            P.plugin("mysqlx").cmd(OptArg).check("check_compression_level_range"),
            "Max value of compression level for deflate algorithm";
        mysqlx_lz4_max_client_compression_level: Int(0, 16, 1) = 8,
            P.plugin("mysqlx").cmd(OptArg).check("check_compression_level_range"),
            "Max value of compression level for lz4 algorithm";
        mysqlx_zstd_max_client_compression_level: Int(4194176 * 1024, 22, 1) = 11,
            P.plugin("mysqlx").cmd(OptArg).check("check_compression_level_range"),
            "Max value of compression level for zstd algorithm";
        // ngram
        ngram_token_size: Int(1, 10, 1) = 2, P.plugin("ngram").read_only().cmd(ReqArg),
            "InnoDB ngram full text plugin parser token size in characters";
        character_set_system: Str() = Some("utf8mb3"), P.read_only().non_persist(),
            "The character set used by the server for storing identifiers";
        enforce_gtid_consistency: MultiEnum(ENFORCE_GTID_CONSISTENCY_NAMES, &[("FALSE", 0), ("TRUE", 1)]) = 1,
            P.persist_read_only().cmd(OptArg).check("check_session_admin_outside_trx_outside_sf_outside_sp"),
            "Prevents execution of statements that would be impossible to log in a transactionally safe manner. \
            Currently, the disallowed statements include CREATE TEMPORARY TABLE inside transactions, all updates to \
            non-transactional tables, and CREATE TABLE ... SELECT.";
        gtid_purged: Gtid() = Some(""), P.non_persist().check("check_gtid_purged"),
            "The set of GTIDs that existed in previous, purged binary logs.";
    }
    special {
        core_file: Bool(), P.global_only().read_only().non_persist(),
            "write a core-file on crashes";
        proxy_user: Str(), P.read_only(),
            "The proxy user account name used when logging in";
        external_user: Str(), P.read_only(),
            "The external user account used when logging in";
        system_time_zone: Str(), P.global_only().read_only().non_persist(),
            "The server system time zone";
        gtid_executed: Gtid(), P.global_only().read_only().non_persist(),
            "The global variable contains the set of GTIDs in the binary log. The session variable contains the set \
            of GTIDs in the current, ongoing transaction.";
        gtid_owned: Gtid(), P.scope(SESSION_SCOPE).read_only().non_persist(),
            "The global variable lists all GTIDs owned by all threads. The session variable lists all GTIDs owned by \
            the current thread.";
        timestamp: Double(0.0, 0.0), P.hint().binlog().check("check_timestamp").update("update_timestamp"),
            "Set the time for this client";
        last_insert_id: Ulonglong(0, u64::MAX, 1), P.binlog().update("update_last_insert_id"),
            "The value to be returned from LAST_INSERT_ID()";
        identity: Ulonglong(0, u64::MAX, 1), P.binlog().update("update_last_insert_id"),
            "Synonym for the last_insert_id variable";
        insert_id: Ulonglong(0, u64::MAX, 1), P.hint().update("update_insert_id"),
            "The value to be used by the following INSERT or ALTER TABLE statement when inserting an AUTO_INCREMENT \
            value";
        rand_seed1: Ulonglong(0, u64::MAX, 1), P.binlog().update("update_rand_seed1"),
            "Sets the internal state of the RAND() generator for replication purposes";
        rand_seed2: Ulonglong(0, u64::MAX, 1), P.binlog().update("update_rand_seed2"),
            "Sets the internal state of the RAND() generator for replication purposes";
        error_count: Ulonglong(0, u64::MAX, 1), P.read_only(),
            "The number of errors that resulted from the last statement that generated messages";
        warning_count: Ulonglong(0, u64::MAX, 1), P.read_only(),
            "The number of errors, warnings, and notes that resulted from the last statement that generated messages";
        statement_id: Ulonglong(0, i64::MAX as u64, 1), P.read_only(),
            "statement_id: represents the id of the query When this option is enabled it returns the statement id to \
            the client, the client can find more data about this query from the performance schema(such as: \
            events_statements_history table, rpd_query_stats table etc)  by searching for a specific statement_id \
            value.";
    }
    aliases {
        init_slave => init_replica;
        rpl_stop_slave_timeout => rpl_stop_replica_timeout;
        log_slow_slave_statements => log_slow_replica_statements;
        slave_max_allowed_packet => replica_max_allowed_packet;
        slave_compressed_protocol => replica_compressed_protocol;
        slave_exec_mode => replica_exec_mode;
        slave_type_conversions => replica_type_conversions;
        slave_sql_verify_checksum => replica_sql_verify_checksum;
        slave_preserve_commit_order => replica_preserve_commit_order;
        master_verify_checksum => source_verify_checksum;
        log_slave_updates => log_replica_updates;
        slave_allow_batching => replica_allow_batching;
        slave_load_tmpdir => replica_load_tmpdir;
        slave_net_timeout => replica_net_timeout;
        sql_slave_skip_counter => sql_replica_skip_counter;
        slave_skip_errors => replica_skip_errors;
        slave_checkpoint_period => replica_checkpoint_period;
        slave_checkpoint_group => replica_checkpoint_group;
        sync_master_info => sync_source_info;
        slave_transaction_retries => replica_transaction_retries;
        slave_parallel_workers => replica_parallel_workers;
        slave_pending_jobs_size_max => replica_pending_jobs_size_max;
        pseudo_slave_mode => pseudo_replica_mode;
        skip_slave_start => skip_replica_start;
    }
}
