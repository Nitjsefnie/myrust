// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/my_command.h, sql/sql_parse.cc (Command_names, server_command_flags).

/// `enum_server_command`: the first byte of a packet from the client, and what SHOW PROCESSLIST calls a session's work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum EnumServerCommand {
    Sleep,
    Quit,
    InitDb,
    Query,
    FieldList,
    CreateDb,
    DropDb,
    Unused2,
    Unused1,
    Statistics,
    Unused4,
    Connect,
    Unused5,
    Debug,
    Ping,
    Time,
    DelayedInsert,
    ChangeUser,
    BinlogDump,
    TableDump,
    ConnectOut,
    RegisterSlave,
    StmtPrepare,
    StmtExecute,
    StmtSendLongData,
    StmtClose,
    StmtReset,
    SetOption,
    StmtFetch,
    Daemon,
    BinlogDumpGtid,
    ResetConnection,
    Clone,
    SubscribeGroupReplicationStream,
    /// No command: everything a client sends beyond the others.
    End,
}

use EnumServerCommand::*;

const COMMANDS: [(EnumServerCommand, &str); End as usize + 1] = [
    (Sleep, "Sleep"),
    (Quit, "Quit"),
    (InitDb, "Init DB"),
    (Query, "Query"),
    (FieldList, "Field List"),
    (CreateDb, "Create DB"),
    (DropDb, "Drop DB"),
    (Unused2, "Refresh"),
    (Unused1, "Shutdown"),
    (Statistics, "Statistics"),
    (Unused4, "Processlist"),
    (Connect, "Connect"),
    (Unused5, "Kill"),
    (Debug, "Debug"),
    (Ping, "Ping"),
    (Time, "Time"),
    (DelayedInsert, "Delayed insert"),
    (ChangeUser, "Change user"),
    (BinlogDump, "Binlog Dump"),
    (TableDump, "Table Dump"),
    (ConnectOut, "Connect Out"),
    (RegisterSlave, "Register Replica"),
    (StmtPrepare, "Prepare"),
    (StmtExecute, "Execute"),
    (StmtSendLongData, "Long Data"),
    (StmtClose, "Close stmt"),
    (StmtReset, "Reset stmt"),
    (SetOption, "Set option"),
    (StmtFetch, "Fetch"),
    (Daemon, "Daemon"),
    (BinlogDumpGtid, "Binlog Dump GTID"),
    (ResetConnection, "Reset Connection"),
    (Clone, "clone"),
    (
        SubscribeGroupReplicationStream,
        "Group Replication Data Stream subscription",
    ),
    (End, "Error"),
];

impl EnumServerCommand {
    pub fn from_byte(byte: u8) -> EnumServerCommand {
        COMMANDS.get(byte as usize).map_or(End, |c| c.0)
    }

    /// `Command_names::str_session`; `use_previous` is the setting `terminology_use_previous` of the reader.
    pub fn name(self, use_previous: bool) -> &'static str {
        if use_previous && self == RegisterSlave {
            return "Register Slave";
        }
        COMMANDS[self as usize].1
    }

    /// `CF_SKIP_QUESTIONS`: not counted as a question.
    pub fn skips_questions(self) -> bool {
        matches!(self, Statistics | Ping | StmtPrepare | StmtClose | StmtReset)
    }
}
