// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/handler.h, sql/table.h, sql/field.h, sql/key.h.

//! What the server and a storage engine tell each other: fields, records, keys, tables, and the traits of an engine.
//!
//! In MySQL a `Field` points into the record buffer of one `TABLE`. Here it holds offsets, belongs to the `TableShare` and is
//! given the record it works on, so that a table opened by a hundred sessions has its fields once.

mod bitmap;
mod buf;
mod create_field;
mod field;
mod field_conv;
mod field_json;
mod field_merge;
mod field_num;
mod field_str;
mod field_temporal;
mod field_val;
mod ha_clone;
mod ha_table;
mod handler;
mod inplace;
mod key;
mod lock_types;
mod partition_info;
mod priority_queue;
mod record;
mod schema_dir;
mod share_users;
mod sql_tmp_table;
mod table;
mod table_psi;
mod table_share;
mod thr_lock;
mod transaction;
pub mod tree;

pub use bitmap::Bitmap;
pub use buf::Buf;
pub use create_field::*;
pub use field::*;
pub use field_conv::*;
pub use field_json::*;
pub use field_merge::*;
pub use field_str::{WellFormedCopy, well_formed_copy_nchars};
pub use field_val::change_double_for_sort;
pub use ha_table::*;
pub use handler::*;
pub use inplace::*;
pub use key::*;
pub use lock_types::*;
pub use partition_info::*;
pub use priority_queue::PriorityQueue;
pub use record::{BLOB_REF_LENGTH, FieldState, Record};
pub use schema_dir::rm_dir_w_symlink;
pub use share_users::{ShareUse, ShareUsers};
pub use sql_tmp_table::*;
pub use table::*;
pub use table_psi::TablePsi;
pub use table_share::*;
pub use thr_lock::*;
pub use transaction::*;
