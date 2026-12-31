// Copyright (c) 2003, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/csv/ha_tina.cc, storage/csv/ha_tina.h, storage/csv/transparent_file.cc.

//! The engine CSV: a table is a text file (`.CSV`), a line for each row, with the number of rows and whether it is in order in another (`.CSM`).
//! A change writes a new file (`.CSN`), which then takes the place of the old one: the changed rows first, then those that stay.

mod ha_tina;

pub use ha_tina::{HaTina, TinaHton};
