// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/types/routine.h, function.h, procedure.h, library.h, parameter.h,
// parameter_type_element.h, and their sql/dd/impl/types/….

use super::table::{ColumnTypeElement, EnumColumnTypes};
use super::view::EnumSecurityType;
use crate::object_id::{INVALID_OBJECT_ID, ObjectId};
use crate::properties::Properties;
use crate::sdi::{dd_enum, dd_object};
use crate::string_type::StringTally;

dd_enum!(EnumRoutineType { Function = 1, Procedure, Library } default Procedure);
dd_enum!(EnumSqlDataAccess { ContainsSql = 1, NoSql, ReadsSqlData, ModifiesSqlData } default ContainsSql);
dd_enum!(EnumParameterMode { In = 1, Out, Inout } default In);

dd_object!(
    /// The value of a function is its parameter number 0, without a name and a mode.
    Parameter {
        name: String = String::new(), "name";
        is_name_null: bool = false, "is_name_null";
        parameter_mode: EnumParameterMode = Default::default(), "parameter_mode";
        parameter_mode_null: bool = false, "parameter_mode_null";
        data_type: EnumColumnTypes = Default::default(), "data_type";
        data_type_utf8: String = String::new(), "data_type_utf8";
        is_zerofill: bool = false, "is_zerofill";
        is_unsigned: bool = false, "is_unsigned";
        ordinal_position: u32 = 0, "ordinal_position";
        char_length: u64 = 0, "char_length";
        numeric_precision: u32 = 0, "numeric_precision";
        numeric_precision_null: bool = true, "numeric_precision_null";
        numeric_scale: u32 = 0, "numeric_scale";
        numeric_scale_null: bool = true, "numeric_scale_null";
        datetime_precision: u32 = 0, "datetime_precision";
        datetime_precision_null: bool = true, "datetime_precision_null";
        elements: Vec<ColumnTypeElement> = Vec::new(), "elements";
        options: Properties = Properties::default(), "options";
        collation_id: ObjectId = INVALID_OBJECT_ID, "collation_id";
    }
);

dd_object!(
    /// `Function`, `Procedure` and `Library`: MySQL has no serialized form of them. What `Function` adds, the type of its
    /// value, is the first parameter's too.
    Routine {
        name: String = String::new(), "name";
        schema_ref: String = String::new(), "schema_ref";
        routine_type: EnumRoutineType = Default::default(), "routine_type";
        sql_data_access: EnumSqlDataAccess = Default::default(), "sql_data_access";
        security_type: EnumSecurityType = Default::default(), "security_type";
        is_deterministic: bool = false, "is_deterministic";
        sql_mode: u64 = 0, "sql_mode";
        created: u64 = 0, "created";
        last_altered: u64 = 0, "last_altered";
        definition: Vec<u8> = Vec::new(), "definition";
        definition_utf8: String = String::new(), "definition_utf8";
        parameter_str: Vec<u8> = Vec::new(), "parameter_str";
        definer_user: String = String::new(), "definer_user";
        definer_host: String = String::new(), "definer_host";
        comment: String = String::new(), "comment";
        external_language: String = "SQL".into(), "external_language";
        options: Properties = Properties::default(), "options";
        parameters: Vec<Parameter> = Vec::new(), "parameters";
        client_collation_id: ObjectId = INVALID_OBJECT_ID, "client_collation_id";
        connection_collation_id: ObjectId = INVALID_OBJECT_ID, "connection_collation_id";
        schema_collation_id: ObjectId = INVALID_OBJECT_ID, "schema_collation_id";
    }
    hidden {
        id: ObjectId = INVALID_OBJECT_ID;
        schema_id: ObjectId = INVALID_OBJECT_ID;
        strings: StringTally = StringTally::default();
    }
);
