// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_gtid_func.h, sql/item_gtid_func.cc.

//! `GTID_SUBSET`, `GTID_SUBTRACT`, `WAIT_FOR_EXECUTED_GTID_SET`

use crate::*;
use binlog::gtid_mode;
use binlog::rpl_gtid_state::wait_for_gtid_set;
use binlog_event::gtid::{GtidSet, OwnedGtid, UUID_TEXT_LENGTH};
use binlog_event::gtid_strconv::decode_gtid_set;
use errors::*;
use handler::FieldType;
use session::{Reported, Thd};
use std::sync::OnceLock;

/// Both arguments; `None` when one is NULL.
fn two_sets(cx: &mut EvalContext, args: &[ItemId]) -> Val<Result<[GtidSet; 2], Reported>> {
    let (mut a, mut b) = (Buf::new(), Buf::new());
    if cx.val_str(args[0], &mut a)?.is_none() || cx.val_str(args[1], &mut b)?.is_none() {
        return Ok(None);
    }
    let read = |thd: &mut Thd, text: &[u8]| {
        decode_gtid_set(text).map_err(|why| thd.my_error(ER_MALFORMED_GTID_SET_SPECIFICATION, &[(&why).into()]))
    };
    let first = read(cx.thd, a.as_bytes());
    Ok(Some(first.and_then(|first| Ok([first, read(cx.thd, b.as_bytes())?]))))
}

#[derive(Clone)]
pub struct ItemFuncGtidSubset;

impl FuncImpl for ItemFuncGtidSubset {
    fn func_name(&self) -> &'static str {
        "gtid_subset"
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn is_bool_func(&self) -> bool {
        true
    }
    fn resolve_type(&mut self, cx: &mut ResolveContext, _: &mut ItemBase, args: &mut [ItemId]) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Varchar)
    }
    fn int_op(&self, cx: &mut EvalContext, _: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let Some(sets) = two_sets(cx, args)? else {
            return Ok(None);
        };
        let [a, b] = sets?;
        Ok(Some(a.is_subset(&b).into()))
    }
}

#[derive(Clone)]
pub struct ItemFuncGtidSubtract;

impl FuncImpl for ItemFuncGtidSubtract {
    fn func_name(&self) -> &'static str {
        "gtid_subtract"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    fn init(&mut self, me: &mut ItemBase) {
        me.collation.repertoire = MY_REPERTOIRE_ASCII;
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Varchar)?;
        me.collation = DTCollation {
            collation: cx.default_charset(),
            derivation: Derivation::Coercible,
            repertoire: MY_REPERTOIRE_ASCII,
        };
        let length = |i: usize| cx.base(args[i]).max_length as u64;
        // A second argument shorter than a UUID wraps around there, and the result is a LONGTEXT.
        let more = length(1).wrapping_sub(UUID_TEXT_LENGTH as u64).wrapping_mul(5) / 2;
        me.set_data_type_string(length(0).wrapping_add(more));
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let Some(sets) = two_sets(cx, args)? else {
            return Ok(None);
        };
        let [mut a, b] = sets?;
        a.remove_gtid_set(&b);
        out.copy_from(a.to_string().as_bytes(), me.collation.collation);
        cx.ascii_result(me, out);
        Ok(Some(()))
    }
}

#[derive(Clone)]
pub struct ItemWaitForExecutedGtidSet;

impl FuncImpl for ItemWaitForExecutedGtidSet {
    fn func_name(&self) -> &'static str {
        "wait_for_executed_gtid_set"
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn null_on_null(&self) -> bool {
        false
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(&args[..1], FieldType::Varchar)?;
        cx.param_type_is_default(&args[1..], FieldType::Double)?;
        me.nullable = true;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let mut text = Buf::new();
        if cx.val_str(args[0], &mut text)?.is_none() {
            return Err(cx.thd.my_error(ER_MALFORMED_GTID_SET_SPECIFICATION, &["NULL".into()]));
        }
        let mut timeout = 0.0;
        if let Some(&arg) = args.get(1) {
            timeout = match cx.val_real(arg)? {
                Some(timeout) if timeout >= 0.0 => timeout,
                _ => {
                    return Err(cx
                        .thd
                        .my_error(ER_WRONG_ARGUMENTS, &["WAIT_FOR_EXECUTED_GTID_SET.".into()]));
                }
            };
        }
        // It would wait for itself.
        if cx.thd.is_slave_thread() {
            return Ok(None);
        }
        if gtid_mode::get() == gtid_mode::OFF {
            return Err(cx
                .thd
                .my_error(ER_GTID_MODE_OFF, &["use WAIT_FOR_EXECUTED_GTID_SET".into()]));
        }
        let Ok(set) = GtidSet::parse(text.as_bytes()) else {
            return Err(cx
                .thd
                .my_error(ER_MALFORMED_GTID_SET_SPECIFICATION, &[text.as_bytes().into()]));
        };
        if let OwnedGtid::Gtid(own) = &cx.thd.owned_gtid
            && set.set.contains_gtid(&own.tsid, own.gno)
        {
            let own = own.to_string();
            let args = [(&own).into()];
            return Err(cx
                .thd
                .my_error(ER_CANT_WAIT_FOR_EXECUTED_GTID_SET_WHILE_OWNING_A_GTID, &args));
        }
        wait_for_gtid_set(cx.thd, &set.set, timeout, true).map(|late| Some(late.into()))
    }
}
/// The place in the log of the source, the time in seconds (0: for ever) and the channel; `None` is NULL.
pub type WaitForPos = fn(&mut Thd, (&[u8], i64), f64, Option<&[u8]>) -> Option<i64>;

/// `Relay_log_info::wait_for_pos`, brought at the start by who has the channels
pub static WAIT_FOR_POS: OnceLock<WaitForPos> = OnceLock::new();

/// `SOURCE_POS_WAIT(log, position, timeout, channel)`
#[derive(Clone)]
pub struct ItemSourcePosWait;

impl FuncImpl for ItemSourcePosWait {
    fn func_name(&self) -> &'static str {
        "source_pos_wait"
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn null_on_null(&self) -> bool {
        false
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(&args[..1], FieldType::Varchar)?;
        cx.param_type_is_default(&args[1..2], FieldType::Longlong)?;
        if args.len() > 2 {
            cx.param_type_is_default(&args[2..3], FieldType::Double)?;
            cx.param_type_is_default(&args[3..], FieldType::Varchar)?;
        }
        me.nullable = true;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let (mut log, mut channel) = (Buf::new(), Buf::new());
        if cx.val_str(args[0], &mut log)?.is_none() || log.as_bytes().is_empty() || cx.thd.is_slave_thread() {
            return Ok(None);
        }
        let pos = cx.val_int(args[1])?.unwrap_or(0);
        let mut timeout = 0.0;
        if let Some(&arg) = args.get(2) {
            timeout = match cx.val_real(arg)? {
                Some(timeout) if timeout >= 0.0 => timeout,
                _ => return Err(cx.thd.my_error(ER_WRONG_ARGUMENTS, &["SOURCE_POS_WAIT.".into()])),
            };
        }
        let channel = match args.get(3) {
            Some(&arg) => cx.val_str(arg, &mut channel)?.map(|()| channel.as_bytes()),
            None => None,
        };
        let waited = WAIT_FOR_POS
            .get()
            .and_then(|wait| wait(cx.thd, (log.as_bytes(), pos), timeout, channel));
        cx.thd.check_killed()?;
        Ok(waited)
    }
}
