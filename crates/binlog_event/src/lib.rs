// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, libs/mysql/binlog/event, libs/mysql/gtid.

//! What the binary log is made of, as bytes, without a server: the events, and the sets of GTIDs.

pub mod binlog_event;
pub mod control_events;
pub mod gtid;
pub mod gtid_strconv;
mod gtid_tagged;
pub mod log_event;
pub mod rows_event;
pub mod statement_events;
