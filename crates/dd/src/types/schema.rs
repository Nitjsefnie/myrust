// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/types/schema.h, sql/dd/impl/types/schema_impl.cc.

use crate::object_id::{INVALID_OBJECT_ID, ObjectId};
use crate::properties::Properties;
use crate::sdi::{dd_enum, dd_object};
use crate::string_type::StringTally;

dd_enum!(EnumEncryptionType { No = 1, Yes } default No);

dd_object!(
    /// MySQL has no serialized form of it: the keys are the columns of `mysql.schemata`.
    Schema {
        name: String = String::new(), "name";
        created: u64 = 0, "created";
        last_altered: u64 = 0, "last_altered";
        default_encryption: EnumEncryptionType = Default::default(), "default_encryption";
        se_private_data: Properties = Properties::default(), "se_private_data";
        options: Properties = Properties::default(), "options";
        default_collation_id: ObjectId = INVALID_OBJECT_ID, "default_collation_id";
    }
    hidden {
        id: ObjectId = INVALID_OBJECT_ID;
        strings: StringTally = StringTally::default();
    }
);

impl Schema {
    pub fn read_only(&self) -> bool {
        self.options.get_bool("read_only").unwrap_or(false)
    }

    pub fn set_read_only(&mut self, state: bool) {
        self.options.set_bool("read_only", state);
    }
}
