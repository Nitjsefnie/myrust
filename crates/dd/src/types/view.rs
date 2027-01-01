// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/types/view.h, view_table.h, view_routine.h, and their sql/dd/impl/types/….

use super::table::{Column, TableHidden};
use crate::object_id::{INVALID_OBJECT_ID, ObjectId};
use crate::properties::Properties;
use crate::sdi::{MYSQL_VERSION_ID, dd_enum, dd_object};
use crate::string_type::StringTally;

dd_enum!(
    /// `enum_table_type`, for the views among them.
    EnumTableType { InvalidTable = 0, BaseTable, UserView, SystemView } default UserView
);
dd_enum!(EnumCheckOption { None = 1, Local, Cascaded } default None);
dd_enum!(EnumViewAlgorithm { Undefined = 1, TemporaryTable, Merge } default Undefined);
dd_enum!(EnumSecurityType { Default = 1, Invoker, Definer } default Invoker);

dd_object!(ViewTable {
    table_catalog: String = String::new(), "table_catalog";
    table_schema: String = String::new(), "table_schema";
    table_name: String = String::new(), "table_name";
});

dd_object!(ViewRoutine {
    routine_catalog: String = String::new(), "routine_catalog";
    routine_schema: String = String::new(), "routine_schema";
    routine_name: String = String::new(), "routine_name";
});

dd_object!(
    /// MySQL has no serialized form of it: the keys are the names of the members.
    View {
        name: String = String::new(), "name";
        mysql_version_id: u32 = MYSQL_VERSION_ID, "mysql_version_id";
        created: u64 = 0, "created";
        last_altered: u64 = 0, "last_altered";
        hidden: TableHidden = Default::default(), "hidden";
        options: Properties = Properties::default(), "options";
        columns: Vec<Column> = Vec::new(), "columns";
        schema_ref: String = String::new(), "schema_ref";
        type_: EnumTableType = Default::default(), "type";
        is_updatable: bool = false, "is_updatable";
        check_option: EnumCheckOption = Default::default(), "check_option";
        algorithm: EnumViewAlgorithm = Default::default(), "algorithm";
        security_type: EnumSecurityType = Default::default(), "security_type";
        definition: Vec<u8> = Vec::new(), "definition";
        definition_utf8: String = String::new(), "definition_utf8";
        definer_user: String = String::new(), "definer_user";
        definer_host: String = String::new(), "definer_host";
        /// The names that CREATE VIEW gave its columns.
        column_names: Properties = Properties::default(), "column_names";
        tables: Vec<ViewTable> = Vec::new(), "tables";
        routines: Vec<ViewRoutine> = Vec::new(), "routines";
        client_collation_id: ObjectId = INVALID_OBJECT_ID, "client_collation_id";
        connection_collation_id: ObjectId = INVALID_OBJECT_ID, "connection_collation_id";
    }
    hidden {
        id: ObjectId = INVALID_OBJECT_ID;
        schema_id: ObjectId = INVALID_OBJECT_ID;
        strings: StringTally = StringTally::default();
    }
);
