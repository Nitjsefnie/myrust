// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc, mysys/my_init.cc (PSI_stage_info stage_...).

//! What a session is doing: the column State of SHOW PROCESSLIST and the stages of the performance schema.

#![allow(non_upper_case_globals)] // the names of MySQL

/// A stage of a statement (`PSI_stage_info`), by its place in the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stage(pub(crate) u16);

macro_rules! stages {
    ($($name:ident $text:literal)*) => {
        #[allow(non_camel_case_types, dead_code)]
        #[repr(u16)]
        enum Index { $($name),* }
        $(pub const $name: Stage = Stage(Index::$name as u16);)*
        pub const NAMES: &[&str] = &[$($text),*];
    };
}

impl Stage {
    /// Its instrument; `None` while stages are not measured, which is the rule.
    pub(crate) fn class(self) -> Option<&'static psi::InstrClass> {
        static CLASSES: std::sync::OnceLock<Vec<Option<&'static psi::InstrClass>>> = std::sync::OnceLock::new();
        let classes = CLASSES.get_or_init(|| {
            let of = |name: &&str| psi::classes().find(&format!("stage/sql/{name}"));
            NAMES.iter().map(of).collect()
        });
        classes.get(usize::from(self.0)).copied().flatten()
    }

    pub(crate) const NONE: Stage = Stage(u16::MAX);

    /// The text of `proc_info`; `None` between two statements.
    pub fn name(self) -> Option<&'static str> {
        NAMES.get(self.0 as usize).copied()
    }
}

stages! {
    stage_waiting_on_empty_queue "Waiting on empty queue"
    stage_waiting_for_next_activation "Waiting for next activation"
    stage_after_create "After create"
    stage_alter_inplace_prepare "preparing for alter table"
    stage_alter_inplace "altering table"
    stage_alter_inplace_commit "committing alter table to storage engine"
    stage_changing_source "Changing replication source"
    stage_checking_source_version "Checking source version"
    stage_checking_permissions "checking permissions"
    stage_cleaning_up "cleaning up"
    stage_closing_tables "closing tables"
    stage_compressing_gtid_table "Compressing gtid_executed table"
    stage_connecting_to_source "Connecting to source"
    stage_converting_heap_to_ondisk "converting HEAP to ondisk"
    stage_copy_to_tmp_table "copy to tmp table"
    stage_creating_index "Creating index"
    stage_creating_table "creating table"
    stage_creating_tmp_table "Creating tmp table"
    stage_deleting_from_main_table "deleting from main table"
    stage_deleting_from_reference_tables "deleting from reference tables"
    stage_discard_or_import_tablespace "discard_or_import_tablespace"
    stage_end "end"
    stage_executing "executing"
    stage_execution_of_init_command "Execution of init_command"
    stage_explaining "explaining"
    stage_finished_reading_one_binlog_switching_to_next_binlog "Finished reading one binlog; switching to next binlog"
    stage_flushing_applier_and_connection_metadata "Flushing relay log and source info repository."
    stage_flushing_applier_metadata "Flushing relay-log info file."
    stage_freeing_items "freeing items"
    stage_fulltext_initialization "FULLTEXT initialization"
    stage_init "init"
    stage_killing_replica "Killing replica"
    stage_logging_slow_query "logging slow query"
    stage_making_temp_file_append_before_load_data "Making temporary file (append) before replaying LOAD DATA INFILE"
    stage_manage_keys "manage keys"
    stage_source_has_sent_all_binlog_to_replica "Source has sent all binlog to replica; waiting for more updates"
    stage_opening_tables "Opening tables"
    stage_optimizing "optimizing"
    stage_preparing "preparing"
    stage_purging_old_relay_logs "Purging old relay logs"
    stage_query_end "query end"
    stage_queueing_source_event_to_the_relay_log "Queueing source event to the relay log"
    stage_reading_event_from_the_relay_log "Reading event from the relay log"
    stage_registering_replica_on_source "Registering replica on source"
    stage_removing_tmp_table "removing tmp table"
    stage_rename "rename"
    stage_rename_result_table "rename result table"
    stage_requesting_binlog_dump "Requesting binlog dump"
    stage_searching_rows_for_update "Searching rows for update"
    stage_sending_binlog_event_to_replica "Sending binlog event to replica"
    stage_setup "setup"
    stage_replica_has_read_all_relay_log "Replica has read all relay log; waiting for more updates"
    stage_replica_reconnecting_after_failed_binlog_dump_request "Reconnecting after a failed binlog dump request"
    stage_replica_reconnecting_after_failed_event_read "Reconnecting after a failed source event read"
    stage_replica_reconnecting_after_failed_registration_on_source "Reconnecting after a failed registration on source"
    stage_replica_waiting_event_from_coordinator "Waiting for an event from Coordinator"
    stage_replica_waiting_for_workers_to_process_queue "Waiting for replica workers to process their queues"
    stage_replica_waiting_to_reconnect_after_failed_binlog_dump_request "Waiting to reconnect after a failed binlog dump request"
    stage_replica_waiting_to_reconnect_after_failed_event_read "Waiting to reconnect after a failed source event read"
    stage_replica_waiting_to_reconnect_after_failed_registration_on_source "Waiting to reconnect after a failed registration on source"
    stage_replica_waiting_worker_queue "Waiting for Replica Worker queue"
    stage_replica_waiting_worker_to_free_events "Waiting for Replica Workers to free pending events"
    stage_replica_waiting_worker_to_release_partition "Waiting for Replica Worker to release partition"
    stage_replica_waiting_workers_to_exit "Waiting for workers to exit"
    stage_rpl_apply_row_evt_write "Applying batch of row changes (write)"
    stage_rpl_apply_row_evt_update "Applying batch of row changes (update)"
    stage_rpl_apply_row_evt_delete "Applying batch of row changes (delete)"
    stage_statistics "statistics"
    stage_sql_thd_waiting_until_delay "Waiting until SOURCE_DELAY seconds after source executed event"
    stage_system_lock "System lock"
    stage_update "update"
    stage_updating "updating"
    stage_updating_main_table "updating main table"
    stage_updating_reference_tables "updating reference tables"
    stage_user_lock "User lock"
    stage_user_sleep "User sleep"
    stage_verifying_table "verifying table"
    stage_waiting_for_gtid_to_be_committed "Waiting for GTID to be committed"
    stage_waiting_for_handler_commit "waiting for handler commit"
    stage_waiting_for_source_to_send_event "Waiting for source to send event"
    stage_waiting_for_source_update "Waiting for source update"
    stage_waiting_for_relay_log_space "Waiting for the replica SQL thread to free relay log space"
    stage_waiting_for_replica_mutex_on_exit "Waiting for replica mutex on exit"
    stage_waiting_for_replica_thread_to_start "Waiting for replica thread to start"
    stage_waiting_for_table_flush "Waiting for table flush"
    stage_waiting_for_the_next_event_in_relay_log "Waiting for the next event in relay log"
    stage_waiting_for_the_replica_thread_to_advance_position "Waiting for the replica SQL thread to advance position"
    stage_waiting_to_finalize_termination "Waiting to finalize termination"
    stage_worker_waiting_for_its_turn_to_commit "Waiting for preceding transaction to commit"
    stage_worker_waiting_for_commit_parent "Waiting for dependent transaction to commit"
    stage_suspending "Suspending"
    stage_starting "starting"
    stage_waiting_for_no_channel_reference "Waiting for no channel reference."
    stage_hook_begin_trans "Executing hook on transaction begin."
    stage_binlog_transaction_compress "Compressing transaction changes."
    stage_binlog_transaction_decompress "Decompressing transaction changes."
    stage_rpl_failover_fetching_source_member_details "Fetching source member details from connected source"
    stage_rpl_failover_updating_source_member_details "Updating fetched source member details on receiver"
    stage_rpl_failover_wait_before_next_fetch "Wait before trying to fetch next membership changes from source"
    stage_communication_delegation "Connection delegated to Group Replication"
    stage_wait_on_commit_ticket "Waiting for Binlog Group Commit ticket"
    stage_waiting_for_table_level_lock "Waiting for table level lock"
    // The waits for metadata locks (`MDL_key::m_namespace_to_wait_state_name`), which have no names in the source.
    waiting_for_global_read_lock "Waiting for global read lock"
    waiting_for_backup_lock "Waiting for backup lock"
    waiting_for_tablespace_metadata_lock "Waiting for tablespace metadata lock"
    waiting_for_schema_metadata_lock "Waiting for schema metadata lock"
    waiting_for_table_metadata_lock "Waiting for table metadata lock"
    waiting_for_stored_function_metadata_lock "Waiting for stored function metadata lock"
    waiting_for_stored_procedure_metadata_lock "Waiting for stored procedure metadata lock"
    waiting_for_library_metadata_lock "Waiting for library metadata lock"
    waiting_for_trigger_metadata_lock "Waiting for trigger metadata lock"
    waiting_for_event_metadata_lock "Waiting for event metadata lock"
    waiting_for_commit_lock "Waiting for commit lock"
    user_lock "User lock"
    waiting_for_locking_service_lock "Waiting for locking service lock"
    waiting_for_spatial_reference_system_lock "Waiting for spatial reference system lock"
    waiting_for_acl_cache_lock "Waiting for acl cache lock"
    waiting_for_column_statistics_lock "Waiting for column statistics lock"
    waiting_for_resource_groups_metadata_lock "Waiting for resource groups metadata lock"
    waiting_for_foreign_key_metadata_lock "Waiting for foreign key metadata lock"
    waiting_for_check_constraint_metadata_lock "Waiting for check constraint metadata lock"
    stage_waiting_in_connection_control_plugin "Waiting in connection_control plugin"
}
