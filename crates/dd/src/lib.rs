// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/.

//! The data dictionary.

pub mod bootstrapper;
pub mod cache;
pub mod dd_schema;
pub mod dd_table;
pub mod dd_table_share;
pub mod object_id;
pub mod properties;
pub mod raw_table;
pub mod rj;
pub mod sdi;
mod spatial_reference_systems;
pub mod tables;
pub mod types;
pub mod utils;

pub use cache::{AbstractTable, DictionaryClient, Kind};
pub use object_id::{INVALID_OBJECT_ID, ObjectId, TablespaceId};
pub use properties::Properties;
pub use spatial_reference_systems::SpatialReferenceSystem;
pub use types::*;
