// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/types/, sql/dd/impl/types/.

//! The objects of the dictionary. A reference inside of a table (`column_opx`, `index_opx`) is the place in the table's
//! list, counted from 0, so a list is only changed as a whole.

mod event;
mod routine;
mod schema;
mod table;
mod tablespace;
mod trigger;
mod view;

pub use event::*;
pub use routine::*;
pub use schema::*;
pub use table::*;
pub use tablespace::*;
pub use trigger::*;
pub use view::*;
