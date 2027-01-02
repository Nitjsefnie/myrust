// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sp_head.cc.

//! A stored program and how it is run.

use crate::prelocking::UsedByProgram;
use crate::sp_instr::{Next, SpInstrState};
use crate::sp_rcontext::{SpRcontext, SpTriggerRows, constant_like, set_sp_variable};
use crate::sql_db::mysql_change_db;
use auth::{RoutineType, change_security_context, check_routine_access, check_table_access};
use errors::*;
use item::item_func_var::ItemFuncSetUserVar;
use item::{EvalContext, Item, ItemId, ItemKind, Items, NoServices, OpenTables, SpFrame};
use parser::{EnumSpType, SpChistics, SpProgram, SpType, SpVariableMode};
use protocol::Protocol;
use session::auth_acls::{EXECUTE_ACL, TRIGGER_ACL};
use session::charset::CollationId;
use session::query_options::OPTION_LOG_OFF;
use session::security_ctx::AuthId;
use session::{DiagnosticsArea, KilledState, Reported, SavedSecurityContext, SecurityContext, Thd};
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

/// `Stored_program_creation_ctx`: the character sets that the program was made with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CreationCtx {
    pub client: CollationId,
    pub connection: CollationId,
    pub database: CollationId,
}

impl CreationCtx {
    pub fn of(thd: &Thd) -> CreationCtx {
        CreationCtx {
            client: thd.variables.character_set_client,
            connection: thd.variables.collation_connection,
            database: thd.variables.collation_database,
        }
    }

    /// `set_n_backup`, `restore_env`: gives what was there.
    pub fn set(self, thd: &mut Thd) -> CreationCtx {
        let before = CreationCtx::of(thd);
        thd.variables.character_set_client = self.client;
        thd.variables.collation_connection = self.connection;
        thd.variables.collation_database = self.database;
        before
    }
}

/// `sp_head`: a program, ready to run in the session that has it.
pub struct SpHead {
    pub type_: EnumSpType,
    pub db: String,
    pub name: String,
    pub sql_mode: u64,
    pub creation_ctx: CreationCtx,
    pub chistics: SpChistics,
    pub definer: (String, String),
    /// A trigger that runs after the change, or of DELETE.
    pub new_is_read_only: bool,
    /// `m_flags`: bits `SP_*`.
    pub flags: u32,
    pub program: SpProgram,
    /// The text of `CREATE` with and without comments, in which the places of the trees count.
    pub raw_text: Arc<[u8]>,
    pub text: Arc<[u8]>,
    /// The variables of all scopes as columns (`m_var_table`).
    pub variables: Arc<::handler::TableShare>,
    /// `m_return_field_def`: the value of a function as a column.
    pub result: RefCell<Option<Arc<::handler::TableShare>>>,
    pub returns: Option<SpType>,
    /// What the instructions keep from one execution to the next.
    pub states: Vec<RefCell<SpInstrState>>,
    /// `IS_INVOKED`, `m_recursion_level`: how many executions are running.
    pub invoked: Cell<u32>,
    /// What its statements use, once somebody asked.
    pub used: OnceCell<Rc<UsedByProgram>>,
}

/// Everything of the session that running a program changes and gives back.
struct Saved {
    creation_ctx: CreationCtx,
    sql_mode: u64,
    query_id: u64,
    in_stored_program: bool,
    query: Option<Arc<[u8]>>,
    shown: Option<Arc<[u8]>>,
}

impl SpHead {
    /// `m_qname`
    pub fn qname(&self) -> String {
        match self.db.is_empty() {
            true => self.name.clone(),
            false => format!("{}.{}", self.db, self.name),
        }
    }

    /// `execute`
    fn execute(
        &self,
        thd: &mut Thd,
        protocol: &mut Protocol,
        rctx: &mut SpRcontext,
        merge_da_on_success: bool,
    ) -> Result<(), Reported> {
        thd.check_stack_overrun(8 * session::STACK_MIN_SIZE)?;
        // `init_external_routine`: no component runs another language.
        let language = self.chistics.language.as_deref().unwrap_or(b"SQL");
        if !language.eq_ignore_ascii_case(b"SQL") {
            return Err(thd.my_error(ER_LANGUAGE_COMPONENT_NOT_AVAILABLE, &[]));
        }
        let caller_db = thd.db().cloned();
        let changes_db = !self.db.is_empty() && caller_db.as_deref() != Some(self.db.as_bytes());
        if changes_db {
            mysql_change_db(thd, self.db.as_bytes(), false)?;
        }
        self.invoked.set(self.invoked.get() + 1);
        let depth = thd.da_depth();
        thd.push_copied_diagnostics_area();
        let saved = Saved {
            creation_ctx: self.creation_ctx.set(thd),
            sql_mode: std::mem::replace(&mut thd.variables.sql_mode, self.sql_mode),
            query_id: thd.query_id,
            in_stored_program: std::mem::replace(&mut thd.in_stored_program, true),
            query: thd.query().cloned(),
            shown: thd.shared.data().query.clone(),
        };
        rctx.psi = psi::find_or_create_program(
            crate::sp::type_name(self.type_),
            self.db.as_bytes(),
            self.name.as_bytes(),
        );
        let program = rctx.psi.clone();
        let mut result = psi::run_program(program.as_ref(), || self.run(thd, protocol, rctx));
        rctx.pop_all_cursors(thd);
        thd.set_query(saved.query);
        thd.shared.data().query = saved.shown;
        thd.in_stored_program = saved.in_stored_program;
        saved.creation_ctx.set(thd);
        thd.variables.sql_mode = saved.sql_mode;
        thd.query_id = saved.query_id;
        let max = thd.variables.max_error_count;
        // A handler that ended the program: what it was called for is done with.
        let in_handler = thd.da_depth() > depth + 1;
        let last: DiagnosticsArea = std::mem::take(thd.da());
        while thd.da_depth() > depth {
            thd.pop_diagnostics_area();
        }
        let caller = thd.da();
        if let (Err(_), Some(error)) = (&result, last.error()) {
            caller.set_error_status(error.clone());
        }
        if result.is_err() || merge_da_on_success {
            caller.copy_conditions_from(&last, result.is_ok() && in_handler, max);
        }
        self.invoked.set(self.invoked.get() - 1);
        if thd.shared.killed() != KilledState::NotKilled && result.is_ok() {
            result = thd.check_killed();
        }
        if changes_db && thd.shared.killed() != KilledState::KillConnection {
            let back = mysql_change_db(thd, caller_db.as_deref().unwrap_or_default(), true);
            result = result.and(back);
        }
        result
    }

    /// One instruction after the other, until there is none or an error has no handler.
    fn run(&self, thd: &mut Thd, protocol: &mut Protocol, rctx: &mut SpRcontext) -> Result<(), Reported> {
        let mut ip = 0;
        while let Some(instr) = self.program.instructions.get(ip as usize) {
            if thd.in_sub_stmt == 0 {
                thd.start_time = match thd.user_time {
                    0 => session::my_micro_time(),
                    time => time,
                };
            }
            let next = self.execute_instr(thd, protocol, rctx, ip as usize);
            thd.cleanup_after_query();
            let may_be_handled = !thd.is_fatal_error && thd.shared.killed() == KilledState::NotKilled;
            let handler = if may_be_handled {
                let cont_dest = self.cont_dest(ip as usize);
                rctx.handle_sql_condition(thd, &self.program, instr.ctx, cont_dest)
            } else {
                None
            };
            if handler.is_some() && std::mem::take(&mut rctx.end_partial_result_set) {
                protocol.end_partial_result_set(thd)?;
            }
            rctx.end_partial_result_set = false;
            ip = match handler {
                Some(first) => first,
                None => match next? {
                    Next::Instr(next) => next,
                    Next::End => break,
                },
            };
            thd.check_killed()?;
        }
        Ok(())
    }

    /// Whose program it is.
    pub fn definer_id(&self) -> AuthId {
        AuthId::new(self.definer.0.as_str(), self.definer.1.as_str())
    }

    /// `set_security_ctx`: gives the caller's, if the program runs as its definer, who has to be allowed to run it, too.
    fn set_security_ctx(&self, thd: &mut Thd) -> Result<Option<SavedSecurityContext>, Reported> {
        if self.chistics.suid == Some(false) || self.definer.0.is_empty() {
            return Ok(None);
        }
        let definer = self.definer_id();
        if thd.security_ctx.skip_grants {
            let ctx = SecurityContext {
                priv_user: definer.user,
                priv_host: definer.host,
                ..thd.security_ctx.clone()
            };
            return Ok(Some(thd.set_security_ctx(ctx)));
        }
        let db = self.db.as_bytes();
        let Some(saved) = change_security_context(thd, &definer, Some(db))? else {
            return Ok(None);
        };
        let allowed = match self.type_ {
            EnumSpType::Function => {
                check_routine_access(thd, EXECUTE_ACL, db, self.name.as_bytes(), RoutineType::Function)
            }
            EnumSpType::Procedure => {
                check_routine_access(thd, EXECUTE_ACL, db, self.name.as_bytes(), RoutineType::Procedure)
            }
            EnumSpType::Trigger | EnumSpType::Event | EnumSpType::Library => Ok(()),
        };
        if let Err(reported) = allowed {
            thd.restore_security_ctx(saved);
            return Err(reported);
        }
        Ok(Some(saved))
    }

    /// `execute_trigger`: the definer needs the privilege TRIGGER on the table.
    fn set_security_ctx_of_trigger(
        &self,
        thd: &mut Thd,
        table: &str,
    ) -> Result<Option<SavedSecurityContext>, Reported> {
        let saved = self.set_security_ctx(thd)?;
        let (db, table) = (self.db.as_bytes(), table.as_bytes());
        if let Err(reported) = check_table_access(thd, TRIGGER_ACL, db, table, false) {
            if let Some(saved) = saved {
                thd.restore_security_ctx(saved);
            }
            return Err(reported);
        }
        Ok(saved)
    }

    /// The second half of `execute_procedure`: the parameters have their values, OUT and INOUT ones go to `args`.
    pub fn execute_procedure(
        &self,
        thd: &mut Thd,
        protocol: &mut Protocol,
        mut rctx: SpRcontext,
        args: &[Argument],
    ) -> Result<(), Reported> {
        let caller = SpFrame::of(thd);
        let saved = rctx.enter(thd);
        let option_bits = thd.variables.option_bits;
        let enable_slow_log = thd.enable_slow_log;
        // The statements of an event are logged as if a client had sent them.
        if self.type_ != EnumSpType::Event {
            thd.variables.option_bits |= OPTION_LOG_OFF;
            thd.enable_slow_log = false;
        }
        let security_ctx = match self.set_security_ctx(thd) {
            Ok(security_ctx) => security_ctx,
            Err(reported) => {
                thd.variables.option_bits = option_bits;
                thd.enable_slow_log = enable_slow_log;
                thd.sp_runtime_ctx = saved;
                return Err(reported);
            }
        };
        let mut result = self.execute(thd, protocol, &mut rctx, true);
        if option_bits & OPTION_LOG_OFF == 0 {
            thd.variables.option_bits &= !OPTION_LOG_OFF;
        }
        thd.enable_slow_log = enable_slow_log;
        if result.is_ok() {
            result = self.store_out_params(thd, caller.as_deref(), args);
        }
        if let Some(saved) = security_ctx {
            thd.restore_security_ctx(saved);
        }
        thd.sp_runtime_ctx = saved;
        result
    }

    /// The end of `execute_procedure`: OUT and INOUT go to the variables that the caller named.
    fn store_out_params(&self, thd: &mut Thd, caller: Option<&SpFrame>, args: &[Argument]) -> Result<(), Reported> {
        let root = self.program.contexts.root();
        for (i, target) in args.iter().enumerate() {
            let variable = root.variable(i);
            if variable.mode == SpVariableMode::In {
                continue;
            }
            if matches!(target, Argument::Param(_)) {
                // `sql_prepare::OutParams` has it.
                continue;
            }
            let value = variable_value(thd, variable.offset)?;
            match target {
                Argument::SpVariable(offset) => {
                    let caller = caller.expect("its variable was named");
                    set_sp_variable(thd, caller, *offset, value)?;
                }
                Argument::UserVariable(name) => set_user_variable(thd, name, value)?,
                Argument::TriggerField(name) => {
                    let caller = caller.expect("its row was named");
                    set_trigger_field(thd, caller, name, value)?;
                }
                Argument::Param(_) | Argument::Expression => unreachable!("checked before the program ran"),
            }
        }
        Ok(())
    }

    /// The first half of `execute_function`: the arguments become the values of the parameters.
    pub fn eval_function_arguments(
        &self,
        cx: &mut EvalContext,
        rctx: &SpRcontext,
        args: &[ItemId],
    ) -> Result<(), Reported> {
        let params = self.program.contexts.root().context_var_count();
        if args.len() as u32 != params {
            let name = self.qname();
            let args = [
                "FUNCTION".into(),
                (&name).into(),
                params.into(),
                (args.len() as u32).into(),
            ];
            return Err(cx.thd.my_error(ER_SP_WRONG_NO_OF_ARGS, &args));
        }
        for (field, &arg) in rctx.frame.share.fields.iter().zip(args) {
            cx.sp_eval_expr(arg, field, &rctx.frame.variables)?;
        }
        Ok(())
    }

    /// The second half: runs it, and leaves its value in `result`.
    pub fn execute_function(
        &self,
        thd: &mut Thd,
        mut rctx: SpRcontext,
        (field, row): (&::handler::Field, &RefCell<::handler::Record>),
    ) -> Result<(), Reported> {
        let saved = rctx.enter(thd);
        let mut protocol = crate::sp::protocol_of_nobody(thd);
        let mut done = self.set_security_ctx(thd).and_then(|security_ctx| {
            let done = self.execute(thd, &mut protocol, &mut rctx, true);
            if let Some(saved) = security_ctx {
                thd.restore_security_ctx(saved);
            }
            done
        });
        thd.sp_runtime_ctx = saved;
        if done.is_ok() && !rctx.return_value_set {
            done = Err(thd.my_error(ER_SP_NORETURNEND, &[(&self.name).into()]));
        }
        match done {
            Ok(()) => {
                let (_, value) = rctx.frame.result.as_ref().expect("it is a function");
                *row.borrow_mut() = value.take();
            }
            Err(_) => field.set_null(thd, &mut row.borrow_mut()),
        }
        done
    }

    /// `execute_trigger`; gives the rows back, and the columns that it has set.
    pub fn execute_trigger(
        &self,
        thd: &mut Thd,
        rows: SpTriggerRows,
    ) -> (SpTriggerRows, Vec<u16>, Result<(), Reported>) {
        let mut rctx = SpRcontext::new(thd, self, Some(rows));
        let saved = rctx.enter(thd);
        let mut protocol = crate::sp::protocol_of_nobody(thd);
        let table = rctx
            .frame
            .trigger
            .as_ref()
            .expect("it is a trigger")
            .0
            .table_name
            .clone();
        let result = self.set_security_ctx_of_trigger(thd, &table).and_then(|security_ctx| {
            let result = self.execute(thd, &mut protocol, &mut rctx, false);
            if let Some(saved) = security_ctx {
                thd.restore_security_ctx(saved);
            }
            result
        });
        thd.sp_runtime_ctx = saved;
        let frame = std::rc::Rc::into_inner(rctx.frame).expect("the program has ended");
        let rows = frame.trigger.expect("it is a trigger");
        (rows, frame.columns_set.into_inner(), result)
    }
}

/// An argument of `CALL`: where the value of an OUT parameter goes (`Settable_routine_parameter`).
#[derive(Debug)]
pub enum Argument {
    Expression,
    SpVariable(u32),
    UserVariable(Box<[u8]>),
    /// `NEW.x`
    TriggerField(Box<[u8]>),
    /// The parameter of a prepared statement with this number
    Param(u32),
}

/// The value of a variable of the program that runs, as a constant.
pub fn variable_value(thd: &mut Thd, offset: u32) -> Result<Item, Reported> {
    let mut items = Items::default();
    let item = items.add(Item {
        base: Default::default(),
        kind: ItemKind::SpLocal {
            name: Box::default(),
            offset,
        },
    });
    let frame = SpFrame::of(thd).expect("a stored program runs");
    items[item]
        .base
        .set_field_properties(&frame.share.fields[offset as usize]);
    items[item].base.fixed = true;
    let value = EvalContext {
        thd,
        items: &items,
        tables: &mut OpenTables::default(),
        services: &NoServices,
    }
    .val_native(item)?;
    Ok(constant_like(value, &items[item].base))
}

/// `Item_trigger_field::set_value`, of a program that runs or of the one that called it.
pub fn set_trigger_field(thd: &mut Thd, frame: &SpFrame, name: &[u8], value: Item) -> Result<(), Reported> {
    let (share, rows) = frame.trigger.as_ref().expect("only a trigger has NEW");
    let same = |f: &&::handler::Field| query::same_name(f.field_name.as_bytes(), name);
    let Some(field) = share.fields.iter().find(same) else {
        return Err(thd.my_error(ER_BAD_FIELD_ERROR, &[name.into(), "NEW".into()]));
    };
    let mut items = Items::default();
    let item = items.add(value);
    EvalContext {
        thd,
        items: &items,
        tables: &mut OpenTables::default(),
        services: &NoServices,
    }
    .set_trigger_field(item, field, rows)
}

/// `Item_func_get_user_var::set_value`
pub fn set_user_variable(thd: &mut Thd, name: &[u8], value: Item) -> Result<(), Reported> {
    let mut items = Items::default();
    let value = items.add(value);
    let function = ItemFuncSetUserVar::new(name);
    let update = {
        let mut cx = EvalContext {
            thd,
            items: &items,
            tables: &mut OpenTables::default(),
            services: &NoServices,
        };
        function.check(&mut cx, &[value])?
    };
    update.update(thd)
}

/// The end of what was no statement of its own (`sp_lex_instr::reset_lex_and_exec_core`): an expression with tables, a cursor, the
/// arguments of CALL. Its tables are closed.
pub fn release_locks(thd: &mut Thd) {
    let _ = crate::transaction::after_statement(thd, false, Ok(()));
}
