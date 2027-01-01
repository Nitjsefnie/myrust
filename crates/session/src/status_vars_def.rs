// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc (status_vars, com_status_vars), storage/innobase/handler/ha_innodb.cc
// (innodb_status_variables), storage/perfschema/ha_perfschema.cc, plugin/x/src/xpl_plugin.cc.

//! Every status variable.

use crate::status_vars::*;

status_vars! {
    session {
        bytes_received: All, "Bytes_received";
        bytes_sent: All, "Bytes_sent";
        created_tmp_disk_tables: All, "Created_tmp_disk_tables";
        created_tmp_tables: All, "Created_tmp_tables";
        count_hit_tmp_table_size: All, "Count_hit_tmp_table_size";
        ha_commit_count: All, "Handler_commit";
        ha_delete_count: All, "Handler_delete";
        ha_discover_count: All, "Handler_discover";
        ha_external_lock_count: All, "Handler_external_lock";
        ha_multi_range_read_init_count: All, "Handler_mrr_init";
        ha_prepare_count: All, "Handler_prepare";
        ha_read_first_count: All, "Handler_read_first";
        ha_read_key_count: All, "Handler_read_key";
        ha_read_last_count: All, "Handler_read_last";
        ha_read_next_count: All, "Handler_read_next";
        ha_read_prev_count: All, "Handler_read_prev";
        ha_read_rnd_count: All, "Handler_read_rnd";
        ha_read_rnd_next_count: All, "Handler_read_rnd_next";
        ha_rollback_count: All, "Handler_rollback";
        ha_savepoint_count: All, "Handler_savepoint";
        ha_savepoint_rollback_count: All, "Handler_savepoint_rollback";
        ha_update_count: All, "Handler_update";
        ha_write_count: All, "Handler_write";
        last_query_cost: Session, "Last_query_cost";
        last_query_partial_plans: Session, "Last_query_partial_plans";
        max_execution_time_exceeded: All, "Max_execution_time_exceeded";
        max_execution_time_set: All, "Max_execution_time_set";
        max_execution_time_set_failed: All, "Max_execution_time_set_failed";
        opened_tables: All, "Opened_tables";
        opened_shares: All, "Opened_table_definitions";
        questions: All, "Questions";
        secondary_engine_execution_count: All, "Secondary_engine_execution_count";
        select_full_join_count: All, "Select_full_join";
        select_full_range_join_count: All, "Select_full_range_join";
        select_range_count: All, "Select_range";
        select_range_check_count: All, "Select_range_check";
        select_scan_count: All, "Select_scan";
        long_query_count: All, "Slow_queries";
        filesort_merge_passes: All, "Sort_merge_passes";
        filesort_range_count: All, "Sort_range";
        filesort_rows: All, "Sort_rows";
        filesort_scan_count: All, "Sort_scan";
        table_open_cache_hits: All, "Table_open_cache_hits";
        table_open_cache_misses: All, "Table_open_cache_misses";
        table_open_cache_overflows: All, "Table_open_cache_overflows";
        table_open_cache_triggers_hits: All, "Table_open_cache_triggers_hits";
        table_open_cache_triggers_misses: All, "Table_open_cache_triggers_misses";
        table_open_cache_triggers_overflows: All, "Table_open_cache_triggers_overflows";
    }
    global {
        aborted_threads: Global, "Aborted_clients", true;
        binlog_cache_disk_use: Global, "Binlog_cache_disk_use", true;
        binlog_cache_use: Global, "Binlog_cache_use", true;
        binlog_stmt_cache_disk_use: Global, "Binlog_stmt_cache_disk_use", true;
        binlog_stmt_cache_use: Global, "Binlog_stmt_cache_use", true;
        connection_errors_accept: Global, "Connection_errors_accept", true;
        connection_errors_select: Global, "Connection_errors_select", true;
        connection_errors_internal: Global, "Connection_errors_internal", true;
        connection_errors_max_connection: Global, "Connection_errors_max_connections", false;
        connection_errors_peer_addr: Global, "Connection_errors_peer_address", true;
        my_tmp_file_created: Global, "Created_tmp_files", true;
        delayed_insert_errors: Global, "Delayed_errors", true;
        delayed_insert_threads: Global, "Delayed_insert_threads", false;
        delayed_insert_writes: Global, "Delayed_writes", true;
        log_sink_pfs_buffered_bytes: Global, "Error_log_buffered_bytes", false;
        log_sink_pfs_buffered_events: Global, "Error_log_buffered_events", false;
        log_sink_pfs_expired_events: Global, "Error_log_expired_events", true;
        log_sink_pfs_latest_timestamp: Global, "Error_log_latest_write", true;
        refresh_version: Global, "Flush_commands", false;
        locked_account_connection_count: Global, "Locked_connects", true;
        max_used_connections: Global, "Max_used_connections", true;
        delayed_rows_in_use: Global, "Not_flushed_delayed_rows", false;
        my_file_opened: Global, "Open_files", false;
        my_stream_opened: Global, "Open_streams", false;
        my_file_total_opened: Global, "Opened_files", false;
        slow_launch_threads: All, "Slow_launch_threads", true;
        locks_immediate: Global, "Table_locks_immediate", true;
        locks_waited: Global, "Table_locks_waited", true;
        tc_log_max_pages_used: Global, "Tc_log_max_pages_used", true;
        tc_log_page_size: Global, "Tc_log_page_size", false;
        tc_log_page_waits: Global, "Tc_log_page_waits", true;
        blocked_pthread_count: Global, "Threads_cached", false;
        connection_count: Global, "Threads_connected", false;
        option_tracker_binary_log: Global, "option_tracker_usage:Binary Log", true;
        option_tracker_replication_replica: Global, "option_tracker_usage:Replication Replica", true;
        option_tracker_traditional_optimizer: Global, "option_tracker_usage:Traditional Optimizer", true;
        option_tracker_hypergraph_optimizer: Global, "option_tracker_usage:Hypergraph Optimizer", true;
        option_tracker_json_duality_view: Global, "option_tracker_usage:JSON Duality View", true;
    }
    read {
        "Aborted_connects": Global;
        "Acl_cache_items_count": Global;
        "Ongoing_anonymous_transaction_count": Global;
        "Compression": Session;
        "Compression_algorithm": Session;
        "Compression_level": Session;
        "Connections": Global;
        "Connection_errors_tcpwrap": Global;
        "Count_hit_query_past_connection_memory_status_limit": Global;
        "Count_hit_query_past_global_connection_memory_status_limit": Global;
        "Global_connection_memory": Global;
        "Key_blocks_not_flushed": Global;
        "Key_blocks_unused": Global;
        "Key_blocks_used": Global;
        "Key_read_requests": Global;
        "Key_reads": Global;
        "Key_write_requests": Global;
        "Key_writes": Global;
        "Max_used_connections_time": Global;
        "Open_table_definitions": Global;
        "Open_tables": All;
        "Prepared_stmt_count": Global;
        "Replica_open_temp_tables": Global;
        "Queries": All;
        "Slave_open_temp_tables": Global;
        "Ssl_accept_renegotiates": Global;
        "Ssl_accepts": Global;
        "Ssl_callback_cache_hits": Global;
        "Ssl_cipher": All;
        "Ssl_cipher_list": All;
        "Ssl_client_connects": Global;
        "Ssl_connect_renegotiates": Global;
        "Ssl_ctx_verify_depth": Global;
        "Ssl_ctx_verify_mode": Global;
        "Ssl_default_timeout": All;
        "Ssl_finished_accepts": Global;
        "Ssl_finished_connects": Global;
        "Ssl_session_cache_hits": Global;
        "Ssl_session_cache_misses": Global;
        "Ssl_session_cache_mode": Global;
        "Ssl_session_cache_overflows": Global;
        "Ssl_session_cache_size": Global;
        "Ssl_session_cache_timeouts": Global;
        "Ssl_sessions_reused": All;
        "Ssl_used_session_cache_entries": Global;
        "Ssl_verify_depth": All;
        "Ssl_verify_mode": All;
        "Ssl_version": All;
        "Ssl_server_not_before": All;
        "Ssl_server_not_after": All;
        "Current_tls_ca": Global;
        "Current_tls_capath": Global;
        "Current_tls_cert": Global;
        "Current_tls_key": Global;
        "Current_tls_version": Global;
        "Current_tls_cipher": Global;
        "Current_tls_ciphersuites": Global;
        "Current_tls_crl": Global;
        "Current_tls_crlpath": Global;
        "Rsa_public_key": Global;
        "Threads_created": Global;
        "Threads_running": Global;
        "Uptime": Global;
        "Uptime_since_flush_status": Global;
        "Ssl_session_cache_timeout": Global;
        "Tls_library_version": Global;
        "Resource_group_supported": Global;
        "Telemetry_logs_supported": Global;
        "Telemetry_metrics_supported": Global;
        "Telemetry_traces_supported": Global;
        "Tls_sni_server_name": Session;
        "Deprecated_use_i_s_processlist_count": Global;
        "Deprecated_use_i_s_processlist_last_timestamp": Global;
        "Deprecated_use_fk_on_non_standard_key_count": Global;
        "Deprecated_use_fk_on_non_standard_key_last_timestamp": Global;
        "Caching_sha2_password_rsa_public_key": Global;
        "Innodb_buffer_pool_dump_status": Global;
        "Innodb_buffer_pool_load_status": Global;
        "Innodb_buffer_pool_resize_status": Global;
        "Innodb_buffer_pool_resize_status_code": Global;
        "Innodb_buffer_pool_resize_status_progress": Global;
        "Innodb_buffer_pool_pages_data": Global;
        "Innodb_buffer_pool_bytes_data": Global;
        "Innodb_buffer_pool_pages_dirty": Global;
        "Innodb_buffer_pool_bytes_dirty": Global;
        "Innodb_buffer_pool_pages_flushed": Global;
        "Innodb_buffer_pool_pages_free": Global;
        "Innodb_buffer_pool_pages_misc": Global;
        "Innodb_buffer_pool_pages_total": Global;
        "Innodb_buffer_pool_read_ahead_rnd": Global;
        "Innodb_buffer_pool_read_ahead": Global;
        "Innodb_buffer_pool_read_ahead_evicted": Global;
        "Innodb_buffer_pool_read_requests": Global;
        "Innodb_buffer_pool_reads": Global;
        "Innodb_buffer_pool_wait_free": Global;
        "Innodb_buffer_pool_write_requests": Global;
        "Innodb_data_fsyncs": Global;
        "Innodb_data_pending_fsyncs": Global;
        "Innodb_data_pending_reads": Global;
        "Innodb_data_pending_writes": Global;
        "Innodb_data_read": Global;
        "Innodb_data_reads": Global;
        "Innodb_data_writes": Global;
        "Innodb_data_written": Global;
        "Innodb_dblwr_pages_written": Global;
        "Innodb_dblwr_writes": Global;
        "Innodb_redo_log_read_only": Global;
        "Innodb_redo_log_uuid": Global;
        "Innodb_redo_log_checkpoint_lsn": Global;
        "Innodb_redo_log_current_lsn": Global;
        "Innodb_redo_log_flushed_to_disk_lsn": Global;
        "Innodb_redo_log_logical_size": Global;
        "Innodb_redo_log_physical_size": Global;
        "Innodb_redo_log_capacity_resized": Global;
        "Innodb_redo_log_resize_status": Global;
        "Innodb_log_waits": Global;
        "Innodb_log_write_requests": Global;
        "Innodb_log_writes": Global;
        "Innodb_os_log_fsyncs": Global;
        "Innodb_os_log_pending_fsyncs": Global;
        "Innodb_os_log_pending_writes": Global;
        "Innodb_os_log_written": Global;
        "Innodb_page_size": Global;
        "Innodb_pages_created": Global;
        "Innodb_pages_read": Global;
        "Innodb_pages_written": Global;
        "Innodb_redo_log_enabled": Global;
        "Innodb_row_lock_current_waits": Global;
        "Innodb_row_lock_time": Global;
        "Innodb_row_lock_time_avg": Global;
        "Innodb_row_lock_time_max": Global;
        "Innodb_row_lock_waits": Global;
        "Innodb_rows_deleted": Global;
        "Innodb_rows_inserted": Global;
        "Innodb_rows_read": Global;
        "Innodb_rows_updated": Global;
        "Innodb_system_rows_deleted": Global;
        "Innodb_system_rows_inserted": Global;
        "Innodb_system_rows_read": Global;
        "Innodb_system_rows_updated": Global;
        "Innodb_sampled_pages_read": Global;
        "Innodb_sampled_pages_skipped": Global;
        "Innodb_num_open_files": Global;
        "Innodb_truncated_status_writes": Global;
        "Innodb_undo_tablespaces_total": Global;
        "Innodb_undo_tablespaces_implicit": Global;
        "Innodb_undo_tablespaces_explicit": Global;
        "Innodb_undo_tablespaces_active": Global;
        "Mysqlx_aborted_clients": All;
        "Mysqlx_address": All;
        "Mysqlx_bytes_received": All;
        "Mysqlx_bytes_received_compressed_payload": All;
        "Mysqlx_bytes_received_uncompressed_frame": All;
        "Mysqlx_bytes_sent": All;
        "Mysqlx_bytes_sent_compressed_payload": All;
        "Mysqlx_bytes_sent_uncompressed_frame": All;
        "Mysqlx_compression_algorithm": All;
        "Mysqlx_compression_level": All;
        "Mysqlx_connection_accept_errors": All;
        "Mysqlx_connection_errors": All;
        "Mysqlx_connections_accepted": All;
        "Mysqlx_connections_closed": All;
        "Mysqlx_connections_rejected": All;
        "Mysqlx_crud_create_view": All;
        "Mysqlx_crud_delete": All;
        "Mysqlx_crud_drop_view": All;
        "Mysqlx_crud_find": All;
        "Mysqlx_crud_insert": All;
        "Mysqlx_crud_modify_view": All;
        "Mysqlx_crud_update": All;
        "Mysqlx_cursor_close": All;
        "Mysqlx_cursor_fetch": All;
        "Mysqlx_cursor_open": All;
        "Mysqlx_errors_sent": All;
        "Mysqlx_errors_unknown_message_type": All;
        "Mysqlx_expect_close": All;
        "Mysqlx_expect_open": All;
        "Mysqlx_init_error": All;
        "Mysqlx_messages_sent": All;
        "Mysqlx_notice_global_sent": All;
        "Mysqlx_notice_other_sent": All;
        "Mysqlx_notice_warning_sent": All;
        "Mysqlx_notified_by_group_replication": All;
        "Mysqlx_port": All;
        "Mysqlx_prep_deallocate": All;
        "Mysqlx_prep_execute": All;
        "Mysqlx_prep_prepare": All;
        "Mysqlx_rows_sent": All;
        "Mysqlx_sessions": All;
        "Mysqlx_sessions_accepted": All;
        "Mysqlx_sessions_closed": All;
        "Mysqlx_sessions_fatal_error": All;
        "Mysqlx_sessions_killed": All;
        "Mysqlx_sessions_rejected": All;
        "Mysqlx_socket": All;
        "Mysqlx_ssl_accepts": All;
        "Mysqlx_ssl_active": All;
        "Mysqlx_ssl_cipher": All;
        "Mysqlx_ssl_cipher_list": All;
        "Mysqlx_ssl_ctx_verify_depth": All;
        "Mysqlx_ssl_ctx_verify_mode": All;
        "Mysqlx_ssl_finished_accepts": All;
        "Mysqlx_ssl_server_not_after": All;
        "Mysqlx_ssl_server_not_before": All;
        "Mysqlx_ssl_verify_depth": All;
        "Mysqlx_ssl_verify_mode": All;
        "Mysqlx_ssl_version": All;
        "Mysqlx_stmt_create_collection": All;
        "Mysqlx_stmt_create_collection_index": All;
        "Mysqlx_stmt_disable_notices": All;
        "Mysqlx_stmt_drop_collection": All;
        "Mysqlx_stmt_drop_collection_index": All;
        "Mysqlx_stmt_enable_notices": All;
        "Mysqlx_stmt_ensure_collection": All;
        "Mysqlx_stmt_execute_mysqlx": All;
        "Mysqlx_stmt_execute_sql": All;
        "Mysqlx_stmt_execute_xplugin": All;
        "Mysqlx_stmt_get_collection_options": All;
        "Mysqlx_stmt_kill_client": All;
        "Mysqlx_stmt_list_clients": All;
        "Mysqlx_stmt_list_notices": All;
        "Mysqlx_stmt_list_objects": All;
        "Mysqlx_stmt_modify_collection_options": All;
        "Mysqlx_stmt_ping": All;
        "Mysqlx_worker_threads": All;
        "Mysqlx_worker_threads_active": All;
        "Performance_schema_accounts_lost": Global;
        "Performance_schema_cond_classes_lost": Global;
        "Performance_schema_cond_instances_lost": Global;
        "Performance_schema_digest_lost": Global;
        "Performance_schema_file_classes_lost": Global;
        "Performance_schema_file_handles_lost": Global;
        "Performance_schema_file_instances_lost": Global;
        "Performance_schema_hosts_lost": Global;
        "Performance_schema_index_stat_lost": Global;
        "Performance_schema_locker_lost": Global;
        "Performance_schema_logger_lost": Global;
        "Performance_schema_memory_classes_lost": Global;
        "Performance_schema_metadata_lock_lost": Global;
        "Performance_schema_meter_lost": Global;
        "Performance_schema_metric_lost": Global;
        "Performance_schema_mutex_classes_lost": Global;
        "Performance_schema_mutex_instances_lost": Global;
        "Performance_schema_nested_statement_lost": Global;
        "Performance_schema_prepared_statements_lost": Global;
        "Performance_schema_program_lost": Global;
        "Performance_schema_rwlock_classes_lost": Global;
        "Performance_schema_rwlock_instances_lost": Global;
        "Performance_schema_session_connect_attrs_longest_seen": Global;
        "Performance_schema_session_connect_attrs_lost": Global;
        "Performance_schema_socket_classes_lost": Global;
        "Performance_schema_socket_instances_lost": Global;
        "Performance_schema_stage_classes_lost": Global;
        "Performance_schema_statement_classes_lost": Global;
        "Performance_schema_table_handles_lost": Global;
        "Performance_schema_table_instances_lost": Global;
        "Performance_schema_table_lock_stat_lost": Global;
        "Performance_schema_thread_classes_lost": Global;
        "Performance_schema_thread_instances_lost": Global;
        "Performance_schema_users_lost": Global;
        "TempTable_count_hit_max_ram": Global;
    }
    com {
        "admin_commands", "assign_to_keycache", "alter_db", "alter_event", "alter_function", "alter_instance",
        "alter_library", "alter_procedure", "alter_resource_group", "alter_server", "alter_table",
        "alter_tablespace", "alter_user", "alter_user_default_role", "analyze", "begin", "binlog", "call_procedure",
        "change_db", "change_repl_filter", "change_replication_source", "check", "checksum", "clone", "commit",
        "create_db", "create_event", "create_function", "create_index", "create_library", "create_masking_policy",
        "create_procedure", "create_role", "create_server", "create_table", "create_resource_group",
        "create_trigger", "create_udf", "create_user", "create_view", "create_spatial_reference_system",
        "dealloc_sql", "delete", "delete_multi", "do", "drop_db", "drop_event", "drop_function", "drop_index",
        "drop_library", "drop_masking_policy", "drop_procedure", "drop_resource_group", "drop_role", "drop_server",
        "drop_spatial_reference_system", "drop_table", "drop_trigger", "drop_user", "drop_view", "empty_query",
        "execute_sql", "explain_other", "flush", "get_diagnostics", "grant", "grant_roles", "ha_close", "ha_open",
        "ha_read", "help", "import", "insert", "insert_select", "install_component", "install_plugin", "kill",
        "load", "lock_instance", "lock_tables", "optimize", "preload_keys", "prepare_sql", "purge",
        "purge_before_date", "release_savepoint", "rename_table", "rename_user", "repair", "replace",
        "replace_select", "reset", "resignal", "restart", "revoke", "revoke_all", "revoke_roles", "rollback",
        "rollback_to_savepoint", "savepoint", "select", "set_option", "set_password", "set_resource_group",
        "set_role", "signal", "show_binlog_events", "show_binlogs", "show_charsets", "show_collations",
        "show_create_db", "show_create_event", "show_create_func", "show_create_library",
        "show_create_masking_policy", "show_create_proc", "show_create_table", "show_create_trigger",
        "show_databases", "show_engine_logs", "show_engine_mutex", "show_engine_status", "show_events",
        "show_errors", "show_fields", "show_function_code", "show_function_status", "show_grants", "show_keys",
        "show_library_status", "show_binary_log_status", "show_open_tables", "show_parse_tree", "show_plugins",
        "show_privileges", "show_procedure_code", "show_procedure_status", "show_processlist", "show_profile",
        "show_profiles", "show_relaylog_events", "show_replicas", "show_replica_status", "show_status",
        "show_storage_engines", "show_table_status", "show_tables", "show_triggers", "show_variables",
        "show_warnings", "show_create_user", "shutdown", "replica_start", "replica_stop", "group_replication_start",
        "group_replication_stop", "stmt_execute", "stmt_close", "stmt_fetch", "stmt_prepare", "stmt_reset",
        "stmt_send_long_data", "truncate", "uninstall_component", "uninstall_plugin", "unlock_instance",
        "unlock_tables", "update", "update_multi", "xa_commit", "xa_end", "xa_prepare", "xa_recover", "xa_rollback",
        "xa_start", "stmt_reprepare",
    }
}
