// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/types/trigger.h, sql/dd/impl/types/trigger_impl.cc.

use crate::object_id::{INVALID_OBJECT_ID, ObjectId};
use crate::sdi::{dd_enum, dd_object};

dd_enum!(EnumEventType { Insert = 1, Update, Delete } default Insert);
dd_enum!(EnumActionTiming { Before = 1, After } default Before);

dd_object!(
    /// A part of its table, which MySQL's serialized form leaves out: the keys are the columns of `mysql.triggers`.
    Trigger {
        name: String = String::new(), "name";
        event_type: EnumEventType = Default::default(), "event_type";
        action_timing: EnumActionTiming = Default::default(), "action_timing";
        action_order: u32 = 0, "action_order";
        action_statement: Vec<u8> = Vec::new(), "action_statement";
        action_statement_utf8: String = String::new(), "action_statement_utf8";
        /// Microseconds since 1970, of which two digits behind the point count.
        created: u64 = 0, "created";
        last_altered: u64 = 0, "last_altered";
        sql_mode: u64 = 0, "sql_mode";
        definer_user: String = String::new(), "definer_user";
        definer_host: String = String::new(), "definer_host";
        client_collation_id: ObjectId = INVALID_OBJECT_ID, "client_collation_id";
        connection_collation_id: ObjectId = INVALID_OBJECT_ID, "connection_collation_id";
        schema_collation_id: ObjectId = INVALID_OBJECT_ID, "schema_collation_id";
    }
);
