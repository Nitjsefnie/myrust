// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/types/tablespace.h, tablespace_file.h, and their sql/dd/impl/types/….

use crate::object_id::{INVALID_OBJECT_ID, ObjectId};
use crate::properties::Properties;
use crate::sdi::dd_object;
use crate::string_type::StringTally;

dd_object!(TablespaceFile {
    ordinal_position: u32 = 0, "ordinal_position";
    filename: String = String::new(), "filename";
    se_private_data: Properties = Properties::default(), "se_private_data";
});

dd_object!(
    Tablespace {
        name: String = String::new(), "name";
        comment: String = String::new(), "comment";
        options: Properties = Properties::default(), "options";
        se_private_data: Properties = Properties::default(), "se_private_data";
        engine: String = String::new(), "engine";
        engine_attribute: String = String::new(), "engine_attribute";
        files: Vec<TablespaceFile> = Vec::new(), "files";
    }
    hidden {
        id: ObjectId = INVALID_OBJECT_ID;
        strings: StringTally = StringTally::default();
    }
);
