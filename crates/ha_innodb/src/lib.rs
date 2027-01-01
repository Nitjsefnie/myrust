// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/.

//! InnoDB behind the traits of `handler`. The engine itself is the crate `innodb`, which knows neither the server's rows nor
//! its dictionary.
//!
//! 1. `innodb::univ::srv_page_size_set`, [`charsets_init`], then [`InnobaseHton::start`] on a data directory; an empty one is
//!    filled. The engine is given to the server's list of engines.
//! 2. When the dictionary is there, [`InnobaseHton::dict_recover`]: it finds tables that nobody has opened, for rollback and
//!    purge.
//! 3. [`InnobaseHton::shutdown`] when no session is left.

#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals)]

mod charsets;
mod create_table_info;
mod ddl;
mod dict0dd;
mod discard_import;
mod ha_innodb;
mod ha_innopart;
mod handler0alter;
mod hton;
pub mod i_s;
mod intrinsic;
pub mod srv0mon;
mod srv0srv;
mod tablespace;
mod undo;
mod vcol;

pub use charsets::charsets_init;
pub use dict0dd::{dd_fill_dict_table, get_extra_columns_and_keys};
pub use ha_innodb::HaInnobase;
pub use ha_innopart::{HaInnopart, leaf_partitions};
pub use hton::{InnobaseHton, innodb_init_params, predefined_tablespaces};
