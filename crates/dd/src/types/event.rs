// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/types/event.h, sql/dd/impl/types/event_impl.cc.

use crate::object_id::{INVALID_OBJECT_ID, ObjectId};
use crate::rj::{Json, Writer};
use crate::sdi::{SdiContext, SdiField, dd_enum, dd_object};
use crate::string_type::{StringTally, Strings};

dd_enum!(EnumIntervalField {
    Year = 1, Quarter, Month, Day, Hour, Minute, Week, Second, Microsecond, YearMonth, DayHour, DayMinute, DaySecond,
    HourMinute, HourSecond, MinuteSecond, DayMicrosecond, HourMicrosecond, MinuteMicrosecond, SecondMicrosecond
} default Year);
dd_enum!(EnumEventStatus { Enabled = 1, Disabled, ReplicaSideDisabled } default Disabled);
dd_enum!(EnumOnCompletion { Drop = 1, Preserve } default Drop);

/// A value that may be NULL: `KEY_null`, and `KEY` when it is not.
impl<T: SdiField> SdiField for Option<T> {
    fn write(&self, key: &str, w: &mut Writer, ctx: &dyn SdiContext) {
        self.is_none().write(&format!("{key}_null"), w, ctx);
        if let Some(v) = self {
            v.write(key, w, ctx);
        }
    }
    fn read(from: &Json, key: &str, ctx: &dyn SdiContext) -> Option<Option<T>> {
        if bool::read(from, &format!("{key}_null"), ctx)? {
            return Some(None);
        }
        T::read(from, key, ctx).map(Some)
    }
    fn add_strings(&self, to: &mut Strings) {
        self.iter().for_each(|v| v.add_strings(to));
    }
}

dd_object!(
    /// MySQL has no serialized form of it: the keys are the names of the members.
    Event {
        name: String = String::new(), "name";
        schema_ref: String = String::new(), "schema_ref";
        definer_user: String = String::new(), "definer_user";
        definer_host: String = String::new(), "definer_host";
        time_zone: String = String::new(), "time_zone";
        definition: Vec<u8> = Vec::new(), "definition";
        definition_utf8: String = String::new(), "definition_utf8";
        /// Times are seconds since 1970.
        execute_at: Option<i64> = None, "execute_at";
        interval_value: Option<u32> = None, "interval_value";
        interval_field: Option<EnumIntervalField> = None, "interval_field";
        sql_mode: u64 = 0, "sql_mode";
        starts: Option<i64> = None, "starts";
        ends: Option<i64> = None, "ends";
        event_status: EnumEventStatus = Default::default(), "event_status";
        on_completion: EnumOnCompletion = Default::default(), "on_completion";
        created: u64 = 0, "created";
        last_altered: u64 = 0, "last_altered";
        last_executed: Option<i64> = None, "last_executed";
        comment: String = String::new(), "comment";
        originator: u64 = 0, "originator";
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
