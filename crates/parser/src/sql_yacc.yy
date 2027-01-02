/*
   Copyright (c) 2000, 2026, Oracle and/or its affiliates.
   Ported from MySQL 9.7.4, sql/sql_yacc.yy: the same tokens, numbers, precedences and rules in the same order.
*/

%{
use crate::PtHintList;
use crate::bison::Tables;
use crate::error::Message;
use crate::error::Reported;
use crate::lex_string::LexString;
use crate::lex_user::*;
use crate::parse_location::{Pos, SymbolLocation};
use crate::parse_tree_accounts::*;
use crate::parse_tree_admin::*;
use crate::parse_tree_column_attrs::*;
use crate::parse_tree_ddl::*;
use crate::parse_tree_dml::*;
use crate::parse_tree_helpers::*;
use crate::parse_tree_items::FuncClass::*;
use crate::parse_tree_items::*;
use crate::parse_tree_nodes::*;
use crate::parse_tree_partitions::*;
use crate::parse_tree_replication::*;
use crate::parse_tree_server::*;
use crate::parse_tree_set::*;
use crate::parse_tree_show::*;
use crate::parse_tree_sp::*;
use crate::parse_tree_window::*;
use crate::reported;
use crate::sp_head::{EventBody, SpDecls, SpHead, check_function_type, sp_expr, sqlstate};
use crate::sp_name::SpName;
use crate::sp_pcontext::*;
use crate::sql_digest::TOK_GENERIC_VALUE;
use crate::sql_mode::*;
use crate::sql_parse::Parser;
use crate::statement::*;
use errors::*;
use mysys::TimestampType;
use mysys::my_time::IntervalType;
use strings::{
    CharsetInfo, my_charset_bin, my_charset_latin1, my_charset_latin1_bin, my_charset_utf8mb3_general_ci,
};
type Stop = crate::bison::Stop<crate::error::Reported>;
%}

%start start_entry
%parse-param { p: &mut Parser<'_> }

/* What the scanner gives with a token. */
%type <LexString>
        IDENT IDENT_QUOTED TEXT_STRING DECIMAL_NUM FLOAT_NUM NUM LONG_NUM HEX_NUM LEX_HOSTNAME ULONGLONG_NUM
        DOLLAR_QUOTED_STRING_SYM NCHAR_STRING BIN_NUM
%type <&'static CharsetInfo> UNDERSCORE_CHARSET
%type <Option<Box<PtHintList>>> SELECT_SYM INSERT_SYM REPLACE_SYM UPDATE_SYM DELETE_SYM

/* What the rules give. */
%type <&'static CharsetInfo>
        ascii charset_name collation_name default_charset default_collation old_or_new_charset_name unicode
%type <(FkOption, FkOption)>
        opt_on_update_delete
%type <(Option<Box<EventSchedule>>, Option<bool>)>
        ev_alter_on_schedule_completion
%type <(Option<LexString>, Option<HaKeyAlg>)>
        opt_index_name_and_type
%type <(QueryExpressionBody, bool)>
        query_expression_body
%type <(bool, Option<LexString>)>
        opt_if_exists_ident
%type <(u32, u32)>
        vcpu_num_or_range
%type <AclType>
        opt_acl_type
%type <AdmPartition>
        adm_partition
%type <AlterFlags>
        alter_commands_modifier alter_commands_modifier_list opt_index_lock_and_algorithm
%type <AlterInstance>
        alter_instance_action
%type <AlterTableAlgorithm>
        alter_algorithm_option alter_algorithm_option_value
%type <AlterTableLock>
        alter_lock_option alter_lock_option_value
%type <Args>
        expr_list fields_or_vars ident_list ident_list_arg insert_columns opt_expr_list opt_field_or_var_spec
        opt_lead_lag_info opt_paren_expr_list opt_udf_expr_list opt_values row_value row_value_explicit udf_expr_list
        values when_list
%type <Box<(AlterFlags, Box<PtAlterTableStandaloneAction>)>>
        standalone_alter_table_action
%type <Box<(AlterFlags, Vec<PtDdlTableOption>)>>
        alter_list opt_alter_command_list opt_alter_table_actions
%type <Box<(Args, PtInsertValuesList)>>
        insert_from_constructor
%type <Box<(Args, QueryExpressionBody)>>
        insert_query_expression
%type <Box<(DiagnosticsTarget, ConditionItemName)>>
        condition_information_item
%type <Box<(DiagnosticsTarget, bool)>>
        statement_information_item
%type <Box<(Explainable, Option<LexString>)>>
        explainable_stmt
%type <Box<(Expr, Expr)>>
        update_elem
%type <Box<(LexString, bool)>>
        library_string
%type <Box<(Option<LexString>, SslType)>>
        opt_datadir_ssl
%type <Box<(PtBorder, PtBorder)>>
        window_frame_between window_frame_extent
%type <Box<(QueryExpressionBody, ViewCheck, SymbolLocation)>>
        view_query_block
%type <Box<(TableIdent, TableIdent)>>
        table_to_table
%type <Box<(u32, Option<LexString>)>>
        flush_option flush_options_list
%type <Box<(u32, Vec<TableIdent>, Option<LexString>)>>
        flush_options
%type <Box<BipartiteName>>
        lvalue_variable rvalue_system_variable
%type <Box<CastType>>
        cast_type opt_returning_type
%type <Box<ColumnAttrKind>>
        column_attribute
%type <Box<CreateTableElements>>
        opt_create_partitioning_etc opt_create_table_options_etc opt_duplicate_as_qe
%type <Box<DatabaseOption>>
        alter_database_option create_database_option
%type <Box<DatabaseOptions>>
        alter_database_options create_database_options opt_create_database_options
%type <Box<DiagnosticsInformation>>
        diagnostics_information
%type <Box<DiagnosticsTarget>>
        simple_target_specification
%type <Box<EventBody>>
        ev_sql_stmt
%type <Box<EventSchedule>>
        ev_schedule_time
%type <Box<ExplainOptions>>
        opt_explain_options
%type <Box<FieldSeparators>>
        field_term field_term_list opt_field_term
%type <Box<FileInformation>>
        opt_outfile_file_info outfile_file_info_elem outfile_file_info_list
%type <Box<GrantStatement>>
        grant revoke
%type <Box<HandlerStatement>>
        handler_stmt
%type <Box<Histogram>>
        opt_histogram
%type <Box<InstallComponentSetElement>>
        install_set_value
%type <Box<JsonResponses>>
        opt_on_empty_or_error opt_on_empty_or_error_json_table
%type <Box<KeycacheTable>>
        assign_to_keycache preload_keys
%type <Box<LexAlter>>
        opt_account_lock_password_expire_option opt_account_lock_password_expire_option_list
        opt_account_lock_password_expire_options
%type <Box<LexMfa>>
        identification identified_by_password identified_by_random_password identified_with_plugin
        identified_with_plugin_as_auth identified_with_plugin_by_password identified_with_plugin_by_random_password
        opt_initial_auth opt_user_registration
%type <Box<LexUser>>
        alter_user create_user role user user_func user_ident_or_text
%type <Box<LibraryWithAlias>>
        library_name
%type <Box<LineSeparators>>
        line_term line_term_list opt_line_term
%type <Box<LoadDataSetElem>>
        load_data_set_elem
%type <Box<LoadDataSetList>>
        load_data_set_list opt_load_data_set_spec
%type <Box<OptionValueKind>>
        option_value_following_option_type option_value_no_option_type
%type <Box<PartValues>>
        opt_part_values part_values_in
%type <Box<Precision>>
        float_options opt_precision precision standard_float_options
%type <Box<PtAlterTableStandaloneAction>>
        standalone_alter_commands
%type <Box<PtAlterTableStmt>>
        alter_table_stmt
%type <Box<PtBorder>>
        window_frame_bound window_frame_start
%type <Box<PtColumnDef>>
        column_def
%type <Box<PtCommonTableExpr>>
        common_table_expr
%type <Box<PtCreateIndexStmt>>
        create_index_stmt
%type <Box<PtCreateTableOption>>
        create_table_option
%type <Box<PtCreateTableStmt>>
        create_table_stmt
%type <Box<PtDdlTableOption>>
        alter_list_item alter_table_partition_options
%type <Box<PtDelete>>
        delete_stmt
%type <Box<PtExplain>>
        explain_stmt
%type <Box<PtFieldDef>>
        field_def
%type <Box<PtFileAttributes>>
        file_attribute file_attributes
%type <Box<PtIndexOption>>
        common_index_option fulltext_index_option index_option spatial_index_option
%type <Box<PtInsert>>
        insert_stmt replace_stmt
%type <Box<PtIntoDestination>>
        into_clause into_destination
%type <Box<PtJdvNameValue>>
        jdv_name_value
%type <Box<PtJsonTableColumn>>
        jt_column
%type <Box<PtKeyPartSpecification>>
        key_part key_part_with_expression
%type <Box<PtLimitClause>>
        limit_clause limit_options
%type <Box<PtLoadTable>>
        load_stmt
%type <Box<PtLockingClause>>
        locking_clause
%type <Box<PtOptionValue>>
        option_value
%type <Box<PtOrderExpr>>
        alter_order_item grouping_expr order_expr
%type <Box<PtOrderList>>
        alter_order_list empty_grouping_set gorder_list group_list order_clause order_list
%type <Box<PtPartDefinition>>
        part_definition
%type <Box<PtPartTypeDef>>
        part_type_def
%type <Box<PtPartValueItem>>
        part_value_item
%type <Box<PtPartValueItemListParen>>
        part_value_item_list_paren
%type <Box<PtPartition>>
        partition_clause
%type <Box<PtPartitionOption>>
        part_option
%type <Box<PtRoleOrPrivilege>>
        role_or_privilege
%type <Box<PtSelectItemList>>
        select_item_list
%type <Box<PtSelectStmt>>
        select_stmt select_stmt_with_into
%type <Box<PtSelectVar>>
        select_var_ident
%type <Box<PtSet>>
        set
%type <Box<PtShow>>
        describe_stmt show_binary_log_status_stmt show_binary_logs_stmt show_binlog_events_stmt
        show_character_set_stmt show_collation_stmt show_columns_stmt show_count_errors_stmt show_count_warnings_stmt
        show_create_database_stmt show_create_event_stmt show_create_function_stmt show_create_library_stmt
        show_create_masking_policy_stmt show_create_procedure_stmt show_create_table_stmt show_create_trigger_stmt
        show_create_user_stmt show_create_view_stmt show_databases_stmt show_engine_logs_stmt show_engine_mutex_stmt
        show_engine_status_stmt show_engines_stmt show_errors_stmt show_events_stmt show_function_code_stmt
        show_function_status_stmt show_grants_stmt show_keys_stmt show_library_status_stmt show_open_tables_stmt
        show_parse_tree_stmt show_plugins_stmt show_privileges_stmt show_procedure_code_stmt
        show_procedure_status_stmt show_processlist_stmt show_profile_stmt show_profiles_stmt
        show_relaylog_events_stmt show_replica_status_stmt show_replicas_stmt show_status_stmt show_table_status_stmt
        show_tables_stmt show_triggers_stmt show_variables_stmt show_warnings_stmt
%type <Box<PtString>>
        opt_gconcat_separator outfile_uri text_string
%type <Box<PtSubpartition>>
        sub_part_definition
%type <Box<PtSubquery>>
        row_subquery subquery table_subquery
%type <Box<PtTableConstraintDef>>
        table_constraint_def
%type <Box<PtType>>
        spatial_type type
%type <Box<PtUpdate>>
        update_stmt
%type <Box<PtWindow>>
        window_definition window_name_or_spec window_spec window_spec_details windowing_clause
%type <Box<PtWithClause>>
        with_clause
%type <Box<PtiTextLiteral>>
        text_literal
%type <Box<References>>
        references
%type <Box<ReplicationFilter>>
        filter_def
%type <Box<RequireClause>>
        require_clause require_list
%type <Box<ResetOptions>>
        reset_option reset_options
%type <Box<SpBody>>
        stored_routine_body
%type <Box<SpChistic>>
        lib_chistic sp_a_chistic sp_c_chistic sp_chistic
%type <Box<SpChistics>>
        lib_chistics sp_a_chistics sp_c_chistics
%type <Box<SpName>>
        sp_name
%type <Box<SrsAttributes>>
        srs_attributes
%type <Box<Statement>>
        alter_database_stmt alter_event_stmt alter_function_stmt alter_instance_stmt alter_library_stmt
        alter_procedure_stmt alter_resource_group_stmt alter_server_stmt alter_user_stmt alter_view_stmt
        analyze_table_stmt begin_stmt binlog_base64_event call_stmt change_replication_stmt check_table_stmt checksum
        clone_stmt commit create create_library_stmt create_masking_policy_stmt create_resource_group_stmt
        create_role_stmt create_srs_stmt deallocate definer_tail do_stmt drop_database_stmt drop_event_stmt
        drop_function_stmt drop_index_stmt drop_library_stmt drop_masking_policy_stmt drop_procedure_stmt
        drop_resource_group_stmt drop_role_stmt drop_server_stmt drop_srs_stmt drop_table_stmt drop_trigger_stmt
        drop_user_stmt drop_view_stmt event_tail execute flush get_diagnostics group_replication help import_stmt
        install_stmt keycache_stmt kill lock no_definer_tail optimize_table_stmt preload_stmt prepare purge
        purge_option purge_options release rename repair_table_stmt reset resignal_stmt restart_server_stmt rollback
        savepoint set_resource_group_stmt set_role_stmt sf_tail shutdown_stmt signal_stmt simple_statement sp_tail
        start start_replica_stmt stop_replica_stmt trigger_tail truncate_stmt udf_tail uninstall unlock use
        view_or_trigger_or_sp_or_event view_tail xa
%type <Box<TableIdent>>
        table_ident table_ident_opt_wild
%type <Box<TableLock>>
        table_lock
%type <Box<TablespaceStatement>>
        alter_logfile_stmt alter_tablespace_stmt alter_undo_tablespace_stmt drop_logfile_stmt drop_tablespace_stmt
        drop_undo_tablespace_stmt
%type <Box<UpdateList>>
        update_list
%type <Box<UserResources>>
        connect_option connect_option_list connect_options
%type <Box<WildOrWhere>>
        opt_wild_or_where
%type <Box<WithRoles>>
        opt_with_roles
%type <Box<Xid>>
        xid
%type <CharsetWithOptBinary>
        opt_charset_with_opt_binary
%type <ColumnFormatType>
        column_format
%type <CompCreator>
        comp_op
%type <ConditionItemName>
        condition_information_item_name signal_condition_information_item_name
%type <EnumOrder>
        opt_ordering_direction ordering_direction
%type <Expr>
        NUM_literal bit_expr bool_pri check_constraint condition_number expr expr_or_default field_or_var
        function_call_conflict function_call_generic function_call_keyword function_call_nonkeyword geometry_function
        grouping_operation in_expression_user_variable_assignment in_sum_expr insert_column install_set_rvalue
        int64_literal limit_option literal literal_or_null now_or_signed_literal null_as_literal param_marker
        param_or_var predicate rvalue_system_or_user_variable sampling_percentage select_item
        set_function_specification signal_allowed_expr signed_literal signed_literal_or_null simple_expr simple_ident
        simple_ident_nospvar simple_ident_q stable_integer sum_expr table_wild temporal_literal udf_expr where_clause
        window_func_call
%type <FieldTypes>
        int_type numeric_type real_type
%type <FileType>
        data_or_xml
%type <FkMatchOpt>
        opt_match_clause
%type <FkOption>
        delete_option
%type <GrantIdent>
        grant_ident
%type <HaKeyAlg>
        index_type index_type_clause
%type <HaReadMode>
        handler_rkey_function handler_scan_function
%type <HaRkeyFunction>
        handler_rkey_mode
%type <HistogramParam>
        opt_histogram_update_param
%type <IndexHintType>
        index_hint_type
%type <IntervalType>
        interval interval_time_stamp
%type <JsonConstructorNullClause>
        opt_json_constructor_null_clause
%type <JsonOnResponse>
        json_on_response on_empty on_error
%type <KeyAlgorithm>
        opt_key_algo
%type <KeyType>
        constraint_key_type opt_unique
%type <LexString>
        IDENT_sys TEXT_STRING_filesystem TEXT_STRING_hash TEXT_STRING_literal TEXT_STRING_password TEXT_STRING_sys
        TEXT_STRING_sys_nonewline TEXT_STRING_validated default_encryption execute_var_ident field_length
        filter_db_ident filter_string filter_table_ident filter_wild_db_table_string ident ident_or_text
        json_attribute key_cache_name key_usage_element label_ident lg_undofile lvalue_ident persisted_variable_ident
        role_ident role_ident_or_text routine_string schema ts_datafile window_name
%type <LoadDataLock>
        load_data_lock
%type <LoadSourceType>
        load_source_type
%type <LockOption>
        insert_lock_option lock_option replace_lock_option
%type <LockStrength>
        lock_strength
%type <LockedRowAction>
        locked_row_action opt_locked_row_action
%type <MergeInsert>
        merge_insert_types
%type <MiFlags>
        mi_check_type mi_check_types mi_repair_type mi_repair_types opt_mi_check_types opt_mi_repair_types
%type <NullTreatment>
        opt_null_treatment
%type <OlapType>
        olap_opt
%type <OnDuplicate>
        duplicate opt_duplicate
%type <OptPlace>
        opt_place
%type <Option<&'static CharsetInfo>>
        old_or_new_charset_name_or_default opt_collate opt_load_data_charset
%type <Option<Box<(LexString, Vec<LexString>)>>>
        opt_values_reference
%type <Option<Box<(bool, LexString)>>>
        trigger_follows_precedes_clause
%type <Option<Box<EventBody>>>
        opt_ev_sql_stmt
%type <Option<Box<GrantAs>>>
        opt_grant_as
%type <Option<Box<PtForeignKeyDefinition>>>
        opt_references
%type <Option<Box<PtFrame>>>
        opt_window_frame_clause
%type <Option<Box<PtGroup>>>
        opt_group_clause
%type <Option<Box<PtLimitClause>>>
        opt_limit_clause
%type <Option<Box<PtOrderList>>>
        opt_gorder_clause opt_order_clause opt_partition_clause opt_window_order_by_clause
%type <Option<Box<PtPartValueItemListParen>>>
        part_func_max
%type <Option<Box<PtString>>>
        opt_xml_rows_identified_by
%type <Option<Box<PtSubPartition>>>
        opt_sub_part
%type <Option<Box<PtTablesample>>>
        opt_tablesample_clause
%type <Option<Box<PtWindow>>>
        opt_windowing_clause
%type <Option<Box<PtWithClause>>>
        opt_with_clause
%type <Option<Box<SpName>>>
        opt_ev_rename_to
%type <Option<Box<UpdateList>>>
        opt_insert_update_list
%type <Option<EventStatus>>
        opt_ev_status
%type <Option<ExplainFormatType>>
        opt_explain_format
%type <Option<Expr>>
        ev_ends ev_starts opt_else opt_expr opt_having_clause opt_ll_default opt_qualify_clause opt_simple_limit
        opt_where_clause set_expr_or_default
%type <Option<HaKeyAlg>>
        opt_index_type_clause
%type <Option<LexString>>
        engine_or_all ident_or_empty opt_binlog_in opt_channel opt_compression_algorithm opt_constraint_name opt_db
        opt_describe_column opt_ev_comment opt_existing_window_name opt_explain_for_schema opt_explain_into
        opt_field_length opt_ident opt_library_alias opt_logfile_group_name opt_replace_password opt_table_alias
        opt_ts_datafile_name select_alias sp_opt_label type_datetime_precision
%type <Option<SpConditionValue>>
        opt_signal_value
%type <Option<TxIsolation>>
        opt_isolation_level
%type <Option<ValidationRows>>
        opt_validation_only
%type <Option<Vec<IndexHint>>>
        opt_cache_key_list opt_index_hints_list opt_key_definition
%type <Option<Vec<LexString>>>
        all_or_alt_part_name_list opt_column_list opt_name_list opt_use_partition
%type <Option<Vec<PtPartDefinition>>>
        opt_part_defs
%type <Option<Vec<PtSubpartition>>>
        opt_sub_partition
%type <Option<WindowFrameExclusion>>
        opt_window_frame_exclusion
%type <Option<bool>>
        opt_chain opt_ev_on_completion opt_release opt_resource_group_enable_disable opt_transaction_access_mode
%type <Option<i32>>
        opt_resource_group_priority
%type <Option<u64>>
        source_reset_options
%type <PrepareSrc>
        prepare_src
%type <PtStartOptionValueList>
        start_option_value_list start_option_value_list_following_option_type
%type <PtTableElement>
        table_element
%type <PtTransactionCharacteristics>
        transaction_characteristics
%type <QueryExpressionBody>
        as_create_query_expression query_expression query_expression_parens query_expression_with_opt_locking_clauses
        query_primary query_specification
%type <RequireElement>
        require_list_element
%type <RowType>
        row_types
%type <ShowCmdType>
        opt_show_cmd_type
%type <SignalItems>
        opt_set_signal_information signal_information_item_list
%type <SpConditionValue>
        signal_value sp_cond sp_hcond sqlstate
%type <SpDecls>
        sp_decl sp_decls
%type <SpDefault>
        sp_opt_default
%type <SpVariableMode>
        sp_opt_inout
%type <SslType>
        opt_ssl
%type <StorageMedia>
        storage_media
%type <TableReference>
        derived_table esc_table_reference explicit_table joined_table joined_table_parens single_table
        single_table_parens table_factor table_function table_reference
%type <TableType>
        opt_temporary_or_external
%type <TablespaceOption>
        alter_logfile_group_option alter_tablespace_option drop_ts_option logfile_group_option tablespace_option
        ts_option_autoextend_size ts_option_comment ts_option_encryption ts_option_engine ts_option_engine_attribute
        ts_option_extent_size ts_option_file_block_size ts_option_initial_size ts_option_max_size ts_option_nodegroup
        ts_option_redo_buffer_size ts_option_undo_buffer_size ts_option_wait undo_tablespace_option
%type <TernaryOption>
        ternary_option
%type <TimestampType>
        date_time_type
%type <TriggerEvent>
        trg_event
%type <TxIsolation>
        isolation_level isolation_types
%type <UdfType>
        udf_type
%type <UserAttribute>
        opt_user_attribute
%type <ValidationRows>
        opt_validation_row_limit
%type <VarType>
        install_option_type opt_rvalue_system_variable_type opt_set_var_ident_type opt_var_type option_type
%type <Vec<(DiagnosticsTarget, ConditionItemName)>>
        condition_information
%type <Vec<(DiagnosticsTarget, bool)>>
        statement_information
%type <Vec<(LexString, LexString)>>
        filter_db_pair_list opt_filter_db_pair_list
%type <Vec<(LexUser, LexUser)>>
        rename_list
%type <Vec<(TableIdent, TableIdent)>>
        table_to_table_list
%type <Vec<(u32, u32)>>
        opt_resource_group_vcpu_list vcpu_range_spec_list
%type <Vec<Args>>
        insert_values table_value_constructor values_list values_row_list
%type <Vec<IndexHint>>
        index_hint_definition index_hints_list
%type <Vec<InstallComponentSetElement>>
        install_set_value_list opt_install_set_value_list
%type <Vec<KeycacheTable>>
        keycache_list preload_list
%type <Vec<LexMfa>>
        opt_create_user_with_mfa
%type <Vec<LexString>>
        TEXT_STRING_sys_list column_list execute_using execute_var_list filter_db_list filter_string_list
        filter_table_list ident_string_list name_list opt_derived_column_list opt_filter_db_list
        opt_filter_string_list opt_filter_table_list opt_ref_list reference_list simple_ident_list use_partition
        using_list
%type <Vec<LexUser>>
        alter_user_list create_user_list default_role_clause opt_except_role_list role_list user_list
%type <Vec<LibraryWithAlias>>
        library_list
%type <Vec<Option<LexString>>>
        key_usage_list opt_key_usage_list
%type <Vec<PtColumnAttr>>
        column_attribute_list opt_column_attribute_list
%type <Vec<PtCommonTableExpr>>
        with_list
%type <Vec<PtCreateTableOption>>
        create_table_options create_table_options_space_separated
%type <Vec<PtFileAttributes>>
        external_files
%type <Vec<PtIndexOption>>
        fulltext_index_options index_options opt_fulltext_index_options opt_index_options opt_spatial_index_options
        spatial_index_options
%type <Vec<PtJdvNameValue>>
        jdv_name_value_list
%type <Vec<PtJsonTableColumn>>
        columns_clause columns_list
%type <Vec<PtKeyPartSpecification>>
        key_list key_list_with_expression
%type <Vec<PtLockingClause>>
        locking_clause_list
%type <Vec<PtOptionValue>>
        option_value_list option_value_list_continued
%type <Vec<PtOrderList>>
        grouping_set_list simple_grouping_expr_list
%type <Vec<PtPartDefinition>>
        part_def_list
%type <Vec<PtPartValueItem>>
        part_value_item_list
%type <Vec<PtPartValueItemListParen>>
        part_value_list
%type <Vec<PtPartitionOption>>
        opt_part_options part_option_list
%type <Vec<PtRoleOrPrivilege>>
        role_or_privilege_list
%type <Vec<PtSelectVar>>
        select_var_list
%type <Vec<PtString>>
        string_list
%type <Vec<PtSubpartition>>
        sub_part_list
%type <Vec<PtTableElement>>
        table_element_list
%type <Vec<PtWindow>>
        opt_window_clause window_definition_list
%type <Vec<ReplicationFilter>>
        filter_defs
%type <Vec<TableIdent>>
        opt_table_list table_alias_ref_list table_list table_locking_list
%type <Vec<TableLock>>
        table_lock_list
%type <Vec<TableReference>>
        from_clause from_tables opt_from_clause table_reference_list table_reference_list_parens
%type <Vec<TablespaceOption>>
        alter_logfile_group_option_list alter_tablespace_option_list drop_ts_option_list logfile_group_option_list
        opt_alter_logfile_group_options opt_alter_tablespace_options opt_drop_ts_options opt_logfile_group_options
        opt_tablespace_options opt_undo_tablespace_options tablespace_option_list undo_tablespace_option_list
%type <Vec<u32>>
        sp_fetch_list
%type <Vec<u64>>
        ignore_server_id_list thread_id_list thread_id_list_options
%type <ViewCheck>
        view_check_option
%type <WindowFrameUnit>
        window_frame_units
%type <WithValidation>
        opt_guided opt_with_validation with_validation
%type <XaOption>
        opt_join_or_resume opt_one_phase opt_suspend
%type <bool>
        all_or_any alter_user_command constraint_enforcement ev_on_completion grant_options if_exists jt_column_type
        kill_option opt_array_cast opt_bin_mod opt_constraint_enforcement opt_convert_xid opt_discard_old_password
        opt_distinct opt_extended opt_force opt_from_first_last opt_full opt_grant_option opt_histogram_auto_update
        opt_if_not_exists opt_ignore opt_ignore_leaves opt_ignore_unknown_user opt_interval opt_linear
        opt_load_algorithm opt_local opt_low_priority opt_no_write_to_binlog opt_not opt_replica_reset_options
        opt_replica_until opt_retain_current_password opt_source_order opt_stored_attribute opt_temporary
        opt_with_admin_option resource_group_types sampling_method sp_handler_type sp_suid
        statement_information_item_name transaction_access_mode transaction_access_mode_types trg_action_time
        trigger_action_order undo_tablespace_state union_option visibility which_area
%type <i32>
        signed_num
%type <u32>
        factor field_opt_list field_option field_options jdv_table_tag jdv_table_tags opt_checksum_type opt_flush_lock
        opt_for_query opt_histogram_num_buckets opt_jdv_table_tags opt_profile_defs opt_replica_thread_option_list
        opt_start_transaction_option_list profile_def profile_defs replica_thread_option replica_thread_option_list
        start_transaction_option start_transaction_option_list ws_num_codepoints
%type <u64>
        binlog_from ignore_server_id opt_ignore_lines opt_load_memory opt_load_parallel opt_num_parts opt_num_subparts
        opt_source_count option_autoextend_size query_spec_option real_ulong_num real_ulonglong_num select_option
        select_option_list select_options size_number ulong_num ulonglong_num
%type <u8>
        fulltext_options func_datetime_precision index_hint_clause inner_join_type natural_join_type now
        opt_delete_option opt_delete_options opt_natural_language_mode opt_query_expansion outer_join_type
%type <usize>
        sp_decl_idents

%expect 37
%token ABORT_SYM 258
%token ACCESSIBLE_SYM 259
%token ACCOUNT_SYM 260
%token ACTION 261
%token ADD 262
%token ADDDATE_SYM 263
%token AFTER_SYM 264
%token AGAINST 265
%token AGGREGATE_SYM 266
%token ALGORITHM_SYM 267
%token ALL 268
%token ALTER 269
%token ALWAYS_SYM 270
%token OBSOLETE_TOKEN_271 271
%token ANALYZE_SYM 272
%token AND_AND_SYM 273
%token AND_SYM 274
%token ANY_SYM 275
%token AS 276
%token ASC 277
%token ASCII_SYM 278
%token ASENSITIVE_SYM 279
%token AT_SYM 280
%token AUTOEXTEND_SIZE_SYM 281
%token AUTO_INC 282
%token AVG_ROW_LENGTH 283
%token AVG_SYM 284
%token BACKUP_SYM 285
%token BEFORE_SYM 286
%token BEGIN_SYM 287
%token BETWEEN_SYM 288
%token BIGINT_SYM 289
%token BINARY_SYM 290
%token BINLOG_SYM 291
%token BIN_NUM 292
%token BIT_AND_SYM 293
%token BIT_OR_SYM 294
%token BIT_SYM 295
%token BIT_XOR_SYM 296
%token BLOB_SYM 297
%token BLOCK_SYM 298
%token BOOLEAN_SYM 299
%token BOOL_SYM 300
%token BOTH 301
%token BTREE_SYM 302
%token BY 303
%token BYTE_SYM 304
%token CACHE_SYM 305
%token CALL_SYM 306
%token CASCADE 307
%token CASCADED 308
%token CASE_SYM 309
%token CAST_SYM 310
%token CATALOG_NAME_SYM 311
%token CHAIN_SYM 312
%token CHANGE 313
%token CHANGED 314
%token CHANNEL_SYM 315
%token CHARSET 316
%token CHAR_SYM 317
%token CHECKSUM_SYM 318
%token CHECK_SYM 319
%token CIPHER_SYM 320
%token CLASS_ORIGIN_SYM 321
%token CLIENT_SYM 322
%token CLOSE_SYM 323
%token COALESCE 324
%token CODE_SYM 325
%token COLLATE_SYM 326
%token COLLATION_SYM 327
%token COLUMNS 328
%token COLUMN_SYM 329
%token COLUMN_FORMAT_SYM 330
%token COLUMN_NAME_SYM 331
%token COMMENT_SYM 332
%token COMMITTED_SYM 333
%token COMMIT_SYM 334
%token COMPACT_SYM 335
%token COMPLETION_SYM 336
%token COMPRESSED_SYM 337
%token COMPRESSION_SYM 338
%token ENCRYPTION_SYM 339
%token CONCURRENT 340
%token CONDITION_SYM 341
%token CONNECTION_SYM 342
%token CONSISTENT_SYM 343
%token CONSTRAINT 344
%token CONSTRAINT_CATALOG_SYM 345
%token CONSTRAINT_NAME_SYM 346
%token CONSTRAINT_SCHEMA_SYM 347
%token CONTAINS_SYM 348
%token CONTEXT_SYM 349
%token CONTINUE_SYM 350
%token CONVERT_SYM 351
%token COUNT_SYM 352
%token CPU_SYM 353
%token CREATE 354
%token CROSS 355
%token CUBE_SYM 356
%token CURDATE 357
%token CURRENT_SYM 358
%token CURRENT_USER 359
%token CURSOR_SYM 360
%token CURSOR_NAME_SYM 361
%token CURTIME 362
%token DATABASE 363
%token DATABASES 364
%token DATAFILE_SYM 365
%token DATA_SYM 366
%token DATETIME_SYM 367
%token DATE_ADD_INTERVAL 368
%token DATE_SUB_INTERVAL 369
%token DATE_SYM 370
%token DAY_HOUR_SYM 371
%token DAY_MICROSECOND_SYM 372
%token DAY_MINUTE_SYM 373
%token DAY_SECOND_SYM 374
%token DAY_SYM 375
%token DEALLOCATE_SYM 376
%token DECIMAL_NUM 377
%token DECIMAL_SYM 378
%token DECLARE_SYM 379
%token DEFAULT_SYM 380
%token DEFAULT_AUTH_SYM 381
%token DEFINER_SYM 382
%token DELAYED_SYM 383
%token DELAY_KEY_WRITE_SYM 384
%token DELETE_SYM 385
%token DESC 386
%token DESCRIBE 387
%token OBSOLETE_TOKEN_388 388
%token DETERMINISTIC_SYM 389
%token DIAGNOSTICS_SYM 390
%token DIRECTORY_SYM 391
%token DISABLE_SYM 392
%token DISCARD_SYM 393
%token DISK_SYM 394
%token DISTINCT 395
%token DIV_SYM 396
%token DOUBLE_SYM 397
%token DO_SYM 398
%token DROP 399
%token DUAL_SYM 400
%token DUMPFILE 401
%token DUPLICATE_SYM 402
%token DYNAMIC_SYM 403
%token EACH_SYM 404
%token ELSE 405
%token ELSEIF_SYM 406
%token ENABLE_SYM 407
%token ENCLOSED 408
%token END 409
%token ENDS_SYM 410
%token END_OF_INPUT 411
%token ENGINES_SYM 412
%token ENGINE_SYM 413
%token ENUM_SYM 414
%token EQ 415
%token EQUAL_SYM 416
%token ERROR_SYM 417
%token ERRORS 418
%token ESCAPED 419
%token ESCAPE_SYM 420
%token EVENTS_SYM 421
%token EVENT_SYM 422
%token EVERY_SYM 423
%token EXCHANGE_SYM 424
%token EXECUTE_SYM 425
%token EXISTS 426
%token EXIT_SYM 427
%token EXPANSION_SYM 428
%token EXPIRE_SYM 429
%token EXPORT_SYM 430
%token EXTENDED_SYM 431
%token EXTENT_SIZE_SYM 432
%token EXTRACT_SYM 433
%token FALSE_SYM 434
%token FAST_SYM 435
%token FAULTS_SYM 436
%token FETCH_SYM 437
%token FILE_SYM 438
%token FILE_BLOCK_SIZE_SYM 439
%token FILTER_SYM 440
%token FIRST_SYM 441
%token FIXED_SYM 442
%token FLOAT_NUM 443
%token FLOAT_SYM 444
%token FLUSH_SYM 445
%token FOLLOWS_SYM 446
%token FORCE_SYM 447
%token FOREIGN 448
%token FOR_SYM 449
%token FORMAT_SYM 450
%token FOUND_SYM 451
%token FROM 452
%token FULL 453
%token FULLTEXT_SYM 454
%token FUNCTION_SYM 455
%token GE 456
%token GENERAL 457
%token GENERATED 458
%token GROUP_REPLICATION 459
%token GEOMETRYCOLLECTION_SYM 460
%token GEOMETRY_SYM 461
%token GET_FORMAT 462
%token GET_SYM 463
%token GLOBAL_SYM 464
%token GRANT 465
%token GRANTS 466
%token GROUP_SYM 467
%token GROUP_CONCAT_SYM 468
%token GT_SYM 469
%token HANDLER_SYM 470
%token HASH_SYM 471
%token HAVING 472
%token HELP_SYM 473
%token HEX_NUM 474
%token HIGH_PRIORITY 475
%token HOST_SYM 476
%token HOSTS_SYM 477
%token HOUR_MICROSECOND_SYM 478
%token HOUR_MINUTE_SYM 479
%token HOUR_SECOND_SYM 480
%token HOUR_SYM 481
%token IDENT 482
%token IDENTIFIED_SYM 483
%token IDENT_QUOTED 484
%token IF 485
%token IGNORE_SYM 486
%token IGNORE_SERVER_IDS_SYM 487
%token IMPORT 488
%token INDEXES 489
%token INDEX_SYM 490
%token INFILE_SYM 491
%token INITIAL_SIZE_SYM 492
%token INNER_SYM 493
%token INOUT_SYM 494
%token INSENSITIVE_SYM 495
%token INSERT_SYM 496
%token INSERT_METHOD 497
%token INSTANCE_SYM 498
%token INSTALL_SYM 499
%token INTERVAL_SYM 500
%token INTO 501
%token INT_SYM 502
%token INVOKER_SYM 503
%token IN_SYM 504
%token IO_AFTER_GTIDS 505
%token IO_BEFORE_GTIDS 506
%token IO_SYM 507
%token IPC_SYM 508
%token IS 509
%token ISOLATION 510
%token ISSUER_SYM 511
%token ITERATE_SYM 512
%token JOIN_SYM 513
%token JSON_SEPARATOR_SYM 514
%token JSON_SYM 515
%token KEYS 516
%token KEY_BLOCK_SIZE 517
%token KEY_SYM 518
%token KILL_SYM 519
%token LANGUAGE_SYM 520
%token LAST_SYM 521
%token LE 522
%token LEADING 523
%token LEAVES 524
%token LEAVE_SYM 525
%token LEFT 526
%token LESS_SYM 527
%token LEVEL_SYM 528
%token LEX_HOSTNAME 529
%token LIKE 530
%token LIMIT 531
%token LINEAR_SYM 532
%token LINES 533
%token LINESTRING_SYM 534
%token LIST_SYM 535
%token LOAD 536
%token LOCAL_SYM 537
%token OBSOLETE_TOKEN_538 538
%token LOCKS_SYM 539
%token LOCK_SYM 540
%token LOGFILE_SYM 541
%token LOGS_SYM 542
%token LONGBLOB_SYM 543
%token LONGTEXT_SYM 544
%token LONG_NUM 545
%token LONG_SYM 546
%token LOOP_SYM 547
%token LOW_PRIORITY 548
%token LT 549
%token OBSOLETE_TOKEN_550 550
%token OBSOLETE_TOKEN_551 551
%token OBSOLETE_TOKEN_552 552
%token OBSOLETE_TOKEN_553 553
%token OBSOLETE_TOKEN_554 554
%token OBSOLETE_TOKEN_555 555
%token OBSOLETE_TOKEN_556 556
%token OBSOLETE_TOKEN_557 557
%token OBSOLETE_TOKEN_558 558
%token OBSOLETE_TOKEN_559 559
%token OBSOLETE_TOKEN_561 561
%token OBSOLETE_TOKEN_562 562
%token OBSOLETE_TOKEN_563 563
%token OBSOLETE_TOKEN_564 564
%token OBSOLETE_TOKEN_565 565
%token OBSOLETE_TOKEN_566 566
%token OBSOLETE_TOKEN_567 567
%token OBSOLETE_TOKEN_568 568
%token OBSOLETE_TOKEN_569 569
%token OBSOLETE_TOKEN_570 570
%token MASTER_SYM 571
%token OBSOLETE_TOKEN_572 572
%token OBSOLETE_TOKEN_573 573
%token MATCH 574
%token MAX_CONNECTIONS_PER_HOUR 575
%token MAX_QUERIES_PER_HOUR 576
%token MAX_ROWS 577
%token MAX_SIZE_SYM 578
%token MAX_SYM 579
%token MAX_UPDATES_PER_HOUR 580
%token MAX_USER_CONNECTIONS_SYM 581
%token MAX_VALUE_SYM 582
%token MEDIUMBLOB_SYM 583
%token MEDIUMINT_SYM 584
%token MEDIUMTEXT_SYM 585
%token MEDIUM_SYM 586
%token MEMORY_SYM 587
%token MERGE_SYM 588
%token MESSAGE_TEXT_SYM 589
%token MICROSECOND_SYM 590
%token MIGRATE_SYM 591
%token MINUTE_MICROSECOND_SYM 592
%token MINUTE_SECOND_SYM 593
%token MINUTE_SYM 594
%token MIN_ROWS 595
%token MIN_SYM 596
%token MODE_SYM 597
%token MODIFIES_SYM 598
%token MODIFY_SYM 599
%token MOD_SYM 600
%token MONTH_SYM 601
%token MULTILINESTRING_SYM 602
%token MULTIPOINT_SYM 603
%token MULTIPOLYGON_SYM 604
%token MUTEX_SYM 605
%token MYSQL_ERRNO_SYM 606
%token NAMES_SYM 607
%token NAME_SYM 608
%token NATIONAL_SYM 609
%token NATURAL 610
%token NCHAR_STRING 611
%token NCHAR_SYM 612
%token NDBCLUSTER_SYM 613
%token NE 614
%token NEG 615
%token NEVER_SYM 616
%token NEW_SYM 617
%token NEXT_SYM 618
%token NODEGROUP_SYM 619
%token NONE_SYM 620
%token NOT2_SYM 621
%token NOT_SYM 622
%token NOW_SYM 623
%token NO_SYM 624
%token NO_WAIT_SYM 625
%token NO_WRITE_TO_BINLOG 626
%token NULL_SYM 627
%token NUM 628
%token NUMBER_SYM 629
%token NUMERIC_SYM 630
%token NVARCHAR_SYM 631
%token OFFSET_SYM 632
%token ON_SYM 633
%token ONE_SYM 634
%token ONLY_SYM 635
%token OPEN_SYM 636
%token OPTIMIZE 637
%token OPTIMIZER_COSTS_SYM 638
%token OPTIONS_SYM 639
%token OPTION 640
%token OPTIONALLY 641
%token OR2_SYM 642
%token ORDER_SYM 643
%token OR_OR_SYM 644
%token OR_SYM 645
%token OUTER_SYM 646
%token OUTFILE 647
%token OUT_SYM 648
%token OWNER_SYM 649
%token PACK_KEYS_SYM 650
%token PAGE_SYM 651
%token PARAM_MARKER 652
%token PARSER_SYM 653
%token OBSOLETE_TOKEN_654 654
%token PARTIAL 655
%token PARTITION_SYM 656
%token PARTITIONS_SYM 657
%token PARTITIONING_SYM 658
%token PASSWORD 659
%token PHASE_SYM 660
%token PLUGIN_DIR_SYM 661
%token PLUGIN_SYM 662
%token PLUGINS_SYM 663
%token POINT_SYM 664
%token POLYGON_SYM 665
%token PORT_SYM 666
%token POSITION_SYM 667
%token PRECEDES_SYM 668
%token PRECISION 669
%token PREPARE_SYM 670
%token PRESERVE_SYM 671
%token PREV_SYM 672
%token PRIMARY_SYM 673
%token PRIVILEGES 674
%token PROCEDURE_SYM 675
%token PROCESS 676
%token PROCESSLIST_SYM 677
%token PROFILE_SYM 678
%token PROFILES_SYM 679
%token PROXY_SYM 680
%token PURGE 681
%token QUARTER_SYM 682
%token QUERY_SYM 683
%token QUICK 684
%token RANGE_SYM 685
%token READS_SYM 686
%token READ_ONLY_SYM 687
%token READ_SYM 688
%token READ_WRITE_SYM 689
%token REAL_SYM 690
%token REBUILD_SYM 691
%token RECOVER_SYM 692
%token OBSOLETE_TOKEN_693 693
%token REDO_BUFFER_SIZE_SYM 694
%token REDUNDANT_SYM 695
%token REFERENCES 696
%token REGEXP 697
%token RELAY 698
%token RELAYLOG_SYM 699
%token RELAY_LOG_FILE_SYM 700
%token RELAY_LOG_POS_SYM 701
%token RELAY_THREAD 702
%token RELEASE_SYM 703
%token RELOAD 704
%token REMOVE_SYM 705
%token RENAME 706
%token REORGANIZE_SYM 707
%token REPAIR 708
%token REPEATABLE_SYM 709
%token REPEAT_SYM 710
%token REPLACE_SYM 711
%token REPLICATION 712
%token REPLICATE_DO_DB 713
%token REPLICATE_IGNORE_DB 714
%token REPLICATE_DO_TABLE 715
%token REPLICATE_IGNORE_TABLE 716
%token REPLICATE_WILD_DO_TABLE 717
%token REPLICATE_WILD_IGNORE_TABLE 718
%token REPLICATE_REWRITE_DB 719
%token REQUIRE_SYM 720
%token RESET_SYM 721
%token RESIGNAL_SYM 722
%token RESOURCES 723
%token RESTORE_SYM 724
%token RESTRICT 725
%token RESUME_SYM 726
%token RETURNED_SQLSTATE_SYM 727
%token RETURNS_SYM 728
%token RETURN_SYM 729
%token REVERSE_SYM 730
%token REVOKE 731
%token RIGHT 732
%token ROLLBACK_SYM 733
%token ROLLUP_SYM 734
%token ROTATE_SYM 735
%token ROUTINE_SYM 736
%token ROWS_SYM 737
%token ROW_FORMAT_SYM 738
%token ROW_SYM 739
%token ROW_COUNT_SYM 740
%token RTREE_SYM 741
%token SAVEPOINT_SYM 742
%token SCHEDULE_SYM 743
%token SCHEMA_NAME_SYM 744
%token SECOND_MICROSECOND_SYM 745
%token SECOND_SYM 746
%token SECURITY_SYM 747
%token SELECT_SYM 748
%token SENSITIVE_SYM 749
%token SEPARATOR_SYM 750
%token SERIALIZABLE_SYM 751
%token SERIAL_SYM 752
%token SESSION_SYM 753
%token SERVER_SYM 754
%token OBSOLETE_TOKEN_755 755
%token SET_SYM 756
%token SET_VAR 757
%token SHARE_SYM 758
%token SHIFT_LEFT 759
%token SHIFT_RIGHT 760
%token SHOW 761
%token SHUTDOWN 762
%token SIGNAL_SYM 763
%token SIGNED_SYM 764
%token SIMPLE_SYM 765
%token SLAVE 766
%token SLOW 767
%token SMALLINT_SYM 768
%token SNAPSHOT_SYM 769
%token SOCKET_SYM 770
%token SONAME_SYM 771
%token SOUNDS_SYM 772
%token SOURCE_SYM 773
%token SPATIAL_SYM 774
%token SPECIFIC_SYM 775
%token SQLEXCEPTION_SYM 776
%token SQLSTATE_SYM 777
%token SQLWARNING_SYM 778
%token SQL_AFTER_GTIDS 779
%token SQL_AFTER_MTS_GAPS 780
%token SQL_BEFORE_GTIDS 781
%token SQL_BIG_RESULT 782
%token SQL_BUFFER_RESULT 783
%token OBSOLETE_TOKEN_784 784
%token SQL_CALC_FOUND_ROWS 785
%token SQL_NO_CACHE_SYM 786
%token SQL_SMALL_RESULT 787
%token SQL_SYM 788
%token SQL_THREAD 789
%token SSL_SYM 790
%token STACKED_SYM 791
%token STARTING 792
%token STARTS_SYM 793
%token START_SYM 794
%token STATS_AUTO_RECALC_SYM 795
%token STATS_PERSISTENT_SYM 796
%token STATS_SAMPLE_PAGES_SYM 797
%token STATUS_SYM 798
%token STDDEV_SAMP_SYM 799
%token STD_SYM 800
%token STOP_SYM 801
%token STORAGE_SYM 802
%token STORED_SYM 803
%token STRAIGHT_JOIN 804
%token STRING_SYM 805
%token SUBCLASS_ORIGIN_SYM 806
%token SUBDATE_SYM 807
%token SUBJECT_SYM 808
%token SUBPARTITIONS_SYM 809
%token SUBPARTITION_SYM 810
%token SUBSTRING 811
%token SUM_SYM 812
%token SUPER_SYM 813
%token SUSPEND_SYM 814
%token SWAPS_SYM 815
%token SWITCHES_SYM 816
%token SYSDATE 817
%token TABLES 818
%token TABLESPACE_SYM 819
%token OBSOLETE_TOKEN_820 820
%token TABLE_SYM 821
%token TABLE_CHECKSUM_SYM 822
%token TABLE_NAME_SYM 823
%token TEMPORARY 824
%token TEMPTABLE_SYM 825
%token TERMINATED 826
%token TEXT_STRING 827
%token TEXT_SYM 828
%token THAN_SYM 829
%token THEN_SYM 830
%token TIMESTAMP_SYM 831
%token TIMESTAMP_ADD 832
%token TIMESTAMP_DIFF 833
%token TIME_SYM 834
%token TINYBLOB_SYM 835
%token TINYINT_SYM 836
%token TINYTEXT_SYN 837
%token TO_SYM 838
%token TRAILING 839
%token TRANSACTION_SYM 840
%token TRIGGERS_SYM 841
%token TRIGGER_SYM 842
%token TRIM 843
%token TRUE_SYM 844
%token TRUNCATE_SYM 845
%token TYPES_SYM 846
%token TYPE_SYM 847
%token OBSOLETE_TOKEN_848 848
%token ULONGLONG_NUM 849
%token UNCOMMITTED_SYM 850
%token UNDEFINED_SYM 851
%token UNDERSCORE_CHARSET 852
%token UNDOFILE_SYM 853
%token UNDO_BUFFER_SIZE_SYM 854
%token UNDO_SYM 855
%token UNICODE_SYM 856
%token UNINSTALL_SYM 857
%token UNION_SYM 858
%token UNIQUE_SYM 859
%token UNKNOWN_SYM 860
%token UNLOCK_SYM 861
%token UNSIGNED_SYM 862
%token UNTIL_SYM 863
%token UPDATE_SYM 864
%token UPGRADE_SYM 865
%token USAGE 866
%token USER 867
%token USE_FRM 868
%token USE_SYM 869
%token USING 870
%token UTC_DATE_SYM 871
%token UTC_TIMESTAMP_SYM 872
%token UTC_TIME_SYM 873
%token VALIDATION_SYM 874
%token VALUES 875
%token VALUE_SYM 876
%token VARBINARY_SYM 877
%token VARCHAR_SYM 878
%token VARIABLES 879
%token VARIANCE_SYM 880
%token VARYING 881
%token VAR_SAMP_SYM 882
%token VIEW_SYM 883
%token VIRTUAL_SYM 884
%token WAIT_SYM 885
%token WARNINGS 886
%token WEEK_SYM 887
%token WEIGHT_STRING_SYM 888
%token WHEN_SYM 889
%token WHERE 890
%token WHILE_SYM 891
%token WITH 892
%token OBSOLETE_TOKEN_893 893
%token WITH_ROLLUP_SYM 894
%token WITHOUT_SYM 895
%token WORK_SYM 896
%token WRAPPER_SYM 897
%token WRITE_SYM 898
%token X509_SYM 899
%token XA_SYM 900
%token XID_SYM 901
%token XML_SYM 902
%token XOR 903
%token YEAR_MONTH_SYM 904
%token YEAR_SYM 905
%token ZEROFILL_SYM 906
%token JSON_UNQUOTED_SEPARATOR_SYM 907
%token PERSIST_SYM 908
%token ROLE_SYM 909
%token ADMIN_SYM 910
%token INVISIBLE_SYM 911
%token VISIBLE_SYM 912
%token EXCEPT_SYM 913
%token COMPONENT_SYM 914
%token RECURSIVE_SYM 915
%token GRAMMAR_SELECTOR_EXPR 916
%token GRAMMAR_SELECTOR_GCOL 917
%token GRAMMAR_SELECTOR_PART 918
%token GRAMMAR_SELECTOR_CTE 919
%token JSON_OBJECTAGG 920
%token JSON_ARRAYAGG 921
%token OF_SYM 922
%token SKIP_SYM 923
%token LOCKED_SYM 924
%token NOWAIT_SYM 925
%token GROUPING_SYM 926
%token PERSIST_ONLY_SYM 927
%token HISTOGRAM_SYM 928
%token BUCKETS_SYM 929
%token OBSOLETE_TOKEN_930 930
%token CLONE_SYM 931
%token CUME_DIST_SYM 932
%token DENSE_RANK_SYM 933
%token EXCLUDE_SYM 934
%token FIRST_VALUE_SYM 935
%token FOLLOWING_SYM 936
%token GROUPS_SYM 937
%token LAG_SYM 938
%token LAST_VALUE_SYM 939
%token LEAD_SYM 940
%token NTH_VALUE_SYM 941
%token NTILE_SYM 942
%token NULLS_SYM 943
%token OTHERS_SYM 944
%token OVER_SYM 945
%token PERCENT_RANK_SYM 946
%token PRECEDING_SYM 947
%token RANK_SYM 948
%token RESPECT_SYM 949
%token ROW_NUMBER_SYM 950
%token TIES_SYM 951
%token UNBOUNDED_SYM 952
%token WINDOW_SYM 953
%token EMPTY_SYM 954
%token JSON_TABLE_SYM 955
%token NESTED_SYM 956
%token ORDINALITY_SYM 957
%token PATH_SYM 958
%token HISTORY_SYM 959
%token REUSE_SYM 960
%token SRID_SYM 961
%token THREAD_PRIORITY_SYM 962
%token RESOURCE_SYM 963
%token SYSTEM_SYM 964
%token VCPU_SYM 965
%token OBSOLETE_TOKEN_966 966
%token OBSOLETE_TOKEN_967 967
%token RESTART_SYM 968
%token DEFINITION_SYM 969
%token DESCRIPTION_SYM 970
%token ORGANIZATION_SYM 971
%token REFERENCE_SYM 972
%token ACTIVE_SYM 973
%token INACTIVE_SYM 974
%token LATERAL_SYM 975
%token ARRAY_SYM 976
%token MEMBER_SYM 977
%token OPTIONAL_SYM 978
%token SECONDARY_SYM 979
%token SECONDARY_ENGINE_SYM 980
%token SECONDARY_LOAD_SYM 981
%token SECONDARY_UNLOAD_SYM 982
%token RETAIN_SYM 983
%token OLD_SYM 984
%token ENFORCED_SYM 985
%token OJ_SYM 986
%token NETWORK_NAMESPACE_SYM 987
%token RANDOM_SYM 988
%token OBSOLETE_TOKEN_989 989
%token OBSOLETE_TOKEN_990 990
%token PRIVILEGE_CHECKS_USER_SYM 991
%token OBSOLETE_TOKEN_992 992
%token REQUIRE_ROW_FORMAT_SYM 993
%token PASSWORD_LOCK_TIME_SYM 994
%token FAILED_LOGIN_ATTEMPTS_SYM 995
%token REQUIRE_TABLE_PRIMARY_KEY_CHECK_SYM 996
%token STREAM_SYM 997
%token OFF_SYM 998
%token RETURNING_SYM 999
%token YYUNDEF 1150
%token JSON_VALUE_SYM 1151
%token TLS_SYM 1152
%token ATTRIBUTE_SYM 1153
%token ENGINE_ATTRIBUTE_SYM 1154
%token SECONDARY_ENGINE_ATTRIBUTE_SYM 1155
%token SOURCE_CONNECTION_AUTO_FAILOVER_SYM 1156
%token ZONE_SYM 1157
%token GRAMMAR_SELECTOR_DERIVED_EXPR 1158
%token REPLICA_SYM 1159
%token REPLICAS_SYM 1160
%token ASSIGN_GTIDS_TO_ANONYMOUS_TRANSACTIONS_SYM 1161
%token GET_SOURCE_PUBLIC_KEY_SYM 1162
%token SOURCE_AUTO_POSITION_SYM 1163
%token SOURCE_BIND_SYM 1164
%token SOURCE_COMPRESSION_ALGORITHM_SYM 1165
%token SOURCE_CONNECT_RETRY_SYM 1166
%token SOURCE_DELAY_SYM 1167
%token SOURCE_HEARTBEAT_PERIOD_SYM 1168
%token SOURCE_HOST_SYM 1169
%token SOURCE_LOG_FILE_SYM 1170
%token SOURCE_LOG_POS_SYM 1171
%token SOURCE_PASSWORD_SYM 1172
%token SOURCE_PORT_SYM 1173
%token SOURCE_PUBLIC_KEY_PATH_SYM 1174
%token SOURCE_RETRY_COUNT_SYM 1175
%token SOURCE_SSL_SYM 1176
%token SOURCE_SSL_CA_SYM 1177
%token SOURCE_SSL_CAPATH_SYM 1178
%token SOURCE_SSL_CERT_SYM 1179
%token SOURCE_SSL_CIPHER_SYM 1180
%token SOURCE_SSL_CRL_SYM 1181
%token SOURCE_SSL_CRLPATH_SYM 1182
%token SOURCE_SSL_KEY_SYM 1183
%token SOURCE_SSL_VERIFY_SERVER_CERT_SYM 1184
%token SOURCE_TLS_CIPHERSUITES_SYM 1185
%token SOURCE_TLS_VERSION_SYM 1186
%token SOURCE_USER_SYM 1187
%token SOURCE_ZSTD_COMPRESSION_LEVEL_SYM 1188
%token ST_COLLECT_SYM 1189
%token KEYRING_SYM 1190
%token AUTHENTICATION_SYM 1191
%token FACTOR_SYM 1192
%token FINISH_SYM 1193
%token INITIATE_SYM 1194
%token REGISTRATION_SYM 1195
%token UNREGISTER_SYM 1196
%token INITIAL_SYM 1197
%token CHALLENGE_RESPONSE_SYM 1198
%token GTID_ONLY_SYM 1199
%token INTERSECT_SYM 1200
%token BULK_SYM 1201
%token URL_SYM 1202
%token GENERATE_SYM 1203
%token DOLLAR_QUOTED_STRING_SYM 1204
%token PARSE_TREE_SYM 1205
%token LOG_SYM 1206
%token GTIDS_SYM 1207
%token PARALLEL_SYM 1208
%token S3_SYM 1209
%token QUALIFY_SYM 1210
%token AUTO_SYM 1211
%token MANUAL_SYM 1212
%token BERNOULLI_SYM 1213
%token TABLESAMPLE_SYM 1214
%token VECTOR_SYM 1215
%token PARAMETERS_SYM 1216
%token HEADER_SYM 1217
%token LIBRARY_SYM 1218
%token URI_SYM 1219
%token DUALITY_SYM 1220
%token RELATIONAL_SYM 1221
%token JSON_DUALITY_OBJECT_SYM 1222
%token ABSENT_SYM 1223
%token FILE_FORMAT_SYM 1224
%token FILES_SYM 1225
%token FILE_NAME_SYM 1226
%token FILE_PATTERN_SYM 1227
%token FILE_PREFIX_SYM 1228
%token ALLOW_MISSING_FILES_SYM 1229
%token AUTO_REFRESH_SYM 1230
%token AUTO_REFRESH_SOURCE_SYM 1231
%token VERIFY_KEY_CONSTRAINTS_SYM 1232
%token STRICT_LOAD_SYM 1233
%token EXTERNAL_FORMAT_SYM 1234
%token EXTERNAL_SYM 1235
%token MATERIALIZED_SYM 1236
%token GUIDED_SYM 1237
%token SETS_SYM 1238
%token VALIDATE_SYM 1239
%token MASKING_SYM 1240
%token POLICY_SYM 1241
%token GRAMMAR_SELECTOR_MASKING_EXPR 1242
%left KEYWORD_USED_AS_IDENT
%nonassoc TEXT_STRING
%left KEYWORD_USED_AS_KEYWORD
%right UNIQUE_SYM KEY_SYM
%left UNION_SYM EXCEPT_SYM
%left INTERSECT_SYM
%left CONDITIONLESS_JOIN
%left JOIN_SYM INNER_SYM CROSS STRAIGHT_JOIN NATURAL LEFT RIGHT ON_SYM USING
%left SET_VAR
%left OR_SYM OR2_SYM
%left XOR
%left AND_SYM AND_AND_SYM
%left BETWEEN_SYM CASE_SYM WHEN_SYM THEN_SYM ELSE
%left EQ EQUAL_SYM GE GT_SYM LE LT NE IS LIKE REGEXP IN_SYM
%left '|'
%left '&'
%left SHIFT_LEFT SHIFT_RIGHT
%left '-' '+'
%left '*' '/' '%' DIV_SYM MOD_SYM
%left '^'
%left OR_OR_SYM
%left NEG '~'
%right NOT_SYM NOT2_SYM
%right BINARY_SYM COLLATE_SYM
%left INTERVAL_SYM
%left PREFER_PARENTHESES
%left '(' ')'
%left EMPTY_FROM_CLAUSE
%right INTO

%%

start_entry:
          sql_statement
        | GRAMMAR_SELECTOR_EXPR bit_expr END_OF_INPUT { p.statement = Statement::Partial(PartialTree::Expression($2)); }
        | GRAMMAR_SELECTOR_PART partition_clause END_OF_INPUT
          { p.statement = Statement::Partial(PartialTree::Partition($2)); }
        | GRAMMAR_SELECTOR_GCOL IDENT_sys '(' expr ')' END_OF_INPUT { p.gcol_expression($2, $4)?; }
        | GRAMMAR_SELECTOR_CTE table_subquery END_OF_INPUT
          { p.statement = Statement::Partial(PartialTree::CommonTableExpr(*$2)); }
        | GRAMMAR_SELECTOR_DERIVED_EXPR expr END_OF_INPUT
          { p.statement = Statement::Partial(PartialTree::Expression($2)); }
        | GRAMMAR_SELECTOR_MASKING_EXPR expr END_OF_INPUT
          { p.statement = Statement::Partial(PartialTree::Expression($2)); }
        ;

sql_statement:
          END_OF_INPUT { p.empty_query()?; }
        | simple_statement_or_begin { p.lip.end_of_statement(); } ';' opt_end_of_input
        | simple_statement_or_begin END_OF_INPUT
        ;

opt_end_of_input:
          %empty
        | END_OF_INPUT
        ;

simple_statement_or_begin:
          simple_statement { p.statement = *$1; }
        | begin_stmt { p.statement = *$1; }
        ;

simple_statement:
          alter_database_stmt
        | alter_event_stmt
        | alter_function_stmt
        | alter_instance_stmt
        | alter_library_stmt
        | alter_logfile_stmt { $$ = Box::new(Statement::Tablespace($1)); }
        | alter_procedure_stmt
        | alter_resource_group_stmt
        | alter_server_stmt
        | alter_tablespace_stmt { $$ = Box::new(Statement::Tablespace($1)); }
        | alter_undo_tablespace_stmt { $$ = Box::new(Statement::Tablespace($1)); }
        | alter_table_stmt { $$ = Box::new(Statement::AlterTable($1)); }
        | alter_user_stmt
        | alter_view_stmt
        | analyze_table_stmt
        | binlog_base64_event
        | call_stmt
        | change_replication_stmt
        | check_table_stmt
        | checksum
        | clone_stmt
        | commit
        | create
        | create_index_stmt { $$ = Box::new(Statement::CreateIndex($1)); }
        | create_library_stmt
        | create_masking_policy_stmt
        | create_resource_group_stmt
        | create_role_stmt
        | create_srs_stmt
        | create_table_stmt { $$ = Box::new(Statement::CreateTable($1)); }
        | deallocate
        | delete_stmt { $$ = Box::new(Statement::Delete($1)); }
        | describe_stmt { $$ = Box::new(Statement::Show($1)); }
        | do_stmt
        | drop_database_stmt
        | drop_event_stmt
        | drop_function_stmt
        | drop_index_stmt
        | drop_library_stmt
        | drop_logfile_stmt { $$ = Box::new(Statement::Tablespace($1)); }
        | drop_masking_policy_stmt
        | drop_procedure_stmt
        | drop_resource_group_stmt
        | drop_role_stmt
        | drop_server_stmt
        | drop_srs_stmt
        | drop_tablespace_stmt { $$ = Box::new(Statement::Tablespace($1)); }
        | drop_undo_tablespace_stmt { $$ = Box::new(Statement::Tablespace($1)); }
        | drop_table_stmt
        | drop_trigger_stmt
        | drop_user_stmt
        | drop_view_stmt
        | execute
        | explain_stmt { $$ = Box::new(Statement::Explain($1)); }
        | flush
        | get_diagnostics
        | group_replication
        | grant { $$ = Box::new(Statement::Grant($1)); }
        | handler_stmt { $$ = Box::new(Statement::Handler($1)); }
        | help
        | import_stmt
        | insert_stmt { $$ = Box::new(Statement::Insert($1)); }
        | install_stmt
        | kill
        | load_stmt { $$ = Box::new(Statement::LoadTable($1)); }
        | lock
        | optimize_table_stmt
        | keycache_stmt
        | preload_stmt
        | prepare
        | purge
        | release
        | rename
        | repair_table_stmt
        | replace_stmt { $$ = Box::new(Statement::Insert($1)); }
        | reset
        | resignal_stmt
        | restart_server_stmt
        | revoke { $$ = Box::new(Statement::Grant($1)); }
        | rollback
        | savepoint
        | select_stmt { $$ = Box::new(Statement::Select($1)); }
        | set { $$ = Box::new(Statement::Set($1)); }
        | set_resource_group_stmt
        | set_role_stmt
        | show_binary_log_status_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_binary_logs_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_binlog_events_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_character_set_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_collation_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_columns_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_count_errors_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_count_warnings_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_create_database_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_create_event_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_create_function_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_create_library_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_create_masking_policy_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_create_procedure_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_create_table_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_create_trigger_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_create_user_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_create_view_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_databases_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_engine_logs_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_engine_mutex_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_engine_status_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_engines_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_errors_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_events_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_function_code_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_function_status_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_grants_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_keys_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_library_status_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_open_tables_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_parse_tree_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_plugins_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_privileges_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_procedure_code_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_procedure_status_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_processlist_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_profile_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_profiles_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_relaylog_events_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_replica_status_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_replicas_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_status_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_table_status_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_tables_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_triggers_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_variables_stmt { $$ = Box::new(Statement::Show($1)); }
        | show_warnings_stmt { $$ = Box::new(Statement::Show($1)); }
        | shutdown_stmt
        | signal_stmt
        | start
        | start_replica_stmt
        | stop_replica_stmt
        | truncate_stmt
        | uninstall
        | unlock
        | update_stmt { $$ = Box::new(Statement::Update($1)); }
        | use
        | xa
        ;

deallocate:
          deallocate_or_drop PREPARE_SYM ident
          { $$ = Box::new(Statement::DeallocatePrepare { prepared_stmt_name: $3 }); }
        ;

deallocate_or_drop:
          DEALLOCATE_SYM
        | DROP
        ;

prepare:
          PREPARE_SYM ident FROM prepare_src
          {
            // There may be a password in the text.
            p.contains_plaintext_password = true;
            $$ = Box::new(Statement::Prepare { prepared_stmt_name: $2, code: $4 });
          }
        ;

prepare_src:
          TEXT_STRING_sys { $$ = PrepareSrc::Text($1); }
        | '@' ident_or_text { $$ = PrepareSrc::Variable($2); }
        ;

execute:
          EXECUTE_SYM ident {} execute_using
          { $$ = Box::new(Statement::Execute { prepared_stmt_name: $2, params: $4 }); }
        ;

execute_using:
          %empty { $$ = Vec::new(); }
        | USING execute_var_list { $$ = $2; }
        ;

execute_var_list:
          execute_var_list ',' execute_var_ident
          {
            $$ = $1;
            $$.push($3);
          }
        | execute_var_ident { $$ = vec![$1]; }
        ;

execute_var_ident:
          '@' ident_or_text { $$ = $2; }
        ;

help:
          HELP_SYM { p.not_in_stored_program("HELP")?; } ident_or_text
          { $$ = Box::new(Statement::Help { help_arg: $3 }); }
        ;

change_replication_stmt:
          CHANGE REPLICATION SOURCE_SYM TO_SYM {} source_defs opt_channel
          {
            let options = Box::new(std::mem::take(&mut p.mi));
            $$ = Box::new(Statement::ChangeReplicationSource { options, opt_channel_name: channel_name($7) });
          }
        | CHANGE REPLICATION FILTER_SYM {} filter_defs opt_channel
          { $$ = Box::new(Statement::ChangeReplicationFilter { filters: $5, opt_channel_name: channel_name($6) }); }
        ;

filter_defs:
          filter_def { $$ = vec![*$1]; }
        | filter_defs ',' filter_def
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

filter_def:
          REPLICATE_DO_DB EQ opt_filter_db_list { $$ = Box::new(ReplicationFilter::DoDb($3)); }
        | REPLICATE_IGNORE_DB EQ opt_filter_db_list { $$ = Box::new(ReplicationFilter::IgnoreDb($3)); }
        | REPLICATE_DO_TABLE EQ opt_filter_table_list { $$ = Box::new(ReplicationFilter::DoTable($3)); }
        | REPLICATE_IGNORE_TABLE EQ opt_filter_table_list { $$ = Box::new(ReplicationFilter::IgnoreTable($3)); }
        | REPLICATE_WILD_DO_TABLE EQ opt_filter_string_list { $$ = Box::new(ReplicationFilter::WildDoTable($3)); }
        | REPLICATE_WILD_IGNORE_TABLE EQ opt_filter_string_list
          { $$ = Box::new(ReplicationFilter::WildIgnoreTable($3)); }
        | REPLICATE_REWRITE_DB EQ opt_filter_db_pair_list { $$ = Box::new(ReplicationFilter::RewriteDb($3)); }
        ;

opt_filter_db_list:
          '(' ')' { $$ = Vec::new(); }
        | '(' filter_db_list ')' { $$ = $2; }
        ;

filter_db_list:
          filter_db_ident { $$ = vec![$1]; }
        | filter_db_list ',' filter_db_ident
          {
            $$ = $1;
            $$.push($3);
          }
        ;

filter_db_ident:
          ident
        ;

opt_filter_db_pair_list:
          '(' ')' { $$ = Vec::new(); }
        | '(' filter_db_pair_list ')' { $$ = $2; }
        ;

filter_db_pair_list:
          '(' filter_db_ident ',' filter_db_ident ')' { $$ = vec![($2, $4)]; }
        | filter_db_pair_list ',' '(' filter_db_ident ',' filter_db_ident ')'
          {
            $$ = $1;
            $$.push(($4, $6));
          }
        ;

opt_filter_table_list:
          '(' ')' { $$ = Vec::new(); }
        | '(' filter_table_list ')' { $$ = $2; }
        ;

filter_table_list:
          filter_table_ident { $$ = vec![$1]; }
        | filter_table_list ',' filter_table_ident
          {
            $$ = $1;
            $$.push($3);
          }
        ;

filter_table_ident:
          schema '.' ident { $$ = [&$1[..], b".", &$3].concat().into(); }
        ;

opt_filter_string_list:
          '(' ')' { $$ = Vec::new(); }
        | '(' filter_string_list ')' { $$ = $2; }
        ;

filter_string_list:
          filter_string { $$ = vec![$1]; }
        | filter_string_list ',' filter_string
          {
            $$ = $1;
            $$.push($3);
          }
        ;

filter_string:
          filter_wild_db_table_string
        ;

source_defs:
          source_def
        | source_defs ',' source_def
        ;

source_def:
          SOURCE_HOST_SYM EQ TEXT_STRING_sys_nonewline { p.mi.host = Some($3); }
        | NETWORK_NAMESPACE_SYM EQ TEXT_STRING_sys_nonewline { p.mi.network_namespace = Some($3); }
        | SOURCE_BIND_SYM EQ TEXT_STRING_sys_nonewline { p.mi.bind_addr = Some($3); }
        | SOURCE_USER_SYM EQ TEXT_STRING_sys_nonewline { p.mi.user = Some($3); }
        | SOURCE_PASSWORD_SYM EQ TEXT_STRING_sys_nonewline { p.source_password($3)?; }
        | SOURCE_PORT_SYM EQ ulong_num { p.mi.port = Some($3 as u32); }
        | SOURCE_CONNECT_RETRY_SYM EQ ulong_num { p.mi.connect_retry = Some($3 as u32); }
        | SOURCE_RETRY_COUNT_SYM EQ ulong_num { p.mi.retry_count = Some($3); }
        | SOURCE_DELAY_SYM EQ ulong_num { p.source_delay(@3, $3)?; }
        | SOURCE_SSL_SYM EQ ulong_num { p.mi.ssl = Some($3 != 0); }
        | SOURCE_SSL_CA_SYM EQ TEXT_STRING_sys_nonewline { p.mi.ssl_ca = Some($3); }
        | SOURCE_SSL_CAPATH_SYM EQ TEXT_STRING_sys_nonewline { p.mi.ssl_capath = Some($3); }
        | SOURCE_TLS_VERSION_SYM EQ TEXT_STRING_sys_nonewline { p.mi.tls_version = Some($3); }
        | SOURCE_TLS_CIPHERSUITES_SYM EQ source_tls_ciphersuites_def
        | SOURCE_SSL_CERT_SYM EQ TEXT_STRING_sys_nonewline { p.mi.ssl_cert = Some($3); }
        | SOURCE_SSL_CIPHER_SYM EQ TEXT_STRING_sys_nonewline { p.mi.ssl_cipher = Some($3); }
        | SOURCE_SSL_KEY_SYM EQ TEXT_STRING_sys_nonewline { p.mi.ssl_key = Some($3); }
        | SOURCE_SSL_VERIFY_SERVER_CERT_SYM EQ ulong_num { p.mi.ssl_verify_server_cert = Some($3 != 0); }
        | SOURCE_SSL_CRL_SYM EQ TEXT_STRING_sys_nonewline { p.mi.ssl_crl = Some($3); }
        | SOURCE_SSL_CRLPATH_SYM EQ TEXT_STRING_sys_nonewline { p.mi.ssl_crlpath = Some($3); }
        | SOURCE_PUBLIC_KEY_PATH_SYM EQ TEXT_STRING_sys_nonewline { p.mi.public_key_path = Some($3); }
        | GET_SOURCE_PUBLIC_KEY_SYM EQ ulong_num { p.mi.get_public_key = Some($3 != 0); }
        | SOURCE_HEARTBEAT_PERIOD_SYM EQ NUM_literal
          {
            let (PtExprKind::Int { num } | PtExprKind::Uint { num } | PtExprKind::Decimal { num } | PtExprKind::Float { num }) =
                &$3.kind
            else {
                unreachable!("NUM_literal is a number")
            };
            p.heartbeat_period(num)?;
          }
        | IGNORE_SERVER_IDS_SYM EQ '(' ignore_server_id_list ')' { p.mi.repl_ignore_server_ids = Some($4); }
        | SOURCE_COMPRESSION_ALGORITHM_SYM EQ TEXT_STRING_sys { p.mi.compression_algorithm = Some($3); }
        | SOURCE_ZSTD_COMPRESSION_LEVEL_SYM EQ ulong_num { p.mi.zstd_compression_level = Some($3 as u32); }
        | SOURCE_AUTO_POSITION_SYM EQ ulong_num { p.mi.auto_position = Some($3 != 0); }
        | PRIVILEGE_CHECKS_USER_SYM EQ privilege_check_def
        | REQUIRE_ROW_FORMAT_SYM EQ ulong_num
          {
            p.mi.require_row_format = match $3 {
                0 => Some(false),
                1 => Some(true),
                _ => return Err(reported!(ER_REQUIRE_ROW_FORMAT_INVALID_VALUE, p.lip.raw(@3.raw)).into()),
            };
          }
        | REQUIRE_TABLE_PRIMARY_KEY_CHECK_SYM EQ table_primary_key_check_def
        | SOURCE_CONNECTION_AUTO_FAILOVER_SYM EQ real_ulong_num
          { p.mi.source_connection_auto_failover = p.zero_or_one(@3, $3, None)?; }
        | ASSIGN_GTIDS_TO_ANONYMOUS_TRANSACTIONS_SYM EQ assign_gtids_to_anonymous_transactions_def
        | GTID_ONLY_SYM EQ real_ulong_num
          {
            let text = "You have an error in your CHANGE REPLICATION SOURCE syntax; GTID_ONLY only accepts values 0 or 1";
            p.mi.gtid_only = p.zero_or_one(@3, $3, Some(text))?;
          }
        | source_file_def
        ;

ignore_server_id_list:
          %empty { $$ = Vec::new(); }
        | ignore_server_id { $$ = vec![$1]; }
        | ignore_server_id_list ',' ignore_server_id
          {
            $$ = $1;
            $$.push($3);
          }
        ;

ignore_server_id:
          ulong_num
        ;

privilege_check_def:
          user_ident_or_text { p.mi.privilege_checks_user = Some($1.user.zip($1.host)); }
        | NULL_SYM { p.mi.privilege_checks_user = Some(None); }
        ;

table_primary_key_check_def:
          STREAM_SYM { p.mi.require_table_primary_key_check = Some(PrimaryKeyCheck::Stream); }
        | ON_SYM { p.mi.require_table_primary_key_check = Some(PrimaryKeyCheck::On); }
        | OFF_SYM { p.mi.require_table_primary_key_check = Some(PrimaryKeyCheck::Off); }
        | GENERATE_SYM { p.mi.require_table_primary_key_check = Some(PrimaryKeyCheck::Generate); }
        ;

assign_gtids_to_anonymous_transactions_def:
          OFF_SYM { p.mi.assign_gtids_to_anonymous_transactions = Some(AnonymousToGtid::Off); }
        | LOCAL_SYM { p.mi.assign_gtids_to_anonymous_transactions = Some(AnonymousToGtid::Local); }
        | TEXT_STRING
          {
            if !is_uuid(&$1) {
                return Err(reported!(ER_WRONG_VALUE, "UUID", c_str(&$1)).into());
            }
            p.mi.assign_gtids_to_anonymous_transactions = Some(AnonymousToGtid::Uuid($1));
          }
        ;

source_tls_ciphersuites_def:
          TEXT_STRING_sys_nonewline { p.mi.tls_ciphersuites = Some(Some($1)); }
        | NULL_SYM { p.mi.tls_ciphersuites = Some(None); }
        ;

source_file_def:
          SOURCE_LOG_FILE_SYM EQ TEXT_STRING_sys_nonewline { p.mi.log_file_name = Some($3); }
        | SOURCE_LOG_POS_SYM EQ ulonglong_num { p.mi.pos = Some($3.max(BIN_LOG_HEADER_SIZE)); }
        | RELAY_LOG_FILE_SYM EQ TEXT_STRING_sys_nonewline { p.mi.relay_log_name = Some($3); }
        | RELAY_LOG_POS_SYM EQ ulong_num { p.mi.relay_log_pos = Some($3.max(BIN_LOG_HEADER_SIZE)); }
        ;

opt_channel:
          %empty { $$ = None; }
        | FOR_SYM CHANNEL_SYM TEXT_STRING_sys_nonewline { $$ = Some($3); }
        ;

create_table_stmt:
          CREATE opt_temporary_or_external TABLE_SYM opt_if_not_exists table_ident '(' table_element_list ')' opt_create_table_options_etc
          {
            let mut elements = $9;
            elements.opt_table_element_list = Some($7);
            elements.columns_end_pos = @8;
            $$ = p.create_table(@$, $2, $4, *$5, CreateTableDefinition::Elements(elements));
          }
        | CREATE opt_temporary_or_external TABLE_SYM opt_if_not_exists table_ident opt_create_table_options_etc
          { $$ = p.create_table(@$, $2, $4, *$5, CreateTableDefinition::Elements($6)); }
        | CREATE opt_temporary_or_external TABLE_SYM opt_if_not_exists table_ident LIKE table_ident
          { $$ = p.create_table(@$, $2, $4, *$5, CreateTableDefinition::Like(*$7)); }
        | CREATE opt_temporary_or_external TABLE_SYM opt_if_not_exists table_ident '(' LIKE table_ident ')'
          { $$ = p.create_table(@$, $2, $4, *$5, CreateTableDefinition::Like(*$8)); }
        ;

create_role_stmt:
          CREATE ROLE_SYM opt_if_not_exists role_list
          { $$ = Box::new(Statement::CreateRole { if_not_exists: $3, roles: $4 }); }
        ;

create_resource_group_stmt:
          CREATE RESOURCE_SYM GROUP_SYM ident TYPE_SYM opt_equal resource_group_types opt_resource_group_vcpu_list opt_resource_group_priority opt_resource_group_enable_disable
          {
            let group = ResourceGroup { name: $4, cpu_list: $8, priority: $9, enabled: $10 };
            $$ = Box::new(Statement::CreateResourceGroup { group: Box::new(group), is_system: $7 });
          }
        ;

create:
          CREATE DATABASE opt_if_not_exists ident {} opt_create_database_options
          { $$ = Box::new(Statement::CreateDatabase { if_not_exists: $3, name: $4, options: $6 }); }
        | CREATE view_or_trigger_or_sp_or_event { $$ = $2; }
        | CREATE USER opt_if_not_exists create_user_list default_role_clause require_clause connect_options opt_account_lock_password_expire_options opt_user_attribute
          {
            $$ = Box::new(Statement::CreateUser(Box::new(UserStatement {
                if_exists: $3,
                users: $4,
                default_roles: $5,
                require: *$6,
                mqh: *$7,
                alter_password: *$8,
                attribute: $9,
            })));
          }
        | CREATE LOGFILE_SYM GROUP_SYM ident ADD lg_undofile opt_logfile_group_options
          {
            let options = tablespace_options($7)?;
            let create = TablespaceStatement::CreateLogfileGroup { name: $4, undofile: $6, options };
            $$ = Box::new(Statement::Tablespace(Box::new(create)));
          }
        | CREATE TABLESPACE_SYM ident opt_ts_datafile_name opt_logfile_group_name opt_tablespace_options
          {
            let options = tablespace_options($6)?;
            let create = TablespaceStatement::Create { name: $3, datafile: $4, logfile_group: $5, options };
            $$ = Box::new(Statement::Tablespace(Box::new(create)));
          }
        | CREATE UNDO_SYM TABLESPACE_SYM ident ADD ts_datafile opt_undo_tablespace_options
          {
            let create = TablespaceStatement::CreateUndo { name: $4, datafile: $6, options: tablespace_options($7)? };
            $$ = Box::new(Statement::Tablespace(Box::new(create)));
          }
        | CREATE SERVER_SYM ident_or_text FOREIGN DATA_SYM WRAPPER_SYM ident_or_text OPTIONS_SYM '(' server_options_list ')'
          {
            if $3.is_empty() {
                return Err(reported!(ER_WRONG_VALUE, "server name", "").into());
            }
            let options = ServerOptions { server_name: $3, scheme: Some($7), ..std::mem::take(&mut p.server_options) };
            $$ = Box::new(Statement::CreateServer(Box::new(options)));
          }
        ;

create_srs_stmt:
          CREATE OR_SYM REPLACE_SYM SPATIAL_SYM REFERENCE_SYM SYSTEM_SYM real_ulonglong_num srs_attributes
          {
            let create = CreateSrs { srid: $7, attributes: *$8, or_replace: true, if_not_exists: false };
            $$ = Box::new(Statement::CreateSrs(Box::new(create)));
          }
        | CREATE SPATIAL_SYM REFERENCE_SYM SYSTEM_SYM opt_if_not_exists real_ulonglong_num srs_attributes
          {
            let create = CreateSrs { srid: $6, attributes: *$7, or_replace: false, if_not_exists: $5 };
            $$ = Box::new(Statement::CreateSrs(Box::new(create)));
          }
        ;

srs_attributes:
          %empty { $$ = Box::default(); }
        | srs_attributes NAME_SYM TEXT_STRING_sys_nonewline
          {
            $$ = $1;
            srs_attribute(&mut $$.srs_name, $3, "NAME")?;
          }
        | srs_attributes DEFINITION_SYM TEXT_STRING_sys_nonewline
          {
            $$ = $1;
            srs_attribute(&mut $$.definition, $3, "DEFINITION")?;
          }
        | srs_attributes ORGANIZATION_SYM TEXT_STRING_sys_nonewline IDENTIFIED_SYM BY real_ulonglong_num
          {
            $$ = $1;
            srs_attribute(&mut $$.organization, $3, "ORGANIZATION")?;
            $$.organization_coordsys_id = $6;
          }
        | srs_attributes DESCRIPTION_SYM TEXT_STRING_sys_nonewline
          {
            $$ = $1;
            srs_attribute(&mut $$.description, $3, "DESCRIPTION")?;
          }
        ;

default_role_clause:
          %empty { $$ = Vec::new(); }
        | DEFAULT_SYM ROLE_SYM role_list { $$ = $3; }
        ;

create_index_stmt:
          CREATE opt_unique INDEX_SYM ident opt_index_type_clause ON_SYM table_ident '(' key_list_with_expression ')' opt_index_options opt_index_lock_and_algorithm
          {
            $$ = Box::new(PtCreateIndexStmt {
                pos: @$,
                keytype: $2,
                name: $4,
                type_: $5,
                table_ident: *$7,
                columns: $9,
                options: $11,
                flags: $12,
            });
          }
        | CREATE FULLTEXT_SYM INDEX_SYM ident ON_SYM table_ident '(' key_list_with_expression ')' opt_fulltext_index_options opt_index_lock_and_algorithm
          {
            $$ = Box::new(PtCreateIndexStmt {
                pos: @$,
                keytype: KeyType::Fulltext,
                name: $4,
                type_: None,
                table_ident: *$6,
                columns: $8,
                options: $10,
                flags: $11,
            });
          }
        | CREATE SPATIAL_SYM INDEX_SYM ident ON_SYM table_ident '(' key_list_with_expression ')' opt_spatial_index_options opt_index_lock_and_algorithm
          {
            $$ = Box::new(PtCreateIndexStmt {
                pos: @$,
                keytype: KeyType::Spatial,
                name: $4,
                type_: None,
                table_ident: *$6,
                columns: $8,
                options: $10,
                flags: $11,
            });
          }
        ;

server_options_list:
          server_option
        | server_options_list ',' server_option
        ;

server_option:
          USER TEXT_STRING_sys { p.server_options.username = Some($2); }
        | HOST_SYM TEXT_STRING_sys { p.server_options.host = Some($2); }
        | DATABASE TEXT_STRING_sys { p.server_options.db = Some($2); }
        | OWNER_SYM TEXT_STRING_sys { p.server_options.owner = Some($2); }
        | PASSWORD TEXT_STRING_sys
          {
            p.server_options.password = Some($2);
            p.contains_plaintext_password = true;
          }
        | SOCKET_SYM TEXT_STRING_sys { p.server_options.socket = Some($2); }
        | PORT_SYM ulong_num { p.server_options.port = Some($2); }
        ;

event_tail:
          EVENT_SYM opt_if_not_exists sp_name {} ON_SYM SCHEDULE_SYM ev_schedule_time opt_ev_on_completion opt_ev_status opt_ev_comment DO_SYM ev_sql_stmt
          {
            let (definer, body) = *$12;
            $$ = Box::new(Statement::Event(Box::new(EventStatement {
                is_alter: false,
                definer,
                if_not_exists: $2,
                name: $3,
                schedule: Some($7),
                on_completion_preserve: $8,
                rename_to: None,
                status: $9,
                comment: $10,
                body: Some(Box::new(body)),
                definition_begin: @1.cpp.start,
            })));
          }
        ;

ev_schedule_time:
          EVERY_SYM expr interval { p.raise_deferred()?; } ev_starts ev_ends
          { $$ = Box::new(EventSchedule::Every { expression: $2, interval: $3, starts: $5, ends: $6 }); }
        | AT_SYM expr
          {
            p.raise_deferred()?;
            $$ = Box::new(EventSchedule::At($2));
          }
        ;

opt_ev_status:
          %empty { $$ = None; }
        | ENABLE_SYM { $$ = Some(EventStatus::Enabled); }
        | DISABLE_SYM ON_SYM SLAVE
          {
            p.lip.push_deprecated_warn(
                "<CREATE|ALTER> EVENT ... DISABLE ON SLAVE",
                "<CREATE|ALTER> EVENT ... DISABLE ON REPLICA",
            );
            $$ = Some(EventStatus::ReplicaSideDisabled);
          }
        | DISABLE_SYM ON_SYM REPLICA_SYM { $$ = Some(EventStatus::ReplicaSideDisabled); }
        | DISABLE_SYM { $$ = Some(EventStatus::Disabled); }
        ;

ev_starts:
          %empty { $$ = None; }
        | STARTS_SYM expr
          {
            p.raise_deferred()?;
            $$ = Some($2);
          }
        ;

ev_ends:
          %empty { $$ = None; }
        | ENDS_SYM expr
          {
            p.raise_deferred()?;
            $$ = Some($2);
          }
        ;

opt_ev_on_completion:
          %empty { $$ = None; }
        | ev_on_completion { $$ = Some($1); }
        ;

ev_on_completion:
          ON_SYM COMPLETION_SYM PRESERVE_SYM { $$ = true; }
        | ON_SYM COMPLETION_SYM NOT_SYM PRESERVE_SYM { $$ = false; }
        ;

opt_ev_comment:
          %empty { $$ = None; }
        | COMMENT_SYM TEXT_STRING_sys { $$ = Some($2); }
        ;

ev_sql_stmt:
          { p.start_event_body(@$.cpp.start)?; } ev_sql_stmt_inner
          {
            let body = p.sp_finish_parsing();
            $$ = Box::new((p.take_sp().definer, body));
          }
        ;

ev_sql_stmt_inner:
          sp_proc_stmt_statement
        | sp_proc_stmt_return
        | sp_proc_stmt_if
        | case_stmt_specification
        | sp_labeled_block
        | sp_unlabeled_block
        | sp_labeled_control
        | sp_proc_stmt_unlabeled
        | sp_proc_stmt_leave
        | sp_proc_stmt_iterate
        | sp_proc_stmt_open
        | sp_proc_stmt_fetch
        | sp_proc_stmt_close
        ;

sp_name:
          ident '.' ident { $$ = p.sp_name(Some($1), $3)?; }
        | ident { $$ = p.sp_name(None, $1)?; }
        ;

sp_a_chistics:
          %empty { $$ = Box::default(); }
        | sp_a_chistics sp_a_chistic
          {
            $$ = $1;
            p.add_chistic(&mut $$, @2, *$2)?;
          }
        ;

sp_c_chistics:
          %empty { $$ = Box::default(); }
        | sp_c_chistics sp_c_chistic
          {
            $$ = $1;
            p.add_chistic(&mut $$, @2, *$2)?;
          }
        ;

sp_chistic:
          COMMENT_SYM TEXT_STRING_sys { $$ = Box::new(SpChistic::Comment($2)); }
        | LANGUAGE_SYM SQL_SYM { $$ = Box::new(SpChistic::Language("SQL".into())); }
        | LANGUAGE_SYM ident { $$ = Box::new(SpChistic::Language($2)); }
        | NO_SYM SQL_SYM { $$ = Box::new(SpChistic::DataAccess(SpDataAccess::NoSql)); }
        | CONTAINS_SYM SQL_SYM { $$ = Box::new(SpChistic::DataAccess(SpDataAccess::ContainsSql)); }
        | READS_SYM SQL_SYM DATA_SYM { $$ = Box::new(SpChistic::DataAccess(SpDataAccess::ReadsSqlData)); }
        | MODIFIES_SYM SQL_SYM DATA_SYM { $$ = Box::new(SpChistic::DataAccess(SpDataAccess::ModifiesSqlData)); }
        | sp_suid { $$ = Box::new(SpChistic::Suid($1)); }
        | USING '(' library_list ')' { $$ = Box::new(SpChistic::Using($3)); }
        ;

sp_a_chistic:
          sp_chistic
        | USING '(' ')' { $$ = Box::new(SpChistic::Using(Vec::new())); }
        ;

sp_c_chistic:
          sp_chistic
        | DETERMINISTIC_SYM { $$ = Box::new(SpChistic::Deterministic(true)); }
        | not DETERMINISTIC_SYM { $$ = Box::new(SpChistic::Deterministic(false)); }
        ;

library_list:
          library_list ',' library_name
          {
            $$ = $1;
            $$.push(*$3);
          }
        | library_name { $$ = vec![*$1]; }
        ;

library_name:
          sp_name opt_library_alias { $$ = Box::new(LibraryWithAlias { name: *$1, alias: $2 }); }
        ;

opt_library_alias:
          %empty { $$ = None; }
        | AS ident { $$ = Some($2); }
        | ident { $$ = Some($1); }
        ;

sp_suid:
          SQL_SYM SECURITY_SYM DEFINER_SYM { $$ = true; }
        | SQL_SYM SECURITY_SYM INVOKER_SYM { $$ = false; }
        ;

call_stmt:
          CALL_SYM sp_name opt_paren_expr_list { $$ = Box::new(Statement::Call { proc_name: $2, opt_expr_list: $3 }); }
        ;

opt_paren_expr_list:
          %empty { $$ = Args::new(); }
        | '(' opt_expr_list ')' { $$ = $2; }
        ;

sp_fdparam_list:
          %empty
        | sp_fdparams
        ;

sp_fdparams:
          sp_fdparams ',' sp_fdparam
        | sp_fdparam
        ;

sp_fdparam:
          ident type opt_collate { p.sp_param(SpVariableMode::In, $1, $2, $3)?; }
        ;

sp_pdparam_list:
          %empty
        | sp_pdparams
        ;

sp_pdparams:
          sp_pdparams ',' sp_pdparam
        | sp_pdparam
        ;

sp_pdparam:
          sp_opt_inout ident type opt_collate { p.sp_param($1, $2, $3, $4)?; }
        ;

sp_opt_inout:
          %empty { $$ = SpVariableMode::In; }
        | IN_SYM { $$ = SpVariableMode::In; }
        | OUT_SYM { $$ = SpVariableMode::Out; }
        | INOUT_SYM { $$ = SpVariableMode::Inout; }
        ;

sp_proc_stmts:
          %empty
        | sp_proc_stmts sp_proc_stmt ';'
        ;

sp_proc_stmts1:
          sp_proc_stmt ';'
        | sp_proc_stmts1 sp_proc_stmt ';'
        ;

sp_decls:
          %empty { $$ = SpDecls::default(); }
        | sp_decls sp_decl ';' { $$ = $1.and($2)?; }
        ;

sp_decl:
          DECLARE_SYM sp_decl_idents type opt_collate sp_opt_default { $$ = p.sp_decl_vars($2, $3, $4, $5)?; }
        | DECLARE_SYM ident CONDITION_SYM FOR_SYM sp_cond { $$ = p.sp_decl_condition($2, $5)?; }
        | DECLARE_SYM sp_handler_type HANDLER_SYM FOR_SYM { p.begin_handler(*$2); } sp_hcond_list sp_proc_stmt
          { $$ = p.end_handler($2); }
        | DECLARE_SYM ident CURSOR_SYM FOR_SYM { p.reset_lex(); } select_stmt
          {
            let query = SymbolLocation { start: @4.raw.end, end: @6.raw.end };
            $$ = p.sp_decl_cursor($2, $6, query)?;
          }
        ;

sp_handler_type:
          EXIT_SYM { $$ = false; }
        | CONTINUE_SYM { $$ = true; }
        ;

sp_hcond_list:
          sp_hcond_element
        | sp_hcond_list ',' sp_hcond_element
        ;

sp_hcond_element:
          sp_hcond { p.sp_hcond_element($1)?; }
        ;

sp_cond:
          ulong_num
          {
            if $1 == 0 {
                return Err(reported!(ER_WRONG_VALUE, "CONDITION", "0").into());
            }
            $$ = SpConditionValue::ErrorCode($1 as u32);
          }
        | sqlstate
        ;

sqlstate:
          SQLSTATE_SYM opt_value TEXT_STRING_literal { $$ = sqlstate(&$3)?; }
        ;

opt_value:
          %empty
        | VALUE_SYM
        ;

sp_hcond:
          sp_cond
        | ident { $$ = p.sp_condition(&$1)?; }
        | SQLWARNING_SYM { $$ = SpConditionValue::Warning; }
        | not FOUND_SYM { $$ = SpConditionValue::NotFound; }
        | SQLEXCEPTION_SYM { $$ = SpConditionValue::Exception; }
        ;

signal_stmt:
          SIGNAL_SYM signal_value opt_set_signal_information
          {
            let signal = SignalStatement { is_resignal: false, condition: Some($2), set: $3 };
            $$ = Box::new(Statement::Signal(Box::new(signal)));
          }
        ;

signal_value:
          ident { $$ = p.signal_condition(&$1)?; }
        | sqlstate
        ;

opt_signal_value:
          %empty { $$ = None; }
        | signal_value { $$ = Some($1); }
        ;

opt_set_signal_information:
          %empty { $$ = Vec::new(); }
        | SET_SYM signal_information_item_list { $$ = $2; }
        ;

signal_information_item_list:
          signal_condition_information_item_name EQ signal_allowed_expr { $$ = vec![($1, $3)]; }
        | signal_information_item_list ',' signal_condition_information_item_name EQ signal_allowed_expr
          {
            $$ = $1;
            if $$.iter().any(|item| item.0 == $3) {
                return Err(reported!(ER_DUP_SIGNAL_SET, $3.name()).into());
            }
            $$.push(($3, $5));
          }
        ;

signal_allowed_expr:
          literal_or_null
          {
            p.raise_deferred()?;
            $$ = $1;
          }
        | rvalue_system_or_user_variable
          {
            p.raise_deferred()?;
            $$ = $1;
          }
        | simple_ident
          {
            p.raise_deferred()?;
            $$ = $1;
          }
        ;

signal_condition_information_item_name:
          CLASS_ORIGIN_SYM { $$ = ConditionItemName::ClassOrigin; }
        | SUBCLASS_ORIGIN_SYM { $$ = ConditionItemName::SubclassOrigin; }
        | CONSTRAINT_CATALOG_SYM { $$ = ConditionItemName::ConstraintCatalog; }
        | CONSTRAINT_SCHEMA_SYM { $$ = ConditionItemName::ConstraintSchema; }
        | CONSTRAINT_NAME_SYM { $$ = ConditionItemName::ConstraintName; }
        | CATALOG_NAME_SYM { $$ = ConditionItemName::CatalogName; }
        | SCHEMA_NAME_SYM { $$ = ConditionItemName::SchemaName; }
        | TABLE_NAME_SYM { $$ = ConditionItemName::TableName; }
        | COLUMN_NAME_SYM { $$ = ConditionItemName::ColumnName; }
        | CURSOR_NAME_SYM { $$ = ConditionItemName::CursorName; }
        | MESSAGE_TEXT_SYM { $$ = ConditionItemName::MessageText; }
        | MYSQL_ERRNO_SYM { $$ = ConditionItemName::MysqlErrno; }
        ;

resignal_stmt:
          RESIGNAL_SYM opt_signal_value opt_set_signal_information
          {
            let signal = SignalStatement { is_resignal: true, condition: $2, set: $3 };
            $$ = Box::new(Statement::Signal(Box::new(signal)));
          }
        ;

get_diagnostics:
          GET_SYM which_area DIAGNOSTICS_SYM diagnostics_information
          { $$ = Box::new(Statement::GetDiagnostics(Box::new(GetDiagnostics { is_stacked: $2, information: *$4 }))); }
        ;

which_area:
          %empty { $$ = false; }
        | CURRENT_SYM { $$ = false; }
        | STACKED_SYM { $$ = true; }
        ;

diagnostics_information:
          statement_information { $$ = Box::new(DiagnosticsInformation::Statement($1)); }
        | CONDITION_SYM condition_number condition_information
          { $$ = Box::new(DiagnosticsInformation::Condition { number: $2, items: $3 }); }
        ;

statement_information:
          statement_information_item { $$ = vec![*$1]; }
        | statement_information ',' statement_information_item
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

statement_information_item:
          simple_target_specification EQ statement_information_item_name { $$ = Box::new((*$1, $3)); }
        ;

simple_target_specification:
          ident { $$ = Box::new(DiagnosticsTarget::SpVar(p.sp_variable(&$1)?)); }
        | '@' ident_or_text { $$ = Box::new(DiagnosticsTarget::UserVar($2)); }
        ;

statement_information_item_name:
          NUMBER_SYM { $$ = false; }
        | ROW_COUNT_SYM { $$ = true; }
        ;

condition_number:
          signal_allowed_expr
        ;

condition_information:
          condition_information_item { $$ = vec![*$1]; }
        | condition_information ',' condition_information_item
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

condition_information_item:
          simple_target_specification EQ condition_information_item_name { $$ = Box::new((*$1, $3)); }
        ;

condition_information_item_name:
          CLASS_ORIGIN_SYM { $$ = ConditionItemName::ClassOrigin; }
        | SUBCLASS_ORIGIN_SYM { $$ = ConditionItemName::SubclassOrigin; }
        | CONSTRAINT_CATALOG_SYM { $$ = ConditionItemName::ConstraintCatalog; }
        | CONSTRAINT_SCHEMA_SYM { $$ = ConditionItemName::ConstraintSchema; }
        | CONSTRAINT_NAME_SYM { $$ = ConditionItemName::ConstraintName; }
        | CATALOG_NAME_SYM { $$ = ConditionItemName::CatalogName; }
        | SCHEMA_NAME_SYM { $$ = ConditionItemName::SchemaName; }
        | TABLE_NAME_SYM { $$ = ConditionItemName::TableName; }
        | COLUMN_NAME_SYM { $$ = ConditionItemName::ColumnName; }
        | CURSOR_NAME_SYM { $$ = ConditionItemName::CursorName; }
        | MESSAGE_TEXT_SYM { $$ = ConditionItemName::MessageText; }
        | MYSQL_ERRNO_SYM { $$ = ConditionItemName::MysqlErrno; }
        | RETURNED_SQLSTATE_SYM { $$ = ConditionItemName::ReturnedSqlstate; }
        ;

sp_decl_idents:
          ident
          {
            p.sp_decl_ident(&$1)?;
            $$ = 1;
          }
        | sp_decl_idents ',' ident
          {
            p.sp_decl_ident(&$3)?;
            $$ = $1 + 1;
          }
        ;

sp_opt_default:
          %empty { $$ = None; }
        | DEFAULT_SYM expr { $$ = Some(Box::new(sp_expr(@1, @2, $2))); }
        ;

sp_proc_stmt:
          sp_proc_stmt_statement
        | sp_proc_stmt_return
        | sp_proc_stmt_if
        | case_stmt_specification
        | sp_labeled_block
        | sp_unlabeled_block
        | sp_labeled_control
        | sp_proc_stmt_unlabeled
        | sp_proc_stmt_leave
        | sp_proc_stmt_iterate
        | sp_proc_stmt_open
        | sp_proc_stmt_fetch
        | sp_proc_stmt_close
        ;

sp_proc_stmt_if:
          IF { p.new_cont_backpatch(); } sp_if END IF { p.do_cont_backpatch(); }
        ;

sp_proc_stmt_statement:
          { p.reset_lex(); } simple_statement { p.sp_statement(@2, $2)?; }
        ;

sp_proc_stmt_return:
          RETURN_SYM { p.reset_lex(); } expr { p.sp_return(sp_expr(@1, @3, $3))?; }
        ;

sp_proc_stmt_unlabeled:
          { p.push_secret_label(SpLabelType::Implicit); } sp_unlabeled_control { p.pop_label(None)?; }
        ;

sp_proc_stmt_leave:
          LEAVE_SYM label_ident { p.leave_or_iterate(&$2, false)?; }
        ;

sp_proc_stmt_iterate:
          ITERATE_SYM label_ident { p.leave_or_iterate(&$2, true)?; }
        ;

sp_proc_stmt_open:
          OPEN_SYM ident
          {
            let cursor_idx = p.cursor(&$2)?;
            p.sp().add_instr(SpInstrKind::Copen { cursor_idx });
          }
        ;

sp_proc_stmt_fetch:
          FETCH_SYM sp_opt_fetch_noise ident INTO { p.cursor(&$3)?; } sp_fetch_list
          {
            let (cursor_idx, vars) = (p.cursor(&$3)?, $6);
            p.sp().add_instr(SpInstrKind::Cfetch { cursor_idx, vars });
          }
        ;

sp_proc_stmt_close:
          CLOSE_SYM ident
          {
            let cursor_idx = p.cursor(&$2)?;
            p.sp().add_instr(SpInstrKind::Cclose { cursor_idx });
          }
        ;

sp_opt_fetch_noise:
          %empty
        | NEXT_SYM FROM
        | FROM
        ;

sp_fetch_list:
          ident { $$ = vec![p.sp_variable(&$1)?]; }
        | sp_fetch_list ',' ident
          {
            let offset = p.sp_variable(&$3)?;
            $$ = $1;
            $$.push(offset);
          }
        ;

sp_if:
          { p.reset_lex(); } expr { p.if_condition(sp_expr(@1, @2, $<take>2))?; } THEN_SYM sp_proc_stmts1 { p.if_then(); } sp_elseifs
          { p.end_else(); }
        ;

sp_elseifs:
          %empty
        | ELSEIF_SYM sp_if
        | ELSE sp_proc_stmts1
        ;

case_stmt_specification:
          simple_case_stmt
        | searched_case_stmt
        ;

simple_case_stmt:
          CASE_SYM {
            p.begin_case();
            p.reset_lex();
          } expr { p.case_expr(sp_expr(@1, @3, $<take>3))?; } simple_when_clause_list else_clause_opt END CASE_SYM
          { p.end_case(true); }
        ;

searched_case_stmt:
          CASE_SYM { p.begin_case(); } searched_when_clause_list else_clause_opt END CASE_SYM { p.end_case(false); }
        ;

simple_when_clause_list:
          simple_when_clause
        | simple_when_clause_list simple_when_clause
        ;

searched_when_clause_list:
          searched_when_clause
        | searched_when_clause_list searched_when_clause
        ;

simple_when_clause:
          WHEN_SYM { p.reset_lex(); } expr { p.case_when(sp_expr(@1, @3, $<take>3), true)?; } THEN_SYM sp_proc_stmts1
          { p.case_then(); }
        ;

searched_when_clause:
          WHEN_SYM { p.reset_lex(); } expr { p.case_when(sp_expr(@1, @3, $<take>3), false)?; } THEN_SYM sp_proc_stmts1
          { p.case_then(); }
        ;

else_clause_opt:
          %empty { p.case_not_found(); }
        | ELSE sp_proc_stmts1
        ;

sp_labeled_control:
          label_ident ':' { p.push_label(&$1, SpLabelType::Iteration)?; } sp_unlabeled_control sp_opt_label
          { p.pop_label($5)?; }
        ;

sp_opt_label:
          %empty { $$ = None; }
        | label_ident { $$ = Some($1); }
        ;

sp_labeled_block:
          label_ident ':' { p.push_label(&$1, SpLabelType::Begin)?; } sp_block_content sp_opt_label
          { p.pop_label($5)?; }
        ;

sp_unlabeled_block:
          { p.push_secret_label(SpLabelType::Begin); } sp_block_content { p.pop_label(None)?; }
        ;

sp_block_content:
          BEGIN_SYM { p.begin_block(); } sp_decls sp_proc_stmts END { p.end_block($3); }
        ;

sp_unlabeled_control:
          LOOP_SYM sp_proc_stmts1 END LOOP_SYM { p.loop_back(); }
        | WHILE_SYM { p.reset_lex(); } expr { p.while_condition(sp_expr(@1, @3, $<take>3))?; } DO_SYM sp_proc_stmts1 END WHILE_SYM
          {
            p.loop_back();
            p.do_cont_backpatch();
          }
        | REPEAT_SYM sp_proc_stmts1 UNTIL_SYM { p.reset_lex(); } expr { p.until_condition(sp_expr(@3, @5, $<take>5))?; } END REPEAT_SYM
        ;

trg_action_time:
          BEFORE_SYM { $$ = true; }
        | AFTER_SYM { $$ = false; }
        ;

trg_event:
          INSERT_SYM { $$ = TriggerEvent::Insert; }
        | UPDATE_SYM { $$ = TriggerEvent::Update; }
        | DELETE_SYM { $$ = TriggerEvent::Delete; }
        ;

opt_ts_datafile_name:
          %empty { $$ = None; }
        | ADD ts_datafile { $$ = Some($2); }
        ;

opt_logfile_group_name:
          %empty { $$ = None; }
        | USE_SYM LOGFILE_SYM GROUP_SYM ident { $$ = Some($4); }
        ;

opt_tablespace_options:
          %empty { $$ = Vec::new(); }
        | tablespace_option_list
        ;

tablespace_option_list:
          tablespace_option { $$ = vec![$1]; }
        | tablespace_option_list opt_comma tablespace_option
          {
            $$ = $1;
            $$.push($3);
          }
        ;

tablespace_option:
          ts_option_initial_size
        | ts_option_autoextend_size
        | ts_option_max_size
        | ts_option_extent_size
        | ts_option_nodegroup
        | ts_option_engine
        | ts_option_wait
        | ts_option_comment
        | ts_option_file_block_size
        | ts_option_encryption
        | ts_option_engine_attribute
        ;

opt_alter_tablespace_options:
          %empty { $$ = Vec::new(); }
        | alter_tablespace_option_list
        ;

alter_tablespace_option_list:
          alter_tablespace_option { $$ = vec![$1]; }
        | alter_tablespace_option_list opt_comma alter_tablespace_option
          {
            $$ = $1;
            $$.push($3);
          }
        ;

alter_tablespace_option:
          ts_option_initial_size
        | ts_option_autoextend_size
        | ts_option_max_size
        | ts_option_engine
        | ts_option_wait
        | ts_option_encryption
        | ts_option_engine_attribute
        ;

opt_undo_tablespace_options:
          %empty { $$ = Vec::new(); }
        | undo_tablespace_option_list
        ;

undo_tablespace_option_list:
          undo_tablespace_option { $$ = vec![$1]; }
        | undo_tablespace_option_list opt_comma undo_tablespace_option
          {
            $$ = $1;
            $$.push($3);
          }
        ;

undo_tablespace_option:
          ts_option_engine
        ;

opt_logfile_group_options:
          %empty { $$ = Vec::new(); }
        | logfile_group_option_list
        ;

logfile_group_option_list:
          logfile_group_option { $$ = vec![$1]; }
        | logfile_group_option_list opt_comma logfile_group_option
          {
            $$ = $1;
            $$.push($3);
          }
        ;

logfile_group_option:
          ts_option_initial_size
        | ts_option_undo_buffer_size
        | ts_option_redo_buffer_size
        | ts_option_nodegroup
        | ts_option_engine
        | ts_option_wait
        | ts_option_comment
        ;

opt_alter_logfile_group_options:
          %empty { $$ = Vec::new(); }
        | alter_logfile_group_option_list
        ;

alter_logfile_group_option_list:
          alter_logfile_group_option { $$ = vec![$1]; }
        | alter_logfile_group_option_list opt_comma alter_logfile_group_option
          {
            $$ = $1;
            $$.push($3);
          }
        ;

alter_logfile_group_option:
          ts_option_initial_size
        | ts_option_engine
        | ts_option_wait
        ;

ts_datafile:
          DATAFILE_SYM TEXT_STRING_sys { $$ = $2; }
        ;

undo_tablespace_state:
          ACTIVE_SYM { $$ = true; }
        | INACTIVE_SYM { $$ = false; }
        ;

lg_undofile:
          UNDOFILE_SYM TEXT_STRING_sys { $$ = $2; }
        ;

ts_option_initial_size:
          INITIAL_SIZE_SYM opt_equal size_number { $$ = TablespaceOption::InitialSize($3); }
        ;

ts_option_autoextend_size:
          option_autoextend_size { $$ = TablespaceOption::AutoextendSize($1); }
        ;

option_autoextend_size:
          AUTOEXTEND_SIZE_SYM opt_equal size_number { $$ = $3; }
        ;

ts_option_max_size:
          MAX_SIZE_SYM opt_equal size_number { $$ = TablespaceOption::MaxSize($3); }
        ;

ts_option_extent_size:
          EXTENT_SIZE_SYM opt_equal size_number { $$ = TablespaceOption::ExtentSize($3); }
        ;

ts_option_undo_buffer_size:
          UNDO_BUFFER_SIZE_SYM opt_equal size_number { $$ = TablespaceOption::UndoBufferSize($3); }
        ;

ts_option_redo_buffer_size:
          REDO_BUFFER_SIZE_SYM opt_equal size_number { $$ = TablespaceOption::RedoBufferSize($3); }
        ;

ts_option_nodegroup:
          NODEGROUP_SYM opt_equal real_ulong_num { $$ = TablespaceOption::Nodegroup($3); }
        ;

ts_option_comment:
          COMMENT_SYM opt_equal TEXT_STRING_sys { $$ = TablespaceOption::Comment($3); }
        ;

ts_option_engine:
          opt_storage ENGINE_SYM opt_equal ident_or_text { $$ = TablespaceOption::Engine($4); }
        ;

ts_option_file_block_size:
          FILE_BLOCK_SIZE_SYM opt_equal size_number { $$ = TablespaceOption::FileBlockSize($3); }
        ;

ts_option_wait:
          WAIT_SYM { $$ = TablespaceOption::WaitUntilCompleted(true); }
        | NO_WAIT_SYM { $$ = TablespaceOption::WaitUntilCompleted(false); }
        ;

ts_option_encryption:
          ENCRYPTION_SYM opt_equal TEXT_STRING_sys { $$ = TablespaceOption::Encryption($3); }
        ;

ts_option_engine_attribute:
          ENGINE_ATTRIBUTE_SYM opt_equal json_attribute { $$ = TablespaceOption::EngineAttribute($3); }
        ;

size_number:
          real_ulonglong_num
        | IDENT_sys { $$ = size_number(&$1)?; }
        ;

opt_create_table_options_etc:
          create_table_options opt_create_partitioning_etc
          {
            $$ = $2;
            $$.opt_create_table_options = $1;
          }
        | opt_create_partitioning_etc
        ;

opt_create_partitioning_etc:
          partition_clause opt_duplicate_as_qe
          {
            $$ = $2;
            $$.opt_partitioning = Some($1);
          }
        | opt_duplicate_as_qe
        ;

opt_duplicate_as_qe:
          %empty { $$ = Box::default(); }
        | duplicate as_create_query_expression
          { $$ = Box::new(CreateTableElements { on_duplicate: $1, opt_query_expression: Some($2), ..Default::default() }); }
        | as_create_query_expression
          { $$ = Box::new(CreateTableElements { opt_query_expression: Some($1), ..Default::default() }); }
        ;

as_create_query_expression:
          AS query_expression_with_opt_locking_clauses { $$ = $2; }
        | query_expression_with_opt_locking_clauses
        ;

partition_clause:
          PARTITION_SYM BY part_type_def opt_num_parts opt_sub_part opt_part_defs
          {
            $$ = Box::new(PtPartition {
                pos: @$,
                part_type_def: *$3,
                opt_num_parts: $4,
                opt_sub_part: $5.map(|sub_part| *sub_part),
                part_defs_pos: @6,
                part_defs: $6,
            });
          }
        ;

part_type_def:
          opt_linear KEY_SYM opt_key_algo '(' opt_name_list ')'
          { $$ = Box::new(PtPartTypeDef::Key { is_linear: $1, key_algo: $3, opt_columns: $5 }); }
        | opt_linear HASH_SYM '(' bit_expr ')'
          { $$ = Box::new(PtPartTypeDef::Hash { is_linear: $1, expr_pos: @4, expr: $4 }); }
        | RANGE_SYM '(' bit_expr ')' { $$ = Box::new(PtPartTypeDef::RangeExpr { expr_pos: @3, expr: $3 }); }
        | RANGE_SYM COLUMNS '(' name_list ')' { $$ = Box::new(PtPartTypeDef::RangeColumns { columns: $4 }); }
        | LIST_SYM '(' bit_expr ')' { $$ = Box::new(PtPartTypeDef::ListExpr { expr_pos: @3, expr: $3 }); }
        | LIST_SYM COLUMNS '(' name_list ')' { $$ = Box::new(PtPartTypeDef::ListColumns { columns: $4 }); }
        ;

opt_linear:
          %empty { $$ = false; }
        | LINEAR_SYM { $$ = true; }
        ;

opt_key_algo:
          %empty { $$ = KeyAlgorithm::None; }
        | ALGORITHM_SYM EQ real_ulong_num
          {
            $$ = match $3 {
                1 => KeyAlgorithm::V51,
                2 => KeyAlgorithm::V55,
                _ => return Err(p.syntax_error().into()),
            };
          }
        ;

opt_num_parts:
          %empty { $$ = 0; }
        | PARTITIONS_SYM real_ulong_num
          {
            if $2 == 0 {
                return Err(reported!(ER_NO_PARTS_ERROR, "partitions").into());
            }
            $$ = $2;
          }
        ;

opt_sub_part:
          %empty { $$ = None; }
        | SUBPARTITION_SYM BY opt_linear HASH_SYM '(' bit_expr ')' opt_num_subparts
          {
            $$ = Some(Box::new(PtSubPartition {
                pos: @$,
                is_linear: $3,
                by: SubPartitionBy::Hash { hash_pos: @6, hash: $6 },
                opt_num_subparts: $8,
            }));
          }
        | SUBPARTITION_SYM BY opt_linear KEY_SYM opt_key_algo '(' name_list ')' opt_num_subparts
          {
            $$ = Some(Box::new(PtSubPartition {
                pos: @$,
                is_linear: $3,
                by: SubPartitionBy::Key { key_algo: $5, field_names: $7 },
                opt_num_subparts: $9,
            }));
          }
        ;

opt_name_list:
          %empty { $$ = None; }
        | name_list { $$ = Some($1); }
        ;

name_list:
          ident { $$ = vec![$1]; }
        | name_list ',' ident
          {
            $$ = $1;
            $$.push($3);
          }
        ;

opt_num_subparts:
          %empty { $$ = 0; }
        | SUBPARTITIONS_SYM real_ulong_num
          {
            if $2 == 0 {
                return Err(reported!(ER_NO_PARTS_ERROR, "subpartitions").into());
            }
            $$ = $2;
          }
        ;

opt_part_defs:
          %empty { $$ = None; }
        | '(' part_def_list ')' { $$ = Some(first_part_def_at(@1, $2)); }
        ;

part_def_list:
          part_definition { $$ = vec![*$1]; }
        | part_def_list ',' part_definition
          {
            $$ = $1;
            let mut next = *$3;
            next.errpos = @2;
            $$.push(next);
          }
        ;

part_definition:
          PARTITION_SYM ident opt_part_values opt_part_options opt_sub_partition
          {
            $$ = Box::new(PtPartDefinition {
                pos: @$,
                errpos: @1,
                name: $2,
                values: *$3,
                values_pos: @3,
                opt_part_options: $4,
                opt_sub_partitions: $5,
                sub_partitions_pos: @5,
            });
          }
        ;

opt_part_values:
          %empty { $$ = Box::new(PartValues::None); }
        | VALUES LESS_SYM THAN_SYM part_func_max { $$ = Box::new(PartValues::LessThan($4.map(|values| *values))); }
        | VALUES IN_SYM part_values_in { $$ = $3; }
        ;

part_func_max:
          MAX_VALUE_SYM { $$ = None; }
        | part_value_item_list_paren { $$ = Some($1); }
        ;

part_values_in:
          part_value_item_list_paren { $$ = Box::new(PartValues::InItem { errpos: @1, item: *$1 }); }
        | '(' part_value_list ')' { $$ = Box::new(PartValues::InList { errpos: @3, list: $2 }); }
        ;

part_value_list:
          part_value_item_list_paren { $$ = vec![*$1]; }
        | part_value_list ',' part_value_item_list_paren
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

part_value_item_list_paren:
          '(' {} part_value_item_list ')'
          { $$ = Box::new(PtPartValueItemListParen { pos: @$, values: $3, paren_pos: @4 }); }
        ;

part_value_item_list:
          part_value_item { $$ = vec![*$1]; }
        | part_value_item_list ',' part_value_item
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

part_value_item:
          MAX_VALUE_SYM { $$ = Box::new(PtPartValueItem { pos: @$, expr: None }); }
        | bit_expr { $$ = Box::new(PtPartValueItem { pos: @$, expr: Some($1) }); }
        ;

opt_sub_partition:
          %empty { $$ = None; }
        | '(' sub_part_list ')' { $$ = Some($2); }
        ;

sub_part_list:
          sub_part_definition { $$ = vec![*$1]; }
        | sub_part_list ',' sub_part_definition
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

sub_part_definition:
          SUBPARTITION_SYM ident_or_text opt_part_options
          { $$ = Box::new(PtSubpartition { pos: @$, errpos: @1, name: $2, options: $3 }); }
        ;

opt_part_options:
          %empty { $$ = Vec::new(); }
        | part_option_list
        ;

part_option_list:
          part_option_list part_option
          {
            $$ = $1;
            $$.push(*$2);
          }
        | part_option { $$ = vec![*$1]; }
        ;

part_option:
          TABLESPACE_SYM opt_equal ident { $$ = Box::new(PtPartitionOption::Tablespace($3)); }
        | opt_storage ENGINE_SYM opt_equal ident_or_text { $$ = Box::new(PtPartitionOption::Engine($4)); }
        | NODEGROUP_SYM opt_equal real_ulong_num { $$ = Box::new(PtPartitionOption::Nodegroup($3)); }
        | MAX_ROWS opt_equal real_ulonglong_num { $$ = Box::new(PtPartitionOption::MaxRows($3)); }
        | MIN_ROWS opt_equal real_ulonglong_num { $$ = Box::new(PtPartitionOption::MinRows($3)); }
        | DATA_SYM DIRECTORY_SYM opt_equal TEXT_STRING_sys { $$ = Box::new(PtPartitionOption::DataDirectory($4)); }
        | INDEX_SYM DIRECTORY_SYM opt_equal TEXT_STRING_sys { $$ = Box::new(PtPartitionOption::IndexDirectory($4)); }
        | COMMENT_SYM opt_equal TEXT_STRING_sys { $$ = Box::new(PtPartitionOption::Comment($3)); }
        ;

alter_database_options:
          alter_database_option
          {
            $$ = Box::default();
            $$.add(*$1)?;
          }
        | alter_database_options alter_database_option
          {
            $$ = $1;
            $$.add(*$2)?;
          }
        ;

alter_database_option:
          create_database_option
        | READ_SYM ONLY_SYM opt_equal ternary_option { $$ = Box::new(DatabaseOption::ReadOnly($4)); }
        ;

opt_create_database_options:
          %empty { $$ = Box::default(); }
        | create_database_options { $$ = $1; }
        ;

create_database_options:
          create_database_option
          {
            $$ = Box::default();
            $$.add(*$1)?;
          }
        | create_database_options create_database_option
          {
            $$ = $1;
            $$.add(*$2)?;
          }
        ;

create_database_option:
          default_collation { $$ = Box::new(DatabaseOption::Collation($1)); }
        | default_charset { $$ = Box::new(DatabaseOption::Charset($1)); }
        | default_encryption { $$ = Box::new(DatabaseOption::Encryption($1)); }
        ;

opt_if_not_exists:
          %empty { $$ = false; }
        | IF not EXISTS { $$ = true; }
        ;

create_table_options_space_separated:
          create_table_option { $$ = vec![*$1]; }
        | create_table_options_space_separated create_table_option
          {
            $$ = $1;
            $$.push(*$2);
          }
        ;

create_table_options:
          create_table_option { $$ = vec![*$1]; }
        | create_table_options opt_comma create_table_option
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

opt_comma:
          %empty
        | ','
        ;

create_table_option:
          ENGINE_SYM opt_equal ident_or_text { $$ = Box::new(PtCreateTableOption::Engine($3)); }
        | SECONDARY_ENGINE_SYM opt_equal NULL_SYM { $$ = Box::new(PtCreateTableOption::SecondaryEngine(None)); }
        | SECONDARY_ENGINE_SYM opt_equal ident_or_text
          { $$ = Box::new(PtCreateTableOption::SecondaryEngine(Some($3))); }
        | MAX_ROWS opt_equal ulonglong_num { $$ = Box::new(PtCreateTableOption::MaxRows($3)); }
        | MIN_ROWS opt_equal ulonglong_num { $$ = Box::new(PtCreateTableOption::MinRows($3)); }
        | AVG_ROW_LENGTH opt_equal ulonglong_num
          {
            let Ok(length) = u32::try_from($3) else {
                let text = "The valid range for avg_row_length is [0,4294967295]. Error";
                return Err(p.syntax_error_text(@3, text).into());
            };
            $$ = Box::new(PtCreateTableOption::AvgRowLength(length));
          }
        | PASSWORD opt_equal TEXT_STRING_sys { $$ = Box::new(PtCreateTableOption::Password($3)); }
        | COMMENT_SYM opt_equal TEXT_STRING_sys { $$ = Box::new(PtCreateTableOption::Comment($3)); }
        | COMPRESSION_SYM opt_equal TEXT_STRING_sys { $$ = Box::new(PtCreateTableOption::Compress($3)); }
        | ENCRYPTION_SYM opt_equal TEXT_STRING_sys { $$ = Box::new(PtCreateTableOption::Encryption($3)); }
        | AUTO_INC opt_equal ulonglong_num { $$ = Box::new(PtCreateTableOption::AutoIncrement($3)); }
        | PACK_KEYS_SYM opt_equal ternary_option { $$ = Box::new(PtCreateTableOption::PackKeys($3)); }
        | STATS_AUTO_RECALC_SYM opt_equal ternary_option { $$ = Box::new(PtCreateTableOption::StatsAutoRecalc($3)); }
        | STATS_PERSISTENT_SYM opt_equal ternary_option { $$ = Box::new(PtCreateTableOption::StatsPersistent($3)); }
        | STATS_SAMPLE_PAGES_SYM opt_equal ulong_num
          {
            if $3 == 0 || $3 > 0xffff {
                let text = "The valid range for stats_sample_pages is [1, 65535]. Error";
                return Err(p.syntax_error_text(@3, text).into());
            }
            $$ = Box::new(PtCreateTableOption::StatsStablePages($3 as u16));
          }
        | STATS_SAMPLE_PAGES_SYM opt_equal DEFAULT_SYM { $$ = Box::new(PtCreateTableOption::StatsStablePages(0)); }
        | CHECKSUM_SYM opt_equal ulong_num { $$ = Box::new(PtCreateTableOption::Checksum($3)); }
        | TABLE_CHECKSUM_SYM opt_equal ulong_num { $$ = Box::new(PtCreateTableOption::Checksum($3)); }
        | DELAY_KEY_WRITE_SYM opt_equal ulong_num { $$ = Box::new(PtCreateTableOption::DelayKeyWrite($3)); }
        | ROW_FORMAT_SYM opt_equal row_types { $$ = Box::new(PtCreateTableOption::RowFormat($3)); }
        | UNION_SYM opt_equal '(' opt_table_list ')' { $$ = Box::new(PtCreateTableOption::Union($4)); }
        | default_charset { $$ = Box::new(PtCreateTableOption::DefaultCharset($1)); }
        | default_collation { $$ = Box::new(PtCreateTableOption::DefaultCollation($1)); }
        | INSERT_METHOD opt_equal merge_insert_types { $$ = Box::new(PtCreateTableOption::InsertMethod($3)); }
        | DATA_SYM DIRECTORY_SYM opt_equal TEXT_STRING_sys { $$ = Box::new(PtCreateTableOption::DataDirectory($4)); }
        | INDEX_SYM DIRECTORY_SYM opt_equal TEXT_STRING_sys { $$ = Box::new(PtCreateTableOption::IndexDirectory($4)); }
        | TABLESPACE_SYM opt_equal ident { $$ = Box::new(PtCreateTableOption::Tablespace($3)); }
        | STORAGE_SYM DISK_SYM { $$ = Box::new(PtCreateTableOption::Storage(StorageMedia::Disk)); }
        | STORAGE_SYM MEMORY_SYM { $$ = Box::new(PtCreateTableOption::Storage(StorageMedia::Memory)); }
        | CONNECTION_SYM opt_equal TEXT_STRING_sys { $$ = Box::new(PtCreateTableOption::Connection($3)); }
        | KEY_BLOCK_SIZE opt_equal ulonglong_num
          {
            let Ok(size) = u16::try_from($3) else {
                let text = "The valid range for key_block_size is [0,65535]. Error";
                return Err(p.syntax_error_text(@3, text).into());
            };
            $$ = Box::new(PtCreateTableOption::KeyBlockSize(size));
          }
        | START_SYM TRANSACTION_SYM { $$ = Box::new(PtCreateTableOption::StartTransaction); }
        | ENGINE_ATTRIBUTE_SYM opt_equal json_attribute { $$ = Box::new(PtCreateTableOption::EngineAttribute($3)); }
        | SECONDARY_ENGINE_ATTRIBUTE_SYM opt_equal json_attribute
          { $$ = Box::new(PtCreateTableOption::SecondaryEngineAttribute($3)); }
        | option_autoextend_size { $$ = Box::new(PtCreateTableOption::TsAutoextendSize($1)); }
        | FILE_FORMAT_SYM opt_equal '(' opt_outfile_file_info opt_field_term opt_line_term opt_ignore_lines ')'
          {
            $$ = Box::new(PtCreateTableOption::ExternalFileFormat(Box::new(ExternalFileFormat {
                file_info: *$4,
                field_term: *$5,
                line_term: *$6,
                ignore_lines: $7,
            })));
          }
        | FILES_SYM opt_equal '(' external_files ')' { $$ = Box::new(PtCreateTableOption::ExternalFiles($4)); }
        | ALLOW_MISSING_FILES_SYM opt_equal ternary_option
          { $$ = Box::new(PtCreateTableOption::AllowMissingFiles($3)); }
        | VERIFY_KEY_CONSTRAINTS_SYM opt_equal ternary_option
          { $$ = Box::new(PtCreateTableOption::VerifyKeyConstraints($3)); }
        | STRICT_LOAD_SYM opt_equal ternary_option { $$ = Box::new(PtCreateTableOption::StrictLoad($3)); }
        | AUTO_REFRESH_SYM opt_equal ternary_option { $$ = Box::new(PtCreateTableOption::AutoRefresh($3)); }
        | AUTO_REFRESH_SOURCE_SYM opt_equal NONE_SYM
          { $$ = Box::new(PtCreateTableOption::AutoRefreshEventSource(None)); }
        | AUTO_REFRESH_SOURCE_SYM opt_equal TEXT_STRING_sys
          { $$ = Box::new(PtCreateTableOption::AutoRefreshEventSource(Some($3))); }
        ;

external_files:
          external_files ',' file_attributes
          {
            $$ = $1;
            $$.push(*$3);
          }
        | file_attributes { $$ = vec![*$1]; }
        ;

file_attributes:
          file_attributes file_attribute
          {
            $$ = $1;
            $$.merge(*$2);
          }
        | file_attribute
        ;

file_attribute:
          URL_SYM opt_equal text_string { $$ = Box::new(PtFileAttributes { uri: Some($3), ..Default::default() }); }
        | URI_SYM opt_equal text_string { $$ = Box::new(PtFileAttributes { uri: Some($3), ..Default::default() }); }
        | FILE_NAME_SYM opt_equal text_string
          { $$ = Box::new(PtFileAttributes { name: Some($3), ..Default::default() }); }
        | FILE_PATTERN_SYM opt_equal text_string
          { $$ = Box::new(PtFileAttributes { pattern: Some($3), ..Default::default() }); }
        | FILE_PREFIX_SYM opt_equal text_string
          { $$ = Box::new(PtFileAttributes { prefix: Some($3), ..Default::default() }); }
        | ALLOW_MISSING_FILES_SYM opt_equal ternary_option
          { $$ = Box::new(PtFileAttributes { allow_missing_files: $3, ..Default::default() }); }
        | STRICT_LOAD_SYM opt_equal ternary_option
          { $$ = Box::new(PtFileAttributes { strict_load: $3, ..Default::default() }); }
        ;

ternary_option:
          ulong_num
          {
            $$ = match $1 {
                0 => TernaryOption::Off,
                1 => TernaryOption::On,
                _ => return Err(p.syntax_error().into()),
            };
          }
        | DEFAULT_SYM { $$ = TernaryOption::Default; }
        ;

default_charset:
          opt_default character_set opt_equal charset_name { $$ = $4; }
        ;

default_collation:
          opt_default COLLATE_SYM opt_equal collation_name { $$ = $4; }
        ;

default_encryption:
          opt_default ENCRYPTION_SYM opt_equal TEXT_STRING_sys { $$ = $4; }
        ;

row_types:
          DEFAULT_SYM { $$ = RowType::Default; }
        | FIXED_SYM { $$ = RowType::Fixed; }
        | DYNAMIC_SYM { $$ = RowType::Dynamic; }
        | COMPRESSED_SYM { $$ = RowType::Compressed; }
        | REDUNDANT_SYM { $$ = RowType::Redundant; }
        | COMPACT_SYM { $$ = RowType::Compact; }
        ;

merge_insert_types:
          NO_SYM { $$ = MergeInsert::Disabled; }
        | FIRST_SYM { $$ = MergeInsert::ToFirst; }
        | LAST_SYM { $$ = MergeInsert::ToLast; }
        ;

udf_type:
          STRING_SYM { $$ = UdfType::String; }
        | REAL_SYM { $$ = UdfType::Real; }
        | DECIMAL_SYM { $$ = UdfType::Decimal; }
        | INT_SYM { $$ = UdfType::Int; }
        ;

table_element_list:
          table_element { $$ = vec![$1]; }
        | table_element_list ',' table_element
          {
            $$ = $1;
            $$.push($3);
          }
        ;

table_element:
          column_def { $$ = PtTableElement::Column($1); }
        | table_constraint_def { $$ = PtTableElement::Constraint($1); }
        ;

column_def:
          ident field_def opt_references
          {
            $$ = Box::new(PtColumnDef {
                pos: @$,
                field_ident: $1,
                field_def: *$2,
                opt_column_constraint: $3,
                opt_place: OptPlace::None,
            });
          }
        ;

opt_references:
          %empty { $$ = None; }
        | references
          {
            $$ = Some(Box::new(PtForeignKeyDefinition {
                pos: @$,
                constraint_name: None,
                key_name: None,
                columns: Vec::new(),
                references: *$1,
            }));
          }
        ;

table_constraint_def:
          key_or_index opt_index_name_and_type '(' key_list_with_expression ')' opt_index_options
          {
            let (name, type_) = $2;
            $$ = inline_index(@$, KeyType::Multiple, name, type_, $4, $6);
          }
        | FULLTEXT_SYM opt_key_or_index opt_ident '(' key_list_with_expression ')' opt_fulltext_index_options
          { $$ = inline_index(@$, KeyType::Fulltext, $3, None, $5, $7); }
        | SPATIAL_SYM opt_key_or_index opt_ident '(' key_list_with_expression ')' opt_spatial_index_options
          { $$ = inline_index(@$, KeyType::Spatial, $3, None, $5, $7); }
        | opt_constraint_name constraint_key_type opt_index_name_and_type '(' key_list_with_expression ')' opt_index_options
          {
            let (name, type_) = $3;
            $$ = inline_index(@$, $2, name.or($1), type_, $5, $7);
          }
        | opt_constraint_name FOREIGN KEY_SYM opt_ident '(' key_list ')' references
          {
            $$ = Box::new(PtTableConstraintDef::ForeignKey(PtForeignKeyDefinition {
                pos: @$,
                constraint_name: $1,
                key_name: $4,
                columns: $6,
                references: *$8,
            }));
          }
        | opt_constraint_name check_constraint opt_constraint_enforcement
          { $$ = Box::new(PtTableConstraintDef::Check(PtCheckConstraint { name: $1, check_expr: $2, is_enforced: $3 })); }
        ;

check_constraint:
          CHECK_SYM '(' expr ')' { $$ = $3; }
        ;

opt_constraint_name:
          %empty { $$ = None; }
        | CONSTRAINT opt_ident { $$ = $2; }
        ;

opt_not:
          %empty { $$ = false; }
        | NOT_SYM { $$ = true; }
        ;

opt_constraint_enforcement:
          %empty { $$ = true; }
        | constraint_enforcement
        ;

constraint_enforcement:
          opt_not ENFORCED_SYM { $$ = !$1; }
        ;

field_def:
          type opt_column_attribute_list
          { $$ = Box::new(PtFieldDef { pos: @$, type_node: *$1, generated: None, attrs: $2 }); }
        | type opt_collate opt_generated_always AS '(' expr ')' opt_stored_attribute opt_column_attribute_list
          {
            let mut attrs = $9;
            if let Some(collation) = $2 {
                attrs.push(PtColumnAttr { pos: @2, kind: ColumnAttrKind::Collate(collation) });
            }
            let generated = Some(PtGenerated { expr: $6, is_stored: $8 });
            $$ = Box::new(PtFieldDef { pos: @$, type_node: *$1, generated, attrs });
          }
        ;

opt_generated_always:
          %empty
        | GENERATED ALWAYS_SYM
        ;

opt_stored_attribute:
          %empty { $$ = false; }
        | VIRTUAL_SYM { $$ = false; }
        | STORED_SYM { $$ = true; }
        ;

type:
          int_type opt_field_length field_options
          { $$ = p.numeric_type(@$, $1, Precision { length: $2, dec: None }, $3); }
        | real_type opt_precision field_options { $$ = p.numeric_type(@$, $1, *$2, $3); }
        | numeric_type float_options field_options { $$ = p.numeric_type(@$, $1, *$2, $3); }
        | BIT_SYM %prec KEYWORD_USED_AS_KEYWORD { $$ = PtType::sized(@$, FieldTypes::Bit, Some("1".into())); }
        | BIT_SYM field_length { $$ = PtType::sized(@$, FieldTypes::Bit, Some($2)); }
        | BOOL_SYM { $$ = PtType::sized(@$, FieldTypes::Tiny, Some("1".into())); }
        | BOOLEAN_SYM { $$ = PtType::sized(@$, FieldTypes::Tiny, Some("1".into())); }
        | CHAR_SYM field_length opt_charset_with_opt_binary { $$ = PtType::text(@$, FieldTypes::String, Some($2), $3); }
        | CHAR_SYM opt_charset_with_opt_binary { $$ = PtType::text(@$, FieldTypes::String, Some("1".into()), $2); }
        | nchar field_length opt_bin_mod { $$ = p.national_type(@$, FieldTypes::String, $2, $3); }
        | nchar opt_bin_mod { $$ = p.national_type(@$, FieldTypes::String, "1".into(), $2); }
        | BINARY_SYM field_length { $$ = PtType::bytes(@$, FieldTypes::String, Some($2)); }
        | BINARY_SYM { $$ = PtType::bytes(@$, FieldTypes::String, Some("1".into())); }
        | varchar field_length opt_charset_with_opt_binary { $$ = PtType::text(@$, FieldTypes::Varchar, Some($2), $3); }
        | nvarchar field_length opt_bin_mod { $$ = p.national_type(@$, FieldTypes::Varchar, $2, $3); }
        | VARBINARY_SYM field_length { $$ = PtType::bytes(@$, FieldTypes::Varchar, Some($2)); }
        | VECTOR_SYM opt_field_length { $$ = PtType::vector(@$, $2); }
        | YEAR_SYM opt_field_length field_options { $$ = p.year_type(@$, $2, $3)?; }
        | DATE_SYM { $$ = PtType::new(@$, FieldTypes::Date); }
        | TIME_SYM type_datetime_precision { $$ = PtType::temporal(@$, FieldTypes::Time2, $2); }
        | TIMESTAMP_SYM type_datetime_precision { $$ = PtType::temporal(@$, FieldTypes::Timestamp2, $2); }
        | DATETIME_SYM type_datetime_precision { $$ = PtType::temporal(@$, FieldTypes::Datetime2, $2); }
        | TINYBLOB_SYM { $$ = PtType::bytes(@$, FieldTypes::TinyBlob, None); }
        | BLOB_SYM opt_field_length { $$ = PtType::bytes(@$, FieldTypes::Blob, $2); }
        | spatial_type
        | MEDIUMBLOB_SYM { $$ = PtType::bytes(@$, FieldTypes::MediumBlob, None); }
        | LONGBLOB_SYM { $$ = PtType::bytes(@$, FieldTypes::LongBlob, None); }
        | LONG_SYM VARBINARY_SYM { $$ = PtType::bytes(@$, FieldTypes::MediumBlob, None); }
        | LONG_SYM varchar opt_charset_with_opt_binary { $$ = PtType::text(@$, FieldTypes::MediumBlob, None, $3); }
        | TINYTEXT_SYN opt_charset_with_opt_binary { $$ = PtType::text(@$, FieldTypes::TinyBlob, None, $2); }
        | TEXT_SYM opt_field_length opt_charset_with_opt_binary { $$ = PtType::text(@$, FieldTypes::Blob, $2, $3); }
        | MEDIUMTEXT_SYM opt_charset_with_opt_binary { $$ = PtType::text(@$, FieldTypes::MediumBlob, None, $2); }
        | LONGTEXT_SYM opt_charset_with_opt_binary { $$ = PtType::text(@$, FieldTypes::LongBlob, None, $2); }
        | ENUM_SYM '(' string_list ')' opt_charset_with_opt_binary
          {
            $$ = PtType::text(@$, FieldTypes::Enum, None, $5);
            $$.interval_list = $3;
          }
        | SET_SYM '(' string_list ')' opt_charset_with_opt_binary
          {
            $$ = PtType::text(@$, FieldTypes::Set, None, $5);
            $$.interval_list = $3;
          }
        | LONG_SYM opt_charset_with_opt_binary { $$ = PtType::text(@$, FieldTypes::MediumBlob, None, $2); }
        | SERIAL_SYM { $$ = PtType::serial(@$); }
        | JSON_SYM { $$ = PtType::bytes(@$, FieldTypes::Json, None); }
        ;

spatial_type:
          GEOMETRY_SYM { $$ = PtType::spatial(@$, GeometryType::Geometry); }
        | GEOMETRYCOLLECTION_SYM { $$ = PtType::spatial(@$, GeometryType::Geometrycollection); }
        | POINT_SYM { $$ = PtType::spatial(@$, GeometryType::Point); }
        | MULTIPOINT_SYM { $$ = PtType::spatial(@$, GeometryType::Multipoint); }
        | LINESTRING_SYM { $$ = PtType::spatial(@$, GeometryType::Linestring); }
        | MULTILINESTRING_SYM { $$ = PtType::spatial(@$, GeometryType::Multilinestring); }
        | POLYGON_SYM { $$ = PtType::spatial(@$, GeometryType::Polygon); }
        | MULTIPOLYGON_SYM { $$ = PtType::spatial(@$, GeometryType::Multipolygon); }
        ;

nchar:
          NCHAR_SYM
        | NATIONAL_SYM CHAR_SYM
        ;

varchar:
          CHAR_SYM VARYING
        | VARCHAR_SYM
        ;

nvarchar:
          NATIONAL_SYM VARCHAR_SYM
        | NVARCHAR_SYM
        | NCHAR_SYM VARCHAR_SYM
        | NATIONAL_SYM CHAR_SYM VARYING
        | NCHAR_SYM VARYING
        ;

int_type:
          INT_SYM { $$ = FieldTypes::Long; }
        | TINYINT_SYM { $$ = FieldTypes::Tiny; }
        | SMALLINT_SYM { $$ = FieldTypes::Short; }
        | MEDIUMINT_SYM { $$ = FieldTypes::Int24; }
        | BIGINT_SYM { $$ = FieldTypes::Longlong; }
        ;

real_type:
          REAL_SYM
          {
            $$ = match p.lip.sql_mode() & MODE_REAL_AS_FLOAT {
                0 => FieldTypes::Double,
                _ => FieldTypes::Float,
            };
          }
        | DOUBLE_SYM opt_PRECISION { $$ = FieldTypes::Double; }
        ;

opt_PRECISION:
          %empty
        | PRECISION
        ;

numeric_type:
          FLOAT_SYM { $$ = FieldTypes::Float; }
        | DECIMAL_SYM { $$ = FieldTypes::Newdecimal; }
        | NUMERIC_SYM { $$ = FieldTypes::Newdecimal; }
        | FIXED_SYM { $$ = FieldTypes::Newdecimal; }
        ;

standard_float_options:
          %empty { $$ = Box::default(); }
        | field_length { $$ = Box::new(Precision { length: Some($1), dec: None }); }
        ;

float_options:
          %empty { $$ = Box::default(); }
        | field_length { $$ = Box::new(Precision { length: Some($1), dec: None }); }
        | precision
        ;

precision:
          '(' NUM ',' NUM ')' { $$ = Box::new(Precision { length: Some($2), dec: Some($4) }); }
        ;

type_datetime_precision:
          %empty { $$ = None; }
        | '(' NUM ')' { $$ = Some($2); }
        ;

func_datetime_precision:
          %empty { $$ = 0; }
        | '(' ')' { $$ = 0; }
        | '(' NUM ')' { $$ = number(&$2) as u8; }
        ;

field_options:
          %empty { $$ = 0; }
        | field_opt_list
        ;

field_opt_list:
          field_opt_list field_option { $$ = $1 | $2; }
        | field_option
        ;

field_option:
          SIGNED_SYM { $$ = 0; }
        | UNSIGNED_SYM { $$ = UNSIGNED_FLAG; }
        | ZEROFILL_SYM
          {
            $$ = ZEROFILL_FLAG;
            p.warn(ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT, ER_WARN_DEPRECATED_ZEROFILL);
          }
        ;

field_length:
          '(' LONG_NUM ')' { $$ = $2; }
        | '(' ULONGLONG_NUM ')' { $$ = $2; }
        | '(' DECIMAL_NUM ')' { $$ = $2; }
        | '(' NUM ')' { $$ = $2; }
        ;

opt_field_length:
          %empty %prec PREFER_PARENTHESES { $$ = None; }
        | field_length { $$ = Some($1); }
        ;

opt_precision:
          %empty { $$ = Box::default(); }
        | precision
        ;

opt_column_attribute_list:
          %empty { $$ = Vec::new(); }
        | column_attribute_list
        ;

column_attribute_list:
          column_attribute_list column_attribute
          {
            $$ = $1;
            add_column_attr(p, &mut $$, PtColumnAttr { pos: @2, kind: *$2 })?;
          }
        | column_attribute
          {
            $$ = Vec::new();
            add_column_attr(p, &mut $$, PtColumnAttr { pos: @1, kind: *$1 })?;
          }
        ;

column_attribute:
          NULL_SYM { $$ = Box::new(ColumnAttrKind::Null); }
        | not NULL_SYM { $$ = Box::new(ColumnAttrKind::NotNull); }
        | not SECONDARY_SYM { $$ = Box::new(ColumnAttrKind::Secondary); }
        | DEFAULT_SYM now_or_signed_literal { $$ = Box::new(ColumnAttrKind::Default($2)); }
        | DEFAULT_SYM '(' expr ')' { $$ = Box::new(ColumnAttrKind::GeneratedDefaultVal($3)); }
        | MASKING_SYM POLICY_SYM ident { $$ = Box::new(ColumnAttrKind::MaskingPolicyName($3)); }
        | ON_SYM UPDATE_SYM now { $$ = Box::new(ColumnAttrKind::OnUpdate { precision: $3 }); }
        | AUTO_INC { $$ = Box::new(ColumnAttrKind::AutoIncrement); }
        | SERIAL_SYM DEFAULT_SYM VALUE_SYM { $$ = Box::new(ColumnAttrKind::SerialDefaultValue); }
        | opt_primary KEY_SYM { $$ = Box::new(ColumnAttrKind::PrimaryKey); }
        | UNIQUE_SYM { $$ = Box::new(ColumnAttrKind::UniqueKey); }
        | UNIQUE_SYM KEY_SYM { $$ = Box::new(ColumnAttrKind::UniqueKey); }
        | COMMENT_SYM TEXT_STRING_sys { $$ = Box::new(ColumnAttrKind::Comment($2)); }
        | COLLATE_SYM collation_name { $$ = Box::new(ColumnAttrKind::Collate($2)); }
        | COLUMN_FORMAT_SYM column_format { $$ = Box::new(ColumnAttrKind::ColumnFormat($2)); }
        | STORAGE_SYM storage_media { $$ = Box::new(ColumnAttrKind::StorageMedia($2)); }
        | SRID_SYM real_ulonglong_num
          {
            let Ok(srid) = u32::try_from($2) else {
                return Err(reported!(ER_DATA_OUT_OF_RANGE, "SRID", "SRID").into());
            };
            $$ = Box::new(ColumnAttrKind::Srid(srid));
          }
        | opt_constraint_name check_constraint
          { $$ = Box::new(ColumnAttrKind::CheckConstraint(PtCheckConstraint { name: $1, check_expr: $2, is_enforced: true })); }
        | constraint_enforcement { $$ = Box::new(ColumnAttrKind::ConstraintEnforcement($1)); }
        | ENGINE_ATTRIBUTE_SYM opt_equal json_attribute { $$ = Box::new(ColumnAttrKind::EngineAttribute($3)); }
        | SECONDARY_ENGINE_ATTRIBUTE_SYM opt_equal json_attribute
          { $$ = Box::new(ColumnAttrKind::SecondaryEngineAttribute($3)); }
        | EXTERNAL_FORMAT_SYM TEXT_STRING_sys { $$ = Box::new(ColumnAttrKind::ExternalFormat($2)); }
        | visibility { $$ = Box::new(ColumnAttrKind::Visibility($1)); }
        ;

column_format:
          DEFAULT_SYM { $$ = ColumnFormatType::Default; }
        | FIXED_SYM { $$ = ColumnFormatType::Fixed; }
        | DYNAMIC_SYM { $$ = ColumnFormatType::Dynamic; }
        ;

storage_media:
          DEFAULT_SYM { $$ = StorageMedia::Default; }
        | DISK_SYM { $$ = StorageMedia::Disk; }
        | MEMORY_SYM { $$ = StorageMedia::Memory; }
        ;

now:
          NOW_SYM func_datetime_precision { $$ = $2; }
        ;

now_or_signed_literal:
          now { $$ = func_dec(@$, FuncDecClass::ItemFuncNowLocal, [], $1); }
        | signed_literal_or_null
        ;

character_set:
          CHAR_SYM SET_SYM
        | CHARSET
        ;

charset_name:
          ident_or_text { $$ = p.charset_name(&$1)?; }
        | BINARY_SYM { $$ = my_charset_bin; }
        ;

opt_load_data_charset:
          %empty { $$ = None; }
        | character_set charset_name { $$ = Some($2); }
        ;

old_or_new_charset_name:
          ident_or_text { $$ = old_or_new_charset_name(&$1)?; }
        | BINARY_SYM { $$ = my_charset_bin; }
        ;

old_or_new_charset_name_or_default:
          old_or_new_charset_name { $$ = Some($1); }
        | DEFAULT_SYM { $$ = None; }
        ;

collation_name:
          ident_or_text { $$ = p.collation_name(&$1)?; }
        | BINARY_SYM { $$ = my_charset_bin; }
        ;

opt_collate:
          %empty { $$ = None; }
        | COLLATE_SYM collation_name { $$ = Some($2); }
        ;

opt_default:
          %empty
        | DEFAULT_SYM
        ;

ascii:
          ASCII_SYM
          {
            p.deprecated_ascii();
            $$ = my_charset_latin1;
          }
        | BINARY_SYM ASCII_SYM
          {
            p.deprecated_binary();
            p.deprecated_ascii();
            $$ = my_charset_latin1_bin;
          }
        | ASCII_SYM BINARY_SYM
          {
            p.deprecated_ascii();
            p.deprecated_binary();
            $$ = my_charset_latin1_bin;
          }
        ;

unicode:
          UNICODE_SYM
          {
            p.deprecated_unicode();
            $$ = ucs2("ucs2_general_ci");
          }
        | UNICODE_SYM BINARY_SYM
          {
            p.deprecated_unicode();
            p.deprecated_binary();
            $$ = ucs2("ucs2_bin");
          }
        | BINARY_SYM UNICODE_SYM
          {
            p.deprecated_binary();
            p.deprecated_unicode();
            $$ = ucs2("ucs2_bin");
          }
        ;

opt_charset_with_opt_binary:
          %empty { $$ = CharsetWithOptBinary::default(); }
        | ascii { $$ = Some($1).into(); }
        | unicode { $$ = Some($1).into(); }
        | BYTE_SYM { $$ = Some(my_charset_bin).into(); }
        | character_set charset_name opt_bin_mod { $$ = Some(if $3 { get_bin_collation($2)? } else { $2 }).into(); }
        | BINARY_SYM
          {
            p.deprecated_binary();
            $$ = CharsetWithOptBinary { charset: None, force_binary: true };
          }
        | BINARY_SYM character_set charset_name
          {
            p.deprecated_binary();
            $$ = Some(get_bin_collation($3)?).into();
          }
        ;

opt_bin_mod:
          %empty { $$ = false; }
        | BINARY_SYM
          {
            p.deprecated_binary();
            $$ = true;
          }
        ;

ws_num_codepoints:
          '(' real_ulong_num {
            if *$2 == 0 {
                return Err(p.syntax_error().into());
            }
          } ')'
          { $$ = $2 as u32; }
        ;

opt_primary:
          %empty
        | PRIMARY_SYM
        ;

references:
          REFERENCES table_ident opt_ref_list opt_match_clause opt_on_update_delete
          {
            let (fk_update_opt, fk_delete_opt) = $5;
            $$ = Box::new(References {
                referenced_table: *$2,
                ref_list: $3,
                fk_match_option: $4,
                fk_update_opt,
                fk_delete_opt,
            });
          }
        ;

opt_ref_list:
          %empty { $$ = Vec::new(); }
        | '(' reference_list ')' { $$ = $2; }
        ;

reference_list:
          reference_list ',' ident
          {
            $$ = $1;
            $$.push($3);
          }
        | ident { $$ = vec![$1]; }
        ;

opt_match_clause:
          %empty { $$ = FkMatchOpt::Undef; }
        | MATCH FULL { $$ = FkMatchOpt::Full; }
        | MATCH PARTIAL { $$ = FkMatchOpt::Partial; }
        | MATCH SIMPLE_SYM { $$ = FkMatchOpt::Simple; }
        ;

opt_on_update_delete:
          %empty { $$ = (FkOption::Undef, FkOption::Undef); }
        | ON_SYM UPDATE_SYM delete_option { $$ = ($3, FkOption::Undef); }
        | ON_SYM DELETE_SYM delete_option { $$ = (FkOption::Undef, $3); }
        | ON_SYM UPDATE_SYM delete_option ON_SYM DELETE_SYM delete_option { $$ = ($3, $6); }
        | ON_SYM DELETE_SYM delete_option ON_SYM UPDATE_SYM delete_option { $$ = ($6, $3); }
        ;

delete_option:
          RESTRICT { $$ = FkOption::Restrict; }
        | CASCADE { $$ = FkOption::Cascade; }
        | SET_SYM NULL_SYM { $$ = FkOption::SetNull; }
        | NO_SYM ACTION { $$ = FkOption::NoAction; }
        | SET_SYM DEFAULT_SYM { $$ = FkOption::Default; }
        ;

constraint_key_type:
          PRIMARY_SYM KEY_SYM { $$ = KeyType::Primary; }
        | UNIQUE_SYM opt_key_or_index { $$ = KeyType::Unique; }
        ;

key_or_index:
          KEY_SYM
        | INDEX_SYM
        ;

opt_key_or_index:
          %empty
        | key_or_index
        ;

keys_or_index:
          KEYS
        | INDEX_SYM
        | INDEXES
        ;

opt_unique:
          %empty { $$ = KeyType::Multiple; }
        | UNIQUE_SYM { $$ = KeyType::Unique; }
        ;

opt_fulltext_index_options:
          %empty { $$ = Vec::new(); }
        | fulltext_index_options
        ;

fulltext_index_options:
          fulltext_index_option { $$ = vec![*$1]; }
        | fulltext_index_options fulltext_index_option
          {
            $$ = $1;
            $$.push(*$2);
          }
        ;

fulltext_index_option:
          common_index_option
        | WITH PARSER_SYM IDENT_sys { $$ = Box::new(PtIndexOption::FulltextIndexParserName($3)); }
        ;

opt_spatial_index_options:
          %empty { $$ = Vec::new(); }
        | spatial_index_options
        ;

spatial_index_options:
          spatial_index_option { $$ = vec![*$1]; }
        | spatial_index_options spatial_index_option
          {
            $$ = $1;
            $$.push(*$2);
          }
        ;

spatial_index_option:
          common_index_option
        ;

opt_index_options:
          %empty { $$ = Vec::new(); }
        | index_options
        ;

index_options:
          index_option { $$ = vec![*$1]; }
        | index_options index_option
          {
            $$ = $1;
            $$.push(*$2);
          }
        ;

index_option:
          common_index_option
        | index_type_clause { $$ = Box::new(PtIndexOption::IndexType($1)); }
        ;

common_index_option:
          KEY_BLOCK_SIZE opt_equal ulong_num { $$ = Box::new(PtIndexOption::BlockSize($3)); }
        | COMMENT_SYM TEXT_STRING_sys { $$ = Box::new(PtIndexOption::Comment($2)); }
        | visibility { $$ = Box::new(PtIndexOption::Visibility($1)); }
        | ENGINE_ATTRIBUTE_SYM opt_equal json_attribute { $$ = Box::new(PtIndexOption::EngineAttribute($3)); }
        | SECONDARY_ENGINE_ATTRIBUTE_SYM opt_equal json_attribute
          { $$ = Box::new(PtIndexOption::SecondaryEngineAttribute($3)); }
        ;

opt_index_name_and_type:
          opt_ident { $$ = ($1, None); }
        | opt_ident USING index_type { $$ = ($1, Some($3)); }
        | ident TYPE_SYM index_type { $$ = (Some($1), Some($3)); }
        ;

opt_index_type_clause:
          %empty { $$ = None; }
        | index_type_clause { $$ = Some($1); }
        ;

index_type_clause:
          USING index_type { $$ = $2; }
        | TYPE_SYM index_type { $$ = $2; }
        ;

visibility:
          VISIBLE_SYM { $$ = true; }
        | INVISIBLE_SYM { $$ = false; }
        ;

index_type:
          BTREE_SYM { $$ = HaKeyAlg::Btree; }
        | RTREE_SYM { $$ = HaKeyAlg::Rtree; }
        | HASH_SYM { $$ = HaKeyAlg::Hash; }
        ;

key_list:
          key_list ',' key_part
          {
            $$ = $1;
            $$.push(*$3);
          }
        | key_part { $$ = vec![*$1]; }
        ;

key_part:
          ident opt_ordering_direction
          {
            let part = KeyPart::Column { column_name: $1, prefix_length: 0 };
            $$ = Box::new(PtKeyPartSpecification { pos: @$, part, order: $2 });
          }
        | ident '(' NUM ')' opt_ordering_direction
          {
            let prefix_length = number(&$3) as u32;
            if prefix_length == 0 {
                return Err(reported!(ER_KEY_PART_0, c_str(&$1)).into());
            }
            let part = KeyPart::Column { column_name: $1, prefix_length };
            $$ = Box::new(PtKeyPartSpecification { pos: @$, part, order: $5 });
          }
        ;

key_list_with_expression:
          key_list_with_expression ',' key_part_with_expression
          {
            $$ = $1;
            $$.push(*$3);
          }
        | key_part_with_expression { $$ = vec![*$1]; }
        ;

key_part_with_expression:
          key_part
        | '(' expr ')' opt_ordering_direction
          { $$ = Box::new(PtKeyPartSpecification { pos: @$, part: KeyPart::Expression($2), order: $4 }); }
        ;

opt_ident:
          %empty { $$ = None; }
        | ident { $$ = Some($1); }
        ;

string_list:
          text_string { $$ = vec![*$1]; }
        | string_list ',' text_string
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

alter_table_stmt:
          ALTER TABLE_SYM table_ident opt_alter_table_actions
          {
            let (flags, actions) = *$4;
            let actions = AlterTableActions::List(actions);
            $$ = p.alter_table(PtAlterTableStmt { pos: @$, table_name: *$3, flags, actions });
          }
        | ALTER TABLE_SYM table_ident standalone_alter_table_action
          {
            let (flags, action) = *$4;
            let actions = AlterTableActions::Standalone(action);
            $$ = p.alter_table(PtAlterTableStmt { pos: @$, table_name: *$3, flags, actions });
          }
        ;

alter_database_stmt:
          ALTER DATABASE ident_or_empty {} alter_database_options
          { $$ = Box::new(Statement::AlterDatabase { name: $3, options: $5 }); }
        ;

alter_procedure_stmt:
          ALTER PROCEDURE_SYM sp_name { p.no_drop_sp("PROCEDURE")?; } sp_a_chistics
          {
            let alter = AlterRoutine { type_: EnumSpType::Procedure, name: $3, chistics: $5 };
            $$ = Box::new(Statement::AlterRoutine(Box::new(alter)));
          }
        ;

alter_function_stmt:
          ALTER FUNCTION_SYM sp_name { p.no_drop_sp("FUNCTION")?; } sp_a_chistics
          {
            let alter = AlterRoutine { type_: EnumSpType::Function, name: $3, chistics: $5 };
            $$ = Box::new(Statement::AlterRoutine(Box::new(alter)));
          }
        ;

alter_library_stmt:
          ALTER LIBRARY_SYM sp_name COMMENT_SYM TEXT_STRING_sys
          { $$ = Box::new(Statement::AlterLibrary { name: $3, comment: $5 }); }
        ;

alter_view_stmt:
          ALTER view_algorithm_or_materialization definer_opt {
            p.not_in_stored_program("ALTER VIEW")?;
            p.create_view.mode = ViewCreateMode::Alter;
          } view_tail
          { $$ = $5; }
        | ALTER definer_opt {
            p.not_in_stored_program("ALTER VIEW")?;
            p.create_view.algorithm = ViewAlgorithm::Undefined;
            p.create_view.mode = ViewCreateMode::Alter;
          } view_tail
          { $$ = $4; }
        ;

alter_event_stmt:
          ALTER definer_opt EVENT_SYM sp_name {} ev_alter_on_schedule_completion opt_ev_rename_to opt_ev_status opt_ev_comment opt_ev_sql_stmt
          {
            let (schedule, on_completion_preserve) = $6;
            if schedule.is_none()
                && on_completion_preserve.is_none()
                && $7.is_none()
                && $8.is_none()
                && $9.is_none()
                && $10.is_none()
            {
                return Err(p.syntax_error().into());
            }
            let (definer, body) = match $10 {
                Some(event) => (event.0, Some(Box::new(event.1))),
                None => (p.definer.take(), None),
            };
            $$ = Box::new(Statement::Event(Box::new(EventStatement {
                is_alter: true,
                definer,
                if_not_exists: false,
                name: $4,
                schedule,
                on_completion_preserve,
                rename_to: $7,
                status: $8,
                comment: $9,
                body,
                definition_begin: @3.cpp.start,
            })));
          }
        ;

alter_logfile_stmt:
          ALTER LOGFILE_SYM GROUP_SYM ident ADD lg_undofile opt_alter_logfile_group_options
          { $$ = Box::new(TablespaceStatement::AlterLogfileGroup { name: $4, undofile: $6, options: tablespace_options($7)? }); }
        ;

alter_tablespace_stmt:
          ALTER TABLESPACE_SYM ident ADD ts_datafile opt_alter_tablespace_options
          { $$ = Box::new(TablespaceStatement::AlterAddDatafile { name: $3, datafile: $5, options: tablespace_options($6)? }); }
        | ALTER TABLESPACE_SYM ident DROP ts_datafile opt_alter_tablespace_options
          { $$ = Box::new(TablespaceStatement::AlterDropDatafile { name: $3, datafile: $5, options: tablespace_options($6)? }); }
        | ALTER TABLESPACE_SYM ident RENAME TO_SYM ident
          { $$ = Box::new(TablespaceStatement::AlterRename { name: $3, new_name: $6 }); }
        | ALTER TABLESPACE_SYM ident alter_tablespace_option_list
          { $$ = Box::new(TablespaceStatement::Alter { name: $3, options: tablespace_options($4)? }); }
        ;

alter_undo_tablespace_stmt:
          ALTER UNDO_SYM TABLESPACE_SYM ident SET_SYM undo_tablespace_state opt_undo_tablespace_options
          { $$ = Box::new(TablespaceStatement::AlterUndo { name: $4, active: $6, options: tablespace_options($7)? }); }
        ;

alter_server_stmt:
          ALTER SERVER_SYM ident_or_text OPTIONS_SYM '(' server_options_list ')'
          {
            let options = ServerOptions { server_name: $3, ..std::mem::take(&mut p.server_options) };
            $$ = Box::new(Statement::AlterServer(Box::new(options)));
          }
        ;

alter_user_stmt:
          alter_user_command alter_user_list require_clause connect_options opt_account_lock_password_expire_options opt_user_attribute
          {
            $$ = Box::new(Statement::AlterUser(Box::new(UserStatement {
                if_exists: $1,
                users: $2,
                default_roles: Vec::new(),
                require: *$3,
                mqh: *$4,
                alter_password: *$5,
                attribute: $6,
            })));
          }
        | alter_user_command user_func identified_by_random_password opt_replace_password opt_retain_current_password
          { $$ = alter_one_user($1, *$2.with_password(*$3, $4, $5)); }
        | alter_user_command user_func identified_by_password opt_replace_password opt_retain_current_password
          { $$ = alter_one_user($1, *$2.with_password(*$3, $4, $5)); }
        | alter_user_command user_func DISCARD_SYM OLD_SYM PASSWORD
          {
            let mut user = $2;
            user.discard_old_password = true;
            $$ = alter_one_user($1, *user);
          }
        | alter_user_command user DEFAULT_SYM ROLE_SYM ALL
          { $$ = default_role($1, vec![*$2], Vec::new(), RoleEnum::All); }
        | alter_user_command user DEFAULT_SYM ROLE_SYM NONE_SYM
          { $$ = default_role($1, vec![*$2], Vec::new(), RoleEnum::None); }
        | alter_user_command user DEFAULT_SYM ROLE_SYM role_list
          { $$ = default_role($1, vec![*$2], $5, RoleEnum::Name); }
        | alter_user_command user opt_user_registration { $$ = alter_one_user($1, *$2.with_factors(vec![*$3])); }
        | alter_user_command user_func opt_user_registration { $$ = alter_one_user($1, *$2.with_factors(vec![*$3])); }
        ;

opt_replace_password:
          %empty { $$ = None; }
        | REPLACE_SYM TEXT_STRING_password { $$ = Some($2); }
        ;

alter_resource_group_stmt:
          ALTER RESOURCE_SYM GROUP_SYM ident opt_resource_group_vcpu_list opt_resource_group_priority opt_resource_group_enable_disable opt_force
          {
            let group = ResourceGroup { name: $4, cpu_list: $5, priority: $6, enabled: $7 };
            $$ = Box::new(Statement::AlterResourceGroup { group: Box::new(group), use_force: $8 });
          }
        ;

alter_user_command:
          ALTER USER if_exists { $$ = $3; }
        ;

opt_user_attribute:
          %empty { $$ = UserAttribute::None; }
        | ATTRIBUTE_SYM TEXT_STRING_literal { $$ = UserAttribute::Attribute($2); }
        | COMMENT_SYM TEXT_STRING_literal { $$ = UserAttribute::Comment($2); }
        ;

opt_account_lock_password_expire_options:
          %empty { $$ = Box::default(); }
        | opt_account_lock_password_expire_option_list
        ;

opt_account_lock_password_expire_option_list:
          opt_account_lock_password_expire_option
        | opt_account_lock_password_expire_option_list opt_account_lock_password_expire_option
          {
            $$ = $1;
            $$.merge(*$2);
          }
        ;

opt_account_lock_password_expire_option:
          ACCOUNT_SYM UNLOCK_SYM { $$ = Box::new(LexAlter { account_locked: Some(false), ..Default::default() }); }
        | ACCOUNT_SYM LOCK_SYM { $$ = Box::new(LexAlter { account_locked: Some(true), ..Default::default() }); }
        | PASSWORD EXPIRE_SYM
          { $$ = Box::new(LexAlter { password_expire: Some(PasswordExpire::Now), ..Default::default() }); }
        | PASSWORD EXPIRE_SYM INTERVAL_SYM real_ulong_num DAY_SYM
          {
            let Some(days) = u16::try_from($4).ok().filter(|&days| days != 0) else {
                return Err(reported!(ER_WRONG_VALUE, "DAY", $4.to_string().as_str()).into());
            };
            $$ = Box::new(LexAlter { password_expire: Some(PasswordExpire::Interval(days)), ..Default::default() });
          }
        | PASSWORD EXPIRE_SYM NEVER_SYM
          { $$ = Box::new(LexAlter { password_expire: Some(PasswordExpire::Never), ..Default::default() }); }
        | PASSWORD EXPIRE_SYM DEFAULT_SYM
          { $$ = Box::new(LexAlter { password_expire: Some(PasswordExpire::Default), ..Default::default() }); }
        | PASSWORD HISTORY_SYM real_ulong_num
          { $$ = Box::new(LexAlter { password_history_length: Some(OrDefault::Value($3 as u32)), ..Default::default() }); }
        | PASSWORD HISTORY_SYM DEFAULT_SYM
          { $$ = Box::new(LexAlter { password_history_length: Some(OrDefault::Default), ..Default::default() }); }
        | PASSWORD REUSE_SYM INTERVAL_SYM real_ulong_num DAY_SYM
          { $$ = Box::new(LexAlter { password_reuse_interval: Some(OrDefault::Value($4 as u32)), ..Default::default() }); }
        | PASSWORD REUSE_SYM INTERVAL_SYM DEFAULT_SYM
          { $$ = Box::new(LexAlter { password_reuse_interval: Some(OrDefault::Default), ..Default::default() }); }
        | PASSWORD REQUIRE_SYM CURRENT_SYM
          { $$ = Box::new(LexAlter { update_password_require_current: Some(RequireCurrent::Yes), ..Default::default() }); }
        | PASSWORD REQUIRE_SYM CURRENT_SYM DEFAULT_SYM
          { $$ = Box::new(LexAlter { update_password_require_current: Some(RequireCurrent::Default), ..Default::default() }); }
        | PASSWORD REQUIRE_SYM CURRENT_SYM OPTIONAL_SYM
          { $$ = Box::new(LexAlter { update_password_require_current: Some(RequireCurrent::No), ..Default::default() }); }
        | FAILED_LOGIN_ATTEMPTS_SYM real_ulong_num
          {
            if $2 > i16::MAX as u64 {
                return Err(reported!(ER_WRONG_VALUE, "FAILED_LOGIN_ATTEMPTS", $2.to_string().as_str()).into());
            }
            $$ = Box::new(LexAlter { failed_login_attempts: Some($2 as u32), ..Default::default() });
          }
        | PASSWORD_LOCK_TIME_SYM real_ulong_num
          {
            if $2 > i16::MAX as u64 {
                return Err(reported!(ER_WRONG_VALUE, "PASSWORD_LOCK_TIME", $2.to_string().as_str()).into());
            }
            $$ = Box::new(LexAlter { password_lock_time: Some($2 as i32), ..Default::default() });
          }
        | PASSWORD_LOCK_TIME_SYM UNBOUNDED_SYM
          { $$ = Box::new(LexAlter { password_lock_time: Some(-1), ..Default::default() }); }
        ;

connect_options:
          %empty { $$ = Box::default(); }
        | WITH connect_option_list { $$ = $2; }
        ;

connect_option_list:
          connect_option_list connect_option
          {
            $$ = $1;
            $$.merge(*$2);
          }
        | connect_option
        ;

connect_option:
          MAX_QUERIES_PER_HOUR ulong_num
          { $$ = Box::new(UserResources { questions: Some($2 as u32), ..Default::default() }); }
        | MAX_UPDATES_PER_HOUR ulong_num
          { $$ = Box::new(UserResources { updates: Some($2 as u32), ..Default::default() }); }
        | MAX_CONNECTIONS_PER_HOUR ulong_num
          { $$ = Box::new(UserResources { conn_per_hour: Some($2 as u32), ..Default::default() }); }
        | MAX_USER_CONNECTIONS_SYM ulong_num
          { $$ = Box::new(UserResources { user_conn: Some($2 as u32), ..Default::default() }); }
        ;

user_func:
          USER '(' ')' { $$ = Box::default(); }
        ;

ev_alter_on_schedule_completion:
          %empty { $$ = (None, None); }
        | ON_SYM SCHEDULE_SYM ev_schedule_time { $$ = (Some($3), None); }
        | ev_on_completion { $$ = (None, Some($1)); }
        | ON_SYM SCHEDULE_SYM ev_schedule_time ev_on_completion { $$ = (Some($3), Some($4)); }
        ;

opt_ev_rename_to:
          %empty { $$ = None; }
        | RENAME TO_SYM sp_name { $$ = Some($3); }
        ;

opt_ev_sql_stmt:
          %empty { $$ = None; }
        | DO_SYM ev_sql_stmt { $$ = Some($2); }
        ;

ident_or_empty:
          %empty { $$ = None; }
        | ident { $$ = Some($1); }
        ;

opt_alter_table_actions:
          opt_alter_command_list
        | opt_alter_command_list alter_table_partition_options
          {
            $$ = $1;
            $$.1.push(*$2);
          }
        ;

standalone_alter_table_action:
          standalone_alter_commands { $$ = Box::new((AlterFlags::default(), $1)); }
        | alter_commands_modifier_list ',' standalone_alter_commands { $$ = Box::new(($1, $3)); }
        ;

alter_table_partition_options:
          partition_clause { $$ = Box::new(PtDdlTableOption::PartitionBy($1)); }
        | REMOVE_SYM PARTITIONING_SYM { $$ = Box::new(PtDdlTableOption::RemovePartitioning); }
        ;

opt_alter_command_list:
          %empty { $$ = Box::default(); }
        | alter_commands_modifier_list { $$ = Box::new(($1, Vec::new())); }
        | alter_list
        | alter_commands_modifier_list ',' alter_list
          {
            let mut flags = $1;
            flags.merge($3.0);
            $$ = Box::new((flags, $3.1));
          }
        ;

standalone_alter_commands:
          DISCARD_SYM TABLESPACE_SYM { $$ = Box::new(PtAlterTableStandaloneAction::DiscardTablespace); }
        | IMPORT TABLESPACE_SYM { $$ = Box::new(PtAlterTableStandaloneAction::ImportTablespace); }
        | ADD PARTITION_SYM opt_no_write_to_binlog
          { $$ = Box::new(PtAlterTableStandaloneAction::AddPartition { no_write_to_binlog: $3 }); }
        | ADD PARTITION_SYM opt_no_write_to_binlog '(' part_def_list ')'
          {
            $$ = Box::new(PtAlterTableStandaloneAction::AddPartitionDefList {
                no_write_to_binlog: $3,
                def_list: first_part_def_at(@4, $5),
            });
          }
        | ADD PARTITION_SYM opt_no_write_to_binlog PARTITIONS_SYM real_ulong_num
          { $$ = Box::new(PtAlterTableStandaloneAction::AddPartitionNum { no_write_to_binlog: $3, num_parts: $5 }); }
        | DROP PARTITION_SYM ident_string_list
          { $$ = Box::new(PtAlterTableStandaloneAction::DropPartition { partitions: $3 }); }
        | REBUILD_SYM PARTITION_SYM opt_no_write_to_binlog all_or_alt_part_name_list
          { $$ = Box::new(PtAlterTableStandaloneAction::RebuildPartition { no_write_to_binlog: $3, names: $4 }); }
        | OPTIMIZE PARTITION_SYM opt_no_write_to_binlog all_or_alt_part_name_list
          { $$ = Box::new(PtAlterTableStandaloneAction::OptimizePartition { no_write_to_binlog: $3, names: $4 }); }
        | ANALYZE_SYM PARTITION_SYM opt_no_write_to_binlog all_or_alt_part_name_list
          { $$ = Box::new(PtAlterTableStandaloneAction::AnalyzePartition { no_write_to_binlog: $3, names: $4 }); }
        | CHECK_SYM PARTITION_SYM all_or_alt_part_name_list opt_mi_check_types
          { $$ = Box::new(PtAlterTableStandaloneAction::CheckPartition { names: $3, options: $4 }); }
        | REPAIR PARTITION_SYM opt_no_write_to_binlog all_or_alt_part_name_list opt_mi_repair_types
          { $$ = Box::new(PtAlterTableStandaloneAction::RepairPartition { no_write_to_binlog: $3, names: $4, options: $5 }); }
        | COALESCE PARTITION_SYM opt_no_write_to_binlog real_ulong_num
          { $$ = Box::new(PtAlterTableStandaloneAction::CoalescePartition { no_write_to_binlog: $3, num_parts: $4 }); }
        | TRUNCATE_SYM PARTITION_SYM all_or_alt_part_name_list
          { $$ = Box::new(PtAlterTableStandaloneAction::TruncatePartition { names: $3 }); }
        | REORGANIZE_SYM PARTITION_SYM opt_no_write_to_binlog
          { $$ = Box::new(PtAlterTableStandaloneAction::ReorganizePartition { no_write_to_binlog: $3 }); }
        | REORGANIZE_SYM PARTITION_SYM opt_no_write_to_binlog ident_string_list INTO '(' part_def_list ')'
          {
            $$ = Box::new(PtAlterTableStandaloneAction::ReorganizePartitionInto {
                no_write_to_binlog: $3,
                partition_names: $4,
                into: first_part_def_at(@6, $7),
            });
          }
        | EXCHANGE_SYM PARTITION_SYM ident WITH TABLE_SYM table_ident opt_with_validation
          {
            $$ = Box::new(PtAlterTableStandaloneAction::ExchangePartition {
                partition_name: $3,
                table_name: *$6,
                validation: $7,
            });
          }
        | DISCARD_SYM PARTITION_SYM all_or_alt_part_name_list TABLESPACE_SYM
          { $$ = Box::new(PtAlterTableStandaloneAction::DiscardPartitionTablespace { names: $3 }); }
        | IMPORT PARTITION_SYM all_or_alt_part_name_list TABLESPACE_SYM
          { $$ = Box::new(PtAlterTableStandaloneAction::ImportPartitionTablespace { names: $3 }); }
        | SECONDARY_LOAD_SYM opt_use_partition opt_validation_only opt_guided
          {
            $$ = Box::new(PtAlterTableStandaloneAction::SecondaryLoad {
                validation_only: $3,
                guided: $4,
                opt_use_partition: $2,
            });
          }
        | SECONDARY_UNLOAD_SYM opt_use_partition
          { $$ = Box::new(PtAlterTableStandaloneAction::SecondaryUnload { opt_use_partition: $2 }); }
        ;

opt_with_validation:
          %empty { $$ = WithValidation::Default; }
        | with_validation
        ;

with_validation:
          WITH VALIDATION_SYM { $$ = WithValidation::With; }
        | WITHOUT_SYM VALIDATION_SYM { $$ = WithValidation::Without; }
        ;

all_or_alt_part_name_list:
          ALL { $$ = None; }
        | ident_string_list { $$ = Some($1); }
        ;

opt_validation_only:
          %empty { $$ = None; }
        | VALIDATE_SYM opt_validation_row_limit ONLY_SYM { $$ = Some($2); }
        ;

opt_validation_row_limit:
          %empty { $$ = ValidationRows::All; }
        | int64_literal ROWS_SYM { $$ = ValidationRows::Limit($1); }
        | ALL ROWS_SYM { $$ = ValidationRows::All; }
        ;

opt_guided:
          %empty { $$ = WithValidation::Default; }
        | GUIDED_SYM ON_SYM { $$ = WithValidation::With; }
        | GUIDED_SYM OFF_SYM { $$ = WithValidation::Without; }
        ;

alter_list:
          alter_list_item { $$ = Box::new((AlterFlags::default(), vec![*$1])); }
        | alter_list ',' alter_list_item
          {
            $$ = $1;
            $$.1.push(*$3);
          }
        | alter_list ',' alter_commands_modifier
          {
            $$ = $1;
            $$.0.merge($3);
          }
        | create_table_options_space_separated
          {
            let options = $1.into_iter().map(PtDdlTableOption::Option).collect();
            $$ = Box::new((AlterFlags::default(), options));
          }
        | alter_list ',' create_table_options_space_separated
          {
            $$ = $1;
            $$.1.extend($3.into_iter().map(PtDdlTableOption::Option));
          }
        ;

alter_commands_modifier_list:
          alter_commands_modifier
        | alter_commands_modifier_list ',' alter_commands_modifier
          {
            $$ = $1;
            $$.merge($3);
          }
        ;

alter_list_item:
          ADD opt_column ident field_def opt_references opt_place
          {
            $$ = Box::new(PtDdlTableOption::AddColumn(Box::new(PtColumnDef {
                pos: @$,
                field_ident: $3,
                field_def: *$4,
                opt_column_constraint: $5,
                opt_place: $6,
            })));
          }
        | ADD opt_column '(' table_element_list ')' { $$ = Box::new(PtDdlTableOption::AddColumns($4)); }
        | ADD table_constraint_def { $$ = Box::new(PtDdlTableOption::AddConstraint($2)); }
        | CHANGE opt_column ident ident field_def opt_place
          {
            $$ = Box::new(PtDdlTableOption::ChangeColumn(Box::new(PtAlterTableChangeColumn {
                pos: @$,
                old_name: $3,
                new_name: $4,
                field_def: *$5,
                opt_place: $6,
            })));
          }
        | MODIFY_SYM opt_column ident field_def opt_place
          {
            $$ = Box::new(PtDdlTableOption::ChangeColumn(Box::new(PtAlterTableChangeColumn {
                pos: @$,
                old_name: $3.clone(),
                new_name: $3,
                field_def: *$4,
                opt_place: $5,
            })));
          }
        | DROP opt_column ident opt_restrict { $$ = Box::new(PtDdlTableOption::DropColumn($3)); }
        | DROP FOREIGN KEY_SYM ident { $$ = Box::new(PtDdlTableOption::DropForeignKey($4)); }
        | DROP PRIMARY_SYM KEY_SYM { $$ = Box::new(PtDdlTableOption::DropKey("PRIMARY".into())); }
        | DROP key_or_index ident { $$ = Box::new(PtDdlTableOption::DropKey($3)); }
        | DROP CHECK_SYM ident { $$ = Box::new(PtDdlTableOption::DropCheckConstraint($3)); }
        | DROP CONSTRAINT ident { $$ = Box::new(PtDdlTableOption::DropConstraint($3)); }
        | DISABLE_SYM KEYS { $$ = Box::new(PtDdlTableOption::EnableKeys(false)); }
        | ENABLE_SYM KEYS { $$ = Box::new(PtDdlTableOption::EnableKeys(true)); }
        | ALTER opt_column ident SET_SYM DEFAULT_SYM signed_literal_or_null
          { $$ = Box::new(PtDdlTableOption::SetDefault { name: $3, expr_pos: @6, expr: Some($6) }); }
        | ALTER opt_column ident SET_SYM DEFAULT_SYM '(' expr ')'
          { $$ = Box::new(PtDdlTableOption::SetDefault { name: $3, expr_pos: @7, expr: Some($7) }); }
        | ALTER opt_column ident DROP DEFAULT_SYM
          { $$ = Box::new(PtDdlTableOption::SetDefault { name: $3, expr_pos: @5, expr: None }); }
        | ALTER opt_column ident SET_SYM MASKING_SYM POLICY_SYM ident
          { $$ = Box::new(PtDdlTableOption::SetMaskingPolicyName { name: $3, policy_name: Some($7) }); }
        | ALTER opt_column ident DROP MASKING_SYM POLICY_SYM
          { $$ = Box::new(PtDdlTableOption::SetMaskingPolicyName { name: $3, policy_name: None }); }
        | ALTER opt_column ident SET_SYM visibility
          { $$ = Box::new(PtDdlTableOption::ColumnVisibility { name: $3, is_visible: $5 }); }
        | ALTER INDEX_SYM ident visibility
          { $$ = Box::new(PtDdlTableOption::IndexVisible { name: $3, is_visible: $4 }); }
        | ALTER CHECK_SYM ident constraint_enforcement
          { $$ = Box::new(PtDdlTableOption::EnforceCheckConstraint { name: $3, is_enforced: $4 }); }
        | ALTER CONSTRAINT ident constraint_enforcement
          { $$ = Box::new(PtDdlTableOption::EnforceConstraint { name: $3, is_enforced: $4 }); }
        | RENAME opt_to table_ident { $$ = Box::new(PtDdlTableOption::Rename($3)); }
        | RENAME key_or_index ident TO_SYM ident { $$ = Box::new(PtDdlTableOption::RenameKey { from: $3, to: $5 }); }
        | RENAME COLUMN_SYM ident TO_SYM ident { $$ = Box::new(PtDdlTableOption::RenameColumn { from: $3, to: $5 }); }
        | CONVERT_SYM TO_SYM character_set charset_name opt_collate
          { $$ = Box::new(PtDdlTableOption::ConvertToCharset { charset: Some($4), collation: $5 }); }
        | CONVERT_SYM TO_SYM character_set DEFAULT_SYM opt_collate
          { $$ = Box::new(PtDdlTableOption::ConvertToCharset { charset: None, collation: $5 }); }
        | FORCE_SYM { $$ = Box::new(PtDdlTableOption::Force); }
        | ORDER_SYM BY alter_order_list { $$ = Box::new(PtDdlTableOption::Order($3)); }
        ;

alter_commands_modifier:
          alter_algorithm_option { $$ = AlterFlags::algo($1); }
        | alter_lock_option { $$ = AlterFlags::lock($1); }
        | with_validation { $$ = AlterFlags { validation: Some($1), ..Default::default() }; }
        ;

opt_index_lock_and_algorithm:
          %empty { $$ = AlterFlags::default(); }
        | alter_lock_option { $$ = AlterFlags::lock($1); }
        | alter_algorithm_option { $$ = AlterFlags::algo($1); }
        | alter_lock_option alter_algorithm_option
          { $$ = AlterFlags { lock: Some($1), algo: Some($2), validation: None }; }
        | alter_algorithm_option alter_lock_option
          { $$ = AlterFlags { algo: Some($1), lock: Some($2), validation: None }; }
        ;

alter_algorithm_option:
          ALGORITHM_SYM opt_equal alter_algorithm_option_value { $$ = $3; }
        ;

alter_algorithm_option_value:
          DEFAULT_SYM { $$ = AlterTableAlgorithm::Default; }
        | ident
          {
            $$ = match () {
                _ if $1.eq_ignore_ascii_case(b"INPLACE") => AlterTableAlgorithm::Inplace,
                _ if $1.eq_ignore_ascii_case(b"INSTANT") => AlterTableAlgorithm::Instant,
                _ if $1.eq_ignore_ascii_case(b"COPY") => AlterTableAlgorithm::Copy,
                _ => return Err(reported!(ER_UNKNOWN_ALTER_ALGORITHM, c_str(&$1)).into()),
            };
          }
        ;

alter_lock_option:
          LOCK_SYM opt_equal alter_lock_option_value { $$ = $3; }
        ;

alter_lock_option_value:
          DEFAULT_SYM { $$ = AlterTableLock::Default; }
        | ident
          {
            $$ = match () {
                _ if $1.eq_ignore_ascii_case(b"NONE") => AlterTableLock::None,
                _ if $1.eq_ignore_ascii_case(b"SHARED") => AlterTableLock::Shared,
                _ if $1.eq_ignore_ascii_case(b"EXCLUSIVE") => AlterTableLock::Exclusive,
                _ => return Err(reported!(ER_UNKNOWN_ALTER_LOCK, c_str(&$1)).into()),
            };
          }
        ;

opt_column:
          %empty
        | COLUMN_SYM
        ;

opt_ignore:
          %empty { $$ = false; }
        | IGNORE_SYM { $$ = true; }
        ;

opt_restrict:
          %empty
        | RESTRICT
        | CASCADE
        ;

opt_place:
          %empty { $$ = OptPlace::None; }
        | AFTER_SYM ident { $$ = OptPlace::After($2); }
        | FIRST_SYM { $$ = OptPlace::First; }
        ;

opt_to:
          %empty
        | TO_SYM
        | EQ
        | AS
        ;

group_replication:
          group_replication_start opt_group_replication_start_options
          {
            let connection = Box::new(std::mem::take(&mut p.replica_connection));
            $$ = Box::new(Statement::StartGroupReplication { connection });
          }
        | STOP_SYM GROUP_REPLICATION { $$ = Box::new(Statement::StopGroupReplication); }
        ;

group_replication_start:
          START_SYM GROUP_REPLICATION
        ;

opt_group_replication_start_options:
          %empty
        | group_replication_start_options
        ;

group_replication_start_options:
          group_replication_start_option
        | group_replication_start_options ',' group_replication_start_option
        ;

group_replication_start_option:
          group_replication_user
        | group_replication_password
        | group_replication_plugin_auth
        ;

group_replication_user:
          USER EQ TEXT_STRING_sys_nonewline
          {
            if $3.is_empty() {
                return Err(reported!(ER_GROUP_REPLICATION_USER_EMPTY_MSG).into());
            }
            p.replica_connection.user = Some($3);
          }
        ;

group_replication_password:
          PASSWORD EQ TEXT_STRING_sys_nonewline
          {
            if $3.len() > 32 {
                return Err(reported!(ER_GROUP_REPLICATION_PASSWORD_LENGTH).into());
            }
            p.replica_connection.password = Some($3);
            p.contains_plaintext_password = true;
          }
        ;

group_replication_plugin_auth:
          DEFAULT_AUTH_SYM EQ TEXT_STRING_sys_nonewline { p.replica_connection.plugin_auth = Some($3); }
        ;

stop_replica_stmt:
          STOP_SYM REPLICA_SYM opt_replica_thread_option_list opt_channel
          { $$ = Box::new(Statement::StopReplica { thread_options: $3, opt_channel_name: channel_name($4) }); }
        ;

start_replica_stmt:
          START_SYM REPLICA_SYM opt_replica_thread_option_list {} opt_replica_until opt_user_option opt_password_option opt_default_auth_option opt_plugin_dir_option {
            if *$3 & (REPLICA_SQL | REPLICA_IO) == REPLICA_SQL && !p.replica_connection.is_empty() {
                return Err(reported!(ER_SQLTHREAD_WITH_SECURE_REPLICA).into());
            }
          } opt_channel
          {
            $$ = Box::new(Statement::StartReplica(Box::new(StartReplica {
                thread_options: $3,
                until: $5.then(|| Box::new(std::mem::take(&mut p.mi))),
                connection: Box::new(std::mem::take(&mut p.replica_connection)),
                opt_channel_name: channel_name($11),
            })));
          }
        ;

start:
          START_SYM TRANSACTION_SYM opt_start_transaction_option_list
          {
            const BOTH: u32 = MYSQL_START_TRANS_OPT_READ_ONLY | MYSQL_START_TRANS_OPT_READ_WRITE;
            if $3 & BOTH == BOTH {
                return Err(p.syntax_error().into());
            }
            $$ = Box::new(Statement::Begin { start_transaction_opt: $3 });
          }
        ;

opt_start_transaction_option_list:
          %empty { $$ = 0; }
        | start_transaction_option_list
        ;

start_transaction_option_list:
          start_transaction_option
        | start_transaction_option_list ',' start_transaction_option { $$ = $1 | $3; }
        ;

start_transaction_option:
          WITH CONSISTENT_SYM SNAPSHOT_SYM { $$ = MYSQL_START_TRANS_OPT_WITH_CONS_SNAPSHOT; }
        | READ_SYM ONLY_SYM { $$ = MYSQL_START_TRANS_OPT_READ_ONLY; }
        | READ_SYM WRITE_SYM { $$ = MYSQL_START_TRANS_OPT_READ_WRITE; }
        ;

opt_user_option:
          %empty
        | USER EQ TEXT_STRING_sys { p.replica_connection.user = Some($3); }
        ;

opt_password_option:
          %empty
        | PASSWORD EQ TEXT_STRING_sys
          {
            p.replica_connection.password = Some($3);
            p.contains_plaintext_password = true;
          }
        ;

opt_default_auth_option:
          %empty
        | DEFAULT_AUTH_SYM EQ TEXT_STRING_sys { p.replica_connection.plugin_auth = Some($3); }
        ;

opt_plugin_dir_option:
          %empty
        | PLUGIN_DIR_SYM EQ TEXT_STRING_sys { p.replica_connection.plugin_dir = Some($3); }
        ;

opt_replica_thread_option_list:
          %empty { $$ = 0; }
        | replica_thread_option_list
        ;

replica_thread_option_list:
          replica_thread_option
        | replica_thread_option_list ',' replica_thread_option { $$ = $1 | $3; }
        ;

replica_thread_option:
          SQL_THREAD { $$ = REPLICA_SQL; }
        | RELAY_THREAD { $$ = REPLICA_IO; }
        ;

opt_replica_until:
          %empty { $$ = false; }
        | UNTIL_SYM replica_until
          {
            check_until(&p.mi)?;
            $$ = true;
          }
        ;

replica_until:
          source_file_def
        | replica_until ',' source_file_def
        | SQL_BEFORE_GTIDS EQ TEXT_STRING_sys { p.mi.gtid = Some(UntilGtid { after: false, gtid: $3 }); }
        | SQL_AFTER_GTIDS EQ TEXT_STRING_sys { p.mi.gtid = Some(UntilGtid { after: true, gtid: $3 }); }
        | SQL_AFTER_MTS_GAPS { p.mi.until_after_gaps = true; }
        ;

checksum:
          CHECKSUM_SYM table_or_tables table_list opt_checksum_type
          { $$ = Box::new(Statement::ChecksumTable { tables: $3, flags: $4 }); }
        ;

opt_checksum_type:
          %empty { $$ = 0; }
        | QUICK { $$ = T_QUICK; }
        | EXTENDED_SYM { $$ = T_EXTEND; }
        ;

repair_table_stmt:
          REPAIR opt_no_write_to_binlog table_or_tables table_list opt_mi_repair_types
          { $$ = Box::new(Statement::RepairTable { no_write_to_binlog: $2, tables: $4, options: $5 }); }
        ;

opt_mi_repair_types:
          %empty { $$ = MiFlags { flags: T_MEDIUM, sql_flags: 0 }; }
        | mi_repair_types
        ;

mi_repair_types:
          mi_repair_type
        | mi_repair_types mi_repair_type { $$ = $1 | $2; }
        ;

mi_repair_type:
          QUICK { $$ = MiFlags { flags: T_QUICK, sql_flags: 0 }; }
        | EXTENDED_SYM { $$ = MiFlags { flags: T_EXTEND, sql_flags: 0 }; }
        | USE_FRM { $$ = MiFlags { flags: 0, sql_flags: TT_USEFRM }; }
        ;

analyze_table_stmt:
          ANALYZE_SYM opt_no_write_to_binlog table_or_tables table_list opt_histogram
          { $$ = Box::new(Statement::AnalyzeTable { no_write_to_binlog: $2, tables: $4, histogram: $5 }); }
        ;

opt_histogram_auto_update:
          %empty { $$ = false; }
        | MANUAL_SYM UPDATE_SYM { $$ = false; }
        | AUTO_SYM UPDATE_SYM { $$ = true; }
        ;

opt_histogram_num_buckets:
          %empty { $$ = 100; }
        | WITH NUM BUCKETS_SYM
          {
            const MAX_NUMBER_OF_HISTOGRAM_BUCKETS: u64 = 1024;
            let num = number(&$2);
            if num < 1 || num > MAX_NUMBER_OF_HISTOGRAM_BUCKETS {
                return Err(reported!(ER_DATA_OUT_OF_RANGE, "Number of buckets", "ANALYZE TABLE").into());
            }
            $$ = num as u32;
          }
        ;

opt_histogram_update_param:
          opt_histogram_num_buckets opt_histogram_auto_update
          { $$ = HistogramParam::Buckets { num_buckets: $1, auto_update: $2 }; }
        | USING DATA_SYM TEXT_STRING_literal { $$ = HistogramParam::Data($3); }
        ;

opt_histogram:
          %empty { $$ = Box::default(); }
        | UPDATE_SYM HISTOGRAM_SYM ON_SYM ident_string_list opt_histogram_update_param
          { $$ = Box::new(Histogram::Update { columns: $4, param: $5 }); }
        | DROP HISTOGRAM_SYM ON_SYM ident_string_list { $$ = Box::new(Histogram::Drop { columns: $4 }); }
        ;

binlog_base64_event:
          BINLOG_SYM TEXT_STRING_sys { $$ = Box::new(Statement::BinlogBase64Event { binlog_stmt_arg: $2 }); }
        ;

check_table_stmt:
          CHECK_SYM table_or_tables table_list opt_mi_check_types
          {
            if p.in_stored_program() {
                p.defer_error(reported!(ER_SP_BADSTATEMENT, "CHECK"));
            }
            $$ = Box::new(Statement::CheckTable { tables: $3, options: $4 });
          }
        ;

opt_mi_check_types:
          %empty { $$ = MiFlags { flags: T_MEDIUM, sql_flags: 0 }; }
        | mi_check_types
        ;

mi_check_types:
          mi_check_type
        | mi_check_type mi_check_types { $$ = $1 | $2; }
        ;

mi_check_type:
          QUICK { $$ = MiFlags { flags: T_QUICK, sql_flags: 0 }; }
        | FAST_SYM { $$ = MiFlags { flags: T_FAST, sql_flags: 0 }; }
        | MEDIUM_SYM { $$ = MiFlags { flags: T_MEDIUM, sql_flags: 0 }; }
        | EXTENDED_SYM { $$ = MiFlags { flags: T_EXTEND, sql_flags: 0 }; }
        | CHANGED { $$ = MiFlags { flags: T_CHECK_ONLY_CHANGED, sql_flags: 0 }; }
        | FOR_SYM UPGRADE_SYM { $$ = MiFlags { flags: 0, sql_flags: TT_FOR_UPGRADE }; }
        ;

optimize_table_stmt:
          OPTIMIZE opt_no_write_to_binlog table_or_tables table_list
          { $$ = Box::new(Statement::OptimizeTable { no_write_to_binlog: $2, tables: $4 }); }
        ;

opt_no_write_to_binlog:
          %empty { $$ = false; }
        | NO_WRITE_TO_BINLOG { $$ = true; }
        | LOCAL_SYM { $$ = true; }
        ;

rename:
          RENAME table_or_tables {} table_to_table_list { $$ = Box::new(Statement::RenameTable($4)); }
        | RENAME USER rename_list { $$ = Box::new(Statement::RenameUser($3)); }
        ;

rename_list:
          user TO_SYM user { $$ = vec![(*$1, *$3)]; }
        | rename_list ',' user TO_SYM user
          {
            $$ = $1;
            $$.push((*$3, *$5));
          }
        ;

table_to_table_list:
          table_to_table { $$ = vec![*$1]; }
        | table_to_table_list ',' table_to_table
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

table_to_table:
          table_ident TO_SYM table_ident { $$ = Box::new((*$1, *$3)); }
        ;

keycache_stmt:
          CACHE_SYM INDEX_SYM keycache_list IN_SYM key_cache_name
          { $$ = Box::new(Statement::CacheIndex { tables: $3, key_cache_name: $5 }); }
        | CACHE_SYM INDEX_SYM table_ident adm_partition opt_cache_key_list IN_SYM key_cache_name
          {
            let table = KeycacheTable { table: *$3, partition: $4, opt_cache_key_list: $5, ignore_leaves: false };
            $$ = Box::new(Statement::CacheIndex { tables: vec![table], key_cache_name: $7 });
          }
        ;

keycache_list:
          assign_to_keycache { $$ = vec![*$1]; }
        | keycache_list ',' assign_to_keycache
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

assign_to_keycache:
          table_ident opt_cache_key_list
          {
            $$ = Box::new(KeycacheTable {
                table: *$1,
                partition: AdmPartition::None,
                opt_cache_key_list: $2,
                ignore_leaves: false,
            });
          }
        ;

key_cache_name:
          ident
        | DEFAULT_SYM { $$ = "default".into(); }
        ;

preload_stmt:
          LOAD INDEX_SYM INTO CACHE_SYM table_ident adm_partition opt_cache_key_list opt_ignore_leaves
          {
            let table = KeycacheTable { table: *$5, partition: $6, opt_cache_key_list: $7, ignore_leaves: $8 };
            $$ = Box::new(Statement::LoadIndex { tables: vec![table] });
          }
        | LOAD INDEX_SYM INTO CACHE_SYM preload_list { $$ = Box::new(Statement::LoadIndex { tables: $5 }); }
        ;

preload_list:
          preload_keys { $$ = vec![*$1]; }
        | preload_list ',' preload_keys
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

preload_keys:
          table_ident opt_cache_key_list opt_ignore_leaves
          {
            $$ = Box::new(KeycacheTable {
                table: *$1,
                partition: AdmPartition::None,
                opt_cache_key_list: $2,
                ignore_leaves: $3,
            });
          }
        ;

adm_partition:
          PARTITION_SYM '(' all_or_alt_part_name_list ')' { $$ = AdmPartition::new($3); }
        ;

opt_cache_key_list:
          %empty { $$ = None; }
        | key_or_index '(' opt_key_usage_list ')'
          { $$ = Some(init_index_hints($3, IndexHintType::Use, INDEX_HINT_MASK_ALL)); }
        ;

opt_ignore_leaves:
          %empty { $$ = false; }
        | IGNORE_SYM LEAVES { $$ = true; }
        ;

select_stmt:
          query_expression
          { $$ = Box::new(PtSelectStmt { pos: @$, is_do: false, qe: $1, into: None, has_trailing_locking_clauses: false }); }
        | query_expression locking_clause_list
          {
            $$ = Box::new(PtSelectStmt {
                pos: @$,
                is_do: false,
                qe: locking(@$, $1, $2),
                into: None,
                has_trailing_locking_clauses: true,
            });
          }
        | select_stmt_with_into
        ;

select_stmt_with_into:
          '(' select_stmt_with_into ')'
          {
            $$ = $2;
            $$.pos = @$;
          }
        | query_expression into_clause
          { $$ = Box::new(PtSelectStmt { pos: @$, is_do: false, qe: $1, into: Some($2), has_trailing_locking_clauses: false }); }
        | query_expression into_clause locking_clause_list
          {
            $$ = Box::new(PtSelectStmt {
                pos: @$,
                is_do: false,
                qe: locking(@$, $1, $3),
                into: Some($2),
                has_trailing_locking_clauses: true,
            });
          }
        | query_expression locking_clause_list into_clause
          {
            $$ = Box::new(PtSelectStmt {
                pos: @$,
                is_do: false,
                qe: locking(@$, $1, $2),
                into: Some($3),
                has_trailing_locking_clauses: false,
            });
          }
        ;

query_expression:
          query_expression_body opt_order_clause opt_limit_clause { $$ = query_expression(@$, None, $1.0, $2, $3); }
        | with_clause query_expression_body opt_order_clause opt_limit_clause
          { $$ = query_expression(@$, Some($1), $2.0, $3, $4); }
        ;

query_expression_body:
          query_primary { $$ = ($1, false); }
        | query_expression_parens %prec PREFER_PARENTHESES { $$ = ($1, true); }
        | query_expression_body UNION_SYM union_option query_expression_body
          { $$ = (flatten_equal_set_ops(@$, SetopType::Union, $1.0, $3, $4.0, $4.1), false); }
        | query_expression_body EXCEPT_SYM union_option query_expression_body
          { $$ = (flatten_equal_set_ops(@$, SetopType::Except, $1.0, $3, $4.0, $4.1), false); }
        | query_expression_body INTERSECT_SYM union_option query_expression_body
          { $$ = (flatten_equal_set_ops(@$, SetopType::Intersect, $1.0, $3, $4.0, $4.1), false); }
        ;

query_expression_parens:
          '(' query_expression_parens ')'
          {
            $$ = $2;
            $$.pos = @$;
          }
        | '(' query_expression_with_opt_locking_clauses ')'
          {
            $$ = $2;
            $$.pos = @$;
          }
        ;

query_primary:
          query_specification
        | table_value_constructor
          {
            $$ = query_expression_body(
                @$,
                QueryExpressionBodyKind::TableValueConstructor(PtInsertValuesList { pos: @1, many_values: $1 }),
            );
          }
        | explicit_table { $$ = explicit_table(@$, $1); }
        ;

query_specification:
          SELECT_SYM select_options select_item_list into_clause opt_from_clause opt_where_clause opt_group_clause opt_having_clause opt_window_clause opt_qualify_clause
          {
            $$ = query_expression_body(
                @$,
                QueryExpressionBodyKind::QuerySpecification(PtQuerySpecification {
                    opt_hints: $1,
                    options: $2,
                    item_list: *$3,
                    opt_into1: Some($4),
                    is_from_clause_implicit: @5.raw.is_empty(),
                    from_clause: $5,
                    opt_where_clause: $6,
                    opt_group_clause: $7.map(|group| *group),
                    opt_having_clause: $8,
                    opt_window_clause: $9,
                    opt_qualify_clause: $10,
                }),
            );
          }
        | SELECT_SYM select_options select_item_list opt_from_clause opt_where_clause opt_group_clause opt_having_clause opt_window_clause opt_qualify_clause
          {
            $$ = query_expression_body(
                @$,
                QueryExpressionBodyKind::QuerySpecification(PtQuerySpecification {
                    opt_hints: $1,
                    options: $2,
                    item_list: *$3,
                    opt_into1: None,
                    is_from_clause_implicit: @4.raw.is_empty(),
                    from_clause: $4,
                    opt_where_clause: $5,
                    opt_group_clause: $6.map(|group| *group),
                    opt_having_clause: $7,
                    opt_window_clause: $8,
                    opt_qualify_clause: $9,
                }),
            );
          }
        ;

opt_from_clause:
          %empty %prec EMPTY_FROM_CLAUSE { $$ = Vec::new(); }
        | from_clause
        ;

from_clause:
          FROM from_tables { $$ = $2; }
        ;

from_tables:
          DUAL_SYM { $$ = Vec::new(); }
        | table_reference_list
        ;

table_reference_list:
          table_reference { $$ = vec![$1]; }
        | table_reference_list ',' table_reference
          {
            $$ = $1;
            $$.push($3);
          }
        ;

table_value_constructor:
          VALUES values_row_list { $$ = $2; }
        ;

explicit_table:
          TABLE_SYM table_ident { $$ = table_factor(@$, *$2); }
        ;

select_options:
          %empty { $$ = 0; }
        | select_option_list
        ;

select_option_list:
          select_option_list select_option { $$ = $1 | $2; }
        | select_option
        ;

select_option:
          query_spec_option
        | SQL_NO_CACHE_SYM
          {
            p.lip.push_deprecated_warn_no_replacement("SQL_NO_CACHE");
            $$ = 0;
          }
        ;

locking_clause_list:
          locking_clause_list locking_clause
          {
            $$ = $1;
            $$.push(*$2);
          }
        | locking_clause { $$ = vec![*$1]; }
        ;

locking_clause:
          FOR_SYM lock_strength opt_locked_row_action
          { $$ = Box::new(PtLockingClause { pos: @$, lock_strength: $2, locked_row_action: $3, tables: None }); }
        | FOR_SYM lock_strength table_locking_list opt_locked_row_action
          { $$ = Box::new(PtLockingClause { pos: @$, lock_strength: $2, locked_row_action: $4, tables: Some($3) }); }
        | LOCK_SYM IN_SYM SHARE_SYM MODE_SYM
          {
            $$ = Box::new(PtLockingClause {
                pos: @$,
                lock_strength: LockStrength::Share,
                locked_row_action: LockedRowAction::Wait,
                tables: None,
            });
          }
        ;

lock_strength:
          UPDATE_SYM { $$ = LockStrength::Update; }
        | SHARE_SYM { $$ = LockStrength::Share; }
        ;

table_locking_list:
          OF_SYM table_alias_ref_list { $$ = $2; }
        ;

opt_locked_row_action:
          %empty { $$ = LockedRowAction::Wait; }
        | locked_row_action
        ;

locked_row_action:
          SKIP_SYM LOCKED_SYM { $$ = LockedRowAction::Skip; }
        | NOWAIT_SYM { $$ = LockedRowAction::Nowait; }
        ;

select_item_list:
          select_item_list ',' select_item
          {
            $$ = $1;
            $$.pos = @$;
            $$.value.push($3);
          }
        | select_item { $$ = Box::new(PtSelectItemList { pos: @$, value: vec![$1] }); }
        | '*'
          {
            let kind = PtExprKind::Asterisk { opt_schema_name: None, opt_table_name: None };
            $$ = Box::new(PtSelectItemList { pos: @$, value: vec![expr(@$, kind)] });
          }
        ;

select_item:
          table_wild
        | expr select_alias { $$ = expr(@$, PtExprKind::ExprWithAlias { expr: $1, expr_loc: @1.cpp, alias: $2 }); }
        ;

select_alias:
          %empty { $$ = None; }
        | AS ident { $$ = Some($2); }
        | AS TEXT_STRING_validated { $$ = Some($2); }
        | ident { $$ = Some($1); }
        | TEXT_STRING_validated { $$ = Some($1); }
        ;

optional_braces:
          %empty
        | '(' ')'
        ;

expr:
          expr or expr %prec OR_SYM { $$ = flatten_associative_operator(@$, ItemCondOr, $1, $3); }
        | expr XOR expr %prec XOR { $$ = func(@$, ItemFuncXor, [$1, $3]); }
        | expr and expr %prec AND_SYM { $$ = flatten_associative_operator(@$, ItemCondAnd, $1, $3); }
        | NOT_SYM expr %prec NOT_SYM { $$ = truth_transform(@$, $2, BoolTest::Negated); }
        | bool_pri IS TRUE_SYM %prec IS { $$ = truth_transform(@$, $1, BoolTest::IsTrue); }
        | bool_pri IS not TRUE_SYM %prec IS { $$ = truth_transform(@$, $1, BoolTest::NotTrue); }
        | bool_pri IS FALSE_SYM %prec IS { $$ = truth_transform(@$, $1, BoolTest::IsFalse); }
        | bool_pri IS not FALSE_SYM %prec IS { $$ = truth_transform(@$, $1, BoolTest::NotFalse); }
        | bool_pri IS UNKNOWN_SYM %prec IS { $$ = func(@$, ItemFuncIsnull, [$1]); }
        | bool_pri IS not UNKNOWN_SYM %prec IS { $$ = func(@$, ItemFuncIsnotnull, [$1]); }
        | bool_pri %prec SET_VAR
        ;

bool_pri:
          bool_pri IS NULL_SYM %prec IS { $$ = func(@$, ItemFuncIsnull, [$1]); }
        | bool_pri IS not NULL_SYM %prec IS { $$ = func(@$, ItemFuncIsnotnull, [$1]); }
        | bool_pri comp_op predicate
          { $$ = expr(@$, PtExprKind::CompOp { left: $1, boolfunc2creator: $2, right: $3 }); }
        | bool_pri comp_op all_or_any table_subquery %prec EQ
          {
            if $2 == CompCreator::Equal {
                return Err(p.syntax_error_at(@2).into());
            }
            $$ = expr(@$, PtExprKind::CompOpAll { left: $1, comp_op: $2, is_all: $3, subselect: $4 });
          }
        | predicate %prec SET_VAR
        ;

predicate:
          bit_expr IN_SYM table_subquery { $$ = expr(@$, PtExprKind::InSubselect { left: $1, subquery: $3 }); }
        | bit_expr not IN_SYM table_subquery
          {
            let item = expr(@$, PtExprKind::InSubselect { left: $1, subquery: $4 });
            $$ = truth_transform(@$, item, BoolTest::Negated);
          }
        | bit_expr IN_SYM '(' expr ')'
          { $$ = expr(@$, PtExprKind::HandleSql2003Note184Exception { left: $1, is_negation: false, right: $4 }); }
        | bit_expr IN_SYM '(' expr ',' expr_list ')'
          { $$ = expr(@$, PtExprKind::FuncIn { list: front([$1, $4], $6), is_negation: false }); }
        | bit_expr not IN_SYM '(' expr ')'
          { $$ = expr(@$, PtExprKind::HandleSql2003Note184Exception { left: $1, is_negation: true, right: $5 }); }
        | bit_expr not IN_SYM '(' expr ',' expr_list ')'
          { $$ = expr(@$, PtExprKind::FuncIn { list: front([$1, $5], $7), is_negation: true }); }
        | bit_expr MEMBER_SYM opt_of '(' simple_expr ')' { $$ = func(@$, ItemFuncMemberOf, [$1, $5]); }
        | bit_expr BETWEEN_SYM bit_expr AND_SYM predicate
          { $$ = expr(@$, PtExprKind::FuncBetween { args: list_of([$1, $3, $5]), is_negation: false }); }
        | bit_expr not BETWEEN_SYM bit_expr AND_SYM predicate
          { $$ = expr(@$, PtExprKind::FuncBetween { args: list_of([$1, $4, $6]), is_negation: true }); }
        | bit_expr SOUNDS_SYM LIKE bit_expr
          {
            let left = func(@$, ItemFuncSoundex, [$1]);
            let right = func(@$, ItemFuncSoundex, [$4]);
            $$ = func(@$, ItemFuncEq, [left, right]);
          }
        | bit_expr LIKE simple_expr { $$ = func(@$, ItemFuncLike, [$1, $3]); }
        | bit_expr LIKE simple_expr ESCAPE_SYM simple_expr %prec LIKE { $$ = func(@$, ItemFuncLike, [$1, $3, $5]); }
        | bit_expr not LIKE simple_expr { $$ = func(@$, ItemFuncNot, [func(@$, ItemFuncLike, [$1, $4])]); }
        | bit_expr not LIKE simple_expr ESCAPE_SYM simple_expr %prec LIKE
          { $$ = func(@$, ItemFuncNot, [func(@$, ItemFuncLike, [$1, $4, $6])]); }
        | bit_expr REGEXP bit_expr { $$ = func(@1, ItemFuncRegexpLike, [$1, $3]); }
        | bit_expr not REGEXP bit_expr
          { $$ = truth_transform(@$, func(@$, ItemFuncRegexpLike, [$1, $4]), BoolTest::Negated); }
        | bit_expr %prec SET_VAR
        ;

opt_of:
          OF_SYM
        | %empty
        ;

bit_expr:
          bit_expr '|' bit_expr %prec '|' { $$ = func(@$, ItemFuncBitOr, [$1, $3]); }
        | bit_expr '&' bit_expr %prec '&' { $$ = func(@$, ItemFuncBitAnd, [$1, $3]); }
        | bit_expr SHIFT_LEFT bit_expr %prec SHIFT_LEFT { $$ = func(@$, ItemFuncShiftLeft, [$1, $3]); }
        | bit_expr SHIFT_RIGHT bit_expr %prec SHIFT_RIGHT { $$ = func(@$, ItemFuncShiftRight, [$1, $3]); }
        | bit_expr '+' bit_expr %prec '+' { $$ = func(@$, ItemFuncPlus, [$1, $3]); }
        | bit_expr '-' bit_expr %prec '-' { $$ = func(@$, ItemFuncMinus, [$1, $3]); }
        | bit_expr '+' INTERVAL_SYM expr interval %prec '+' { $$ = add_interval(@$, $1, $4, $5, false); }
        | bit_expr '-' INTERVAL_SYM expr interval %prec '-' { $$ = add_interval(@$, $1, $4, $5, true); }
        | bit_expr '*' bit_expr %prec '*' { $$ = func(@$, ItemFuncMul, [$1, $3]); }
        | bit_expr '/' bit_expr %prec '/' { $$ = func(@$, ItemFuncDiv, [$1, $3]); }
        | bit_expr '%' bit_expr %prec '%' { $$ = func(@$, ItemFuncMod, [$1, $3]); }
        | bit_expr DIV_SYM bit_expr %prec DIV_SYM { $$ = func(@$, ItemFuncDivInt, [$1, $3]); }
        | bit_expr MOD_SYM bit_expr %prec MOD_SYM { $$ = func(@$, ItemFuncMod, [$1, $3]); }
        | bit_expr '^' bit_expr { $$ = func(@$, ItemFuncBitXor, [$1, $3]); }
        | simple_expr %prec SET_VAR
        ;

or:
          OR_SYM
        | OR2_SYM
        ;

and:
          AND_SYM
        | AND_AND_SYM { p.lip.push_deprecated_warn("&&", "AND"); }
        ;

not:
          NOT_SYM
        | NOT2_SYM
        ;

not2:
          '!' { p.lip.push_deprecated_warn("!", "NOT"); }
        | NOT2_SYM
        ;

comp_op:
          EQ { $$ = CompCreator::Eq; }
        | EQUAL_SYM { $$ = CompCreator::Equal; }
        | GE { $$ = CompCreator::Ge; }
        | GT_SYM { $$ = CompCreator::Gt; }
        | LE { $$ = CompCreator::Le; }
        | LT { $$ = CompCreator::Lt; }
        | NE { $$ = CompCreator::Ne; }
        ;

all_or_any:
          ALL { $$ = true; }
        | ANY_SYM { $$ = false; }
        ;

simple_expr:
          simple_ident
        | function_call_keyword
        | function_call_nonkeyword
        | function_call_generic
        | function_call_conflict
        | simple_expr COLLATE_SYM ident_or_text %prec NEG
          {
            let collation = p.user_defined_collation($3)?;
            $$ = expr(@$, PtExprKind::FuncSetCollation { expr: $1, collation });
          }
        | literal_or_null
        | param_marker
        | rvalue_system_or_user_variable
        | in_expression_user_variable_assignment
        | set_function_specification
        | window_func_call
        | simple_expr OR_OR_SYM simple_expr { $$ = func(@$, ItemFuncConcat, [$1, $3]); }
        | '+' simple_expr %prec NEG
          {
            $$ = $2;
            $$.pos = @$;
          }
        | '-' simple_expr %prec NEG { $$ = func(@$, ItemFuncNeg, [$2]); }
        | '~' simple_expr %prec NEG { $$ = func(@$, ItemFuncBitNeg, [$2]); }
        | not2 simple_expr %prec NEG { $$ = truth_transform(@$, $2, BoolTest::Negated); }
        | row_subquery { $$ = expr(@$, PtExprKind::SinglerowSubselect { subselect: $1 }); }
        | '(' expr ')'
          {
            $$ = $2;
            $$.pos = @$;
          }
        | '(' expr ',' expr_list ')' { $$ = func_list(@$, ItemRow, front([$2], $4)); }
        | ROW_SYM '(' expr ',' expr_list ')' { $$ = func_list(@$, ItemRow, front([$3], $5)); }
        | EXISTS table_subquery { $$ = expr(@$, PtExprKind::ExistsSubselect { subselect: $2 }); }
        | '{' ident expr '}' { $$ = expr(@$, PtExprKind::OdbcDate { ident: $2, expr: $3 }); }
        | MATCH ident_list_arg AGAINST '(' bit_expr fulltext_options ')'
          { $$ = expr(@$, PtExprKind::FuncMatch { a: $2, against: $5, flags: $6 }); }
        | BINARY_SYM simple_expr %prec NEG
          {
            p.lip.push_deprecated_warn("BINARY expr", "CAST");
            let mut binary = CastType::new(CastTarget::Char);
            binary.charset = Some(my_charset_bin);
            $$ = p.create_func_cast(@$, $2, binary, false)?;
          }
        | CAST_SYM '(' expr AS cast_type opt_array_cast ')' { $$ = p.create_func_cast(@$, $3, *$5, $6)?; }
        | CAST_SYM '(' expr AT_SYM LOCAL_SYM AS cast_type opt_array_cast ')'
          { return Err(reported!(ER_NOT_SUPPORTED_YET, "AT LOCAL").into()); }
        | CAST_SYM '(' expr AT_SYM TIME_SYM ZONE_SYM opt_interval TEXT_STRING_literal AS DATETIME_SYM type_datetime_precision ')'
          {
            let datetime = expr(@3, PtExprKind::FuncAtTimeZone { datetime: $3, specifier: $8, is_interval: $7 });
            let mut cast_type = CastType::new(CastTarget::Datetime);
            cast_type.dec = $11;
            $$ = p.create_func_cast(@$, datetime, cast_type, false)?;
          }
        | CASE_SYM opt_expr when_list opt_else END
          { $$ = expr(@$, PtExprKind::FuncCase { when_list: $3, first_expr: $2, else_expr: $4 }); }
        | CONVERT_SYM '(' expr ',' cast_type ')' { $$ = p.create_func_cast(@$, $3, *$5, false)?; }
        | CONVERT_SYM '(' expr USING charset_name ')'
          { $$ = expr(@$, PtExprKind::FuncConvCharset { expr: $3, charset: $5 }); }
        | DEFAULT_SYM '(' simple_ident ')' { $$ = expr(@$, PtExprKind::DefaultValue { expr: Some($3) }); }
        | VALUES '(' simple_ident_nospvar ')' { $$ = expr(@$, PtExprKind::InsertValue { expr: $3 }); }
        | INTERVAL_SYM expr interval '+' expr %prec INTERVAL_SYM { $$ = add_interval(@$, $5, $2, $3, false); }
        | simple_ident JSON_SEPARATOR_SYM TEXT_STRING_literal
          {
            let path = expr(@3, PtExprKind::String { str: $3 });
            $$ = func(@$, ItemFuncJsonExtract, [$1, path]);
          }
        | simple_ident JSON_UNQUOTED_SEPARATOR_SYM TEXT_STRING_literal
          {
            let path = expr(@3, PtExprKind::String { str: $3 });
            let extract = func(@$, ItemFuncJsonExtract, [$1, path]);
            $$ = func(@$, ItemFuncJsonUnquote, [extract]);
          }
        ;

opt_array_cast:
          %empty { $$ = false; }
        | ARRAY_SYM { $$ = true; }
        ;

function_call_keyword:
          CHAR_SYM '(' expr_list ')' { $$ = expr(@$, PtExprKind::FuncChar { list: $3, charset: None }); }
        | CHAR_SYM '(' expr_list USING charset_name ')'
          { $$ = expr(@$, PtExprKind::FuncChar { list: $3, charset: Some($5) }); }
        | CURRENT_USER optional_braces { $$ = func(@$, ItemFuncCurrentUser, []); }
        | DATE_SYM '(' expr ')' { $$ = func(@$, ItemTypecastDate, [$3]); }
        | DAY_SYM '(' expr ')' { $$ = func(@$, ItemFuncDayofmonth, [$3]); }
        | HOUR_SYM '(' expr ')' { $$ = func(@$, ItemFuncHour, [$3]); }
        | INSERT_SYM '(' expr ',' expr ',' expr ',' expr ')' { $$ = func(@$, ItemFuncInsert, [$3, $5, $7, $9]); }
        | INTERVAL_SYM '(' expr ',' expr ')' %prec INTERVAL_SYM { $$ = func(@$, ItemFuncInterval, [$3, $5]); }
        | INTERVAL_SYM '(' expr ',' expr ',' expr_list ')' %prec INTERVAL_SYM
          { $$ = func_list(@$, ItemFuncInterval, front([$3, $5], $7)); }
        | JSON_DUALITY_OBJECT_SYM '(' opt_jdv_table_tags jdv_name_value_list ')'
          { $$ = p.json_duality_object(@$, $3, $4)?; }
        | JSON_VALUE_SYM '(' simple_expr ',' text_literal opt_returning_type opt_on_empty_or_error ')'
          { $$ = p.create_func_json_value(@3, $3, expr(@5, PtExprKind::TextLiteral($5)), *$6, *$7)?; }
        | LEFT '(' expr ',' expr ')' { $$ = func(@$, ItemFuncLeft, [$3, $5]); }
        | MINUTE_SYM '(' expr ')' { $$ = func(@$, ItemFuncMinute, [$3]); }
        | MONTH_SYM '(' expr ')' { $$ = func(@$, ItemFuncMonth, [$3]); }
        | RIGHT '(' expr ',' expr ')' { $$ = func(@$, ItemFuncRight, [$3, $5]); }
        | SECOND_SYM '(' expr ')' { $$ = func(@$, ItemFuncSecond, [$3]); }
        | TIME_SYM '(' expr ')' { $$ = func(@$, ItemTypecastTime, [$3]); }
        | TIMESTAMP_SYM '(' expr ')' { $$ = func(@$, ItemTypecastDatetime, [$3]); }
        | TIMESTAMP_SYM '(' expr ',' expr ')' { $$ = expr(@$, PtExprKind::FuncAddTime { args: list_of([$3, $5]) }); }
        | TRIM '(' expr ')' { $$ = trim(@$, [$3], TrimMode::BothDefault); }
        | TRIM '(' LEADING expr FROM expr ')' { $$ = trim(@$, [$6, $4], TrimMode::Leading); }
        | TRIM '(' TRAILING expr FROM expr ')' { $$ = trim(@$, [$6, $4], TrimMode::Trailing); }
        | TRIM '(' BOTH expr FROM expr ')' { $$ = trim(@$, [$6, $4], TrimMode::Both); }
        | TRIM '(' LEADING FROM expr ')' { $$ = trim(@$, [$5], TrimMode::Leading); }
        | TRIM '(' TRAILING FROM expr ')' { $$ = trim(@$, [$5], TrimMode::Trailing); }
        | TRIM '(' BOTH FROM expr ')' { $$ = trim(@$, [$5], TrimMode::Both); }
        | TRIM '(' expr FROM expr ')' { $$ = trim(@$, [$5, $3], TrimMode::BothDefault); }
        | USER '(' ')' { $$ = func(@$, ItemFuncUser, []); }
        | YEAR_SYM '(' expr ')' { $$ = func(@$, ItemFuncYear, [$3]); }
        ;

opt_jdv_table_tags:
          %empty { $$ = 0; }
        | WITH jdv_table_tag { $$ = $2; }
        | WITH '(' jdv_table_tags ')' { $$ = $3; }
        ;

jdv_table_tag:
          INSERT_SYM { $$ = DVT_INSERT; }
        | UPDATE_SYM { $$ = DVT_UPDATE; }
        | DELETE_SYM { $$ = DVT_DELETE; }
        | NO_SYM INSERT_SYM { $$ = DVT_NOINSERT; }
        | NO_SYM UPDATE_SYM { $$ = DVT_NOUPDATE; }
        | NO_SYM DELETE_SYM { $$ = DVT_NODELETE; }
        ;

jdv_table_tags:
          jdv_table_tag
        | jdv_table_tags ',' jdv_table_tag { $$ = add_table_tag($1, $3)?; }
        ;

jdv_name_value_list:
          jdv_name_value { $$ = vec![*$1]; }
        | jdv_name_value_list ',' jdv_name_value
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

jdv_name_value:
          TEXT_STRING_sys ':' expr { $$ = Box::new(PtJdvNameValue { pos: @$, name: $1, value: $3, column_tags: 0 }); }
        ;

function_call_nonkeyword:
          ADDDATE_SYM '(' expr ',' expr ')' { $$ = add_interval(@$, $3, $5, IntervalType::Day, false); }
        | ADDDATE_SYM '(' expr ',' INTERVAL_SYM expr interval ')' { $$ = add_interval(@$, $3, $6, $7, false); }
        | CURDATE optional_braces { $$ = func(@$, ItemFuncCurdateLocal, []); }
        | CURTIME func_datetime_precision { $$ = func_dec(@$, FuncDecClass::ItemFuncCurtimeLocal, [], $2); }
        | DATE_ADD_INTERVAL '(' expr ',' INTERVAL_SYM expr interval ')' %prec INTERVAL_SYM
          { $$ = add_interval(@$, $3, $6, $7, false); }
        | DATE_SUB_INTERVAL '(' expr ',' INTERVAL_SYM expr interval ')' %prec INTERVAL_SYM
          { $$ = add_interval(@$, $3, $6, $7, true); }
        | EXTRACT_SYM '(' interval FROM expr ')' { $$ = expr(@$, PtExprKind::Extract { int_type: $3, expr: $5 }); }
        | GET_FORMAT '(' date_time_type ',' expr ')'
          { $$ = expr(@$, PtExprKind::FuncGetFormat { date_type: $3, expr: $5 }); }
        | LOG_SYM '(' expr ')' { $$ = func(@$, ItemFuncLog, [$3]); }
        | LOG_SYM '(' expr ',' expr ')' { $$ = func(@$, ItemFuncLog, [$3, $5]); }
        | now { $$ = func_dec(@$, FuncDecClass::PtiFunctionCallNonkeywordNow, [], $1); }
        | POSITION_SYM '(' bit_expr IN_SYM expr ')' { $$ = func(@$, ItemFuncLocate, [$5, $3]); }
        | SUBDATE_SYM '(' expr ',' expr ')' { $$ = add_interval(@$, $3, $5, IntervalType::Day, true); }
        | SUBDATE_SYM '(' expr ',' INTERVAL_SYM expr interval ')' { $$ = add_interval(@$, $3, $6, $7, true); }
        | SUBSTRING '(' expr ',' expr ',' expr ')' { $$ = func(@$, ItemFuncSubstr, [$3, $5, $7]); }
        | SUBSTRING '(' expr ',' expr ')' { $$ = func(@$, ItemFuncSubstr, [$3, $5]); }
        | SUBSTRING '(' expr FROM expr FOR_SYM expr ')' { $$ = func(@$, ItemFuncSubstr, [$3, $5, $7]); }
        | SUBSTRING '(' expr FROM expr ')' { $$ = func(@$, ItemFuncSubstr, [$3, $5]); }
        | SYSDATE func_datetime_precision { $$ = func_dec(@$, FuncDecClass::PtiFunctionCallNonkeywordSysdate, [], $2); }
        | TIMESTAMP_ADD '(' interval_time_stamp ',' expr ',' expr ')' { $$ = add_interval(@$, $7, $5, $3, false); }
        | TIMESTAMP_DIFF '(' interval_time_stamp ',' expr ',' expr ')'
          { $$ = expr(@$, PtExprKind::FuncTimestampDiff { a: $5, b: $7, int_type: $3 }); }
        | UTC_DATE_SYM optional_braces { $$ = func(@$, ItemFuncCurdateUtc, []); }
        | UTC_TIME_SYM func_datetime_precision { $$ = func_dec(@$, FuncDecClass::ItemFuncCurtimeUtc, [], $2); }
        | UTC_TIMESTAMP_SYM func_datetime_precision { $$ = func_dec(@$, FuncDecClass::ItemFuncNowUtc, [], $2); }
        ;

opt_returning_type:
          %empty
          {
            let mut char512 = CastType::new(CastTarget::Char);
            char512.length = Some("512".into());
            $$ = Box::new(char512);
          }
        | RETURNING_SYM cast_type { $$ = $2; }
        ;

function_call_conflict:
          ASCII_SYM '(' expr ')' { $$ = func(@$, ItemFuncAscii, [$3]); }
        | CHARSET '(' expr ')' { $$ = func(@$, ItemFuncCharset, [$3]); }
        | COALESCE '(' expr_list ')' { $$ = func_list(@$, ItemFuncCoalesce, $3); }
        | COLLATION_SYM '(' expr ')' { $$ = func(@$, ItemFuncCollation, [$3]); }
        | DATABASE '(' ')' { $$ = func(@$, ItemFuncDatabase, []); }
        | IF '(' expr ',' expr ',' expr ')' { $$ = func(@$, ItemFuncIf, [$3, $5, $7]); }
        | FORMAT_SYM '(' expr ',' expr ')' { $$ = func(@$, ItemFuncFormat, [$3, $5]); }
        | FORMAT_SYM '(' expr ',' expr ',' expr ')' { $$ = func(@$, ItemFuncFormat, [$3, $5, $7]); }
        | MICROSECOND_SYM '(' expr ')' { $$ = func(@$, ItemFuncMicrosecond, [$3]); }
        | MOD_SYM '(' expr ',' expr ')' { $$ = func(@$, ItemFuncMod, [$3, $5]); }
        | QUARTER_SYM '(' expr ')' { $$ = func(@$, ItemFuncQuarter, [$3]); }
        | REPEAT_SYM '(' expr ',' expr ')' { $$ = func(@$, ItemFuncRepeat, [$3, $5]); }
        | REPLACE_SYM '(' expr ',' expr ',' expr ')' { $$ = func(@$, ItemFuncReplace, [$3, $5, $7]); }
        | REVERSE_SYM '(' expr ')' { $$ = func(@$, ItemFuncReverse, [$3]); }
        | ROW_COUNT_SYM '(' ')' { $$ = func(@$, ItemFuncRowCount, []); }
        | TRUNCATE_SYM '(' expr ',' expr ')'
          { $$ = expr(@$, PtExprKind::FuncRoundTruncate { args: list_of([$3, $5]) }); }
        | WEEK_SYM '(' expr ')' { $$ = func(@$, ItemFuncWeek, [$3]); }
        | WEEK_SYM '(' expr ',' expr ')' { $$ = func(@$, ItemFuncWeek, [$3, $5]); }
        | WEIGHT_STRING_SYM '(' expr ')' { $$ = weight_string(@$, $3, [0, 0, 0], false); }
        | WEIGHT_STRING_SYM '(' expr AS CHAR_SYM ws_num_codepoints ')'
          { $$ = weight_string(@$, $3, [0, $6, 0], false); }
        | WEIGHT_STRING_SYM '(' expr AS BINARY_SYM ws_num_codepoints ')'
          { $$ = weight_string(@$, $3, [0, $6, 0], true); }
        | WEIGHT_STRING_SYM '(' expr ',' ulong_num ',' ulong_num ',' ulong_num ')'
          { $$ = weight_string(@$, $3, [$5 as u32, $7 as u32, $9 as u32], false); }
        | geometry_function
        ;

geometry_function:
          GEOMETRYCOLLECTION_SYM '(' opt_expr_list ')'
          { $$ = spatial_collection(@$, $3, WkbType::Geometrycollection, WkbType::Point); }
        | LINESTRING_SYM '(' expr_list ')' { $$ = spatial_collection(@$, $3, WkbType::Linestring, WkbType::Point); }
        | MULTILINESTRING_SYM '(' expr_list ')'
          { $$ = spatial_collection(@$, $3, WkbType::Multilinestring, WkbType::Linestring); }
        | MULTIPOINT_SYM '(' expr_list ')' { $$ = spatial_collection(@$, $3, WkbType::Multipoint, WkbType::Point); }
        | MULTIPOLYGON_SYM '(' expr_list ')'
          { $$ = spatial_collection(@$, $3, WkbType::Multipolygon, WkbType::Polygon); }
        | POINT_SYM '(' expr ',' expr ')' { $$ = func(@$, ItemFuncPoint, [$3, $5]); }
        | POLYGON_SYM '(' expr_list ')' { $$ = spatial_collection(@$, $3, WkbType::Polygon, WkbType::Linestring); }
        ;

function_call_generic:
          IDENT_sys '(' opt_udf_expr_list ')'
          { $$ = expr(@$, PtExprKind::FunctionCallGenericIdentSys { ident: $1, opt_udf_expr_list: $3 }); }
        | ident '.' ident '(' opt_expr_list ')'
          { $$ = expr(@$, PtExprKind::FunctionCallGeneric2d { db: $1, func: $3, opt_expr_list: $5 }); }
        ;

fulltext_options:
          opt_natural_language_mode opt_query_expansion { $$ = $1 | $2; }
        | IN_SYM BOOLEAN_SYM MODE_SYM { $$ = FT_BOOL; }
        ;

opt_natural_language_mode:
          %empty { $$ = 0; }
        | IN_SYM NATURAL LANGUAGE_SYM MODE_SYM { $$ = 0; }
        ;

opt_query_expansion:
          %empty { $$ = 0; }
        | WITH QUERY_SYM EXPANSION_SYM { $$ = FT_EXPAND; }
        ;

opt_udf_expr_list:
          %empty { $$ = Args::new(); }
        | udf_expr_list
        ;

udf_expr_list:
          udf_expr { $$ = list_of([$1]); }
        | udf_expr_list ',' udf_expr
          {
            $$ = $1;
            $$.push($3);
          }
        ;

udf_expr:
          expr select_alias { $$ = expr(@$, PtExprKind::UdfExpr { expr: $1, select_alias: $2, expr_loc: @1.cpp }); }
        ;

set_function_specification:
          sum_expr
        | grouping_operation
        ;

sum_expr:
          AVG_SYM '(' in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::Avg, false, [$3], $5); }
        | AVG_SYM '(' DISTINCT in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::Avg, true, [$4], $6); }
        | BIT_AND_SYM '(' in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::And, false, [$3], $5); }
        | BIT_OR_SYM '(' in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::Or, false, [$3], $5); }
        | JSON_ARRAYAGG '(' in_sum_expr opt_json_constructor_null_clause ')' opt_windowing_clause
          { $$ = sum(@$, SumClass::JsonArray($4), false, [$3], $6); }
        | JSON_OBJECTAGG '(' in_sum_expr ',' in_sum_expr ')' opt_windowing_clause
          { $$ = sum(@$, SumClass::JsonObject, false, [$3, $5], $7); }
        | ST_COLLECT_SYM '(' in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::Collect, false, [$3], $5); }
        | ST_COLLECT_SYM '(' DISTINCT in_sum_expr ')' opt_windowing_clause
          { $$ = sum(@$, SumClass::Collect, true, [$4], $6); }
        | BIT_XOR_SYM '(' in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::Xor, false, [$3], $5); }
        | COUNT_SYM '(' opt_all '*' ')' opt_windowing_clause { $$ = sum(@$, SumClass::CountSym, false, [], $6); }
        | COUNT_SYM '(' in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::Count, false, [$3], $5); }
        | COUNT_SYM '(' DISTINCT expr_list ')' opt_windowing_clause
          { $$ = expr(@$, PtExprKind::Sum { class: SumClass::Count, distinct: true, args: $4, window: $6 }); }
        | MIN_SYM '(' in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::Min, false, [$3], $5); }
        | MIN_SYM '(' DISTINCT in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::Min, false, [$4], $6); }
        | MAX_SYM '(' in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::Max, false, [$3], $5); }
        | MAX_SYM '(' DISTINCT in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::Max, false, [$4], $6); }
        | STD_SYM '(' in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::Std, false, [$3], $5); }
        | VARIANCE_SYM '(' in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::Variance, false, [$3], $5); }
        | STDDEV_SAMP_SYM '(' in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::StdSamp, false, [$3], $5); }
        | VAR_SAMP_SYM '(' in_sum_expr ')' opt_windowing_clause
          { $$ = sum(@$, SumClass::VarianceSamp, false, [$3], $5); }
        | SUM_SYM '(' in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::Sum, false, [$3], $5); }
        | SUM_SYM '(' DISTINCT in_sum_expr ')' opt_windowing_clause { $$ = sum(@$, SumClass::Sum, true, [$4], $6); }
        | GROUP_CONCAT_SYM '(' opt_distinct expr_list opt_gorder_clause opt_gconcat_separator ')' opt_windowing_clause
          {
            $$ = expr(
                @$,
                PtExprKind::FuncGroupConcat(Box::new(ItemFuncGroupConcat {
                    distinct: $3,
                    select_list: $4,
                    opt_order_list: $5.map(|list| *list),
                    separator: *$6,
                    window: $8,
                })),
            );
          }
        ;

sampling_method:
          SYSTEM_SYM { $$ = false; }
        | BERNOULLI_SYM { $$ = true; }
        ;

sampling_percentage:
          NUM_literal
        | '@' ident_or_text { $$ = expr(@$, PtExprKind::UserVariable { name: $2 }); }
        | param_marker
        ;

opt_tablesample_clause:
          %empty { $$ = None; }
        | TABLESAMPLE_SYM sampling_method '(' sampling_percentage ')'
          { $$ = Some(Box::new(PtTablesample { pos: @$, bernoulli: $2, sample_percentage: $4 })); }
        ;

window_func_call:
          ROW_NUMBER_SYM '(' ')' windowing_clause
          { $$ = window_func(@$, WindowFuncClass::RowNumber, [], NullTreatment::None, $4); }
        | RANK_SYM '(' ')' windowing_clause
          { $$ = window_func(@$, WindowFuncClass::Rank { dense: false }, [], NullTreatment::None, $4); }
        | DENSE_RANK_SYM '(' ')' windowing_clause
          { $$ = window_func(@$, WindowFuncClass::Rank { dense: true }, [], NullTreatment::None, $4); }
        | CUME_DIST_SYM '(' ')' windowing_clause
          { $$ = window_func(@$, WindowFuncClass::CumeDist, [], NullTreatment::None, $4); }
        | PERCENT_RANK_SYM '(' ')' windowing_clause
          { $$ = window_func(@$, WindowFuncClass::PercentRank, [], NullTreatment::None, $4); }
        | NTILE_SYM '(' stable_integer ')' windowing_clause
          { $$ = window_func(@$, WindowFuncClass::Ntile, [$3], NullTreatment::None, $5); }
        | LEAD_SYM '(' expr opt_lead_lag_info ')' opt_null_treatment windowing_clause
          { $$ = lead_lag(@$, true, front([$3], $4), $6, $7); }
        | LAG_SYM '(' expr opt_lead_lag_info ')' opt_null_treatment windowing_clause
          { $$ = lead_lag(@$, false, front([$3], $4), $6, $7); }
        | FIRST_VALUE_SYM '(' expr ')' opt_null_treatment windowing_clause
          { $$ = window_func(@$, WindowFuncClass::FirstLastValue { is_first: true }, [$3], $5, $6); }
        | LAST_VALUE_SYM '(' expr ')' opt_null_treatment windowing_clause
          { $$ = window_func(@$, WindowFuncClass::FirstLastValue { is_first: false }, [$3], $5, $6); }
        | NTH_VALUE_SYM '(' expr ',' simple_expr ')' opt_from_first_last opt_null_treatment windowing_clause
          { $$ = window_func(@$, WindowFuncClass::NthValue { from_last: $7 }, [$3, $5], $8, $9); }
        ;

opt_lead_lag_info:
          %empty { $$ = Args::new(); }
        | ',' stable_integer opt_ll_default
          {
            $$ = list_of([$2]);
            $$.extend($3);
          }
        ;

stable_integer:
          int64_literal
        | param_or_var
        ;

param_or_var:
          param_marker
        | ident { $$ = p.int_splocal(@$, $1); }
        | '@' ident_or_text { $$ = expr(@$, PtExprKind::UserVariable { name: $2 }); }
        ;

opt_ll_default:
          %empty { $$ = None; }
        | ',' expr { $$ = Some($2); }
        ;

opt_null_treatment:
          %empty { $$ = NullTreatment::None; }
        | RESPECT_SYM NULLS_SYM { $$ = NullTreatment::RespectNulls; }
        | IGNORE_SYM NULLS_SYM { $$ = NullTreatment::IgnoreNulls; }
        ;

opt_from_first_last:
          %empty { $$ = false; }
        | FROM FIRST_SYM { $$ = false; }
        | FROM LAST_SYM { $$ = true; }
        ;

opt_json_constructor_null_clause:
          %empty { $$ = JsonConstructorNullClause::NullOnNull; }
        | NULL_SYM ON_SYM NULL_SYM { $$ = JsonConstructorNullClause::NullOnNull; }
        | ABSENT_SYM ON_SYM NULL_SYM { $$ = JsonConstructorNullClause::AbsentOnNull; }
        ;

opt_windowing_clause:
          %empty { $$ = None; }
        | windowing_clause { $$ = Some($1); }
        ;

windowing_clause:
          OVER_SYM window_name_or_spec { $$ = $2; }
        ;

window_name_or_spec:
          window_name { $$ = PtWindow::reference(@$, $1); }
        | window_spec
        ;

window_name:
          ident
        ;

window_spec:
          '(' window_spec_details ')'
          {
            $$ = $2;
            $$.pos = @$;
          }
        ;

window_spec_details:
          opt_existing_window_name opt_partition_clause opt_window_order_by_clause opt_window_frame_clause
          {
            let frame = match $4 {
                Some(frame) => *frame,
                None => PtFrame::absent($3.is_some()),
            };
            $$ = Box::new(PtWindow {
                pos: Pos::default(),
                name: None,
                partition_by: $2.map(|list| *list),
                order_by: $3.map(|list| *list),
                frame: Some(frame),
                inherit_from: $1,
                is_reference: false,
            });
          }
        ;

opt_existing_window_name:
          %empty { $$ = None; }
        | window_name { $$ = Some($1); }
        ;

opt_partition_clause:
          %empty { $$ = None; }
        | PARTITION_SYM BY group_list
          {
            let mut list = $3;
            list.pos = @$;
            $$ = Some(list);
          }
        ;

opt_window_order_by_clause:
          %empty { $$ = None; }
        | ORDER_SYM BY order_list
          {
            let mut list = $3;
            list.pos = @$;
            $$ = Some(list);
          }
        ;

opt_window_frame_clause:
          %empty { $$ = None; }
        | window_frame_units window_frame_extent opt_window_frame_exclusion
          {
            let (from, to) = *$2;
            $$ = Some(Box::new(PtFrame { pos: @$, unit: $1, from, to, exclusion: $3, originally_absent: false }));
          }
        ;

window_frame_extent:
          window_frame_start { $$ = Box::new((*$1, *PtBorder::new(@$, WindowBorderType::CurrentRow))); }
        | window_frame_between
        ;

window_frame_start:
          UNBOUNDED_SYM PRECEDING_SYM { $$ = PtBorder::new(@$, WindowBorderType::UnboundedPreceding); }
        | NUM_literal PRECEDING_SYM { $$ = PtBorder::at(@$, WindowBorderType::ValuePreceding, $1, None); }
        | param_marker PRECEDING_SYM { $$ = PtBorder::at(@$, WindowBorderType::ValuePreceding, $1, None); }
        | INTERVAL_SYM expr interval PRECEDING_SYM
          { $$ = PtBorder::at(@$, WindowBorderType::ValuePreceding, $2, Some($3)); }
        | CURRENT_SYM ROW_SYM { $$ = PtBorder::new(@$, WindowBorderType::CurrentRow); }
        ;

window_frame_between:
          BETWEEN_SYM window_frame_bound AND_SYM window_frame_bound { $$ = Box::new((*$2, *$4)); }
        ;

window_frame_bound:
          window_frame_start
        | UNBOUNDED_SYM FOLLOWING_SYM { $$ = PtBorder::new(@$, WindowBorderType::UnboundedFollowing); }
        | NUM_literal FOLLOWING_SYM { $$ = PtBorder::at(@$, WindowBorderType::ValueFollowing, $1, None); }
        | param_marker FOLLOWING_SYM { $$ = PtBorder::at(@$, WindowBorderType::ValueFollowing, $1, None); }
        | INTERVAL_SYM expr interval FOLLOWING_SYM
          { $$ = PtBorder::at(@$, WindowBorderType::ValueFollowing, $2, Some($3)); }
        ;

opt_window_frame_exclusion:
          %empty { $$ = None; }
        | EXCLUDE_SYM CURRENT_SYM ROW_SYM { $$ = Some(WindowFrameExclusion::CurrentRow); }
        | EXCLUDE_SYM GROUP_SYM { $$ = Some(WindowFrameExclusion::Group); }
        | EXCLUDE_SYM TIES_SYM { $$ = Some(WindowFrameExclusion::Ties); }
        | EXCLUDE_SYM NO_SYM OTHERS_SYM { $$ = Some(WindowFrameExclusion::NoOthers); }
        ;

window_frame_units:
          ROWS_SYM { $$ = WindowFrameUnit::Rows; }
        | RANGE_SYM { $$ = WindowFrameUnit::Range; }
        | GROUPS_SYM { $$ = WindowFrameUnit::Groups; }
        ;

grouping_operation:
          GROUPING_SYM '(' expr_list ')' { $$ = func_list(@$, ItemFuncGrouping, $3); }
        ;

in_expression_user_variable_assignment:
          '@' ident_or_text SET_VAR expr
          {
            p.warn(ER_WARN_DEPRECATED_SYNTAX, ER_WARN_DEPRECATED_USER_SET_EXPR);
            $$ = expr(@$, PtExprKind::VariableAuxSetVar { name: $2, expr: $4 });
          }
        ;

rvalue_system_or_user_variable:
          '@' ident_or_text { $$ = expr(@$, PtExprKind::UserVariable { name: $2 }); }
        | '@' '@' opt_rvalue_system_variable_type rvalue_system_variable
          {
            let (opt_prefix, name) = *$4;
            $$ = expr(@$, PtExprKind::GetSystemVariable { scope: $3, name_pos: @4, opt_prefix, name });
          }
        ;

opt_distinct:
          %empty { $$ = false; }
        | DISTINCT { $$ = true; }
        ;

opt_gconcat_separator:
          %empty { $$ = PtString::boxed(",".into(), my_charset_latin1); }
        | SEPARATOR_SYM text_string { $$ = $2; }
        ;

opt_gorder_clause:
          %empty { $$ = None; }
        | ORDER_SYM BY gorder_list { $$ = Some($3); }
        ;

gorder_list:
          gorder_list ',' order_expr { $$ = $1.push(@$, *$3); }
        | order_expr { $$ = PtOrderList::new(@$, *$1); }
        ;

in_sum_expr:
          opt_all expr { $$ = $2; }
        ;

cast_type:
          BINARY_SYM opt_field_length { $$ = CastType::char(my_charset_bin.into(), $2); }
        | CHAR_SYM opt_field_length opt_charset_with_opt_binary
          {
            let charset = match $3 {
                CharsetWithOptBinary { force_binary: true, charset } => {
                    Some(get_bin_collation(charset.unwrap_or(p.collation_connection))?)
                }
                other => other.charset,
            };
            $$ = CastType::char(charset, $2);
          }
        | nchar opt_field_length
          {
            p.deprecated_national();
            $$ = CastType::char(my_charset_utf8mb3_general_ci.into(), $2);
          }
        | SIGNED_SYM { $$ = Box::new(CastType::new(CastTarget::SignedInt)); }
        | SIGNED_SYM INT_SYM { $$ = Box::new(CastType::new(CastTarget::SignedInt)); }
        | UNSIGNED_SYM { $$ = Box::new(CastType::new(CastTarget::UnsignedInt)); }
        | UNSIGNED_SYM INT_SYM { $$ = Box::new(CastType::new(CastTarget::UnsignedInt)); }
        | DATE_SYM { $$ = Box::new(CastType::new(CastTarget::Date)); }
        | YEAR_SYM { $$ = Box::new(CastType::new(CastTarget::Year)); }
        | TIME_SYM type_datetime_precision
          {
            $$ = Box::new(CastType::new(CastTarget::Time));
            $$.dec = $2;
          }
        | DATETIME_SYM type_datetime_precision
          {
            $$ = Box::new(CastType::new(CastTarget::Datetime));
            $$.dec = $2;
          }
        | DECIMAL_SYM float_options
          {
            $$ = Box::new(CastType::new(CastTarget::Decimal));
            $$.length = $2.length;
            $$.dec = $2.dec;
          }
        | JSON_SYM { $$ = Box::new(CastType::new(CastTarget::Json)); }
        | real_type
          {
            $$ = Box::new(CastType::new(match $1 {
                FieldTypes::Double => CastTarget::Double,
                _ => CastTarget::Float,
            }));
          }
        | FLOAT_SYM standard_float_options
          {
            $$ = Box::new(CastType::new(CastTarget::Float));
            $$.length = $2.length;
          }
        | POINT_SYM { $$ = Box::new(CastType::new(CastTarget::Point)); }
        | LINESTRING_SYM { $$ = Box::new(CastType::new(CastTarget::Linestring)); }
        | POLYGON_SYM { $$ = Box::new(CastType::new(CastTarget::Polygon)); }
        | MULTIPOINT_SYM { $$ = Box::new(CastType::new(CastTarget::Multipoint)); }
        | MULTILINESTRING_SYM { $$ = Box::new(CastType::new(CastTarget::Multilinestring)); }
        | MULTIPOLYGON_SYM { $$ = Box::new(CastType::new(CastTarget::Multipolygon)); }
        | GEOMETRYCOLLECTION_SYM { $$ = Box::new(CastType::new(CastTarget::Geometrycollection)); }
        ;

opt_expr_list:
          %empty { $$ = Args::new(); }
        | expr_list
        ;

expr_list:
          expr { $$ = list_of([$1]); }
        | expr_list ',' expr
          {
            $$ = $1;
            $$.push($3);
          }
        ;

ident_list_arg:
          ident_list
        | '(' ident_list ')' { $$ = $2; }
        ;

ident_list:
          simple_ident { $$ = list_of([$1]); }
        | ident_list ',' simple_ident
          {
            $$ = $1;
            $$.push($3);
          }
        ;

opt_expr:
          %empty { $$ = None; }
        | expr { $$ = Some($1); }
        ;

opt_else:
          %empty { $$ = None; }
        | ELSE expr { $$ = Some($2); }
        ;

when_list:
          WHEN_SYM expr THEN_SYM expr { $$ = list_of([$2, $4]); }
        | when_list WHEN_SYM expr THEN_SYM expr
          {
            $$ = $1;
            $$.push($3);
            $$.push($5);
          }
        ;

table_reference:
          table_factor
        | joined_table
        | '{' OJ_SYM esc_table_reference '}' { $$ = $3; }
        ;

esc_table_reference:
          table_factor
        | joined_table
        ;

joined_table:
          table_reference inner_join_type table_reference ON_SYM expr
          { $$ = joined_table(@$, $1, @2, $2, $3, JoinCondition::On($5)); }
        | table_reference inner_join_type table_reference USING '(' using_list ')'
          { $$ = joined_table(@$, $1, @2, $2, $3, JoinCondition::Using($6)); }
        | table_reference outer_join_type table_reference ON_SYM expr
          { $$ = joined_table(@$, $1, @2, $2, $3, JoinCondition::On($5)); }
        | table_reference outer_join_type table_reference USING '(' using_list ')'
          { $$ = joined_table(@$, $1, @2, $2, $3, JoinCondition::Using($6)); }
        | table_reference inner_join_type table_reference %prec CONDITIONLESS_JOIN
          { $$ = add_cross_join(@$, $1, @2, $2, $3); }
        | table_reference natural_join_type table_factor
          { $$ = joined_table(@$, $1, @2, $2, $3, JoinCondition::Natural); }
        ;

natural_join_type:
          NATURAL opt_inner JOIN_SYM { $$ = JTT_NATURAL_INNER; }
        | NATURAL RIGHT opt_outer JOIN_SYM { $$ = JTT_NATURAL_RIGHT; }
        | NATURAL LEFT opt_outer JOIN_SYM { $$ = JTT_NATURAL_LEFT; }
        ;

inner_join_type:
          JOIN_SYM { $$ = JTT_INNER; }
        | INNER_SYM JOIN_SYM { $$ = JTT_INNER; }
        | CROSS JOIN_SYM { $$ = JTT_INNER; }
        | STRAIGHT_JOIN { $$ = JTT_STRAIGHT_INNER; }
        ;

outer_join_type:
          LEFT opt_outer JOIN_SYM { $$ = JTT_LEFT; }
        | RIGHT opt_outer JOIN_SYM { $$ = JTT_RIGHT; }
        ;

opt_inner:
          %empty
        | INNER_SYM
        ;

opt_outer:
          %empty
        | OUTER_SYM
        ;

opt_use_partition:
          %empty { $$ = None; }
        | use_partition { $$ = Some($1); }
        ;

use_partition:
          PARTITION_SYM '(' using_list ')' { $$ = $3; }
        ;

table_factor:
          single_table
        | single_table_parens
        | derived_table
        | joined_table_parens
          { $$ = table_reference(@$, TableReferenceKind::TableFactorJoinedTable { joined_table: $1 }); }
        | table_reference_list_parens
          { $$ = table_reference(@$, TableReferenceKind::TableReferenceListParens { table_list: $1 }); }
        | table_function
        ;

table_reference_list_parens:
          '(' table_reference_list_parens ')' { $$ = $2; }
        | '(' table_reference_list ',' table_reference ')'
          {
            $$ = $2;
            $$.push($4);
          }
        ;

single_table_parens:
          '(' single_table_parens ')' { $$ = $2; }
        | '(' single_table ')' { $$ = $2; }
        ;

single_table:
          table_ident opt_use_partition opt_table_alias opt_key_definition opt_tablesample_clause
          {
            $$ = table_reference(
                @$,
                TableReferenceKind::TableFactorTableIdent(PtTableFactorTableIdent {
                    table_ident: *$1,
                    opt_use_partition: $2,
                    opt_table_alias: $3,
                    opt_key_definition: $4,
                    opt_tablesample: $5.map(|sample| *sample),
                }),
            );
          }
        ;

joined_table_parens:
          '(' joined_table_parens ')' { $$ = $2; }
        | '(' joined_table ')' { $$ = $2; }
        ;

derived_table:
          table_subquery opt_table_alias opt_derived_column_list { $$ = derived_table(@$, false, $1, $2, $3)?; }
        | LATERAL_SYM table_subquery opt_table_alias opt_derived_column_list
          { $$ = derived_table(@$, true, $2, $3, $4)?; }
        ;

table_function:
          JSON_TABLE_SYM '(' expr ',' text_literal columns_clause ')' opt_table_alias
          {
            let Some(table_alias) = $8 else {
                return Err(reported!(ER_TF_MUST_HAVE_ALIAS).into());
            };
            $$ = table_reference(
                @$,
                TableReferenceKind::TableFactorFunction(PtTableFactorFunction {
                    expr: $3,
                    path: expr(@5, PtExprKind::TextLiteral($5)),
                    nested_columns: $6,
                    table_alias,
                }),
            );
          }
        ;

columns_clause:
          COLUMNS '(' columns_list ')' { $$ = $3; }
        ;

columns_list:
          jt_column { $$ = vec![*$1]; }
        | columns_list ',' jt_column
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

jt_column:
          ident FOR_SYM ORDINALITY_SYM
          { $$ = Box::new(PtJsonTableColumn { pos: @$, kind: JsonTableColumnKind::ForOrdinality { name: $1 } }); }
        | ident type opt_collate jt_column_type PATH_SYM text_literal opt_on_empty_or_error_json_table
          {
            $$ = Box::new(PtJsonTableColumn {
                pos: @$,
                kind: JsonTableColumnKind::WithPath(Box::new(PtJsonTableColumnWithPath {
                    name: $1,
                    column_type: *$2,
                    collation: $3,
                    exists: $4,
                    path: expr(@6, PtExprKind::TextLiteral($6)),
                    on_empty: $7.empty,
                    on_error: $7.error,
                })),
            });
          }
        | NESTED_SYM PATH_SYM text_literal columns_clause
          {
            $$ = Box::new(PtJsonTableColumn {
                pos: @$,
                kind: JsonTableColumnKind::WithNestedPath {
                    path: expr(@3, PtExprKind::TextLiteral($3)),
                    nested_columns: $4,
                },
            });
          }
        ;

jt_column_type:
          %empty { $$ = false; }
        | EXISTS { $$ = true; }
        ;

opt_on_empty_or_error:
          %empty { $$ = Box::default(); }
        | on_empty { $$ = Box::new(JsonResponses { empty: $1, error: JsonOnResponse::Implicit }); }
        | on_error { $$ = Box::new(JsonResponses { empty: JsonOnResponse::Implicit, error: $1 }); }
        | on_empty on_error { $$ = Box::new(JsonResponses { empty: $1, error: $2 }); }
        ;

opt_on_empty_or_error_json_table:
          opt_on_empty_or_error
        | on_error on_empty
          {
            p.warn(ER_WARN_DEPRECATED_SYNTAX, ER_WARN_DEPRECATED_JSON_TABLE_ON_ERROR_ON_EMPTY);
            $$ = Box::new(JsonResponses { empty: $2, error: $1 });
          }
        ;

on_empty:
          json_on_response ON_SYM EMPTY_SYM
        ;

on_error:
          json_on_response ON_SYM ERROR_SYM
        ;

json_on_response:
          ERROR_SYM { $$ = JsonOnResponse::Error; }
        | NULL_SYM { $$ = JsonOnResponse::NullValue; }
        | DEFAULT_SYM signed_literal { $$ = JsonOnResponse::Default($2); }
        ;

index_hint_clause:
          %empty { $$ = INDEX_HINT_MASK_ALL; }
        | FOR_SYM JOIN_SYM { $$ = INDEX_HINT_MASK_JOIN; }
        | FOR_SYM ORDER_SYM BY { $$ = INDEX_HINT_MASK_ORDER; }
        | FOR_SYM GROUP_SYM BY { $$ = INDEX_HINT_MASK_GROUP; }
        ;

index_hint_type:
          FORCE_SYM { $$ = IndexHintType::Force; }
        | IGNORE_SYM { $$ = IndexHintType::Ignore; }
        ;

index_hint_definition:
          index_hint_type key_or_index index_hint_clause '(' key_usage_list ')' { $$ = init_index_hints($5, $1, $3); }
        | USE_SYM key_or_index index_hint_clause '(' opt_key_usage_list ')'
          { $$ = init_index_hints($5, IndexHintType::Use, $3); }
        ;

index_hints_list:
          index_hint_definition
        | index_hints_list index_hint_definition
          {
            $$ = $2;
            $$.extend($1);
          }
        ;

opt_index_hints_list:
          %empty { $$ = None; }
        | index_hints_list { $$ = Some($1); }
        ;

opt_key_definition:
          opt_index_hints_list
        ;

opt_key_usage_list:
          %empty { $$ = vec![None]; }
        | key_usage_list
        ;

key_usage_element:
          ident
        | PRIMARY_SYM { $$ = "PRIMARY".into(); }
        ;

key_usage_list:
          key_usage_element { $$ = vec![Some($1)]; }
        | key_usage_list ',' key_usage_element
          {
            $$ = $1;
            $$.push(Some($3));
          }
        ;

using_list:
          ident_string_list
        ;

ident_string_list:
          ident { $$ = vec![$1]; }
        | ident_string_list ',' ident
          {
            $$ = $1;
            $$.push($3);
          }
        ;

interval:
          interval_time_stamp
        | DAY_HOUR_SYM { $$ = IntervalType::DayHour; }
        | DAY_MICROSECOND_SYM { $$ = IntervalType::DayMicrosecond; }
        | DAY_MINUTE_SYM { $$ = IntervalType::DayMinute; }
        | DAY_SECOND_SYM { $$ = IntervalType::DaySecond; }
        | HOUR_MICROSECOND_SYM { $$ = IntervalType::HourMicrosecond; }
        | HOUR_MINUTE_SYM { $$ = IntervalType::HourMinute; }
        | HOUR_SECOND_SYM { $$ = IntervalType::HourSecond; }
        | MINUTE_MICROSECOND_SYM { $$ = IntervalType::MinuteMicrosecond; }
        | MINUTE_SECOND_SYM { $$ = IntervalType::MinuteSecond; }
        | SECOND_MICROSECOND_SYM { $$ = IntervalType::SecondMicrosecond; }
        | YEAR_MONTH_SYM { $$ = IntervalType::YearMonth; }
        ;

interval_time_stamp:
          DAY_SYM { $$ = IntervalType::Day; }
        | WEEK_SYM { $$ = IntervalType::Week; }
        | HOUR_SYM { $$ = IntervalType::Hour; }
        | MINUTE_SYM { $$ = IntervalType::Minute; }
        | MONTH_SYM { $$ = IntervalType::Month; }
        | QUARTER_SYM { $$ = IntervalType::Quarter; }
        | SECOND_SYM { $$ = IntervalType::Second; }
        | MICROSECOND_SYM { $$ = IntervalType::Microsecond; }
        | YEAR_SYM { $$ = IntervalType::Year; }
        ;

date_time_type:
          DATE_SYM { $$ = TimestampType::Date; }
        | TIME_SYM { $$ = TimestampType::Time; }
        | TIMESTAMP_SYM { $$ = TimestampType::Datetime; }
        | DATETIME_SYM { $$ = TimestampType::Datetime; }
        ;

opt_as:
          %empty
        | AS
        ;

opt_table_alias:
          %empty { $$ = None; }
        | opt_as ident { $$ = Some($2); }
        ;

opt_all:
          %empty
        | ALL
        ;

opt_where_clause:
          %empty { $$ = None; }
        | where_clause { $$ = Some($1); }
        ;

where_clause:
          WHERE expr { $$ = $2; }
        ;

opt_having_clause:
          %empty { $$ = None; }
        | HAVING expr { $$ = Some($2); }
        ;

opt_qualify_clause:
          %empty { $$ = None; }
        | QUALIFY_SYM expr { $$ = Some($2); }
        ;

with_clause:
          WITH with_list { $$ = Box::new(PtWithClause { pos: @$, list: $2, recursive: false }); }
        | WITH RECURSIVE_SYM with_list { $$ = Box::new(PtWithClause { pos: @$, list: $3, recursive: true }); }
        ;

with_list:
          with_list ',' common_table_expr
          {
            $$ = $1;
            $$.push(*$3);
          }
        | common_table_expr { $$ = vec![*$1]; }
        ;

common_table_expr:
          ident opt_derived_column_list AS table_subquery
          {
            let program = p.sphead.as_ref().map(|sp| Box::new(sp.names()));
            $$ = Box::new(PtCommonTableExpr { pos: @$, name: $1, subq_text: @4.cpp, subq_node: $4, program, column_names: $2 });
          }
        ;

opt_derived_column_list:
          %empty { $$ = Vec::new(); }
        | '(' simple_ident_list ')' { $$ = $2; }
        ;

simple_ident_list:
          ident { $$ = vec![$1]; }
        | simple_ident_list ',' ident
          {
            $$ = $1;
            $$.push($3);
          }
        ;

opt_window_clause:
          %empty { $$ = Vec::new(); }
        | WINDOW_SYM window_definition_list { $$ = $2; }
        ;

window_definition_list:
          window_definition { $$ = vec![*$1]; }
        | window_definition_list ',' window_definition
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

window_definition:
          window_name AS window_spec
          {
            $$ = $3;
            $$.pos = @$;
            $$.name = Some($1);
          }
        ;

opt_group_clause:
          %empty { $$ = None; }
        | GROUP_SYM BY simple_grouping_expr_list olap_opt
          { $$ = Some(Box::new(PtGroup { pos: @$, group_list: $3, olap: $4 })); }
        | GROUP_SYM BY ROLLUP_SYM '(' simple_grouping_expr_list ')'
          { $$ = Some(Box::new(PtGroup { pos: @$, group_list: $5, olap: OlapType::Rollup })); }
        | GROUP_SYM BY CUBE_SYM '(' simple_grouping_expr_list ')'
          { $$ = Some(Box::new(PtGroup { pos: @$, group_list: $5, olap: OlapType::Cube })); }
        | GROUP_SYM BY GROUPING_SYM SETS_SYM '(' grouping_set_list ')'
          { $$ = Some(Box::new(PtGroup { pos: @$, group_list: $6, olap: OlapType::GroupingSets })); }
        ;

group_list:
          group_list ',' grouping_expr { $$ = $1.push(@$, *$3); }
        | grouping_expr { $$ = PtOrderList::new(@$, *$1); }
        ;

simple_grouping_expr_list:
          group_list { $$ = vec![*$1]; }
        ;

empty_grouping_set:
          '(' ')'
          {
            let item = expr(@$, PtExprKind::Null);
            $$ = PtOrderList::new(@$, PtOrderExpr { pos: @$, item, direction: EnumOrder::NotRelevant });
          }
        ;

grouping_set_list:
          grouping_set_list ',' '(' group_list ')'
          {
            $$ = $1;
            $$.push(*$4);
          }
        | grouping_set_list ',' empty_grouping_set
          {
            $$ = $1;
            $$.push(*$3);
          }
        | '(' simple_grouping_expr_list ')' { $$ = $2; }
        | empty_grouping_set { $$ = vec![*$1]; }
        ;

olap_opt:
          %empty { $$ = OlapType::Unspecified; }
        | WITH_ROLLUP_SYM { $$ = OlapType::Rollup; }
        ;

alter_order_list:
          alter_order_list ',' alter_order_item { $$ = $1.push(@$, *$3); }
        | alter_order_item { $$ = PtOrderList::new(@$, *$1); }
        ;

alter_order_item:
          simple_ident_nospvar opt_ordering_direction
          { $$ = Box::new(PtOrderExpr { pos: @$, item: $1, direction: $2 }); }
        ;

opt_order_clause:
          %empty { $$ = None; }
        | order_clause { $$ = Some($1); }
        ;

order_clause:
          ORDER_SYM BY order_list { $$ = $3; }
        ;

order_list:
          order_list ',' order_expr { $$ = $1.push(@$, *$3); }
        | order_expr { $$ = PtOrderList::new(@$, *$1); }
        ;

opt_ordering_direction:
          %empty { $$ = EnumOrder::NotRelevant; }
        | ordering_direction
        ;

ordering_direction:
          ASC { $$ = EnumOrder::Asc; }
        | DESC { $$ = EnumOrder::Desc; }
        ;

opt_limit_clause:
          %empty { $$ = None; }
        | limit_clause { $$ = Some($1); }
        ;

limit_clause:
          LIMIT limit_options
          {
            $$ = $2;
            $$.pos = @$;
          }
        ;

limit_options:
          limit_option
          { $$ = Box::new(PtLimitClause { pos: @$, limit: $1, opt_offset: None, is_offset_first: false }); }
        | limit_option ',' limit_option
          { $$ = Box::new(PtLimitClause { pos: @$, limit: $3, opt_offset: Some($1), is_offset_first: true }); }
        | limit_option OFFSET_SYM limit_option
          { $$ = Box::new(PtLimitClause { pos: @$, limit: $1, opt_offset: Some($3), is_offset_first: false }); }
        ;

limit_option:
          ident { $$ = p.int_splocal(@$, $1); }
        | param_marker { $$ = expr(@$, PtExprKind::LimitOptionParamMarker { param_marker: $1 }); }
        | ULONGLONG_NUM { $$ = expr(@$, PtExprKind::Uint { num: $1 }); }
        | LONG_NUM { $$ = expr(@$, PtExprKind::Uint { num: $1 }); }
        | NUM { $$ = expr(@$, PtExprKind::Uint { num: $1 }); }
        ;

opt_simple_limit:
          %empty { $$ = None; }
        | LIMIT limit_option { $$ = Some($2); }
        ;

ulong_num:
          NUM { $$ = number(&$1); }
        | HEX_NUM { $$ = hex_number(&$1); }
        | LONG_NUM { $$ = number(&$1); }
        | ULONGLONG_NUM { $$ = number(&$1); }
        | DECIMAL_NUM { $$ = number(&$1); }
        | FLOAT_NUM { $$ = number(&$1); }
        ;

real_ulong_num:
          NUM { $$ = number(&$1); }
        | HEX_NUM { $$ = hex_number(&$1); }
        | LONG_NUM { $$ = number(&$1); }
        | ULONGLONG_NUM { $$ = number(&$1); }
        | dec_num_error { $$ = 0; }
        ;

ulonglong_num:
          NUM { $$ = number(&$1); }
        | ULONGLONG_NUM { $$ = number(&$1); }
        | LONG_NUM { $$ = number(&$1); }
        | DECIMAL_NUM { $$ = number(&$1); }
        | FLOAT_NUM { $$ = number(&$1); }
        ;

real_ulonglong_num:
          NUM { $$ = number(&$1); }
        | HEX_NUM { $$ = hex_number(&$1); }
        | ULONGLONG_NUM { $$ = number(&$1); }
        | LONG_NUM { $$ = number(&$1); }
        | dec_num_error { $$ = 0; }
        ;

dec_num_error:
          dec_num { return Err(p.syntax_error_with(ER_ONLY_INTEGERS_ALLOWED).into()); }
        ;

dec_num:
          DECIMAL_NUM
        | FLOAT_NUM
        ;

select_var_list:
          select_var_list ',' select_var_ident
          {
            $$ = $1;
            $$.push(*$3);
          }
        | select_var_ident { $$ = vec![*$1]; }
        ;

select_var_ident:
          '@' ident_or_text { $$ = Box::new(PtSelectVar { pos: @$, name: $2, sp_offset: None }); }
        | ident_or_text
          {
            let sp_offset = p.sp_variable(&$1).unwrap_or_else(|error| {
                p.defer_error(error);
                0
            });
            $$ = Box::new(PtSelectVar { pos: @$, name: $1, sp_offset: Some(sp_offset) });
          }
        ;

into_clause:
          INTO into_destination { $$ = $2; }
        ;

outfile_uri:
          URL_SYM text_string { $$ = $2; }
        | URI_SYM text_string { $$ = $2; }
        ;

opt_outfile_file_info:
          %empty { $$ = Box::default(); }
        | outfile_file_info_list
        ;

outfile_file_info_list:
          outfile_file_info_list outfile_file_info_elem
          {
            $$ = $1;
            $$.merge(*$2);
          }
        | outfile_file_info_elem
        ;

outfile_file_info_elem:
          FORMAT_SYM ident_or_text { $$ = Box::new(FileInformation { filetype_str: Some($2), ..Default::default() }); }
        | COMPRESSION_SYM ident_or_text
          { $$ = Box::new(FileInformation { compression: Some($2), ..Default::default() }); }
        | HEADER_SYM ON_SYM { $$ = Box::new(FileInformation { with_header: Some(true), ..Default::default() }); }
        | HEADER_SYM OFF_SYM { $$ = Box::new(FileInformation { with_header: Some(false), ..Default::default() }); }
        | character_set charset_name { $$ = Box::new(FileInformation { cs: Some($2), ..Default::default() }); }
        ;

into_destination:
          OUTFILE outfile_uri opt_outfile_file_info opt_field_term opt_line_term
          { $$ = into_outfile(@$, OutfileDestination::Uri(*$2), *$3, *$4, *$5); }
        | OUTFILE WITH PARAMETERS_SYM json_attribute
          {
            $$ = into_outfile(
                @$,
                OutfileDestination::Parameters($4),
                Default::default(),
                Default::default(),
                Default::default(),
            );
          }
        | OUTFILE TEXT_STRING_filesystem opt_outfile_file_info opt_field_term opt_line_term
          { $$ = into_outfile(@$, OutfileDestination::File($2), *$3, *$4, *$5); }
        | DUMPFILE TEXT_STRING_filesystem
          { $$ = Box::new(PtIntoDestination { pos: @$, kind: IntoDestinationKind::Dumpfile { file_name: $2 } }); }
        | select_var_list
          { $$ = Box::new(PtIntoDestination { pos: @$, kind: IntoDestinationKind::SelectVarList($1) }); }
        ;

do_stmt:
          DO_SYM select_item_list { $$ = Box::new(Statement::Do(do_stmt(@$, *$2))); }
        ;

drop_table_stmt:
          DROP opt_temporary table_or_tables if_exists table_list opt_restrict
          { $$ = Box::new(Statement::DropTable { drop_temporary: $2, drop_if_exists: $4, tables: $5 }); }
        ;

drop_index_stmt:
          DROP INDEX_SYM ident ON_SYM table_ident opt_index_lock_and_algorithm
          { $$ = Box::new(Statement::DropIndex(Box::new(PtDropIndexStmt { index_name: $3, table_ident: *$5, flags: $6 }))); }
        ;

drop_database_stmt:
          DROP DATABASE if_exists ident { $$ = Box::new(Statement::DropDatabase { drop_if_exists: $3, name: $4 }); }
        ;

drop_function_stmt:
          DROP FUNCTION_SYM if_exists ident '.' ident
          {
            let name = p.sp_name(Some($4), $6)?;
            p.no_drop_sp("FUNCTION")?;
            $$ = Box::new(Statement::DropRoutine { type_: EnumSpType::Function, drop_if_exists: $3, name });
          }
        | DROP FUNCTION_SYM if_exists ident
          {
            p.no_drop_sp("FUNCTION")?;
            let name = p.sp_name(None, $4)?;
            $$ = Box::new(Statement::DropRoutine { type_: EnumSpType::Function, drop_if_exists: $3, name });
          }
        ;

drop_resource_group_stmt:
          DROP RESOURCE_SYM GROUP_SYM ident opt_force
          { $$ = Box::new(Statement::DropResourceGroup { name: $4, use_force: $5 }); }
        ;

drop_procedure_stmt:
          DROP PROCEDURE_SYM if_exists sp_name
          {
            p.no_drop_sp("PROCEDURE")?;
            $$ = Box::new(Statement::DropRoutine { type_: EnumSpType::Procedure, drop_if_exists: $3, name: $4 });
          }
        ;

drop_user_stmt:
          DROP USER if_exists user_list { $$ = Box::new(Statement::DropUser { drop_if_exists: $3, users: $4 }); }
        ;

drop_view_stmt:
          DROP VIEW_SYM if_exists table_list opt_restrict
          { $$ = Box::new(Statement::DropView { drop_if_exists: $3, tables: $4 }); }
        ;

drop_event_stmt:
          DROP EVENT_SYM if_exists sp_name { $$ = Box::new(Statement::DropEvent { drop_if_exists: $3, name: $4 }); }
        ;

drop_trigger_stmt:
          DROP TRIGGER_SYM if_exists sp_name { $$ = Box::new(Statement::DropTrigger { drop_if_exists: $3, name: $4 }); }
        ;

drop_tablespace_stmt:
          DROP TABLESPACE_SYM ident opt_drop_ts_options
          { $$ = Box::new(TablespaceStatement::Drop { name: $3, options: tablespace_options($4)? }); }
        ;

drop_undo_tablespace_stmt:
          DROP UNDO_SYM TABLESPACE_SYM ident opt_undo_tablespace_options
          { $$ = Box::new(TablespaceStatement::DropUndo { name: $4, options: tablespace_options($5)? }); }
        ;

drop_logfile_stmt:
          DROP LOGFILE_SYM GROUP_SYM ident opt_drop_ts_options
          { $$ = Box::new(TablespaceStatement::DropLogfileGroup { name: $4, options: tablespace_options($5)? }); }
        ;

drop_server_stmt:
          DROP SERVER_SYM if_exists ident_or_text
          { $$ = Box::new(Statement::DropServer { if_exists: $3, server_name: $4 }); }
        ;

drop_srs_stmt:
          DROP SPATIAL_SYM REFERENCE_SYM SYSTEM_SYM if_exists real_ulonglong_num
          { $$ = Box::new(Statement::DropSrs { if_exists: $5, srid: $6 }); }
        ;

drop_role_stmt:
          DROP ROLE_SYM if_exists role_list { $$ = Box::new(Statement::DropRole { ignore_errors: $3, roles: $4 }); }
        ;

drop_masking_policy_stmt:
          DROP MASKING_SYM POLICY_SYM if_exists ident
          { $$ = Box::new(Statement::DropMaskingPolicy { if_exists: $4, name: $5 }); }
        ;

table_list:
          table_ident { $$ = vec![*$1]; }
        | table_list ',' table_ident
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

table_alias_ref_list:
          table_ident_opt_wild { $$ = vec![*$1]; }
        | table_alias_ref_list ',' table_ident_opt_wild
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

if_exists:
          %empty { $$ = false; }
        | IF EXISTS { $$ = true; }
        ;

opt_ignore_unknown_user:
          %empty { $$ = false; }
        | IGNORE_SYM UNKNOWN_SYM USER { $$ = true; }
        ;

opt_temporary:
          %empty { $$ = false; }
        | TEMPORARY { $$ = true; }
        ;

opt_temporary_or_external:
          %empty { $$ = TableType::Normal; }
        | TEMPORARY { $$ = TableType::Temporary; }
        | EXTERNAL_SYM { $$ = TableType::External; }
        ;

opt_drop_ts_options:
          %empty { $$ = Vec::new(); }
        | drop_ts_option_list
        ;

drop_ts_option_list:
          drop_ts_option { $$ = vec![$1]; }
        | drop_ts_option_list opt_comma drop_ts_option
          {
            $$ = $1;
            $$.push($3);
          }
        ;

drop_ts_option:
          ts_option_engine
        | ts_option_wait
        ;

insert_stmt:
          INSERT_SYM insert_lock_option opt_ignore opt_INTO table_ident opt_use_partition insert_from_constructor opt_values_reference opt_insert_update_list
          {
            let (column_list, rows) = *$7;
            let (opt_values_table_alias, opt_values_column_list) = $8.map_or((None, Vec::new()), |r| (Some(r.0), r.1));
            $$ = Box::new(PtInsert {
                pos: @$,
                is_replace: false,
                opt_hints: $1,
                lock_option: $2,
                ignore: $3,
                table_ident: *$5,
                opt_use_partition: $6,
                column_list,
                source: InsertSource::Values(rows),
                opt_values_table_alias,
                opt_values_column_list,
                opt_on_duplicate: $9.map(|list| *list),
            });
          }
        | INSERT_SYM insert_lock_option opt_ignore opt_INTO table_ident opt_use_partition SET_SYM update_list opt_values_reference opt_insert_update_list
          {
            let (column_list, source) = one_row(@$, *$8);
            let (opt_values_table_alias, opt_values_column_list) = $9.map_or((None, Vec::new()), |r| (Some(r.0), r.1));
            $$ = Box::new(PtInsert {
                pos: @$,
                is_replace: false,
                opt_hints: $1,
                lock_option: $2,
                ignore: $3,
                table_ident: *$5,
                opt_use_partition: $6,
                column_list,
                source,
                opt_values_table_alias,
                opt_values_column_list,
                opt_on_duplicate: $10.map(|list| *list),
            });
          }
        | INSERT_SYM insert_lock_option opt_ignore opt_INTO table_ident opt_use_partition insert_query_expression opt_insert_update_list
          {
            let (column_list, query) = *$7;
            $$ = Box::new(PtInsert {
                pos: @$,
                is_replace: false,
                opt_hints: $1,
                lock_option: $2,
                ignore: $3,
                table_ident: *$5,
                opt_use_partition: $6,
                column_list,
                source: InsertSource::QueryExpression(query),
                opt_values_table_alias: None,
                opt_values_column_list: Vec::new(),
                opt_on_duplicate: $8.map(|list| *list),
            });
          }
        ;

replace_stmt:
          REPLACE_SYM replace_lock_option opt_INTO table_ident opt_use_partition insert_from_constructor
          {
            let (column_list, rows) = *$6;
            $$ = replace(@$, $1, $2, *$4, $5, (column_list, InsertSource::Values(rows)));
          }
        | REPLACE_SYM replace_lock_option opt_INTO table_ident opt_use_partition SET_SYM update_list
          {
            let source = one_row(@$, *$7);
            $$ = replace(@$, $1, $2, *$4, $5, source);
          }
        | REPLACE_SYM replace_lock_option opt_INTO table_ident opt_use_partition insert_query_expression
          {
            let (column_list, query) = *$6;
            $$ = replace(@$, $1, $2, *$4, $5, (column_list, InsertSource::QueryExpression(query)));
          }
        ;

insert_lock_option:
          %empty { $$ = LockOption::WriteConcurrentDefault; }
        | LOW_PRIORITY { $$ = LockOption::WriteLowPriority; }
        | DELAYED_SYM
          {
            $$ = LockOption::WriteConcurrentDefault;
            p.legacy_syntax_converted("INSERT DELAYED", "INSERT");
          }
        | HIGH_PRIORITY { $$ = LockOption::Write; }
        ;

replace_lock_option:
          opt_low_priority { $$ = if $1 { LockOption::WriteLowPriority } else { LockOption::WriteDefault }; }
        | DELAYED_SYM
          {
            $$ = LockOption::WriteDefault;
            p.legacy_syntax_converted("REPLACE DELAYED", "REPLACE");
          }
        ;

opt_INTO:
          %empty
        | INTO
        ;

insert_from_constructor:
          insert_values { $$ = Box::new((Args::new(), PtInsertValuesList { pos: @1, many_values: $1 })); }
        | '(' ')' insert_values { $$ = Box::new((Args::new(), PtInsertValuesList { pos: @3, many_values: $3 })); }
        | '(' insert_columns ')' insert_values { $$ = Box::new(($2, PtInsertValuesList { pos: @4, many_values: $4 })); }
        ;

insert_query_expression:
          query_expression_with_opt_locking_clauses { $$ = Box::new((Args::new(), $1)); }
        | '(' ')' query_expression_with_opt_locking_clauses { $$ = Box::new((Args::new(), $3)); }
        | '(' insert_columns ')' query_expression_with_opt_locking_clauses { $$ = Box::new(($2, $4)); }
        ;

insert_columns:
          insert_columns ',' insert_column
          {
            $$ = $1;
            $$.push($3);
          }
        | insert_column { $$ = list_of([$1]); }
        ;

insert_values:
          value_or_values values_list { $$ = $2; }
        ;

query_expression_with_opt_locking_clauses:
          query_expression
        | query_expression locking_clause_list { $$ = locking(@$, $1, $2); }
        ;

value_or_values:
          VALUE_SYM
        | VALUES
        ;

values_list:
          values_list ',' row_value
          {
            $$ = $1;
            $$.push($3);
          }
        | row_value { $$ = vec![$1]; }
        ;

values_row_list:
          values_row_list ',' row_value_explicit
          {
            $$ = $1;
            $$.push($3);
          }
        | row_value_explicit { $$ = vec![$1]; }
        ;

equal:
          EQ
        | SET_VAR
        ;

opt_equal:
          %empty
        | equal
        ;

row_value:
          '(' opt_values ')' { $$ = $2; }
        ;

row_value_explicit:
          ROW_SYM '(' opt_values ')' { $$ = $3; }
        ;

opt_values:
          %empty { $$ = Args::new(); }
        | values
        ;

values:
          values ',' expr_or_default
          {
            $$ = $1;
            $$.push($3);
          }
        | expr_or_default { $$ = list_of([$1]); }
        ;

expr_or_default:
          expr
        | DEFAULT_SYM { $$ = expr(@$, PtExprKind::DefaultValue { expr: None }); }
        ;

opt_values_reference:
          %empty { $$ = None; }
        | AS ident opt_derived_column_list { $$ = Some(Box::new(($2, $3))); }
        ;

opt_insert_update_list:
          %empty { $$ = None; }
        | ON_SYM DUPLICATE_SYM KEY_SYM UPDATE_SYM update_list { $$ = Some($5); }
        ;

update_stmt:
          opt_with_clause UPDATE_SYM opt_low_priority opt_ignore table_reference_list SET_SYM update_list opt_where_clause opt_order_clause opt_simple_limit
          {
            $$ = Box::new(PtUpdate {
                pos: @$,
                with_clause: $1,
                opt_hints: $2,
                low_priority: $3,
                ignore: $4,
                join_table_list: $5,
                update_list: *$7,
                opt_where_clause: $8,
                opt_order_clause: $9,
                opt_limit_clause: $10,
            });
          }
        ;

opt_with_clause:
          %empty { $$ = None; }
        | with_clause { $$ = Some($1); }
        ;

update_list:
          update_list ',' update_elem
          {
            $$ = $1;
            $$.push(@$, *$3);
          }
        | update_elem
          {
            $$ = Box::default();
            $$.push(@$, *$1);
          }
        ;

update_elem:
          simple_ident_nospvar equal expr_or_default { $$ = Box::new(($1, $3)); }
        ;

opt_low_priority:
          %empty { $$ = false; }
        | LOW_PRIORITY { $$ = true; }
        ;

delete_stmt:
          opt_with_clause DELETE_SYM opt_delete_options FROM table_ident opt_table_alias opt_use_partition opt_where_clause opt_order_clause opt_simple_limit
          {
            $$ = Box::new(PtDelete {
                pos: @$,
                with_clause: $1,
                opt_hints: $2,
                opt_delete_options: $3,
                tables: DeleteTables::Single { table_ident: *$5, opt_table_alias: $6, opt_use_partition: $7 },
                opt_where_clause: $8,
                opt_order_clause: $9,
                opt_delete_limit_clause: $10,
            });
          }
        | opt_with_clause DELETE_SYM opt_delete_options table_alias_ref_list FROM table_reference_list opt_where_clause
          {
            $$ = Box::new(PtDelete {
                pos: @$,
                with_clause: $1,
                opt_hints: $2,
                opt_delete_options: $3,
                tables: DeleteTables::Multi { table_list: $4, join_table_list: $6 },
                opt_where_clause: $7,
                opt_order_clause: None,
                opt_delete_limit_clause: None,
            });
          }
        | opt_with_clause DELETE_SYM opt_delete_options FROM table_alias_ref_list USING table_reference_list opt_where_clause
          {
            $$ = Box::new(PtDelete {
                pos: @$,
                with_clause: $1,
                opt_hints: $2,
                opt_delete_options: $3,
                tables: DeleteTables::Multi { table_list: $5, join_table_list: $7 },
                opt_where_clause: $8,
                opt_order_clause: None,
                opt_delete_limit_clause: None,
            });
          }
        ;

opt_wild:
          %empty
        | '.' '*'
        ;

opt_delete_options:
          %empty { $$ = 0; }
        | opt_delete_option opt_delete_options { $$ = $1 | $2; }
        ;

opt_delete_option:
          QUICK { $$ = DELETE_QUICK; }
        | LOW_PRIORITY { $$ = DELETE_LOW_PRIORITY; }
        | IGNORE_SYM { $$ = DELETE_IGNORE; }
        ;

truncate_stmt:
          TRUNCATE_SYM opt_table table_ident { $$ = Box::new(Statement::TruncateTable($3)); }
        ;

opt_table:
          %empty
        | TABLE_SYM
        ;

opt_profile_defs:
          %empty { $$ = 0; }
        | profile_defs
        ;

profile_defs:
          profile_def
        | profile_defs ',' profile_def { $$ = $1 | $3; }
        ;

profile_def:
          CPU_SYM { $$ = PROFILE_CPU; }
        | MEMORY_SYM { $$ = PROFILE_MEMORY; }
        | BLOCK_SYM IO_SYM { $$ = PROFILE_BLOCK_IO; }
        | CONTEXT_SYM SWITCHES_SYM { $$ = PROFILE_CONTEXT; }
        | PAGE_SYM FAULTS_SYM { $$ = PROFILE_PAGE_FAULTS; }
        | IPC_SYM { $$ = PROFILE_IPC; }
        | SWAPS_SYM { $$ = PROFILE_SWAPS; }
        | SOURCE_SYM { $$ = PROFILE_SOURCE; }
        | ALL { $$ = PROFILE_ALL; }
        ;

opt_for_query:
          %empty { $$ = 0; }
        | FOR_SYM QUERY_SYM NUM { $$ = number(&$3) as u32; }
        ;

show_databases_stmt:
          SHOW DATABASES opt_wild_or_where { $$ = Box::new(PtShow::Databases(*$3)); }
        ;

show_tables_stmt:
          SHOW opt_show_cmd_type TABLES opt_db opt_wild_or_where
          { $$ = Box::new(PtShow::Tables { show_cmd_type: $2, opt_db: $4, wild_or_where: $5 }); }
        ;

show_triggers_stmt:
          SHOW opt_full TRIGGERS_SYM opt_db opt_wild_or_where
          { $$ = Box::new(PtShow::Triggers { full: $2, opt_db: $4, wild_or_where: $5 }); }
        ;

show_events_stmt:
          SHOW EVENTS_SYM opt_db opt_wild_or_where { $$ = Box::new(PtShow::Events { opt_db: $3, wild_or_where: $4 }); }
        ;

show_table_status_stmt:
          SHOW TABLE_SYM STATUS_SYM opt_db opt_wild_or_where
          { $$ = Box::new(PtShow::TableStatus { opt_db: $4, wild_or_where: $5 }); }
        ;

show_open_tables_stmt:
          SHOW OPEN_SYM TABLES opt_db opt_wild_or_where
          { $$ = Box::new(PtShow::OpenTables { opt_db: $4, wild_or_where: $5 }); }
        ;

show_plugins_stmt:
          SHOW PLUGINS_SYM { $$ = Box::new(PtShow::Plugins); }
        ;

show_engine_logs_stmt:
          SHOW ENGINE_SYM engine_or_all LOGS_SYM { $$ = Box::new(PtShow::EngineLogs { opt_engine: $3 }); }
        ;

show_engine_mutex_stmt:
          SHOW ENGINE_SYM engine_or_all MUTEX_SYM { $$ = Box::new(PtShow::EngineMutex { opt_engine: $3 }); }
        ;

show_engine_status_stmt:
          SHOW ENGINE_SYM engine_or_all STATUS_SYM { $$ = Box::new(PtShow::EngineStatus { opt_engine: $3 }); }
        ;

show_columns_stmt:
          SHOW opt_show_cmd_type COLUMNS from_or_in table_ident opt_db opt_wild_or_where
          { $$ = Box::new(PtShow::Fields { show_cmd_type: $2, table_ident: change_db($5, $6), wild_or_where: $7 }); }
        ;

show_binary_logs_stmt:
          SHOW BINARY_SYM LOGS_SYM { $$ = Box::new(PtShow::Binlogs); }
        ;

show_replicas_stmt:
          SHOW REPLICAS_SYM { $$ = Box::new(PtShow::Replicas); }
        ;

show_binlog_events_stmt:
          SHOW BINLOG_SYM EVENTS_SYM opt_binlog_in binlog_from opt_limit_clause
          { $$ = Box::new(PtShow::BinlogEvents { opt_log_file_name: $4, pos: $5, opt_limit_clause: $6 }); }
        ;

show_relaylog_events_stmt:
          SHOW RELAYLOG_SYM EVENTS_SYM opt_binlog_in binlog_from opt_limit_clause opt_channel
          {
            $$ = Box::new(PtShow::RelaylogEvents {
                opt_log_file_name: $4,
                pos: $5,
                opt_limit_clause: $6,
                opt_channel_name: channel_name($7),
            });
          }
        ;

show_keys_stmt:
          SHOW opt_extended keys_or_index from_or_in table_ident opt_db opt_where_clause
          { $$ = Box::new(PtShow::Keys { extended_show: $2, table_ident: change_db($5, $6), where_: $7 }); }
        ;

show_engines_stmt:
          SHOW opt_storage ENGINES_SYM { $$ = Box::new(PtShow::Engines); }
        ;

show_count_warnings_stmt:
          SHOW COUNT_SYM '(' '*' ')' WARNINGS { $$ = Box::new(PtShow::CountWarnings); }
        ;

show_count_errors_stmt:
          SHOW COUNT_SYM '(' '*' ')' ERRORS { $$ = Box::new(PtShow::CountErrors); }
        ;

show_warnings_stmt:
          SHOW WARNINGS opt_limit_clause { $$ = Box::new(PtShow::Warnings { opt_limit_clause: $3 }); }
        ;

show_errors_stmt:
          SHOW ERRORS opt_limit_clause { $$ = Box::new(PtShow::Errors { opt_limit_clause: $3 }); }
        ;

show_profiles_stmt:
          SHOW PROFILES_SYM
          {
            p.lip.push_deprecated_warn("SHOW PROFILES", "Performance Schema");
            $$ = Box::new(PtShow::Profiles);
          }
        ;

show_profile_stmt:
          SHOW PROFILE_SYM opt_profile_defs opt_for_query opt_limit_clause
          { $$ = Box::new(PtShow::Profile { opts: $3, thread_id: $4, opt_limit_clause: $5 }); }
        ;

show_status_stmt:
          SHOW opt_var_type STATUS_SYM opt_wild_or_where
          { $$ = Box::new(PtShow::Status { var_type: $2, wild_or_where: $4 }); }
        ;

show_processlist_stmt:
          SHOW opt_full PROCESSLIST_SYM { $$ = Box::new(PtShow::Processlist { verbose: $2 }); }
        ;

show_variables_stmt:
          SHOW opt_var_type VARIABLES opt_wild_or_where
          { $$ = Box::new(PtShow::Variables { var_type: $2, wild_or_where: $4 }); }
        ;

show_character_set_stmt:
          SHOW character_set opt_wild_or_where { $$ = Box::new(PtShow::Charsets(*$3)); }
        ;

show_collation_stmt:
          SHOW COLLATION_SYM opt_wild_or_where { $$ = Box::new(PtShow::Collations(*$3)); }
        ;

show_privileges_stmt:
          SHOW PRIVILEGES { $$ = Box::new(PtShow::Privileges); }
        ;

show_grants_stmt:
          SHOW GRANTS { $$ = Box::new(PtShow::Grants { opt_for_user: None, opt_using_users: Vec::new() }); }
        | SHOW GRANTS FOR_SYM user
          { $$ = Box::new(PtShow::Grants { opt_for_user: Some($4), opt_using_users: Vec::new() }); }
        | SHOW GRANTS FOR_SYM user USING user_list
          { $$ = Box::new(PtShow::Grants { opt_for_user: Some($4), opt_using_users: $6 }); }
        ;

show_create_database_stmt:
          SHOW CREATE DATABASE opt_if_not_exists ident
          { $$ = Box::new(PtShow::CreateDatabase { if_not_exists: $4, name: $5 }); }
        ;

show_create_table_stmt:
          SHOW CREATE TABLE_SYM table_ident { $$ = Box::new(PtShow::CreateTable($4)); }
        ;

show_create_view_stmt:
          SHOW CREATE VIEW_SYM table_ident { $$ = Box::new(PtShow::CreateView($4)); }
        ;

show_binary_log_status_stmt:
          SHOW BINARY_SYM LOG_SYM STATUS_SYM { $$ = Box::new(PtShow::BinaryLogStatus); }
        ;

show_replica_status_stmt:
          SHOW REPLICA_SYM STATUS_SYM opt_channel
          { $$ = Box::new(PtShow::ReplicaStatus { opt_channel_name: channel_name($4) }); }
        ;

show_create_procedure_stmt:
          SHOW CREATE PROCEDURE_SYM sp_name { $$ = Box::new(PtShow::CreateProcedure($4)); }
        ;

show_create_function_stmt:
          SHOW CREATE FUNCTION_SYM sp_name { $$ = Box::new(PtShow::CreateFunction($4)); }
        ;

show_create_library_stmt:
          SHOW CREATE LIBRARY_SYM sp_name { $$ = Box::new(PtShow::CreateLibrary($4)); }
        ;

show_library_status_stmt:
          SHOW LIBRARY_SYM STATUS_SYM opt_wild_or_where { $$ = Box::new(PtShow::StatusLibrary(*$4)); }
        ;

show_create_trigger_stmt:
          SHOW CREATE TRIGGER_SYM sp_name { $$ = Box::new(PtShow::CreateTrigger($4)); }
        ;

show_procedure_status_stmt:
          SHOW PROCEDURE_SYM STATUS_SYM opt_wild_or_where { $$ = Box::new(PtShow::StatusProc(*$4)); }
        ;

show_function_status_stmt:
          SHOW FUNCTION_SYM STATUS_SYM opt_wild_or_where { $$ = Box::new(PtShow::StatusFunc(*$4)); }
        ;

show_procedure_code_stmt:
          SHOW PROCEDURE_SYM CODE_SYM sp_name { $$ = Box::new(PtShow::ProcedureCode($4)); }
        ;

show_function_code_stmt:
          SHOW FUNCTION_SYM CODE_SYM sp_name { $$ = Box::new(PtShow::FunctionCode($4)); }
        ;

show_create_event_stmt:
          SHOW CREATE EVENT_SYM sp_name { $$ = Box::new(PtShow::CreateEvent($4)); }
        ;

show_create_user_stmt:
          SHOW CREATE USER user { $$ = Box::new(PtShow::CreateUser($4)); }
        ;

show_parse_tree_stmt:
          SHOW PARSE_TREE_SYM simple_statement { return Err(p.syntax_error_at(@2).into()); }
        ;

show_create_masking_policy_stmt:
          SHOW CREATE MASKING_SYM POLICY_SYM ident { $$ = Box::new(PtShow::CreateMaskingPolicy { policy_name: $5 }); }
        ;

engine_or_all:
          ident_or_text { $$ = Some($1); }
        | ALL { $$ = None; }
        ;

opt_storage:
          %empty
        | STORAGE_SYM
        ;

opt_db:
          %empty { $$ = None; }
        | from_or_in ident { $$ = Some($2); }
        ;

opt_full:
          %empty { $$ = false; }
        | FULL { $$ = true; }
        ;

opt_extended:
          %empty { $$ = false; }
        | EXTENDED_SYM { $$ = true; }
        ;

opt_show_cmd_type:
          %empty { $$ = ShowCmdType::Standard; }
        | FULL { $$ = ShowCmdType::FullShow; }
        | EXTENDED_SYM { $$ = ShowCmdType::ExtendedShow; }
        | EXTENDED_SYM FULL { $$ = ShowCmdType::ExtendedFullShow; }
        ;

from_or_in:
          FROM
        | IN_SYM
        ;

opt_binlog_in:
          %empty { $$ = None; }
        | IN_SYM TEXT_STRING_sys { $$ = Some($2); }
        ;

binlog_from:
          %empty { $$ = 4; }
        | FROM ulonglong_num { $$ = $2; }
        ;

opt_wild_or_where:
          %empty { $$ = Box::default(); }
        | LIKE TEXT_STRING_literal { $$ = Box::new(WildOrWhere { wild: Some($2), where_: None }); }
        | where_clause { $$ = Box::new(WildOrWhere { wild: None, where_: Some($1) }); }
        ;

describe_stmt:
          describe_command table_ident opt_describe_column
          {
            $$ = Box::new(PtShow::Fields {
                show_cmd_type: ShowCmdType::Standard,
                table_ident: $2,
                wild_or_where: Box::new(WildOrWhere { wild: $3, where_: None }),
            });
          }
        ;

explain_stmt:
          describe_command opt_explain_options explainable_stmt
          {
            let (explainable, schema_name_for_explain) = *$3;
            $$ = Box::new(PtExplain { pos: @$, options: *$2, explainable, schema_name_for_explain });
          }
        ;

explainable_stmt:
          opt_explain_for_schema select_stmt
          { $$ = Box::new((Explainable::Statement(Box::new(Statement::Select($2))), $1)); }
        | opt_explain_for_schema insert_stmt
          { $$ = Box::new((Explainable::Statement(Box::new(Statement::Insert($2))), $1)); }
        | opt_explain_for_schema replace_stmt
          { $$ = Box::new((Explainable::Statement(Box::new(Statement::Insert($2))), $1)); }
        | opt_explain_for_schema update_stmt
          { $$ = Box::new((Explainable::Statement(Box::new(Statement::Update($2))), $1)); }
        | opt_explain_for_schema delete_stmt
          { $$ = Box::new((Explainable::Statement(Box::new(Statement::Delete($2))), $1)); }
        | FOR_SYM CONNECTION_SYM real_ulong_num
          { $$ = Box::new((Explainable::ForConnection { thread_id: $3 as u32 }, None)); }
        ;

describe_command:
          DESC
        | DESCRIBE
        ;

opt_explain_format:
          %empty { $$ = None; }
        | FORMAT_SYM EQ ident_or_text
          {
            $$ = Some(match () {
                _ if $3.eq_ignore_ascii_case(b"JSON") => ExplainFormatType::Json,
                _ if $3.eq_ignore_ascii_case(b"TRADITIONAL") => ExplainFormatType::Traditional,
                _ if $3.eq_ignore_ascii_case(b"TREE") => ExplainFormatType::Tree,
                _ => return Err(reported!(ER_UNKNOWN_EXPLAIN_FORMAT, c_str(&$3)).into()),
            });
          }
        ;

opt_explain_options:
          ANALYZE_SYM opt_explain_format opt_explain_into { $$ = explain_options(true, $2, $3)?; }
        | opt_explain_format opt_explain_into { $$ = explain_options(false, $1, $2)?; }
        ;

opt_explain_into:
          %empty { $$ = None; }
        | INTO '@' ident_or_text
          {
            if check_column_name(&$3) {
                return Err(reported!(ER_ILLEGAL_USER_VAR, c_str(&$3)).into());
            }
            $$ = Some($3);
          }
        ;

opt_explain_for_schema:
          %empty { $$ = None; }
        | FOR_SYM DATABASE ident_or_text { $$ = Some(p.check_and_convert_db_name($3)?); }
        ;

opt_describe_column:
          %empty { $$ = None; }
        | text_string { $$ = Some($1.str); }
        | ident { $$ = Some($1); }
        ;

flush:
          FLUSH_SYM opt_no_write_to_binlog {} flush_options
          {
            let (type_, tables, opt_channel_name) = *$4;
            $$ = Box::new(Statement::Flush { type_, no_write_to_binlog: $2, tables, opt_channel_name });
          }
        ;

flush_options:
          table_or_tables opt_table_list { p.has_query_tables = !$2.is_empty(); } opt_flush_lock
          { $$ = Box::new((REFRESH_TABLES | $4, $2, None)); }
        | flush_options_list { $$ = Box::new(($1.0, Vec::new(), $1.1)); }
        ;

opt_flush_lock:
          %empty { $$ = 0; }
        | WITH READ_SYM LOCK_SYM { $$ = REFRESH_READ_LOCK; }
        | FOR_SYM {
            if !p.has_query_tables {
                return Err(p.syntax_error_with(ER_NO_TABLES_USED).into());
            }
          } EXPORT_SYM
          { $$ = REFRESH_FOR_EXPORT; }
        ;

flush_options_list:
          flush_options_list ',' flush_option
          {
            $$ = $1;
            $$.0 |= $3.0;
            if $3.1.is_some() {
                $$.1 = $3.1;
            }
          }
        | flush_option
        ;

flush_option:
          ERROR_SYM LOGS_SYM { $$ = Box::new((REFRESH_ERROR_LOG, None)); }
        | ENGINE_SYM LOGS_SYM { $$ = Box::new((REFRESH_ENGINE_LOG, None)); }
        | GENERAL LOGS_SYM { $$ = Box::new((REFRESH_GENERAL_LOG, None)); }
        | SLOW LOGS_SYM { $$ = Box::new((REFRESH_SLOW_LOG, None)); }
        | BINARY_SYM LOGS_SYM { $$ = Box::new((REFRESH_BINARY_LOG, None)); }
        | RELAY LOGS_SYM opt_channel { $$ = Box::new((REFRESH_RELAY_LOG, channel_name($3))); }
        | PRIVILEGES { $$ = Box::new((REFRESH_GRANT, None)); }
        | LOGS_SYM { $$ = Box::new((REFRESH_LOG, None)); }
        | STATUS_SYM { $$ = Box::new((REFRESH_STATUS, None)); }
        | RESOURCES { $$ = Box::new((REFRESH_USER_RESOURCES, None)); }
        | OPTIMIZER_COSTS_SYM { $$ = Box::new((REFRESH_OPTIMIZER_COSTS, None)); }
        ;

opt_table_list:
          %empty { $$ = Vec::new(); }
        | table_list
        ;

reset:
          RESET_SYM {} reset_options
          {
            let options = *$3;
            $$ = Box::new(Statement::Reset {
                type_: options.type_,
                replica_all: options.replica_all,
                opt_channel_name: options.channel_name,
                next_binlog_file_nr: options.next_binlog_file_nr,
            });
          }
        | RESET_SYM PERSIST_SYM opt_if_exists_ident
          {
            let (if_exists, name) = $3;
            $$ = Box::new(Statement::ResetPersist { if_exists, name });
          }
        ;

reset_options:
          reset_options ',' reset_option
          {
            $$ = $1;
            $$.merge(*$3);
          }
        | reset_option
        ;

opt_if_exists_ident:
          %empty { $$ = (false, None); }
        | if_exists persisted_variable_ident { $$ = ($1, Some($2)); }
        ;

persisted_variable_ident:
          ident
        | ident '.' ident { $$ = [&$1[..], b".", &$3].concat().into(); }
        | DEFAULT_SYM '.' ident { $$ = [b"default.", &$3[..]].concat().into(); }
        ;

reset_option:
          REPLICA_SYM {} opt_replica_reset_options opt_channel
          {
            $$ = Box::new(ResetOptions {
                type_: REFRESH_REPLICA,
                replica_all: $3,
                channel_name: channel_name($4),
                next_binlog_file_nr: None,
            });
          }
        | BINARY_SYM LOGS_SYM AND_SYM GTIDS_SYM {} source_reset_options
          { $$ = Box::new(ResetOptions { type_: REFRESH_SOURCE, next_binlog_file_nr: $6, ..Default::default() }); }
        ;

opt_replica_reset_options:
          %empty { $$ = false; }
        | ALL { $$ = true; }
        ;

source_reset_options:
          %empty { $$ = None; }
        | TO_SYM real_ulonglong_num
          {
            if $2 == 0 || $2 > MAX_ALLOWED_FN_EXT_RESET_BIN_LOGS {
                let most = MAX_ALLOWED_FN_EXT_RESET_BIN_LOGS;
                return Err(reported!(ER_RESET_SOURCE_TO_VALUE_OUT_OF_RANGE, $2, most).into());
            }
            $$ = Some($2);
          }
        ;

purge:
          PURGE {} purge_options { $$ = $3; }
        ;

purge_options:
          BINARY_SYM LOGS_SYM purge_option { $$ = $3; }
        ;

purge_option:
          TO_SYM TEXT_STRING_sys { $$ = Box::new(Statement::PurgeTo { to_log: $2 }); }
        | BEFORE_SYM expr
          {
            p.no_subquery(&$2)?;
            $$ = Box::new(Statement::PurgeBefore($2));
          }
        ;

kill:
          KILL_SYM kill_option expr { $$ = Box::new(Statement::Kill { only_kill_query: $2, value: $3 }); }
        ;

kill_option:
          %empty { $$ = false; }
        | CONNECTION_SYM { $$ = false; }
        | QUERY_SYM { $$ = true; }
        ;

use:
          USE_SYM ident
          {
            p.not_in_stored_program("USE")?;
            $$ = Box::new(Statement::ChangeDb { db: $2 });
          }
        ;

load_stmt:
          LOAD data_or_xml load_data_lock opt_from_keyword opt_local load_source_type TEXT_STRING_filesystem opt_source_count opt_source_order opt_duplicate INTO TABLE_SYM table_ident opt_use_partition opt_load_data_charset opt_compression_algorithm opt_xml_rows_identified_by opt_field_term opt_line_term opt_ignore_lines opt_field_or_var_spec opt_load_data_set_spec opt_load_parallel opt_load_memory opt_load_algorithm
          {
            if p.in_stored_program() {
                let what = if $2 == FileType::Text { "LOAD DATA" } else { "LOAD XML" };
                p.defer_error(reported!(ER_SP_BADSTATEMENT, what));
            }
            $$ = Box::new(PtLoadTable {
                pos: @$,
                filetype: $2,
                lock_type: $3,
                is_local_file: $5,
                source_type: $6,
                filename: $7,
                file_count: $8,
                in_key_order: $9,
                on_duplicate: $10,
                table: *$13,
                opt_partitions: $14,
                opt_charset: $15,
                compression_algorithm: $16,
                opt_xml_rows_identified_by: $17,
                field_separators: *$18,
                line_separators: *$19,
                ignore_lines: $20,
                fields_or_vars: $21,
                set_list: *$22,
                parallel: $23,
                memory_size: $24,
                is_bulk_operation: $25,
            });
          }
        ;

data_or_xml:
          DATA_SYM { $$ = FileType::Text; }
        | XML_SYM { $$ = FileType::Xml; }
        ;

opt_local:
          %empty { $$ = false; }
        | LOCAL_SYM { $$ = true; }
        ;

opt_from_keyword:
          %empty
        | FROM
        ;

load_data_lock:
          %empty { $$ = LoadDataLock::WriteDefault; }
        | CONCURRENT { $$ = LoadDataLock::WriteConcurrentInsert; }
        | LOW_PRIORITY { $$ = LoadDataLock::WriteLowPriority; }
        ;

load_source_type:
          INFILE_SYM { $$ = LoadSourceType::File; }
        | URL_SYM { $$ = LoadSourceType::Url; }
        | URI_SYM { $$ = LoadSourceType::Url; }
        | S3_SYM { $$ = LoadSourceType::S3; }
        ;

opt_source_count:
          %empty { $$ = 0; }
        | IDENT_sys NUM
          {
            if !$1.eq_ignore_ascii_case(b"count") {
                return Err(p.syntax_error_text(@1, "COUNT expected").into());
            }
            $$ = number(&$2);
            if $$ == 0 {
                return Err(p.syntax_error_text(@2, "The number of files cannot be zero").into());
            }
          }
        ;

opt_source_order:
          %empty { $$ = false; }
        | IN_SYM PRIMARY_SYM KEY_SYM ORDER_SYM { $$ = true; }
        ;

opt_duplicate:
          %empty { $$ = OnDuplicate::Error; }
        | duplicate
        ;

duplicate:
          REPLACE_SYM { $$ = OnDuplicate::ReplaceDup; }
        | IGNORE_SYM { $$ = OnDuplicate::IgnoreDup; }
        ;

opt_field_term:
          %empty { $$ = Box::default(); }
        | COLUMNS field_term_list { $$ = $2; }
        ;

field_term_list:
          field_term_list field_term
          {
            $$ = $1;
            $$.merge(*$2);
          }
        | field_term
        ;

field_term:
          TERMINATED BY text_string { $$ = Box::new(FieldSeparators { field_term: Some(*$3), ..Default::default() }); }
        | OPTIONALLY ENCLOSED BY text_string
          { $$ = Box::new(FieldSeparators { enclosed: Some(*$4), opt_enclosed: true, ..Default::default() }); }
        | ENCLOSED BY text_string { $$ = Box::new(FieldSeparators { enclosed: Some(*$3), ..Default::default() }); }
        | NOT_SYM ENCLOSED { $$ = Box::new(FieldSeparators { not_enclosed: true, ..Default::default() }); }
        | ESCAPED BY text_string { $$ = Box::new(FieldSeparators { escaped: Some(*$3), ..Default::default() }); }
        | DATE_SYM FORMAT_SYM text_string
          { $$ = Box::new(FieldSeparators { date_format: Some(*$3), ..Default::default() }); }
        | TIME_SYM FORMAT_SYM text_string
          { $$ = Box::new(FieldSeparators { time_format: Some(*$3), ..Default::default() }); }
        | DATETIME_SYM FORMAT_SYM text_string
          { $$ = Box::new(FieldSeparators { datetime_format: Some(*$3), ..Default::default() }); }
        | NULL_SYM AS text_string { $$ = Box::new(FieldSeparators { null_value: Some(*$3), ..Default::default() }); }
        | EMPTY_SYM VALUE_SYM text_string
          { $$ = Box::new(FieldSeparators { empty_value: Some(*$3), ..Default::default() }); }
        ;

opt_line_term:
          %empty { $$ = Box::default(); }
        | LINES line_term_list { $$ = $2; }
        ;

line_term_list:
          line_term_list line_term
          {
            $$ = $1;
            $$.merge(*$2);
          }
        | line_term
        ;

line_term:
          TERMINATED BY text_string { $$ = Box::new(LineSeparators { line_term: Some(*$3), line_start: None }); }
        | STARTING BY text_string { $$ = Box::new(LineSeparators { line_term: None, line_start: Some(*$3) }); }
        ;

opt_xml_rows_identified_by:
          %empty { $$ = None; }
        | ROWS_SYM IDENTIFIED_SYM BY text_string { $$ = Some($4); }
        ;

opt_ignore_lines:
          %empty { $$ = 0; }
        | IGNORE_SYM NUM lines_or_rows { $$ = number(&$2); }
        ;

lines_or_rows:
          LINES
        | ROWS_SYM
        ;

opt_field_or_var_spec:
          %empty { $$ = Args::new(); }
        | '(' fields_or_vars ')' { $$ = $2; }
        | '(' ')' { $$ = Args::new(); }
        ;

fields_or_vars:
          fields_or_vars ',' field_or_var
          {
            $$ = $1;
            $$.push($3);
          }
        | field_or_var { $$ = list_of([$1]); }
        ;

field_or_var:
          simple_ident_nospvar
        | '@' ident_or_text { $$ = expr(@$, PtExprKind::UserVarAsOutParam { name: $2 }); }
        ;

opt_load_data_set_spec:
          %empty { $$ = Box::default(); }
        | SET_SYM load_data_set_list { $$ = $2; }
        ;

load_data_set_list:
          load_data_set_list ',' load_data_set_elem
          {
            $$ = $1;
            $$.push(*$3);
          }
        | load_data_set_elem
          {
            $$ = Box::default();
            $$.push(*$1);
          }
        ;

load_data_set_elem:
          simple_ident_nospvar equal expr_or_default
          {
            let text = p.lip.cpp_text(@2.cpp.start, @3.cpp.end);
            $$ = Box::new(($1, $3, LexString::new(&text)));
          }
        ;

opt_load_algorithm:
          %empty { $$ = false; }
        | ALGORITHM_SYM EQ BULK_SYM { $$ = true; }
        ;

opt_compression_algorithm:
          %empty { $$ = None; }
        | COMPRESSION_SYM EQ TEXT_STRING_sys { $$ = Some($3); }
        ;

opt_load_parallel:
          %empty { $$ = 0; }
        | PARALLEL_SYM EQ NUM { $$ = number(&$3); }
        ;

opt_load_memory:
          %empty { $$ = 0; }
        | MEMORY_SYM EQ size_number { $$ = $3; }
        ;

text_literal:
          TEXT_STRING { $$ = Box::new(PtiTextLiteral::new(TextLiteralClass::TextString, $1)); }
        | NCHAR_STRING
          {
            $$ = Box::new(PtiTextLiteral::new(TextLiteralClass::NcharString, $1));
            p.deprecated_national();
          }
        | UNDERSCORE_CHARSET TEXT_STRING
          { $$ = Box::new(PtiTextLiteral::new(TextLiteralClass::UnderscoreCharset($1), $2)); }
        | text_literal TEXT_STRING_literal
          {
            $$ = $1;
            $$.tail.push(TextLiteralTail { is_7bit: p.lip.raw(@2.raw).is_ascii(), literal: $2 });
          }
        ;

text_string:
          TEXT_STRING_literal { $$ = PtString::boxed($1, p.collation_connection); }
        | HEX_NUM { $$ = PtString::boxed(make_hex_str(&$1), my_charset_bin); }
        | BIN_NUM { $$ = PtString::boxed(make_bin_str(&$1), my_charset_bin); }
        ;

param_marker:
          PARAM_MARKER { $$ = p.param_marker(@$); }
        ;

signed_literal:
          literal
        | '+' NUM_literal { $$ = $2; }
        | '-' NUM_literal { $$ = expr(@$, PtExprKind::NegLiteral { literal: $2 }); }
        ;

signed_literal_or_null:
          signed_literal
        | null_as_literal
        ;

null_as_literal:
          NULL_SYM
          {
            if let Some(digest) = &mut p.lip.digest {
                digest.reduce_token(TOK_GENERIC_VALUE, NULL_SYM);
            }
            $$ = expr(@$, PtExprKind::Null);
          }
        ;

literal:
          text_literal { $$ = expr(@$, PtExprKind::TextLiteral($1)); }
        | NUM_literal
        | temporal_literal
        | FALSE_SYM { $$ = func(@$, ItemFuncFalse, []); }
        | TRUE_SYM { $$ = func(@$, ItemFuncTrue, []); }
        | HEX_NUM { $$ = expr(@$, PtExprKind::HexString { digits: $1 }); }
        | BIN_NUM { $$ = expr(@$, PtExprKind::BinString { digits: $1 }); }
        | UNDERSCORE_CHARSET HEX_NUM
          { $$ = expr(@$, PtExprKind::LiteralUnderscoreCharsetHexNum { charset: $1, literal: make_hex_str(&$2) }); }
        | UNDERSCORE_CHARSET BIN_NUM
          { $$ = expr(@$, PtExprKind::LiteralUnderscoreCharsetBinNum { charset: $1, literal: make_bin_str(&$2) }); }
        ;

literal_or_null:
          literal
        | null_as_literal
        ;

NUM_literal:
          int64_literal
        | DECIMAL_NUM { $$ = expr(@$, PtExprKind::Decimal { num: $1 }); }
        | FLOAT_NUM { $$ = expr(@$, PtExprKind::Float { num: $1 }); }
        ;

int64_literal:
          NUM { $$ = expr(@$, PtExprKind::Int { num: $1 }); }
        | LONG_NUM { $$ = expr(@$, PtExprKind::Int { num: $1 }); }
        | ULONGLONG_NUM { $$ = expr(@$, PtExprKind::Uint { num: $1 }); }
        ;

temporal_literal:
          DATE_SYM TEXT_STRING
          { $$ = expr(@$, PtExprKind::TemporalLiteral { literal: $2, field_type: TimestampType::Date }); }
        | TIME_SYM TEXT_STRING
          { $$ = expr(@$, PtExprKind::TemporalLiteral { literal: $2, field_type: TimestampType::Time }); }
        | TIMESTAMP_SYM TEXT_STRING
          { $$ = expr(@$, PtExprKind::TemporalLiteral { literal: $2, field_type: TimestampType::Datetime }); }
        ;

opt_interval:
          %empty { $$ = false; }
        | INTERVAL_SYM { $$ = true; }
        ;

insert_column:
          simple_ident_nospvar
        ;

table_wild:
          ident '.' '*' { $$ = expr(@$, PtExprKind::Asterisk { opt_schema_name: None, opt_table_name: Some($1) }); }
        | ident '.' ident '.' '*' { $$ = p.schema_wild(@$, $1, $3)?; }
        ;

order_expr:
          expr opt_ordering_direction { p.adjust_digest_by_numeric_column(&$1); $$ = Box::new(PtOrderExpr { pos: @$, item: $1, direction: $2 }); }
        ;

grouping_expr:
          expr { p.adjust_digest_by_numeric_column(&$1); $$ = Box::new(PtOrderExpr { pos: @$, item: $1, direction: EnumOrder::NotRelevant }); }
        ;

simple_ident:
          ident { $$ = p.simple_ident(@$, $1); }
        | simple_ident_q
        ;

simple_ident_nospvar:
          ident { $$ = expr(@$, PtExprKind::SimpleIdentNospvarIdent { ident: $1 }); }
        | simple_ident_q
        ;

simple_ident_q:
          ident '.' ident { $$ = p.simple_ident_q(@$, $1, $3); }
        | ident '.' ident '.' ident { $$ = p.simple_ident_q_3d(@$, $1, $3, $5)?; }
        ;

table_ident:
          ident { $$ = Box::new(TableIdent { db: None, table: $1 }); }
        | ident '.' ident { $$ = Box::new(p.table_ident($1, $3)); }
        ;

table_ident_opt_wild:
          ident opt_wild { $$ = Box::new(TableIdent { db: None, table: $1 }); }
        | ident '.' ident opt_wild { $$ = Box::new(p.table_ident($1, $3)); }
        ;

IDENT_sys:
          IDENT
        | IDENT_QUOTED { $$ = p.ident_sys($1)?; }
        ;

TEXT_STRING_sys_nonewline:
          TEXT_STRING_sys
          {
            if $1.contains(&b'\n') {
                return Err(reported!(ER_WRONG_VALUE, "argument contains not-allowed LF", c_str(&$1)).into());
            }
            $$ = $1;
          }
        ;

filter_wild_db_table_string:
          TEXT_STRING_sys_nonewline
          {
            if !$1.contains(&b'.') {
                return Err(reported!(ER_INVALID_RPL_WILD_TABLE_FILTER_PATTERN).into());
            }
            $$ = $1;
          }
        ;

TEXT_STRING_sys:
          TEXT_STRING { $$ = p.text_string_sys($1)?; }
        ;

TEXT_STRING_literal:
          TEXT_STRING { $$ = p.text_string_literal($1)?; }
        ;

TEXT_STRING_filesystem:
          TEXT_STRING { $$ = p.text_string_filesystem($1)?; }
        ;

TEXT_STRING_password:
          TEXT_STRING
        ;

TEXT_STRING_hash:
          TEXT_STRING_sys
        | HEX_NUM { $$ = make_hex_str(&$1); }
        ;

TEXT_STRING_validated:
          TEXT_STRING { $$ = p.text_string_validated($1)?; }
        ;

ident:
          IDENT_sys
        | ident_keyword { $$ = p.keyword(@1); }
        ;

role_ident:
          IDENT_sys
        | role_keyword { $$ = p.keyword(@1); }
        ;

label_ident:
          IDENT_sys
        | label_keyword { $$ = p.keyword(@1); }
        ;

lvalue_ident:
          IDENT_sys
        | lvalue_keyword { $$ = p.keyword(@1); }
        ;

ident_or_text:
          ident
        | TEXT_STRING_sys
        | LEX_HOSTNAME
        ;

role_ident_or_text:
          role_ident
        | TEXT_STRING_sys
        | LEX_HOSTNAME
        ;

user_ident_or_text:
          ident_or_text { $$ = p.lex_user($1, None)?; }
        | ident_or_text '@' ident_or_text { $$ = p.lex_user($1, Some($3))?; }
        ;

user:
          user_ident_or_text
        | CURRENT_USER optional_braces { $$ = Box::default(); }
        ;

role:
          role_ident_or_text { $$ = p.lex_user($1, None)?; }
        | role_ident_or_text '@' ident_or_text { $$ = p.lex_user($1, Some($3))?; }
        ;

schema:
          ident { $$ = p.check_and_convert_db_name($1)?; }
        ;

ident_keyword:
          ident_keywords_unambiguous
        | ident_keywords_ambiguous_1_roles_and_labels
        | ident_keywords_ambiguous_2_labels
        | ident_keywords_ambiguous_3_roles
        | ident_keywords_ambiguous_4_system_variables
        ;

ident_keywords_ambiguous_1_roles_and_labels:
          EXECUTE_SYM
        | RESTART_SYM
        | SHUTDOWN
        ;

ident_keywords_ambiguous_2_labels:
          ASCII_SYM
        | BEGIN_SYM
        | BINLOG_SYM
        | BYTE_SYM
        | CACHE_SYM
        | CHARSET
        | CHECKSUM_SYM
        | CLONE_SYM
        | COMMENT_SYM
        | COMMIT_SYM
        | CONTAINS_SYM
        | DEALLOCATE_SYM
        | DO_SYM
        | END
        | FLUSH_SYM
        | FOLLOWS_SYM
        | HANDLER_SYM
        | HELP_SYM
        | IMPORT
        | INSTALL_SYM
        | LANGUAGE_SYM
        | NO_SYM
        | PRECEDES_SYM
        | PREPARE_SYM
        | REPAIR
        | RESET_SYM
        | ROLLBACK_SYM
        | SAVEPOINT_SYM
        | SIGNED_SYM
        | SLAVE
        | START_SYM
        | STOP_SYM
        | TRUNCATE_SYM
        | UNICODE_SYM
        | UNINSTALL_SYM
        | XA_SYM
        ;

label_keyword:
          ident_keywords_unambiguous
        | ident_keywords_ambiguous_3_roles
        | ident_keywords_ambiguous_4_system_variables
        ;

ident_keywords_ambiguous_3_roles:
          EVENT_SYM
        | FILE_SYM
        | NONE_SYM
        | PROCESS
        | PROXY_SYM
        | RELOAD
        | REPLICATION
        | RESOURCE_SYM
        | SUPER_SYM
        ;

ident_keywords_unambiguous:
          ABSENT_SYM
        | ACTION
        | ACCOUNT_SYM
        | ACTIVE_SYM
        | ADDDATE_SYM
        | ADMIN_SYM
        | AFTER_SYM
        | AGAINST
        | AGGREGATE_SYM
        | ALGORITHM_SYM
        | ALLOW_MISSING_FILES_SYM
        | ALWAYS_SYM
        | ANY_SYM
        | ARRAY_SYM
        | AT_SYM
        | ATTRIBUTE_SYM
        | AUTHENTICATION_SYM
        | AUTOEXTEND_SIZE_SYM
        | AUTO_SYM
        | AUTO_INC
        | AUTO_REFRESH_SYM
        | AUTO_REFRESH_SOURCE_SYM
        | AVG_ROW_LENGTH
        | AVG_SYM
        | BACKUP_SYM
        | BERNOULLI_SYM
        | BIT_SYM %prec KEYWORD_USED_AS_IDENT
        | BLOCK_SYM
        | BOOLEAN_SYM
        | BOOL_SYM
        | BTREE_SYM
        | BUCKETS_SYM
        | BULK_SYM
        | CASCADED
        | CATALOG_NAME_SYM
        | CHAIN_SYM
        | CHALLENGE_RESPONSE_SYM
        | CHANGED
        | CHANNEL_SYM
        | CIPHER_SYM
        | CLASS_ORIGIN_SYM
        | CLIENT_SYM
        | CLOSE_SYM
        | COALESCE
        | CODE_SYM
        | COLLATION_SYM
        | COLUMNS
        | COLUMN_FORMAT_SYM
        | COLUMN_NAME_SYM
        | COMMITTED_SYM
        | COMPACT_SYM
        | COMPLETION_SYM
        | COMPONENT_SYM
        | COMPRESSED_SYM
        | COMPRESSION_SYM
        | CONCURRENT
        | CONNECTION_SYM
        | CONSISTENT_SYM
        | CONSTRAINT_CATALOG_SYM
        | CONSTRAINT_NAME_SYM
        | CONSTRAINT_SCHEMA_SYM
        | CONTEXT_SYM
        | CPU_SYM
        | CURRENT_SYM
        | CURSOR_NAME_SYM
        | DATAFILE_SYM
        | DATA_SYM
        | DATETIME_SYM
        | DATE_SYM %prec KEYWORD_USED_AS_IDENT
        | DAY_SYM
        | DEFAULT_AUTH_SYM
        | DEFINER_SYM
        | DEFINITION_SYM
        | DELAY_KEY_WRITE_SYM
        | DESCRIPTION_SYM
        | DIAGNOSTICS_SYM
        | DIRECTORY_SYM
        | DISABLE_SYM
        | DISCARD_SYM
        | DISK_SYM
        | DUALITY_SYM
        | DUMPFILE
        | DUPLICATE_SYM
        | DYNAMIC_SYM
        | ENABLE_SYM
        | ENCRYPTION_SYM
        | ENDS_SYM
        | ENFORCED_SYM
        | ENGINES_SYM
        | ENGINE_SYM
        | ENGINE_ATTRIBUTE_SYM
        | ENUM_SYM
        | ERRORS
        | ERROR_SYM
        | ESCAPE_SYM
        | EVENTS_SYM
        | EVERY_SYM
        | EXCHANGE_SYM
        | EXCLUDE_SYM
        | EXPANSION_SYM
        | EXPIRE_SYM
        | EXPORT_SYM
        | EXTENDED_SYM
        | EXTENT_SIZE_SYM
        | EXTERNAL_FORMAT_SYM
        | FACTOR_SYM
        | FAILED_LOGIN_ATTEMPTS_SYM
        | FAST_SYM
        | FAULTS_SYM
        | FILES_SYM
        | FILE_BLOCK_SIZE_SYM
        | FILE_FORMAT_SYM
        | FILE_NAME_SYM
        | FILE_PATTERN_SYM
        | FILE_PREFIX_SYM
        | FILTER_SYM
        | FINISH_SYM
        | FIRST_SYM
        | FIXED_SYM
        | FOLLOWING_SYM
        | FORMAT_SYM
        | FOUND_SYM
        | FULL { p.lip.push_warning(Message::new(ER_WARN_DEPRECATED_IDENT, vec!["FULL".into()])); }
        | GENERAL
        | GENERATE_SYM
        | GEOMETRYCOLLECTION_SYM
        | GEOMETRY_SYM
        | GET_FORMAT
        | GET_SOURCE_PUBLIC_KEY_SYM
        | GRANTS
        | GROUP_REPLICATION
        | GTIDS_SYM
        | GTID_ONLY_SYM
        | GUIDED_SYM
        | HASH_SYM
        | HEADER_SYM
        | HISTOGRAM_SYM
        | HISTORY_SYM
        | HOSTS_SYM
        | HOST_SYM
        | HOUR_SYM
        | IDENTIFIED_SYM
        | IGNORE_SERVER_IDS_SYM
        | INACTIVE_SYM
        | INDEXES
        | INITIAL_SIZE_SYM
        | INITIAL_SYM
        | INITIATE_SYM
        | INSERT_METHOD
        | INSTANCE_SYM
        | INVISIBLE_SYM
        | INVOKER_SYM
        | IO_SYM
        | IPC_SYM
        | ISOLATION
        | ISSUER_SYM
        | JSON_SYM
        | JSON_VALUE_SYM
        | KEY_BLOCK_SIZE
        | KEYRING_SYM
        | LAST_SYM
        | LEAVES
        | LESS_SYM
        | LEVEL_SYM
        | LINESTRING_SYM
        | LIST_SYM
        | LOCKED_SYM
        | LOCKS_SYM
        | LOGFILE_SYM
        | LOGS_SYM
        | LOG_SYM
        | NETWORK_NAMESPACE_SYM
        | MANUAL_SYM
        | MASTER_SYM
        | MASKING_SYM
        | MATERIALIZED_SYM
        | MAX_CONNECTIONS_PER_HOUR
        | MAX_QUERIES_PER_HOUR
        | MAX_ROWS
        | MAX_SIZE_SYM
        | MAX_UPDATES_PER_HOUR
        | MAX_USER_CONNECTIONS_SYM
        | MEDIUM_SYM
        | MEMBER_SYM
        | MEMORY_SYM
        | MERGE_SYM
        | MESSAGE_TEXT_SYM
        | MICROSECOND_SYM
        | MIGRATE_SYM
        | MINUTE_SYM
        | MIN_ROWS
        | MODE_SYM
        | MODIFY_SYM
        | MONTH_SYM
        | MULTILINESTRING_SYM
        | MULTIPOINT_SYM
        | MULTIPOLYGON_SYM
        | MUTEX_SYM
        | MYSQL_ERRNO_SYM
        | NAMES_SYM %prec KEYWORD_USED_AS_IDENT
        | NAME_SYM
        | NATIONAL_SYM
        | NCHAR_SYM
        | NDBCLUSTER_SYM
        | NESTED_SYM
        | NEVER_SYM
        | NEW_SYM
        | NEXT_SYM
        | NODEGROUP_SYM
        | NOWAIT_SYM
        | NO_WAIT_SYM
        | NULLS_SYM
        | NUMBER_SYM
        | NVARCHAR_SYM
        | OFF_SYM
        | OFFSET_SYM
        | OJ_SYM
        | OLD_SYM
        | ONE_SYM
        | ONLY_SYM
        | OPEN_SYM
        | OPTIONAL_SYM
        | OPTIONS_SYM
        | ORDINALITY_SYM
        | ORGANIZATION_SYM
        | OTHERS_SYM
        | OWNER_SYM
        | PACK_KEYS_SYM
        | PAGE_SYM
        | PARALLEL_SYM
        | PARSER_SYM
        | PARSE_TREE_SYM
        | PARTIAL
        | PARTITIONING_SYM
        | PARTITIONS_SYM
        | PASSWORD %prec KEYWORD_USED_AS_IDENT
        | PASSWORD_LOCK_TIME_SYM
        | PATH_SYM
        | PHASE_SYM
        | PLUGINS_SYM
        | PLUGIN_DIR_SYM
        | PLUGIN_SYM
        | POINT_SYM
        | POLYGON_SYM
        | POLICY_SYM
        | PORT_SYM
        | PARAMETERS_SYM
        | PRECEDING_SYM
        | PRESERVE_SYM
        | PREV_SYM
        | PRIVILEGES
        | PRIVILEGE_CHECKS_USER_SYM
        | PROCESSLIST_SYM
        | PROFILES_SYM
        | PROFILE_SYM
        | QUARTER_SYM
        | QUERY_SYM
        | QUICK
        | RANDOM_SYM
        | READ_ONLY_SYM
        | REBUILD_SYM
        | RECOVER_SYM
        | REDO_BUFFER_SIZE_SYM
        | REDUNDANT_SYM
        | REFERENCE_SYM
        | REGISTRATION_SYM
        | RELAY
        | RELAYLOG_SYM
        | RELAY_LOG_FILE_SYM
        | RELAY_LOG_POS_SYM
        | RELAY_THREAD
        | REMOVE_SYM
        | ASSIGN_GTIDS_TO_ANONYMOUS_TRANSACTIONS_SYM
        | RELATIONAL_SYM
        | REORGANIZE_SYM
        | REPEATABLE_SYM
        | REPLICAS_SYM
        | REPLICATE_DO_DB
        | REPLICATE_DO_TABLE
        | REPLICATE_IGNORE_DB
        | REPLICATE_IGNORE_TABLE
        | REPLICATE_REWRITE_DB
        | REPLICATE_WILD_DO_TABLE
        | REPLICATE_WILD_IGNORE_TABLE
        | REPLICA_SYM
        | REQUIRE_ROW_FORMAT_SYM
        | REQUIRE_TABLE_PRIMARY_KEY_CHECK_SYM
        | RESOURCES
        | RESPECT_SYM
        | RESTORE_SYM
        | RESUME_SYM
        | RETAIN_SYM
        | RETURNED_SQLSTATE_SYM
        | RETURNING_SYM
        | RETURNS_SYM
        | REUSE_SYM
        | REVERSE_SYM
        | ROLE_SYM
        | ROLLUP_SYM
        | ROTATE_SYM
        | ROUTINE_SYM
        | ROW_COUNT_SYM
        | ROW_FORMAT_SYM
        | RTREE_SYM
        | S3_SYM
        | SCHEDULE_SYM
        | SCHEMA_NAME_SYM
        | SECONDARY_ENGINE_SYM
        | SECONDARY_ENGINE_ATTRIBUTE_SYM
        | SECONDARY_LOAD_SYM
        | SECONDARY_SYM
        | SECONDARY_UNLOAD_SYM
        | SECOND_SYM
        | SECURITY_SYM
        | SERIALIZABLE_SYM
        | SERIAL_SYM
        | SERVER_SYM
        | SETS_SYM
        | SHARE_SYM
        | SIMPLE_SYM
        | SKIP_SYM
        | SLOW
        | SNAPSHOT_SYM
        | SOCKET_SYM
        | SONAME_SYM
        | SOUNDS_SYM
        | SOURCE_AUTO_POSITION_SYM
        | SOURCE_BIND_SYM
        | SOURCE_COMPRESSION_ALGORITHM_SYM
        | SOURCE_CONNECTION_AUTO_FAILOVER_SYM
        | SOURCE_CONNECT_RETRY_SYM
        | SOURCE_DELAY_SYM
        | SOURCE_HEARTBEAT_PERIOD_SYM
        | SOURCE_HOST_SYM
        | SOURCE_LOG_FILE_SYM
        | SOURCE_LOG_POS_SYM
        | SOURCE_PASSWORD_SYM
        | SOURCE_PORT_SYM
        | SOURCE_PUBLIC_KEY_PATH_SYM
        | SOURCE_RETRY_COUNT_SYM
        | SOURCE_SSL_CAPATH_SYM
        | SOURCE_SSL_CA_SYM
        | SOURCE_SSL_CERT_SYM
        | SOURCE_SSL_CIPHER_SYM
        | SOURCE_SSL_CRLPATH_SYM
        | SOURCE_SSL_CRL_SYM
        | SOURCE_SSL_KEY_SYM
        | SOURCE_SSL_SYM
        | SOURCE_SSL_VERIFY_SERVER_CERT_SYM
        | SOURCE_SYM
        | SOURCE_TLS_CIPHERSUITES_SYM
        | SOURCE_TLS_VERSION_SYM
        | SOURCE_USER_SYM
        | SOURCE_ZSTD_COMPRESSION_LEVEL_SYM
        | SQL_AFTER_GTIDS
        | SQL_AFTER_MTS_GAPS
        | SQL_BEFORE_GTIDS
        | SQL_BUFFER_RESULT
        | SQL_NO_CACHE_SYM
        | SQL_THREAD
        | SRID_SYM
        | STACKED_SYM
        | STARTS_SYM
        | STATS_AUTO_RECALC_SYM
        | STATS_PERSISTENT_SYM
        | STATS_SAMPLE_PAGES_SYM
        | STATUS_SYM
        | STORAGE_SYM
        | STREAM_SYM
        | STRICT_LOAD_SYM
        | STRING_SYM
        | ST_COLLECT_SYM
        | SUBCLASS_ORIGIN_SYM
        | SUBDATE_SYM
        | SUBJECT_SYM
        | SUBPARTITIONS_SYM
        | SUBPARTITION_SYM
        | SUSPEND_SYM
        | SWAPS_SYM
        | SWITCHES_SYM
        | TABLES
        | TABLESPACE_SYM
        | TABLE_CHECKSUM_SYM
        | TABLE_NAME_SYM
        | TEMPORARY
        | TEMPTABLE_SYM
        | TEXT_SYM
        | THAN_SYM
        | THREAD_PRIORITY_SYM
        | TIES_SYM
        | TIMESTAMP_ADD
        | TIMESTAMP_DIFF
        | TIMESTAMP_SYM %prec KEYWORD_USED_AS_IDENT
        | TIME_SYM %prec KEYWORD_USED_AS_IDENT
        | TLS_SYM
        | TRANSACTION_SYM
        | TRIGGERS_SYM
        | TYPES_SYM
        | TYPE_SYM
        | UNBOUNDED_SYM
        | UNCOMMITTED_SYM
        | UNDEFINED_SYM
        | UNDOFILE_SYM
        | UNDO_BUFFER_SIZE_SYM
        | UNKNOWN_SYM
        | UNREGISTER_SYM
        | UNTIL_SYM
        | UPGRADE_SYM
        | URI_SYM
        | URL_SYM
        | USER
        | USE_FRM
        | VALIDATE_SYM
        | VALIDATION_SYM
        | VALUE_SYM
        | VARIABLES
        | VCPU_SYM
        | VERIFY_KEY_CONSTRAINTS_SYM
        | VIEW_SYM
        | VISIBLE_SYM
        | WAIT_SYM
        | WARNINGS
        | WEEK_SYM
        | WEIGHT_STRING_SYM
        | WITHOUT_SYM
        | WORK_SYM
        | WRAPPER_SYM
        | X509_SYM
        | XID_SYM
        | XML_SYM
        | YEAR_SYM
        | ZONE_SYM
        | VECTOR_SYM
        ;

role_keyword:
          ident_keywords_unambiguous
        | ident_keywords_ambiguous_2_labels
        | ident_keywords_ambiguous_4_system_variables
        ;

lvalue_keyword:
          ident_keywords_unambiguous
        | ident_keywords_ambiguous_1_roles_and_labels
        | ident_keywords_ambiguous_2_labels
        | ident_keywords_ambiguous_3_roles
        ;

ident_keywords_ambiguous_4_system_variables:
          GLOBAL_SYM
        | LOCAL_SYM
        | PERSIST_SYM
        | PERSIST_ONLY_SYM
        | SESSION_SYM
        ;

set:
          SET_SYM start_option_value_list
          {
            let list = match $2 {
                PtStartOptionValueList::Values(mut values) => {
                    values[0].delimiter_pos = @1;
                    PtStartOptionValueList::Values(values)
                }
                other => other,
            };
            $$ = Box::new(PtSet { pos: @$, set_pos: @1, list });
            p.check_set(&$$)?;
          }
        ;

start_option_value_list:
          option_value_no_option_type option_value_list_continued
          { $$ = option_values(PtOptionValue { pos: @1, delimiter_pos: @1, type_: None, value: *$1 }, $2); }
        | TRANSACTION_SYM transaction_characteristics
          { $$ = PtStartOptionValueList::Transaction { type_: VarType::Default, characteristics: $2 }; }
        | option_type start_option_value_list_following_option_type
          {
            $$ = $2;
            match &mut $$ {
                PtStartOptionValueList::Values(values) => values[0].type_ = Some($1),
                PtStartOptionValueList::Transaction { type_, .. } => *type_ = $1,
                PtStartOptionValueList::Password(_) => {}
            }
          }
        | PASSWORD equal TEXT_STRING_password opt_replace_password opt_retain_current_password
          {
            $$ = PtStartOptionValueList::Password(Box::new(PtSetPassword {
                pos: @$,
                user: None,
                password: Some($3),
                current_password: $4,
                retain_current_password: $5,
                expr_pos: @4,
            }));
          }
        | PASSWORD TO_SYM RANDOM_SYM opt_replace_password opt_retain_current_password
          {
            $$ = PtStartOptionValueList::Password(Box::new(PtSetPassword {
                pos: @$,
                user: None,
                password: None,
                current_password: $4,
                retain_current_password: $5,
                expr_pos: @4,
            }));
          }
        | PASSWORD FOR_SYM user equal TEXT_STRING_password opt_replace_password opt_retain_current_password
          {
            $$ = PtStartOptionValueList::Password(Box::new(PtSetPassword {
                pos: @$,
                user: Some($3),
                password: Some($5),
                current_password: $6,
                retain_current_password: $7,
                expr_pos: @6,
            }));
          }
        | PASSWORD FOR_SYM user TO_SYM RANDOM_SYM opt_replace_password opt_retain_current_password
          {
            $$ = PtStartOptionValueList::Password(Box::new(PtSetPassword {
                pos: @$,
                user: Some($3),
                password: None,
                current_password: $6,
                retain_current_password: $7,
                expr_pos: @6,
            }));
          }
        ;

set_role_stmt:
          SET_SYM ROLE_SYM role_list { $$ = Box::new(Statement::SetRole { role_type: RoleEnum::Name, roles: $3 }); }
        | SET_SYM ROLE_SYM NONE_SYM
          { $$ = Box::new(Statement::SetRole { role_type: RoleEnum::None, roles: Vec::new() }); }
        | SET_SYM ROLE_SYM DEFAULT_SYM
          { $$ = Box::new(Statement::SetRole { role_type: RoleEnum::Default, roles: Vec::new() }); }
        | SET_SYM DEFAULT_SYM ROLE_SYM role_list TO_SYM role_list { $$ = default_role(false, $6, $4, RoleEnum::Name); }
        | SET_SYM DEFAULT_SYM ROLE_SYM NONE_SYM TO_SYM role_list
          { $$ = default_role(false, $6, Vec::new(), RoleEnum::None); }
        | SET_SYM DEFAULT_SYM ROLE_SYM ALL TO_SYM role_list { $$ = default_role(false, $6, Vec::new(), RoleEnum::All); }
        | SET_SYM ROLE_SYM ALL opt_except_role_list
          { $$ = Box::new(Statement::SetRole { role_type: RoleEnum::All, roles: $4 }); }
        ;

opt_except_role_list:
          %empty { $$ = Vec::new(); }
        | EXCEPT_SYM role_list { $$ = $2; }
        ;

set_resource_group_stmt:
          SET_SYM RESOURCE_SYM GROUP_SYM ident
          { $$ = Box::new(Statement::SetResourceGroup { name: $4, thread_id_list: Vec::new() }); }
        | SET_SYM RESOURCE_SYM GROUP_SYM ident FOR_SYM thread_id_list_options
          { $$ = Box::new(Statement::SetResourceGroup { name: $4, thread_id_list: $6 }); }
        ;

thread_id_list:
          real_ulong_num { $$ = vec![$1]; }
        | thread_id_list opt_comma real_ulong_num
          {
            $$ = $1;
            $$.push($3);
          }
        ;

thread_id_list_options:
          thread_id_list
        ;

start_option_value_list_following_option_type:
          option_value_following_option_type option_value_list_continued
          { $$ = option_values(PtOptionValue { pos: @1, delimiter_pos: @1, type_: None, value: *$1 }, $2); }
        | TRANSACTION_SYM transaction_characteristics
          { $$ = PtStartOptionValueList::Transaction { type_: VarType::Default, characteristics: $2 }; }
        ;

option_value_list_continued:
          %empty { $$ = Vec::new(); }
        | ',' option_value_list
          {
            $$ = $2;
            $$[0].delimiter_pos = @1;
          }
        ;

option_value_list:
          option_value { $$ = vec![*$1]; }
        | option_value_list ',' option_value
          {
            $$ = $1;
            let mut next = *$3;
            next.delimiter_pos = @2;
            $$.push(next);
          }
        ;

option_value:
          option_type option_value_following_option_type
          { $$ = Box::new(PtOptionValue { pos: @$, delimiter_pos: @$, type_: Some($1), value: *$2 }); }
        | option_value_no_option_type
          { $$ = Box::new(PtOptionValue { pos: @$, delimiter_pos: @$, type_: None, value: *$1 }); }
        ;

option_type:
          GLOBAL_SYM { $$ = VarType::Global; }
        | PERSIST_SYM { $$ = VarType::Persist; }
        | PERSIST_ONLY_SYM { $$ = VarType::PersistOnly; }
        | LOCAL_SYM { $$ = VarType::Session; }
        | SESSION_SYM { $$ = VarType::Session; }
        ;

opt_var_type:
          %empty { $$ = VarType::Session; }
        | GLOBAL_SYM { $$ = VarType::Global; }
        | LOCAL_SYM { $$ = VarType::Session; }
        | SESSION_SYM { $$ = VarType::Session; }
        ;

opt_rvalue_system_variable_type:
          %empty { $$ = VarType::Default; }
        | GLOBAL_SYM '.' { $$ = VarType::Global; }
        | LOCAL_SYM '.' { $$ = VarType::Session; }
        | SESSION_SYM '.' { $$ = VarType::Session; }
        ;

opt_set_var_ident_type:
          %empty { $$ = VarType::Default; }
        | PERSIST_SYM '.' { $$ = VarType::Persist; }
        | PERSIST_ONLY_SYM '.' { $$ = VarType::PersistOnly; }
        | GLOBAL_SYM '.' { $$ = VarType::Global; }
        | LOCAL_SYM '.' { $$ = VarType::Session; }
        | SESSION_SYM '.' { $$ = VarType::Session; }
        ;

option_value_following_option_type:
          lvalue_variable equal set_expr_or_default
          {
            let (opt_prefix, name) = *$1;
            $$ = Box::new(OptionValueKind::ScopedSystemVariable { varpos: @1, opt_prefix, name, opt_expr: $3 });
          }
        ;

option_value_no_option_type:
          lvalue_variable equal set_expr_or_default
          {
            let (opt_prefix, name) = *$1;
            $$ = Box::new(OptionValueKind::Variable { varpos: @1, opt_prefix, name, expr_pos: @3, opt_expr: $3 });
          }
        | '@' ident_or_text equal expr { $$ = Box::new(OptionValueKind::UserVar { name: $2, expr: $4 }); }
        | '@' '@' opt_set_var_ident_type lvalue_variable equal set_expr_or_default
          {
            let (opt_prefix, name) = *$4;
            $$ = Box::new(OptionValueKind::SystemVariable { scope: $3, name_pos: @4, opt_prefix, name, opt_expr: $6 });
          }
        | character_set old_or_new_charset_name_or_default
          { $$ = Box::new(OptionValueKind::Charset { opt_charset: $2 }); }
        | NAMES_SYM equal expr { $$ = Box::new(OptionValueKind::WrongNames { error_pos: @2 }); }
        | NAMES_SYM charset_name opt_collate
          { $$ = Box::new(OptionValueKind::Names { opt_charset: Some($2), opt_collation: $3 }); }
        | NAMES_SYM DEFAULT_SYM { $$ = Box::new(OptionValueKind::Names { opt_charset: None, opt_collation: None }); }
        ;

lvalue_variable:
          lvalue_ident { $$ = Box::new((None, $1)); }
        | lvalue_ident '.' ident { $$ = p.bipartite_name(@1, $1, $3)?; }
        | DEFAULT_SYM '.' ident { $$ = Box::new((Some("default".into()), $3)); }
        ;

rvalue_system_variable:
          ident_or_text { $$ = Box::new((None, $1)); }
        | ident_or_text '.' ident { $$ = p.bipartite_name(@1, $1, $3)?; }
        ;

transaction_characteristics:
          transaction_access_mode opt_isolation_level
          { $$ = PtTransactionCharacteristics { pos: @$, read_only: Some($1), isolation: $2 }; }
        | isolation_level opt_transaction_access_mode
          { $$ = PtTransactionCharacteristics { pos: @$, read_only: $2, isolation: Some($1) }; }
        ;

transaction_access_mode:
          transaction_access_mode_types
        ;

opt_transaction_access_mode:
          %empty { $$ = None; }
        | ',' transaction_access_mode { $$ = Some($2); }
        ;

isolation_level:
          ISOLATION LEVEL_SYM isolation_types { $$ = $3; }
        ;

opt_isolation_level:
          %empty { $$ = None; }
        | ',' isolation_level { $$ = Some($2); }
        ;

transaction_access_mode_types:
          READ_SYM ONLY_SYM { $$ = true; }
        | READ_SYM WRITE_SYM { $$ = false; }
        ;

isolation_types:
          READ_SYM UNCOMMITTED_SYM { $$ = TxIsolation::ReadUncommitted; }
        | READ_SYM COMMITTED_SYM { $$ = TxIsolation::ReadCommitted; }
        | REPEATABLE_SYM READ_SYM { $$ = TxIsolation::RepeatableRead; }
        | SERIALIZABLE_SYM { $$ = TxIsolation::Serializable; }
        ;

set_expr_or_default:
          expr { $$ = Some($1); }
        | DEFAULT_SYM { $$ = None; }
        | ON_SYM { $$ = Some(system_string(@$, "ON")); }
        | ALL { $$ = Some(system_string(@$, "ALL")); }
        | BINARY_SYM { $$ = Some(system_string(@$, "binary")); }
        | ROW_SYM { $$ = Some(system_string(@$, "ROW")); }
        | SYSTEM_SYM { $$ = Some(system_string(@$, "SYSTEM")); }
        ;

lock:
          LOCK_SYM table_or_tables { p.not_in_stored_program("LOCK")?; } table_lock_list
          { $$ = Box::new(Statement::LockTables($4)); }
        | LOCK_SYM INSTANCE_SYM FOR_SYM BACKUP_SYM { $$ = Box::new(Statement::LockInstance); }
        ;

table_or_tables:
          TABLE_SYM
        | TABLES
        ;

table_lock_list:
          table_lock { $$ = vec![*$1]; }
        | table_lock_list ',' table_lock
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

table_lock:
          table_ident opt_table_alias lock_option
          { $$ = Box::new(TableLock { table_ident: *$1, opt_table_alias: $2, lock_option: $3 }); }
        ;

lock_option:
          READ_SYM { $$ = LockOption::ReadNoInsert; }
        | WRITE_SYM { $$ = LockOption::WriteDefault; }
        | READ_SYM LOCAL_SYM { $$ = LockOption::Read; }
        ;

unlock:
          UNLOCK_SYM { p.not_in_stored_program("UNLOCK")?; } table_or_tables { $$ = Box::new(Statement::UnlockTables); }
        | UNLOCK_SYM INSTANCE_SYM { $$ = Box::new(Statement::UnlockInstance); }
        ;

shutdown_stmt:
          SHUTDOWN { $$ = Box::new(Statement::Shutdown); }
        ;

restart_server_stmt:
          RESTART_SYM { $$ = Box::new(Statement::RestartServer); }
        ;

alter_instance_stmt:
          ALTER INSTANCE_SYM alter_instance_action { $$ = Box::new(Statement::AlterInstance($3)); }
        ;

alter_instance_action:
          ROTATE_SYM ident_or_text MASTER_SYM KEY_SYM
          {
            $$ = match () {
                _ if $2.eq_ignore_ascii_case(b"INNODB") => AlterInstance::RotateInnodbMasterKey,
                _ if $2.eq_ignore_ascii_case(b"BINLOG") => AlterInstance::RotateBinlogMasterKey,
                _ => return Err(p.syntax_error_at(@2).into()),
            };
          }
        | RELOAD TLS_SYM
          { $$ = AlterInstance::ReloadTls { channel_name: "mysql_main".into(), rollback_on_error: true }; }
        | RELOAD TLS_SYM NO_SYM ROLLBACK_SYM ON_SYM ERROR_SYM
          { $$ = AlterInstance::ReloadTls { channel_name: "mysql_main".into(), rollback_on_error: false }; }
        | RELOAD TLS_SYM FOR_SYM CHANNEL_SYM ident
          { $$ = AlterInstance::ReloadTls { channel_name: $5, rollback_on_error: true }; }
        | RELOAD TLS_SYM FOR_SYM CHANNEL_SYM ident NO_SYM ROLLBACK_SYM ON_SYM ERROR_SYM
          { $$ = AlterInstance::ReloadTls { channel_name: $5, rollback_on_error: false }; }
        | ENABLE_SYM ident ident
          {
            p.innodb_redo_log(@2, &$2, @3, &$3)?;
            $$ = AlterInstance::EnableInnodbRedo;
          }
        | DISABLE_SYM ident ident
          {
            p.innodb_redo_log(@2, &$2, @3, &$3)?;
            $$ = AlterInstance::DisableInnodbRedo;
          }
        | RELOAD KEYRING_SYM { $$ = AlterInstance::ReloadKeyring; }
        ;

handler_stmt:
          HANDLER_SYM table_ident OPEN_SYM opt_table_alias
          {
            $$ = Box::new(HandlerStatement::Open { table: $2, opt_table_alias: $4 });
            p.check_handler(&$$);
          }
        | HANDLER_SYM ident CLOSE_SYM
          {
            $$ = Box::new(HandlerStatement::Close { name: $2 });
            p.check_handler(&$$);
          }
        | HANDLER_SYM ident READ_SYM handler_scan_function opt_where_clause opt_limit_clause
          {
            $$ = Box::new(HandlerStatement::TableScan { name: $2, mode: $4, opt_where_clause: $5, opt_limit_clause: $6 });
            p.check_handler(&$$);
          }
        | HANDLER_SYM ident READ_SYM ident handler_rkey_function opt_where_clause opt_limit_clause
          {
            $$ = Box::new(HandlerStatement::IndexScan {
                name: $2,
                index: $4,
                mode: $5,
                opt_where_clause: $6,
                opt_limit_clause: $7,
            });
            p.check_handler(&$$);
          }
        | HANDLER_SYM ident READ_SYM ident handler_rkey_mode '(' values ')' opt_where_clause opt_limit_clause
          {
            $$ = Box::new(HandlerStatement::IndexRangeScan {
                name: $2,
                index: $4,
                mode: $5,
                keypart_values: $7,
                opt_where_clause: $9,
                opt_limit_clause: $10,
            });
            p.check_handler(&$$);
          }
        ;

handler_scan_function:
          FIRST_SYM { $$ = HaReadMode::First; }
        | NEXT_SYM { $$ = HaReadMode::Next; }
        ;

handler_rkey_function:
          FIRST_SYM { $$ = HaReadMode::First; }
        | NEXT_SYM { $$ = HaReadMode::Next; }
        | PREV_SYM { $$ = HaReadMode::Prev; }
        | LAST_SYM { $$ = HaReadMode::Last; }
        ;

handler_rkey_mode:
          EQ { $$ = HaRkeyFunction::ReadKeyExact; }
        | GE { $$ = HaRkeyFunction::ReadKeyOrNext; }
        | LE { $$ = HaRkeyFunction::ReadKeyOrPrev; }
        | GT_SYM { $$ = HaRkeyFunction::ReadAfterKey; }
        | LT { $$ = HaRkeyFunction::ReadBeforeKey; }
        ;

revoke:
          REVOKE if_exists role_or_privilege_list FROM user_list opt_ignore_unknown_user
          {
            let options = RevokeOptions { if_exists: $2, ignore_unknown_user: $6 };
            $$ = Box::new(GrantStatement::RevokeRoles { roles: p.roles_of($3)?, users: $5, options });
          }
        | REVOKE if_exists role_or_privilege_list ON_SYM opt_acl_type grant_ident FROM user_list opt_ignore_unknown_user
          {
            let options = RevokeOptions { if_exists: $2, ignore_unknown_user: $9 };
            let privileges = p.apply_privileges($3)?;
            $$ = Box::new(GrantStatement::Revoke { grant: p.grant_privileges(privileges, $5, $6, $8)?, options });
          }
        | REVOKE if_exists ALL opt_privileges {} ON_SYM opt_acl_type grant_ident FROM user_list opt_ignore_unknown_user
          {
            let options = RevokeOptions { if_exists: $2, ignore_unknown_user: $11 };
            let privileges = Privileges { all_privileges: true, ..Default::default() };
            let is_global = matches!($8, GrantIdent::Global);
            let grant = p.grant_privileges(privileges, $7, $8, $10)?;
            $$ = Box::new(match is_global {
                true => GrantStatement::RevokeAll { users: grant.users, options },
                false => GrantStatement::Revoke { grant, options },
            });
          }
        | REVOKE if_exists ALL opt_privileges ',' GRANT OPTION FROM user_list opt_ignore_unknown_user
          {
            let options = RevokeOptions { if_exists: $2, ignore_unknown_user: $10 };
            $$ = Box::new(GrantStatement::RevokeAll { users: $9, options });
          }
        | REVOKE if_exists PROXY_SYM ON_SYM user FROM user_list opt_ignore_unknown_user
          {
            let options = RevokeOptions { if_exists: $2, ignore_unknown_user: $8 };
            $$ = Box::new(GrantStatement::RevokeProxy { proxied: $5, users: $7, options });
          }
        ;

grant:
          GRANT role_or_privilege_list TO_SYM user_list opt_with_admin_option
          { $$ = Box::new(GrantStatement::GrantRoles { roles: p.roles_of($2)?, users: $4, with_admin_option: $5 }); }
        | GRANT role_or_privilege_list ON_SYM opt_acl_type grant_ident TO_SYM user_list grant_options opt_grant_as
          {
            let mut privileges = p.apply_privileges($2)?;
            if $8 {
                privileges.grant |= GRANT_ACL;
            }
            $$ = Box::new(GrantStatement::Grant { grant: p.grant_privileges(privileges, $4, $5, $7)?, grant_as: $9 });
          }
        | GRANT ALL opt_privileges {} ON_SYM opt_acl_type grant_ident TO_SYM user_list grant_options opt_grant_as
          {
            let grant = if $10 { GRANT_ACL } else { 0 };
            let privileges = Privileges { all_privileges: true, grant, ..Default::default() };
            $$ = Box::new(GrantStatement::Grant { grant: p.grant_privileges(privileges, $6, $7, $9)?, grant_as: $11 });
          }
        | GRANT PROXY_SYM ON_SYM user TO_SYM user_list opt_grant_option
          { $$ = Box::new(GrantStatement::GrantProxy { proxied: $4, users: $6, with_grant_option: $7 }); }
        ;

opt_acl_type:
          %empty { $$ = AclType::Table; }
        | TABLE_SYM { $$ = AclType::Table; }
        | FUNCTION_SYM { $$ = AclType::Function; }
        | PROCEDURE_SYM { $$ = AclType::Procedure; }
        | LIBRARY_SYM { $$ = AclType::Library; }
        ;

opt_privileges:
          %empty
        | PRIVILEGES
        ;

role_or_privilege_list:
          role_or_privilege { $$ = vec![*$1]; }
        | role_or_privilege_list ',' role_or_privilege
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

role_or_privilege:
          role_ident_or_text opt_column_list
          {
            let kind = match $2 {
                None => RoleOrPrivilege::RoleOrDynamicPrivilege($1),
                Some(_) => RoleOrPrivilege::DynamicPrivilege($1),
            };
            $$ = Box::new(PtRoleOrPrivilege { errpos: @1, kind });
          }
        | role_ident_or_text '@' ident_or_text
          { $$ = Box::new(PtRoleOrPrivilege { errpos: @1, kind: RoleOrPrivilege::RoleAtHost { role: $1, host: $3 } }); }
        | SELECT_SYM opt_column_list { $$ = static_privilege(@1, SELECT_ACL, $2.unwrap_or_default()); }
        | INSERT_SYM opt_column_list { $$ = static_privilege(@1, INSERT_ACL, $2.unwrap_or_default()); }
        | UPDATE_SYM opt_column_list { $$ = static_privilege(@1, UPDATE_ACL, $2.unwrap_or_default()); }
        | REFERENCES opt_column_list { $$ = static_privilege(@1, REFERENCES_ACL, $2.unwrap_or_default()); }
        | DELETE_SYM { $$ = static_privilege(@1, DELETE_ACL, Vec::new()); }
        | USAGE { $$ = static_privilege(@1, 0, Vec::new()); }
        | INDEX_SYM { $$ = static_privilege(@1, INDEX_ACL, Vec::new()); }
        | ALTER { $$ = static_privilege(@1, ALTER_ACL, Vec::new()); }
        | CREATE { $$ = static_privilege(@1, CREATE_ACL, Vec::new()); }
        | DROP { $$ = static_privilege(@1, DROP_ACL, Vec::new()); }
        | EXECUTE_SYM { $$ = static_privilege(@1, EXECUTE_ACL, Vec::new()); }
        | RELOAD { $$ = static_privilege(@1, RELOAD_ACL, Vec::new()); }
        | SHUTDOWN { $$ = static_privilege(@1, SHUTDOWN_ACL, Vec::new()); }
        | PROCESS { $$ = static_privilege(@1, PROCESS_ACL, Vec::new()); }
        | FILE_SYM { $$ = static_privilege(@1, FILE_ACL, Vec::new()); }
        | GRANT OPTION { $$ = static_privilege(@1, GRANT_ACL, Vec::new()); }
        | SHOW DATABASES { $$ = static_privilege(@1, SHOW_DB_ACL, Vec::new()); }
        | SUPER_SYM
          {
            $$ = static_privilege(@1, SUPER_ACL, Vec::new());
            p.deprecated_super();
          }
        | CREATE TEMPORARY TABLES { $$ = static_privilege(@1, CREATE_TMP_ACL, Vec::new()); }
        | LOCK_SYM TABLES { $$ = static_privilege(@1, LOCK_TABLES_ACL, Vec::new()); }
        | REPLICATION SLAVE { $$ = static_privilege(@1, REPL_SLAVE_ACL, Vec::new()); }
        | REPLICATION CLIENT_SYM { $$ = static_privilege(@1, REPL_CLIENT_ACL, Vec::new()); }
        | CREATE VIEW_SYM { $$ = static_privilege(@1, CREATE_VIEW_ACL, Vec::new()); }
        | SHOW VIEW_SYM { $$ = static_privilege(@1, SHOW_VIEW_ACL, Vec::new()); }
        | CREATE ROUTINE_SYM { $$ = static_privilege(@1, CREATE_PROC_ACL, Vec::new()); }
        | ALTER ROUTINE_SYM { $$ = static_privilege(@1, ALTER_PROC_ACL, Vec::new()); }
        | CREATE USER { $$ = static_privilege(@1, CREATE_USER_ACL, Vec::new()); }
        | EVENT_SYM { $$ = static_privilege(@1, EVENT_ACL, Vec::new()); }
        | TRIGGER_SYM { $$ = static_privilege(@1, TRIGGER_ACL, Vec::new()); }
        | CREATE TABLESPACE_SYM { $$ = static_privilege(@1, CREATE_TABLESPACE_ACL, Vec::new()); }
        | CREATE ROLE_SYM { $$ = static_privilege(@1, CREATE_ROLE_ACL, Vec::new()); }
        | DROP ROLE_SYM { $$ = static_privilege(@1, DROP_ROLE_ACL, Vec::new()); }
        ;

opt_with_admin_option:
          %empty { $$ = false; }
        | WITH ADMIN_SYM OPTION { $$ = true; }
        ;

opt_and:
          %empty
        | AND_SYM
        ;

require_list:
          require_list_element opt_and require_list
          {
            $$ = $3;
            $$.add($1)?;
          }
        | require_list_element
          {
            $$ = Box::default();
            $$.add($1)?;
          }
        ;

require_list_element:
          SUBJECT_SYM TEXT_STRING { $$ = RequireElement::Subject($2); }
        | ISSUER_SYM TEXT_STRING { $$ = RequireElement::Issuer($2); }
        | CIPHER_SYM TEXT_STRING { $$ = RequireElement::Cipher($2); }
        ;

grant_ident:
          '*' { $$ = GrantIdent::CurrentDb; }
        | schema '.' '*' { $$ = GrantIdent::Db($1); }
        | '*' '.' '*' { $$ = GrantIdent::Global; }
        | ident { $$ = GrantIdent::Table(TableIdent { db: None, table: $1 }); }
        | schema '.' ident { $$ = GrantIdent::Table(p.table_ident($1, $3)); }
        ;

user_list:
          user { $$ = vec![*$1]; }
        | user_list ',' user
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

role_list:
          role { $$ = vec![*$1]; }
        | role_list ',' role
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

opt_retain_current_password:
          %empty { $$ = false; }
        | RETAIN_SYM CURRENT_SYM PASSWORD { $$ = true; }
        ;

opt_discard_old_password:
          %empty { $$ = false; }
        | DISCARD_SYM OLD_SYM PASSWORD { $$ = true; }
        ;

opt_user_registration:
          factor INITIATE_SYM REGISTRATION_SYM
          {
            $$ = Box::new(LexMfa {
                nth_factor: $1,
                init_registration: true,
                requires_registration: true,
                ..Default::default()
            });
          }
        | factor UNREGISTER_SYM { $$ = Box::new(LexMfa { nth_factor: $1, unregister: true, ..Default::default() }); }
        | factor FINISH_SYM REGISTRATION_SYM SET_SYM CHALLENGE_RESPONSE_SYM AS TEXT_STRING_hash
          {
            $$ = Box::new(LexMfa {
                nth_factor: $1,
                finish_registration: true,
                requires_registration: true,
                challenge_response: Some($7),
                ..Default::default()
            });
          }
        ;

create_user:
          user identification opt_create_user_with_mfa
          {
            $$ = $1.with_factors($3);
            $$.first_factor_auth_info = *$2;
          }
        | user identified_with_plugin opt_initial_auth
          {
            let (mut initial, mut second) = (*$3, *$2);
            initial.nth_factor = 1;
            initial.passwordless = false;
            second.nth_factor = 2;
            second.passwordless = true;
            $$ = $1.with_factors(vec![second]);
            $$.first_factor_auth_info = initial;
            $$.with_initial_auth = true;
          }
        | user opt_create_user_with_mfa { $$ = $1.with_factors($2); }
        ;

opt_create_user_with_mfa:
          %empty { $$ = Vec::new(); }
        | AND_SYM identification { $$ = vec![LexMfa { nth_factor: 2, ..*$2 }]; }
        | AND_SYM identification AND_SYM identification
          { $$ = vec![LexMfa { nth_factor: 2, ..*$2 }, LexMfa { nth_factor: 3, ..*$4 }]; }
        ;

identification:
          identified_by_password
        | identified_by_random_password
        | identified_with_plugin
        | identified_with_plugin_as_auth
        | identified_with_plugin_by_password
        | identified_with_plugin_by_random_password
        ;

identified_by_password:
          IDENTIFIED_SYM BY TEXT_STRING_password
          {
            $$ = Box::new(LexMfa { auth: Some($3), uses_identified_by_clause: true, ..Default::default() });
            p.contains_plaintext_password = true;
          }
        ;

identified_by_random_password:
          IDENTIFIED_SYM BY RANDOM_SYM PASSWORD
          {
            $$ = Box::new(LexMfa {
                auth: Some(LexString::default()),
                has_password_generator: true,
                uses_identified_by_clause: true,
                ..Default::default()
            });
            p.contains_plaintext_password = true;
          }
        ;

identified_with_plugin:
          IDENTIFIED_SYM WITH ident_or_text
          {
            $$ = Box::new(LexMfa {
                plugin: $3,
                auth: Some(LexString::default()),
                uses_identified_with_clause: true,
                ..Default::default()
            });
          }
        ;

identified_with_plugin_as_auth:
          IDENTIFIED_SYM WITH ident_or_text AS TEXT_STRING_hash
          {
            $$ = Box::new(LexMfa {
                plugin: $3,
                auth: Some($5),
                uses_authentication_string_clause: true,
                uses_identified_with_clause: true,
                ..Default::default()
            });
          }
        ;

identified_with_plugin_by_password:
          IDENTIFIED_SYM WITH ident_or_text BY TEXT_STRING_password
          {
            $$ = Box::new(LexMfa {
                plugin: $3,
                auth: Some($5),
                uses_identified_by_clause: true,
                uses_identified_with_clause: true,
                ..Default::default()
            });
            p.contains_plaintext_password = true;
          }
        ;

identified_with_plugin_by_random_password:
          IDENTIFIED_SYM WITH ident_or_text BY RANDOM_SYM PASSWORD
          {
            $$ = Box::new(LexMfa {
                plugin: $3,
                uses_identified_by_clause: true,
                uses_identified_with_clause: true,
                has_password_generator: true,
                ..Default::default()
            });
            p.contains_plaintext_password = true;
          }
        ;

opt_initial_auth:
          INITIAL_SYM AUTHENTICATION_SYM identified_by_random_password
          { $$ = Box::new(LexMfa { passwordless: true, nth_factor: 2, ..*$3 }); }
        | INITIAL_SYM AUTHENTICATION_SYM identified_with_plugin_as_auth
          { $$ = Box::new(LexMfa { passwordless: true, nth_factor: 2, ..*$3 }); }
        | INITIAL_SYM AUTHENTICATION_SYM identified_by_password
          { $$ = Box::new(LexMfa { passwordless: true, nth_factor: 2, ..*$3 }); }
        ;

alter_user:
          user identified_by_password REPLACE_SYM TEXT_STRING_password opt_retain_current_password
          { $$ = $1.with_password(*$2, Some($4), $5); }
        | user identified_with_plugin_by_password REPLACE_SYM TEXT_STRING_password opt_retain_current_password
          { $$ = $1.with_password(*$2, Some($4), $5); }
        | user identified_by_password opt_retain_current_password { $$ = $1.with_password(*$2, None, $3); }
        | user identified_by_random_password opt_retain_current_password { $$ = $1.with_password(*$2, None, $3); }
        | user identified_by_random_password REPLACE_SYM TEXT_STRING_password opt_retain_current_password
          { $$ = $1.with_password(*$2, Some($4), $5); }
        | user identified_with_plugin { $$ = $1.with_password(*$2, None, false); }
        | user identified_with_plugin_as_auth opt_retain_current_password { $$ = $1.with_password(*$2, None, $3); }
        | user identified_with_plugin_by_password opt_retain_current_password { $$ = $1.with_password(*$2, None, $3); }
        | user identified_with_plugin_by_random_password opt_retain_current_password
          { $$ = $1.with_password(*$2, None, $3); }
        | user opt_discard_old_password
          {
            $$ = $1;
            $$.discard_old_password = $2;
          }
        | user ADD factor identification
          { $$ = $1.with_factors(vec![LexMfa { nth_factor: $3, add_factor: true, ..*$4 }]); }
        | user ADD factor identification ADD factor identification
          {
            if $3 == $6 {
                return Err(reported!(ER_MFA_METHODS_IDENTICAL).into());
            }
            if $3 > $6 {
                return Err(reported!(ER_MFA_METHODS_INVALID_ORDER, $6 as i64, $3 as i64).into());
            }
            let first = LexMfa { nth_factor: $3, add_factor: true, ..*$4 };
            $$ = $1.with_factors(vec![first, LexMfa { nth_factor: $6, add_factor: true, ..*$7 }]);
          }
        | user MODIFY_SYM factor identification
          { $$ = $1.with_factors(vec![LexMfa { nth_factor: $3, modify_factor: true, ..*$4 }]); }
        | user MODIFY_SYM factor identification MODIFY_SYM factor identification
          {
            if $3 == $6 {
                return Err(reported!(ER_MFA_METHODS_IDENTICAL).into());
            }
            let first = LexMfa { nth_factor: $3, modify_factor: true, ..*$4 };
            $$ = $1.with_factors(vec![first, LexMfa { nth_factor: $6, modify_factor: true, ..*$7 }]);
          }
        | user DROP factor
          { $$ = $1.with_factors(vec![LexMfa { nth_factor: $3, drop_factor: true, ..Default::default() }]); }
        | user DROP factor DROP factor
          {
            if $3 == $5 {
                return Err(reported!(ER_MFA_METHODS_IDENTICAL).into());
            }
            let first = LexMfa { nth_factor: $3, drop_factor: true, ..Default::default() };
            $$ = $1.with_factors(vec![first, LexMfa { nth_factor: $5, drop_factor: true, ..Default::default() }]);
          }
        ;

factor:
          NUM FACTOR_SYM
          {
            $$ = match &$1[..] {
                b"2" => 2,
                b"3" => 3,
                _ => return Err(reported!(ER_WRONG_VALUE, "nth factor", c_str(&$1)).into()),
            };
          }
        ;

create_user_list:
          create_user { $$ = vec![*$1]; }
        | create_user_list ',' create_user
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

alter_user_list:
          alter_user { $$ = vec![*$1]; }
        | alter_user_list ',' alter_user
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

opt_column_list:
          %empty { $$ = None; }
        | '(' column_list ')' { $$ = Some($2); }
        ;

column_list:
          ident { $$ = vec![$1]; }
        | column_list ',' ident
          {
            $$ = $1;
            $$.push($3);
          }
        ;

require_clause:
          %empty { $$ = Box::default(); }
        | REQUIRE_SYM require_list { $$ = $2; }
        | REQUIRE_SYM SSL_SYM { $$ = Box::new(RequireClause { ssl_type: SslType::Any, ..Default::default() }); }
        | REQUIRE_SYM X509_SYM { $$ = Box::new(RequireClause { ssl_type: SslType::X509, ..Default::default() }); }
        | REQUIRE_SYM NONE_SYM { $$ = Box::new(RequireClause { ssl_type: SslType::None, ..Default::default() }); }
        ;

grant_options:
          %empty { $$ = false; }
        | WITH GRANT OPTION { $$ = true; }
        ;

opt_grant_option:
          %empty { $$ = false; }
        | WITH GRANT OPTION { $$ = true; }
        ;

opt_with_roles:
          %empty { $$ = Box::new((RoleEnum::None, Vec::new())); }
        | WITH ROLE_SYM role_list { $$ = Box::new((RoleEnum::Name, $3)); }
        | WITH ROLE_SYM ALL opt_except_role_list { $$ = Box::new((RoleEnum::All, $4)); }
        | WITH ROLE_SYM NONE_SYM { $$ = Box::new((RoleEnum::None, Vec::new())); }
        | WITH ROLE_SYM DEFAULT_SYM { $$ = Box::new((RoleEnum::Default, Vec::new())); }
        ;

opt_grant_as:
          %empty { $$ = None; }
        | AS user opt_with_roles
          {
            let (role_type, role_list) = *$3;
            $$ = Some(Box::new(GrantAs { user: *$2, role_type, role_list }));
          }
        ;

begin_stmt:
          BEGIN_SYM {} opt_work { $$ = Box::new(Statement::Begin { start_transaction_opt: 0 }); }
        ;

opt_work:
          %empty
        | WORK_SYM
        ;

opt_chain:
          %empty { $$ = None; }
        | AND_SYM NO_SYM CHAIN_SYM { $$ = Some(false); }
        | AND_SYM CHAIN_SYM { $$ = Some(true); }
        ;

opt_release:
          %empty { $$ = None; }
        | RELEASE_SYM { $$ = Some(true); }
        | NO_SYM RELEASE_SYM { $$ = Some(false); }
        ;

opt_savepoint:
          %empty
        | SAVEPOINT_SYM
        ;

commit:
          COMMIT_SYM opt_work opt_chain opt_release
          {
            if ($3, $4) == (Some(true), Some(true)) {
                return Err(p.syntax_error().into());
            }
            $$ = Box::new(Statement::Commit { tx_chain: $3, tx_release: $4 });
          }
        ;

rollback:
          ROLLBACK_SYM opt_work opt_chain opt_release
          {
            if ($3, $4) == (Some(true), Some(true)) {
                return Err(p.syntax_error().into());
            }
            $$ = Box::new(Statement::Rollback { tx_chain: $3, tx_release: $4 });
          }
        | ROLLBACK_SYM opt_work TO_SYM opt_savepoint ident { $$ = Box::new(Statement::RollbackToSavepoint($5)); }
        ;

savepoint:
          SAVEPOINT_SYM ident { $$ = Box::new(Statement::Savepoint($2)); }
        ;

release:
          RELEASE_SYM SAVEPOINT_SYM ident { $$ = Box::new(Statement::ReleaseSavepoint($3)); }
        ;

union_option:
          %empty { $$ = true; }
        | DISTINCT { $$ = true; }
        | ALL { $$ = false; }
        ;

row_subquery:
          subquery
        ;

table_subquery:
          subquery
        ;

subquery:
          query_expression_parens %prec PREFER_PARENTHESES { $$ = Box::new(PtSubquery { pos: @$, qe: $1 }); }
        ;

query_spec_option:
          STRAIGHT_JOIN { $$ = SELECT_STRAIGHT_JOIN; }
        | HIGH_PRIORITY { $$ = SELECT_HIGH_PRIORITY; }
        | DISTINCT { $$ = SELECT_DISTINCT; }
        | SQL_SMALL_RESULT { $$ = SELECT_SMALL_RESULT; }
        | SQL_BIG_RESULT { $$ = SELECT_BIG_RESULT; }
        | SQL_BUFFER_RESULT { $$ = OPTION_BUFFER_RESULT; }
        | SQL_CALC_FOUND_ROWS
          {
            p.warn(ER_WARN_DEPRECATED_SYNTAX, ER_WARN_DEPRECATED_SQL_CALC_FOUND_ROWS);
            $$ = OPTION_FOUND_ROWS;
          }
        | ALL { $$ = SELECT_ALL; }
        ;

init_lex_create_info:
          %empty
        ;

view_or_trigger_or_sp_or_event:
          definer init_lex_create_info definer_tail { $$ = $3; }
        | no_definer init_lex_create_info no_definer_tail { $$ = $3; }
        | view_prefix definer_opt init_lex_create_info view_tail { $$ = $4; }
        ;

definer_tail:
          view_tail
        | trigger_tail
        | sp_tail
        | sf_tail
        | event_tail
        ;

no_definer_tail:
          view_tail
        | trigger_tail
        | sp_tail
        | sf_tail
        | udf_tail
        | event_tail
        ;

definer_opt:
          no_definer
        | definer
        ;

no_definer:
          %empty
        ;

definer:
          DEFINER_SYM EQ user { p.definer = Some($3); }
        ;

view_prefix:
          view_replace_or_algorithm
        | view_replace_or_algorithm view_materialization
        | view_materialization
        ;

view_replace_or_algorithm:
          view_replace
        | view_replace view_algorithm
        | view_algorithm
        ;

view_algorithm_or_materialization:
          view_algorithm
        | view_algorithm view_materialization
        | view_materialization
        ;

view_replace:
          OR_SYM REPLACE_SYM { p.create_view.mode = ViewCreateMode::CreateOrReplace; }
        ;

view_algorithm:
          ALGORITHM_SYM EQ UNDEFINED_SYM { p.create_view.algorithm = ViewAlgorithm::Undefined; }
        | ALGORITHM_SYM EQ MERGE_SYM { p.create_view.algorithm = ViewAlgorithm::Merge; }
        | ALGORITHM_SYM EQ TEMPTABLE_SYM { p.create_view.algorithm = ViewAlgorithm::Temptable; }
        ;

view_materialization:
          MATERIALIZED_SYM { p.create_view.materialization = true; }
        ;

view_suid:
          %empty { p.create_view.suid = ViewSuid::Default; }
        | SQL_SYM SECURITY_SYM DEFINER_SYM { p.create_view.suid = ViewSuid::Definer; }
        | SQL_SYM SECURITY_SYM INVOKER_SYM { p.create_view.suid = ViewSuid::Invoker; }
        ;

opt_relational:
          %empty
        | RELATIONAL_SYM
        ;

opt_json_duality:
          %empty
        | JSON_SYM opt_relational DUALITY_SYM { p.create_json_duality_view = true; }
        ;

view_tail:
          view_suid opt_json_duality VIEW_SYM opt_if_not_exists table_ident opt_derived_column_list { p.view_name(@4, *$4, $6)?; } AS view_query_block
          {
            let (query_expression, check, query_block) = *$9;
            let column_names = match p.create_json_duality_view {
                true => vec!["data".into()],
                false => $6,
            };
            $$ = Box::new(Statement::CreateView(Box::new(CreateView {
                mode: p.create_view.mode,
                algorithm: p.create_view.algorithm,
                materialization: p.create_view.materialization,
                suid: p.create_view.suid,
                is_json_duality_view: p.create_json_duality_view,
                definer: p.definer.take(),
                if_not_exists: $4,
                table_ident: *$5,
                column_names,
                query_expression,
                check,
                query_block,
            })));
          }
        ;

view_query_block:
          query_expression_with_opt_locking_clauses view_check_option
          {
            if p.create_json_duality_view && $2 != ViewCheck::None {
                return Err(reported!(ER_JDV_WITH_CHECK_OPTION_NOT_SUPPORTED).into());
            }
            $$ = Box::new(($1, $2, SymbolLocation { start: @1.cpp.start, end: @2.cpp.end }));
          }
        ;

view_check_option:
          %empty { $$ = ViewCheck::None; }
        | WITH CHECK_SYM OPTION { $$ = ViewCheck::Cascaded; }
        | WITH CASCADED CHECK_SYM OPTION { $$ = ViewCheck::Cascaded; }
        | WITH LOCAL_SYM CHECK_SYM OPTION { $$ = ViewCheck::Local; }
        ;

trigger_action_order:
          FOLLOWS_SYM { $$ = true; }
        | PRECEDES_SYM { $$ = false; }
        ;

trigger_follows_precedes_clause:
          %empty { $$ = None; }
        | trigger_action_order ident_or_text { $$ = Some(Box::new(($1, $2))); }
        ;

trigger_tail:
          TRIGGER_SYM opt_if_not_exists sp_name trg_action_time trg_event ON_SYM table_ident FOR_SYM EACH_SYM ROW_SYM trigger_follows_precedes_clause {
            let sp = SpHead::of_trigger(p.definer.take(), *$5, *$4);
            p.sp_start_parsing(sp, "TRIGGER")?;
            p.set_body_start(@11.cpp.end);
          } sp_proc_stmt
          {
            let body = p.sp_finish_parsing();
            let sp = p.take_sp();
            p.check_trigger(&sp)?;
            $$ = Box::new(Statement::CreateTrigger(Box::new(CreateTrigger {
                definer: sp.definer,
                if_not_exists: $2,
                name: $3,
                is_before: $4,
                event: $5,
                table_ident: *$7,
                on_table: SymbolLocation { start: @7.cpp.start, end: @9.cpp.start },
                ordering: $11.map(|ordering| *ordering),
                body,
                definition_begin: @1.cpp.start,
            })));
          }
        ;

udf_tail:
          AGGREGATE_SYM FUNCTION_SYM opt_if_not_exists ident RETURNS_SYM udf_type SONAME_SYM TEXT_STRING_sys
          {
            p.check_udf_name(&$4, $3)?;
            let udf = CreateUdf { is_aggregate: true, if_not_exists: $3, name: $4, returns: $6, dl: $8 };
            $$ = Box::new(Statement::CreateUdf(Box::new(udf)));
          }
        | FUNCTION_SYM opt_if_not_exists ident RETURNS_SYM udf_type SONAME_SYM TEXT_STRING_sys
          {
            p.check_udf_name(&$3, $2)?;
            let udf = CreateUdf { is_aggregate: false, if_not_exists: $2, name: $3, returns: $5, dl: $7 };
            $$ = Box::new(Statement::CreateUdf(Box::new(udf)));
          }
        ;

sf_tail:
          FUNCTION_SYM opt_if_not_exists sp_name '(' {
            let sp = SpHead::new(EnumSpType::Function, p.definer.take());
            p.sp_start_parsing(sp, "FUNCTION")?;
          } sp_fdparam_list ')' {} RETURNS_SYM type opt_collate { check_function_type($10, *$11)?; } sp_c_chistics {
            p.set_chistics($<take>13);
            p.set_body_start(p.lip.yylloc.cpp.start);
          } stored_routine_body
          {
            let sp = p.take_sp();
            p.check_function(&sp, &$3.name)?;
            $$ = Box::new(Statement::CreateRoutine(Box::new(CreateRoutine {
                type_: EnumSpType::Function,
                definer: sp.definer,
                if_not_exists: $2,
                name: $3,
                params_text: SymbolLocation { start: @4.cpp.end, end: @7.cpp.start },
                returns: Some(($10, $11)),
                chistics: sp.chistics,
                body: *$15,
                definition_begin: @1.cpp.start,
            })));
          }
        ;

routine_string:
          TEXT_STRING_literal
        | DOLLAR_QUOTED_STRING_SYM
        ;

stored_routine_body:
          AS routine_string { $$ = p.external_routine_body($2)?; }
        | sp_proc_stmt { $$ = p.sql_routine_body()?; }
        ;

sp_tail:
          PROCEDURE_SYM opt_if_not_exists sp_name {
            let sp = SpHead::new(EnumSpType::Procedure, p.definer.take());
            p.sp_start_parsing(sp, "PROCEDURE")?;
          } '(' {} sp_pdparam_list ')' {} sp_c_chistics {
            p.set_chistics($<take>10);
            p.set_body_start(p.lip.yylloc.cpp.start);
          } stored_routine_body
          {
            let sp = p.take_sp();
            $$ = Box::new(Statement::CreateRoutine(Box::new(CreateRoutine {
                type_: EnumSpType::Procedure,
                definer: sp.definer,
                if_not_exists: $2,
                name: $3,
                params_text: SymbolLocation { start: @5.cpp.end, end: @8.cpp.start },
                returns: None,
                chistics: sp.chistics,
                body: *$12,
                definition_begin: @1.cpp.start,
            })));
          }
        ;

lib_chistics:
          %empty { $$ = Box::default(); }
        | lib_chistics lib_chistic
          {
            $$ = $1;
            p.add_chistic(&mut $$, @2, *$2)?;
          }
        ;

lib_chistic:
          LANGUAGE_SYM ident { $$ = Box::new(SpChistic::Language($2)); }
        | COMMENT_SYM TEXT_STRING_sys { $$ = Box::new(SpChistic::Comment($2)); }
        ;

library_string:
          routine_string { $$ = Box::new(($1, false)); }
        | HEX_NUM { $$ = Box::new((make_hex_str(&$1), true)); }
        | BIN_NUM { $$ = Box::new((make_bin_str(&$1), true)); }
        | UNDERSCORE_CHARSET HEX_NUM { $$ = Box::new((make_hex_str(&$2), true)); }
        | UNDERSCORE_CHARSET BIN_NUM { $$ = Box::new((make_bin_str(&$2), true)); }
        ;

create_library_stmt:
          CREATE LIBRARY_SYM opt_if_not_exists sp_name lib_chistics AS library_string
          {
            let Some(language) = $5.language else {
                return Err(p.syntax_error_text(@6, "Language is not specified for library.").into());
            };
            let (source_code, is_binary) = *$7;
            let library = CreateLibrary { if_not_exists: $3, name: $4, comment: $5.comment, language, source_code, is_binary };
            $$ = Box::new(Statement::CreateLibrary(Box::new(library)));
          }
        ;

drop_library_stmt:
          DROP LIBRARY_SYM if_exists sp_name { $$ = Box::new(Statement::DropLibrary { if_exists: $3, name: $4 }); }
        ;

create_masking_policy_stmt:
          CREATE MASKING_SYM POLICY_SYM opt_if_not_exists ident '(' ident ')' expr
          {
            p.masking_policy_name(&$5);
            p.masking_policy_name(&$7);
            let policy = CreateMaskingPolicy { if_not_exists: $4, policy_name: $5, argument_name: $7, expr: $9 };
            $$ = Box::new(Statement::CreateMaskingPolicy(Box::new(policy)));
          }
        ;

xa:
          XA_SYM begin_or_start xid opt_join_or_resume
          { $$ = Box::new(Statement::Xa(XaCommand::Start { xid: *$3, option: $4 })); }
        | XA_SYM END xid opt_suspend { $$ = Box::new(Statement::Xa(XaCommand::End { xid: *$3, option: $4 })); }
        | XA_SYM PREPARE_SYM xid { $$ = Box::new(Statement::Xa(XaCommand::Prepare(*$3))); }
        | XA_SYM COMMIT_SYM xid opt_one_phase
          { $$ = Box::new(Statement::Xa(XaCommand::Commit { xid: *$3, option: $4 })); }
        | XA_SYM ROLLBACK_SYM xid { $$ = Box::new(Statement::Xa(XaCommand::Rollback(*$3))); }
        | XA_SYM RECOVER_SYM opt_convert_xid
          { $$ = Box::new(Statement::Xa(XaCommand::Recover { print_xid_as_hex: $3 })); }
        ;

opt_convert_xid:
          %empty { $$ = false; }
        | CONVERT_SYM XID_SYM { $$ = true; }
        ;

xid:
          text_string { $$ = p.xid(1, $1.str, LexString::default())?; }
        | text_string ',' text_string { $$ = p.xid(1, $1.str, $3.str)?; }
        | text_string ',' text_string ',' ulong_num { $$ = p.xid($5, $1.str, $3.str)?; }
        ;

begin_or_start:
          BEGIN_SYM
        | START_SYM
        ;

opt_join_or_resume:
          %empty { $$ = XaOption::None; }
        | JOIN_SYM { $$ = XaOption::Join; }
        | RESUME_SYM { $$ = XaOption::Resume; }
        ;

opt_one_phase:
          %empty { $$ = XaOption::None; }
        | ONE_SYM PHASE_SYM { $$ = XaOption::OnePhase; }
        ;

opt_suspend:
          %empty { $$ = XaOption::None; }
        | SUSPEND_SYM { $$ = XaOption::Suspend; }
        | SUSPEND_SYM FOR_SYM MIGRATE_SYM { $$ = XaOption::ForMigrate; }
        ;

install_option_type:
          %empty { $$ = VarType::Global; }
        | GLOBAL_SYM { $$ = VarType::Global; }
        | PERSIST_SYM { $$ = VarType::Persist; }
        ;

install_set_rvalue:
          expr
        | ON_SYM { $$ = system_string(@$, "ON"); }
        ;

install_set_value:
          install_option_type lvalue_variable equal install_set_rvalue
          {
            let (opt_prefix, name) = *$2;
            $$ = Box::new(InstallComponentSetElement { type_: $1, opt_prefix, name, expr: $4 });
          }
        ;

install_set_value_list:
          install_set_value { $$ = vec![*$1]; }
        | install_set_value_list ',' install_set_value
          {
            $$ = $1;
            $$.push(*$3);
          }
        ;

opt_install_set_value_list:
          %empty { $$ = Vec::new(); }
        | SET_SYM install_set_value_list { $$ = $2; }
        ;

install_stmt:
          INSTALL_SYM PLUGIN_SYM ident SONAME_SYM TEXT_STRING_sys
          { $$ = Box::new(Statement::InstallPlugin { name: $3, ident: $5 }); }
        | INSTALL_SYM COMPONENT_SYM TEXT_STRING_sys_list opt_install_set_value_list
          {
            if let Err(error) = $4.iter().try_for_each(|element| p.no_subquery(&element.expr)) {
                p.defer_error(error);
            }
            $$ = Box::new(Statement::InstallComponent { urns: $3, set_elements: $4 });
          }
        ;

uninstall:
          UNINSTALL_SYM PLUGIN_SYM ident { $$ = Box::new(Statement::UninstallPlugin { name: $3 }); }
        | UNINSTALL_SYM COMPONENT_SYM TEXT_STRING_sys_list
          { $$ = Box::new(Statement::UninstallComponent { urns: $3 }); }
        ;

TEXT_STRING_sys_list:
          TEXT_STRING_sys { $$ = vec![$1]; }
        | TEXT_STRING_sys_list ',' TEXT_STRING_sys
          {
            $$ = $1;
            $$.push($3);
          }
        ;

import_stmt:
          IMPORT TABLE_SYM FROM TEXT_STRING_sys_list { $$ = Box::new(Statement::ImportTable { sdi_files: $4 }); }
        ;

clone_stmt:
          CLONE_SYM LOCAL_SYM DATA_SYM DIRECTORY_SYM opt_equal TEXT_STRING_filesystem
          { $$ = Box::new(Statement::Clone(CloneStatement::Local { data_dir: $6 })); }
        | CLONE_SYM INSTANCE_SYM FROM user ':' ulong_num IDENTIFIED_SYM BY TEXT_STRING_sys opt_datadir_ssl
          {
            if @6.raw.start - @4.raw.end != 1 {
                return Err(p.syntax_error_at(@5).into());
            }
            let mut user = $4;
            user.first_factor_auth_info.auth = Some($9);
            user.first_factor_auth_info.uses_identified_by_clause = true;
            p.contains_plaintext_password = true;
            let (data_dir, ssl_type) = *$10;
            $$ = Box::new(Statement::Clone(CloneStatement::Instance { user, port: $6, data_dir, ssl_type }));
          }
        ;

opt_datadir_ssl:
          opt_ssl { $$ = Box::new((None, $1)); }
        | DATA_SYM DIRECTORY_SYM opt_equal TEXT_STRING_filesystem opt_ssl { $$ = Box::new((Some($4), $5)); }
        ;

opt_ssl:
          %empty { $$ = SslType::NotSpecified; }
        | REQUIRE_SYM SSL_SYM { $$ = SslType::Specified; }
        | REQUIRE_SYM NO_SYM SSL_SYM { $$ = SslType::None; }
        ;

resource_group_types:
          USER { $$ = false; }
        | SYSTEM_SYM { $$ = true; }
        ;

opt_resource_group_vcpu_list:
          %empty { $$ = Vec::new(); }
        | VCPU_SYM opt_equal vcpu_range_spec_list { $$ = $3; }
        ;

vcpu_range_spec_list:
          vcpu_num_or_range { $$ = vec![$1]; }
        | vcpu_range_spec_list opt_comma vcpu_num_or_range
          {
            $$ = $1;
            $$.push($3);
          }
        ;

vcpu_num_or_range:
          NUM
          {
            let cpu_id = number(&$1) as u32;
            $$ = (cpu_id, cpu_id);
          }
        | NUM '-' NUM { $$ = (number(&$1) as u32, number(&$3) as u32); }
        ;

signed_num:
          NUM { $$ = number(&$1) as i32; }
        | '-' NUM { $$ = (number(&$2) as i32).wrapping_neg(); }
        ;

opt_resource_group_priority:
          %empty { $$ = None; }
        | THREAD_PRIORITY_SYM opt_equal signed_num { $$ = Some($3); }
        ;

opt_resource_group_enable_disable:
          %empty { $$ = None; }
        | ENABLE_SYM { $$ = Some(true); }
        | DISABLE_SYM { $$ = Some(false); }
        ;

opt_force:
          %empty { $$ = false; }
        | FORCE_SYM { $$ = true; }
        ;

json_attribute:
          TEXT_STRING_sys
          {
            check_json_attribute(&$1)?;
            $$ = $1;
          }
        ;
