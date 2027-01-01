// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_prepare.cc (insert_parameters, insert_parameters_from_vars), sql/item.cc (Item_param::query_val_str), sql/sp_instr.cc
// (subst_spvars), sql/sp.cc (sp_get_item_value), sql/sql_string.cc, mysys/charset.cc (escape_string_for_mysql).

//! The text of a statement with values in place of its parameters and of the variables of the program around it: what the logs and the other sessions see.

use crate::decide_logging_format::BINLOG_FORMAT_ROW;
use binlog::session_log;
use handler::FieldType;
use item::{CachedValue, EvalContext, Item, Items, NoServices, OpenTables, SpFrame};
use query::{Lex, ParamValue};
use session::sql_mode::MODE_NO_BACKSLASH_ESCAPES;
use session::{Reported, Slot, Thd};
use std::sync::Arc;
use strings::{CharsetInfo, SqlString};

/// Where the text of the statement begins in that of its stored program
#[derive(Default)]
pub struct StatementStart(pub Option<u32>);

impl Slot for StatementStart {}

/// Character sets in which the second byte of a character can be a backslash: `escape_with_backslash_is_dangerous`
fn is_backslash_dangerous(cs: &CharsetInfo) -> bool {
    ["big5", "cp932", "gbk", "sjis", "gb18030"].contains(&cs.csname)
}

/// `append_query_string`
fn append_query_string(thd: &Thd, cs: &CharsetInfo, text: &[u8], out: &mut Vec<u8>) {
    if is_backslash_dangerous(cs) {
        out.extend(b"0x");
        text.iter().for_each(|b| out.extend(format!("{b:02X}").bytes()));
        if text.is_empty() {
            out.truncate(out.len() - 2);
            out.extend(b"''");
        }
        return;
    }
    let backslash = thd.variables.sql_mode & MODE_NO_BACKSLASH_ESCAPES == 0;
    out.push(b'\'');
    let mut rest = text;
    while let Some((&c, after)) = rest.split_first() {
        let many = cs.ismbchar(rest);
        if many > 1 {
            out.extend_from_slice(&rest[..many]);
            rest = &rest[many..];
            continue;
        }
        rest = after;
        let escaped = match c {
            b'\'' if !backslash => b'\'',
            _ if !backslash => 0,
            0 => b'0',
            b'\n' => b'n',
            b'\r' => b'r',
            0x1A => b'Z',
            b'\\' | b'\'' | b'"' => c,
            _ => 0,
        };
        match escaped {
            0 => out.push(c),
            b'\'' if !backslash => out.extend(b"''"),
            escaped => out.extend([b'\\', escaped]),
        }
    }
    out.push(b'\'');
}

/// `Item_param::query_val_str`
fn append_param(thd: &mut Thd, param: &ParamValue, out: &mut Vec<u8>) -> Result<(), Reported> {
    match &param.value {
        CachedValue::Null => out.extend(b"NULL"),
        CachedValue::Int(n) if param.unsigned => out.extend((*n as u64).to_string().bytes()),
        CachedValue::Int(n) => out.extend(n.to_string().bytes()),
        CachedValue::String(text) => {
            let client = thd.variables.character_set_client.get().unwrap_or(text.charset());
            append_query_string(thd, client, text.as_bytes(), out);
        }
        value => {
            let (mut items, mut text) = (Items::default(), SqlString::default());
            let id = items.add(Item::param(0));
            items[id].bind_param(value, param.unsigned);
            let mut cx = EvalContext {
                thd,
                items: &items,
                tables: &mut OpenTables::default(),
                services: &NoServices,
            };
            cx.val_str(id, &mut text)?;
            let is_number = matches!(value, CachedValue::Real(_) | CachedValue::Decimal(_));
            let quote: &[u8] = if is_number { b"" } else { b"'" };
            out.extend([quote, text.as_bytes(), quote].concat());
        }
    }
    Ok(())
}

/// `insert_parameters`: the text of a prepared statement with the values of this execution; `positions` are where each `?` stands.
pub fn with_params(
    thd: &mut Thd,
    text: &Arc<[u8]>,
    positions: &[u32],
    params: &[ParamValue],
) -> Result<Arc<[u8]>, Reported> {
    if params.is_empty() || positions.len() != params.len() {
        return Ok(text.clone());
    }
    let (mut out, mut from) = (Vec::with_capacity(text.len() + 32 * params.len()), 0);
    for (&at, param) in positions.iter().zip(params) {
        out.extend_from_slice(&text[from..at as usize]);
        append_param(thd, param, &mut out)?;
        from = at as usize + 1;
    }
    out.extend_from_slice(&text[from..]);
    Ok(out.into())
}

/// `sp_get_item_value`, of a variable of the program that runs
fn append_variable(thd: &mut Thd, frame: &SpFrame, offset: u32, out: &mut Vec<u8>) -> Result<(), Reported> {
    let (field, row) = (&frame.share.fields[offset as usize], frame.variables.borrow());
    if field.is_null(&row) {
        out.extend(b"NULL");
        return Ok(());
    }
    let mut text = SqlString::default();
    field.val_str_into(thd, &row, &mut text)?;
    if field.is_num() && field.field_type() != FieldType::Bit {
        out.extend_from_slice(text.as_bytes());
        return Ok(());
    }
    let client = thd.variables.character_set_client.get().unwrap_or(text.charset());
    out.extend(format!("_{}", text.charset().csname).bytes());
    out.extend(if is_backslash_dangerous(client) { &b" "[..] } else { b"" });
    append_query_string(thd, client, text.as_bytes(), out);
    out.extend(format!(" COLLATE '{}'", text.charset().m_coll_name).bytes());
    Ok(())
}

/// `subst_spvars`: each variable of the program becomes its value, with its name beside it. Nobody but the binary log asks for it.
pub fn subst_spvars(thd: &mut Thd, lex: &mut Lex) -> Result<(), Reported> {
    let mut uses = std::mem::take(&mut lex.sp_variable_uses);
    let text_is_logged = thd.variables.binlog_format != BINLOG_FORMAT_ROW || thd.variables.binlog_rows_query_log_events;
    if uses.is_empty() || thd.in_sub_stmt != 0 || !text_is_logged || !session_log::logs(thd) {
        return Ok(());
    }
    let (start, query) = (thd.slot::<StatementStart>().0, thd.query().cloned());
    let (Some(start), Some(query), Some(frame)) = (start, query, SpFrame::of(thd)) else {
        return Ok(());
    };
    uses.sort_by_key(|u| u.start);
    let (mut out, mut from) = (Vec::with_capacity(query.len() + 32 * uses.len()), 0);
    for u in uses {
        // A view or a default has a text of its own.
        let (Some(at), Some(end)) = (u.start.checked_sub(start), u.end.checked_sub(start)) else {
            continue;
        };
        let (at, end) = (at as usize, end as usize);
        if at < from || end > query.len() {
            continue;
        }
        out.extend_from_slice(&query[from..at]);
        from = end;
        if u.is_limit {
            append_variable(thd, &frame, u.offset, &mut out)?;
            continue;
        }
        out.extend([b" NAME_CONST('", &u.name[..], b"',"].concat());
        append_variable(thd, &frame, u.offset, &mut out)?;
        out.push(b')');
    }
    out.extend_from_slice(&query[from..]);
    thd.set_query(Some(out.into()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_in_quotes() {
        let mut thd = Thd::new(1);
        let quoted = |thd: &Thd, cs: &CharsetInfo, text: &[u8]| {
            let mut out = Vec::new();
            append_query_string(thd, cs, text, &mut out);
            String::from_utf8(out).unwrap()
        };
        let utf8 = strings::my_charset_utf8mb4_0900_ai_ci;
        let text = "a'\"\\\0\n\r\u{1a}\u{e9}".as_bytes();
        assert_eq!(quoted(&thd, utf8, text), "'a\\'\\\"\\\\\\0\\n\\r\\Z\u{e9}'");
        thd.variables.sql_mode |= MODE_NO_BACKSLASH_ESCAPES;
        assert_eq!(quoted(&thd, utf8, b"a'\\b"), "'a''\\b'");
        let gbk = session::charset::get_charset_by_csname(b"gbk").unwrap();
        assert_eq!(quoted(&thd, gbk, b"a'"), "0x6127");
        assert_eq!(quoted(&thd, gbk, b""), "''");
    }
}
