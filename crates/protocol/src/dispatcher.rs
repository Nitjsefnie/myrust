// Copyright (c) 1999, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_parse.cc (dispatch_command): the border between the connections and the statements.

use crate::com_data::{PsParam, StmtParam};
use crate::protocol_classic::Protocol;
use errors::ER_NOT_SUPPORTED_YET;
use session::{EnumServerCommand, Reported, Thd};

/// The commands that need tables, statements or accounts. The program answers the others itself.
///
/// A function says how the command ended in the diagnostics area: an error (`my_error`), `my_ok`, `my_eof` after a result
/// set, or `disable_status` when no answer is due. The caller sends the packet for it (`send_statement_status`), after
/// each function returns. It has reset the status of the diagnostics area, `server_status`, `query_id` and the clock
/// before. `thd.reset_for_next_command` has run before the `stmt_…` that have an answer; `query` and `field_list` call it
/// themselves, for each statement, and then `thd.da().reset_conditions()` unless the statement shows the last one's.
///
/// Every function has a body that answers "not supported", so that each can be written when its time comes.
pub trait Dispatcher: Send + Sync {
    /// COM_QUERY. `thd.query()` is the text, too. Of several statements in it, all but the last are answered here: after
    /// each, `protocol.send_statement_status(thd)`, then `thd.set_query(the rest)` and a new `query_id`.
    /// Returns `true` when the connection has to end.
    fn query(&self, thd: &mut Thd, protocol: &mut Protocol, query: &[u8], parameters: &[PsParam<'_>]) -> bool {
        let _ = (protocol, query, parameters);
        not_supported(thd, "this statement");
        false
    }

    /// COM_INIT_DB, and the database of a handshake: `mysql_change_db`. `db` is in `character_set_client`. The caller
    /// says `my_ok`.
    fn init_db(&self, thd: &mut Thd, db: &[u8]) -> Result<(), Reported> {
        let _ = db;
        Err(not_supported(thd, "COM_INIT_DB"))
    }

    /// COM_FIELD_LIST, with the warning that it is deprecated already raised.
    fn field_list(&self, thd: &mut Thd, protocol: &mut Protocol, table: &[u8], wild: &[u8]) {
        let _ = (protocol, table, wild);
        not_supported(thd, "COM_FIELD_LIST");
    }

    /// The parameters of a prepared statement of this session, without which COM_STMT_EXECUTE cannot be read.
    fn stmt_params(&self, thd: &mut Thd, stmt_id: u32) -> Option<Vec<StmtParam>> {
        let _ = (thd, stmt_id);
        None
    }

    /// COM_STMT_PREPARE. Answers with `store_ps_status` and the metadata of the parameters and columns, and disables the
    /// status then.
    fn stmt_prepare(&self, thd: &mut Thd, protocol: &mut Protocol, query: &[u8]) {
        let _ = (protocol, query);
        not_supported(thd, "COM_STMT_PREPARE");
    }

    /// COM_STMT_EXECUTE. `protocol` sends binary rows here and in `stmt_fetch`.
    fn stmt_execute(&self, thd: &mut Thd, protocol: &mut Protocol, execute: StmtExecute<'_>) {
        let _ = (protocol, execute);
        not_supported(thd, "COM_STMT_EXECUTE");
    }

    fn stmt_fetch(&self, thd: &mut Thd, protocol: &mut Protocol, stmt_id: u32, num_rows: u32) {
        let _ = (protocol, stmt_id, num_rows);
        not_supported(thd, "COM_STMT_FETCH");
    }

    /// COM_STMT_SEND_LONG_DATA. It has no answer: an error is remembered for the execution.
    fn stmt_send_long_data(&self, thd: &mut Thd, stmt_id: u32, param_number: u16, data: &[u8]) {
        let _ = (thd, stmt_id, param_number, data);
    }

    /// COM_STMT_CLOSE. It has no answer.
    fn stmt_close(&self, thd: &mut Thd, stmt_id: u32) {
        let _ = (thd, stmt_id);
    }

    fn stmt_reset(&self, thd: &mut Thd, stmt_id: u32) {
        let _ = stmt_id;
        not_supported(thd, "COM_STMT_RESET");
    }

    /// COM_BINLOG_DUMP, COM_BINLOG_DUMP_GTID, COM_REGISTER_SLAVE, COM_CLONE, with their packet as it is.
    /// Returns `true` when the connection has to end.
    fn other(&self, thd: &mut Thd, protocol: &mut Protocol, command: EnumServerCommand, packet: &[u8]) -> bool {
        let _ = (protocol, packet);
        not_supported(thd, command.name(false));
        false
    }

    /// `THD::cleanup`: rolls back, and lets go of locks, temporary tables, user variables and prepared statements; at the
    /// end of the connection, and for COM_RESET_CONNECTION and COM_CHANGE_USER.
    fn cleanup(&self, thd: &mut Thd) {
        let _ = thd;
    }
}

/// What COM_STMT_EXECUTE asks for.
#[derive(Clone, Copy, Debug)]
pub struct StmtExecute<'a> {
    pub stmt_id: u32,
    /// `CURSOR_TYPE_…`
    pub open_cursor: u8,
    /// Those of the statement, then the query attributes.
    pub parameters: &'a [PsParam<'a>],
    /// The client sent the types along: they replace the ones known.
    pub has_new_types: bool,
}

fn not_supported(thd: &mut Thd, what: &str) -> Reported {
    thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()])
}
