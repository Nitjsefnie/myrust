/*
   Copyright (c) 2015, 2026, Oracle and/or its affiliates.
   Ported from MySQL 9.7.4, sql/sql_hints.yy: the grammar of optimizer hints.
*/

%{
use crate::bison::Tables;
use crate::lex_string::LexString;
use crate::parse_location::Pos;
use crate::parse_tree_hints::*;
use crate::sql_lex_hints::HintScanner;
use errors::*;
type Stop = crate::bison::Stop<crate::error::Reported>;
%}

%parse-param { scanner: &mut HintScanner<'_, '_> }

%expect 0

%token MAX_EXECUTION_TIME_HINT 1000
%token RESOURCE_GROUP_HINT 1001
%token BKA_HINT 1002
%token BNL_HINT 1003
%token DUPSWEEDOUT_HINT 1004
%token FIRSTMATCH_HINT 1005
%token INTOEXISTS_HINT 1006
%token LOOSESCAN_HINT 1007
%token MATERIALIZATION_HINT 1008
%token NO_BKA_HINT 1009
%token NO_BNL_HINT 1010
%token NO_ICP_HINT 1011
%token NO_MRR_HINT 1012
%token NO_RANGE_OPTIMIZATION_HINT 1013
%token NO_SEMIJOIN_HINT 1014
%token MRR_HINT 1015
%token QB_NAME_HINT 1016
%token SEMIJOIN_HINT 1017
%token SUBQUERY_HINT 1018
%token DERIVED_MERGE_HINT 1019
%token NO_DERIVED_MERGE_HINT 1020
%token JOIN_PREFIX_HINT 1021
%token JOIN_SUFFIX_HINT 1022
%token JOIN_ORDER_HINT 1023
%token JOIN_FIXED_ORDER_HINT 1024
%token INDEX_MERGE_HINT 1025
%token NO_INDEX_MERGE_HINT 1026
%token SET_VAR_HINT 1027
%token SKIP_SCAN_HINT 1028
%token NO_SKIP_SCAN_HINT 1029
%token HASH_JOIN_HINT 1030
%token NO_HASH_JOIN_HINT 1031
%token HINT_ARG_NUMBER 1032
%token HINT_ARG_IDENT 1033
%token HINT_ARG_QB_NAME 1034
%token HINT_ARG_TEXT 1035
%token HINT_IDENT_OR_NUMBER_WITH_SCALE 1036
%token HINT_CLOSE 1037
%token HINT_ERROR 1038
%token INDEX_HINT 1039
%token NO_INDEX_HINT 1040
%token JOIN_INDEX_HINT 1041
%token NO_JOIN_INDEX_HINT 1042
%token GROUP_INDEX_HINT 1043
%token NO_GROUP_INDEX_HINT 1044
%token ORDER_INDEX_HINT 1045
%token NO_ORDER_INDEX_HINT 1046
%token DERIVED_CONDITION_PUSHDOWN_HINT 1047
%token NO_DERIVED_CONDITION_PUSHDOWN_HINT 1048
%token HINT_ARG_FLOATING_POINT_NUMBER 1049

%type <OptHints>
        key_level_hint_type_on key_level_hint_type_off table_level_hint_type_on table_level_hint_type_off
%type <Option<PtHint>>
        hint max_execution_time_hint index_level_hint table_level_hint qb_level_hint qb_name_hint set_var_hint
        resource_group_hint
%type <PtHintList> hint_list
%type <LexString>
        hint_param_index HINT_ARG_IDENT HINT_ARG_NUMBER HINT_ARG_FLOATING_POINT_NUMBER HINT_ARG_QB_NAME HINT_ARG_TEXT
        HINT_IDENT_OR_NUMBER_WITH_SCALE MAX_EXECUTION_TIME_HINT set_var_ident set_var_text_value
%type <Option<LexString>> opt_qb_name
%type <Vec<LexString>> hint_param_index_list opt_hint_param_index_list
%type <HintParamTable> hint_param_table hint_param_table_ext
%type <Vec<HintParamTable>> hint_param_table_list opt_hint_param_table_list
%type <Option<HintValue>> set_var_num_item set_var_string_item set_var_arg
%type <u32> semijoin_strategy semijoin_strategies subquery_strategy

%%

start:
          hint_list HINT_CLOSE { scanner.result = Some($1); }
        | hint_list error HINT_CLOSE { scanner.result = Some($1); }
        | error HINT_CLOSE { scanner.result = None; }
        ;

hint_list:
          hint { $$ = PtHintList { hints: $1.into_iter().collect() }; }
        | hint_list hint { $1.hints.extend($2); $$ = $1; }
        ;

hint:
          index_level_hint
        | table_level_hint
        | qb_level_hint
        | qb_name_hint
        | max_execution_time_hint
        | set_var_hint
        | resource_group_hint
        ;

max_execution_time_hint:
          MAX_EXECUTION_TIME_HINT '(' HINT_ARG_NUMBER ')'
          {
            $$ = match parse_int(&$3) {
                Some(n) if n as i64 <= u32::MAX as i64 => Some(PtHint::MaxExecutionTime { milliseconds: n }),
                _ => {
                    scanner.syntax_warning(ER_WARN_BAD_MAX_EXECUTION_TIME);
                    None
                }
            };
          }
        ;

opt_hint_param_table_list:
          %empty { $$ = Vec::new(); }
        | hint_param_table_list
        ;

hint_param_table_list:
          hint_param_table { $$ = vec![$1]; }
        | hint_param_table_list ',' hint_param_table { $1.push($3); $$ = $1; }
        ;

opt_hint_param_index_list:
          %empty { $$ = Vec::new(); }
        | hint_param_index_list
        ;

hint_param_index_list:
          hint_param_index { $$ = vec![$1]; }
        | hint_param_index_list ',' hint_param_index { $1.push($3); $$ = $1; }
        ;

hint_param_index:
          HINT_ARG_IDENT
        ;

hint_param_table:
          HINT_ARG_IDENT opt_qb_name { $$ = HintParamTable { table: $1, opt_query_block: $2 }; }
        ;

hint_param_table_ext:
          hint_param_table
        | HINT_ARG_QB_NAME HINT_ARG_IDENT { $$ = HintParamTable { table: $2, opt_query_block: Some($1) }; }
        ;

opt_qb_name:
          %empty { $$ = None; }
        | HINT_ARG_QB_NAME { $$ = Some($1); }
        ;

qb_level_hint:
          SEMIJOIN_HINT '(' opt_qb_name semijoin_strategies ')'
          { $$ = PtHint::qb_level($3, true, OptHints::Semijoin, $4, Vec::new()); }
        | NO_SEMIJOIN_HINT '(' opt_qb_name semijoin_strategies ')'
          { $$ = PtHint::qb_level($3, false, OptHints::Semijoin, $4, Vec::new()); }
        | SUBQUERY_HINT '(' opt_qb_name subquery_strategy ')'
          { $$ = PtHint::qb_level($3, true, OptHints::Subquery, $4, Vec::new()); }
        | JOIN_PREFIX_HINT '(' opt_hint_param_table_list ')'
          { $$ = PtHint::qb_level(None, true, OptHints::JoinPrefix, 0, $3); }
        | JOIN_PREFIX_HINT '(' HINT_ARG_QB_NAME opt_hint_param_table_list ')'
          { $$ = PtHint::qb_level(Some($3), true, OptHints::JoinPrefix, 0, $4); }
        | JOIN_SUFFIX_HINT '(' opt_hint_param_table_list ')'
          { $$ = PtHint::qb_level(None, true, OptHints::JoinSuffix, 0, $3); }
        | JOIN_SUFFIX_HINT '(' HINT_ARG_QB_NAME opt_hint_param_table_list ')'
          { $$ = PtHint::qb_level(Some($3), true, OptHints::JoinSuffix, 0, $4); }
        | JOIN_ORDER_HINT '(' opt_hint_param_table_list ')'
          { $$ = PtHint::qb_level(None, true, OptHints::JoinOrder, 0, $3); }
        | JOIN_ORDER_HINT '(' HINT_ARG_QB_NAME opt_hint_param_table_list ')'
          { $$ = PtHint::qb_level(Some($3), true, OptHints::JoinOrder, 0, $4); }
        | JOIN_FIXED_ORDER_HINT '(' opt_qb_name ')'
          { $$ = PtHint::qb_level($3, true, OptHints::JoinFixedOrder, 0, Vec::new()); }
        ;

semijoin_strategies:
          %empty { $$ = 0; }
        | semijoin_strategy { $$ = $1; }
        | semijoin_strategies ',' semijoin_strategy { $$ = $1 | $3; }
        ;

semijoin_strategy:
          FIRSTMATCH_HINT { $$ = OPTIMIZER_SWITCH_FIRSTMATCH; }
        | LOOSESCAN_HINT { $$ = OPTIMIZER_SWITCH_LOOSE_SCAN; }
        | MATERIALIZATION_HINT { $$ = OPTIMIZER_SWITCH_MATERIALIZATION; }
        | DUPSWEEDOUT_HINT { $$ = OPTIMIZER_SWITCH_DUPSWEEDOUT; }
        ;

subquery_strategy:
          MATERIALIZATION_HINT { $$ = SUBQ_MATERIALIZATION; }
        | INTOEXISTS_HINT { $$ = SUBQ_EXISTS; }
        ;

table_level_hint:
          table_level_hint_type_on '(' opt_hint_param_table_list ')'
          { $$ = PtHint::table_level(None, $3, true, $1); }
        | table_level_hint_type_on '(' HINT_ARG_QB_NAME opt_hint_param_table_list ')'
          { $$ = PtHint::table_level(Some($3), $4, true, $1); }
        | table_level_hint_type_off '(' opt_hint_param_table_list ')'
          { $$ = PtHint::table_level(None, $3, false, $1); }
        | table_level_hint_type_off '(' HINT_ARG_QB_NAME opt_hint_param_table_list ')'
          { $$ = PtHint::table_level(Some($3), $4, false, $1); }
        ;

index_level_hint:
          key_level_hint_type_on '(' hint_param_table_ext opt_hint_param_index_list ')'
          { $$ = PtHint::key_level($3, $4, true, $1); }
        | key_level_hint_type_off '(' hint_param_table_ext opt_hint_param_index_list ')'
          { $$ = PtHint::key_level($3, $4, false, $1); }
        ;

table_level_hint_type_on:
          BKA_HINT { $$ = OptHints::Bka; }
        | BNL_HINT { $$ = OptHints::Bnl; }
        | HASH_JOIN_HINT { $$ = OptHints::HashJoin; }
        | DERIVED_MERGE_HINT { $$ = OptHints::DerivedMerge; }
        | DERIVED_CONDITION_PUSHDOWN_HINT { $$ = OptHints::DerivedConditionPushdown; }
        ;

table_level_hint_type_off:
          NO_BKA_HINT { $$ = OptHints::Bka; }
        | NO_BNL_HINT { $$ = OptHints::Bnl; }
        | NO_HASH_JOIN_HINT { $$ = OptHints::HashJoin; }
        | NO_DERIVED_MERGE_HINT { $$ = OptHints::DerivedMerge; }
        | NO_DERIVED_CONDITION_PUSHDOWN_HINT { $$ = OptHints::DerivedConditionPushdown; }
        ;

key_level_hint_type_on:
          MRR_HINT { $$ = OptHints::Mrr; }
        | NO_RANGE_OPTIMIZATION_HINT { $$ = OptHints::NoRange; }
        | INDEX_MERGE_HINT { $$ = OptHints::IndexMerge; }
        | SKIP_SCAN_HINT { $$ = OptHints::SkipScan; }
        | INDEX_HINT { $$ = OptHints::Index; }
        | JOIN_INDEX_HINT { $$ = OptHints::JoinIndex; }
        | GROUP_INDEX_HINT { $$ = OptHints::GroupIndex; }
        | ORDER_INDEX_HINT { $$ = OptHints::OrderIndex; }
        ;

key_level_hint_type_off:
          NO_ICP_HINT { $$ = OptHints::Icp; }
        | NO_MRR_HINT { $$ = OptHints::Mrr; }
        | NO_INDEX_MERGE_HINT { $$ = OptHints::IndexMerge; }
        | NO_SKIP_SCAN_HINT { $$ = OptHints::SkipScan; }
        | NO_INDEX_HINT { $$ = OptHints::Index; }
        | NO_JOIN_INDEX_HINT { $$ = OptHints::JoinIndex; }
        | NO_GROUP_INDEX_HINT { $$ = OptHints::GroupIndex; }
        | NO_ORDER_INDEX_HINT { $$ = OptHints::OrderIndex; }
        ;

qb_name_hint:
          QB_NAME_HINT '(' HINT_ARG_IDENT ')' { $$ = Some(PtHint::QbName { qb_name: $3 }); }
        ;

set_var_hint:
          SET_VAR_HINT '(' set_var_ident '=' set_var_arg ')'
          { $$ = Some(PtHint::SysVar { sys_var_name: $3, sys_var_value: $5 }); }
        ;

resource_group_hint:
          RESOURCE_GROUP_HINT '(' HINT_ARG_IDENT ')'
          {
            if !scanner.check_resource_group_name_len(&$3) {
                return Err(Stop::Error);
            }
            $$ = Some(PtHint::ResourceGroup { resource_group_name: $3 });
          }
        ;

set_var_ident:
          HINT_ARG_IDENT
        | MAX_EXECUTION_TIME_HINT
        ;

set_var_num_item:
          HINT_ARG_NUMBER
          {
            $$ = parse_int(&$1).map(HintValue::Int);
            if $$.is_none() {
                scanner.syntax_warning(ER_WRONG_SIZE_NUMBER);
            }
          }
        | HINT_ARG_FLOATING_POINT_NUMBER { $$ = Some(HintValue::Float($1)); }
        | HINT_IDENT_OR_NUMBER_WITH_SCALE
          {
            $$ = parse_scaled_int(&$1).map(HintValue::Int);
            if $$.is_none() {
                scanner.syntax_warning(ER_WRONG_SIZE_NUMBER);
            }
          }
        ;

set_var_text_value:
          HINT_ARG_IDENT
        | HINT_ARG_TEXT
        ;

set_var_string_item:
          set_var_text_value { $$ = Some(HintValue::String($1)); }
        ;

set_var_arg:
          set_var_string_item
        | set_var_num_item
        ;
