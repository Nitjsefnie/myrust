// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/binlog.cc, sql/rpl_*.cc.

//! The binary log: its files, the GTIDs of the server, and how transactions come into it.

pub mod rpl_gtid_state;
pub mod sys_vars;
