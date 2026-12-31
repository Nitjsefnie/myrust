// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/object_id.h.

pub type ObjectId = u64;
pub const INVALID_OBJECT_ID: ObjectId = u64::MAX;

/// A reference to a tablespace, which the serialized form names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TablespaceId(pub ObjectId);

impl Default for TablespaceId {
    fn default() -> Self {
        TablespaceId(INVALID_OBJECT_ID)
    }
}
