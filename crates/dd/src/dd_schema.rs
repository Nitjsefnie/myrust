// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/dd_schema.cc, sql/sql_db.cc (get_default_db_collation).

//! Schemas. The locks on their names are the caller's.

use crate::object_id::ObjectId;
use crate::types::{EnumEncryptionType, Schema};
use crate::utils::my_time_t_to_ull_datetime;
use crate::{DictionaryClient, INVALID_OBJECT_ID};
use errors::ER_UNKNOWN_COLLATION;
use session::charset::CollationId;
use session::{Reported, Thd};
use std::sync::Arc;
use strings::CharsetInfo;

/// `create_schema`: of a name that is free. The caller commits.
pub fn create_schema(
    thd: &mut Thd,
    schema_name: &str,
    charset_info: &CharsetInfo,
    default_encryption: bool,
) -> Result<ObjectId, Reported> {
    let now = my_time_t_to_ull_datetime(thd.start_time / 1_000_000);
    let schema = Schema {
        name: schema_name.into(),
        default_collation_id: charset_info.number.into(),
        default_encryption: if default_encryption {
            EnumEncryptionType::Yes
        } else {
            EnumEncryptionType::No
        },
        created: now,
        last_altered: now,
        id: INVALID_OBJECT_ID,
        ..Schema::default()
    };
    DictionaryClient::store(thd, Arc::new(schema))
}

/// `get_default_db_collation`
pub fn get_default_db_collation(thd: &mut Thd, schema: &Schema) -> Result<&'static CharsetInfo, Reported> {
    let id = schema.default_collation_id;
    let collation = u16::try_from(id).ok().and_then(|id| CollationId(id).get());
    collation.ok_or_else(|| {
        let id = id.to_string();
        thd.my_error(ER_UNKNOWN_COLLATION, &[(&id).into()])
    })
}
