// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/protocol_classic.cc, sql-common/net_serv.cc, sql/sql_parse.cc.

//! The classic protocol, and the border to the statements: what `query` and `sql` need to answer a client, without the
//! program that listens for one.
//!
//! # A statement comes in
//!
//! The program (`mysqld`) reads a command and answers the ones that need no tables (ping, quit, …). For the others it
//! calls the [`Dispatcher`], which `sql` implements and the program is given at its start. A function of it gets the
//! session and the [`Protocol`], and leaves how the statement ended in the diagnostics area: `thd.my_error`, `thd.my_ok`,
//! or `thd.my_eof` after a result set. The packet for that is sent by the caller.
//!
//! # A result set goes out
//!
//! ```ignore
//! let columns = [(SendField { col_name: b"1", length: 2, field_type: FieldType::Longlong, .. }, my_charset_bin)];
//! protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
//! for each row {
//!     protocol.start_row();
//!     protocol.store_longlong(1, false, 0); // one call for each column, or `store_null`
//!     protocol.end_row(thd)?;
//! }
//! thd.my_eof();
//! ```
//!
//! The same calls make text and binary rows: which of them, the command has decided. Each `store_…` belongs to a type of
//! column, and with binary rows the client reads the value by the type in the metadata, so the two have to agree.
//! Integers of all types arrive as `i64`; only `store_longlong` has to know whether it is unsigned. A `store_…` cannot
//! fail; what sends can, and has reported it then. Text is converted to `character_set_results` here.
//!
//! `store_field` does it for a column of a table, and `make_send_field` describes one.
//!
//! What differs from MySQL: the protocol is an argument, no member of `Thd`.

mod com_data;
mod dispatcher;
mod my_compress;
pub mod mysql_com;
mod net_serv;
mod protocol_callback;
mod protocol_classic;
mod store_field;
mod vio;
pub mod viosocket;

pub use com_data::*;
pub use dispatcher::*;
pub use my_compress::{CompressContext, CompressionAlgorithm};
pub use net_serv::{Net, NetError, NetErrorState};
pub use protocol_callback::CommandCallbacks;
pub use protocol_classic::*;
pub use store_field::make_send_field;
pub use vio::{Vio, VioType, is_timeout};
