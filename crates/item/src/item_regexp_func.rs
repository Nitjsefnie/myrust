// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_regexp_func.h, sql/item_regexp_func.cc, sql/regexp/regexp_facade.cc.

//! `REGEXP_LIKE()` and its kin.

use crate::regexp_engine::*;
use crate::*;
use handler::FieldType;
use session::{Reported, Severity, Thd};
use std::cell::RefCell;
use strings::{CharsetInfo, MY_CS_BINSORT, MY_CS_CSSORT, my_charset_latin1};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegexpKind {
    Like,
    Instr,
    Replace,
    Substr,
}

/// `Item_func_regexp` and its subclasses.
#[derive(Clone)]
pub struct ItemFuncRegexp {
    kind: RegexpKind,
    /// The pattern as it was compiled last, with its flags.
    compiled: RefCell<Option<(u32, Regexp)>>,
}

/// `is_binary_string`
fn is_binary_string(cx: &ResolveContext, id: ItemId) -> bool {
    let item = &cx.items[id];
    item.base.data_type == FieldType::Varchar
        && !matches!(item.kind, ItemKind::Param(_) | ItemKind::Null)
        && cx.items.charset_for_protocol(id) == my_charset_bin
}

/// `is_binary_compatible`
fn is_binary_compatible(cx: &ResolveContext, id: ItemId) -> bool {
    !matches!(
        cx.items[id].base.data_type,
        FieldType::Blob | FieldType::String | FieldType::Varchar
    ) || cx.items.charset_for_protocol(id) == my_charset_bin
}

impl ItemFuncRegexp {
    pub fn new(kind: RegexpKind) -> ItemFuncRegexp {
        ItemFuncRegexp {
            kind,
            compiled: RefCell::new(None),
        }
    }

    /// The places of the arguments behind the pattern: position (occurrence follows), return option, match parameter.
    fn places(&self) -> (usize, Option<usize>, usize) {
        match self.kind {
            RegexpKind::Like => (usize::MAX - 1, None, 2),
            RegexpKind::Instr => (2, Some(4), 5),
            RegexpKind::Replace => (3, None, 5),
            RegexpKind::Substr => (2, None, 4),
        }
    }

    fn wrong_arguments(&self, cx: &mut EvalContext, what: &str) -> Reported {
        cx.thd.my_error(errors::ER_WRONG_ARGUMENTS, &[what.into()])
    }

    fn raise(cx: &mut EvalContext, error: RegexpError) -> Reported {
        let RegexpError(code, line, offset) = error;
        let args = [line.into(), offset.into()];
        cx.thd.my_error(
            code,
            if code == errors::ER_REGEXP_RULE_SYNTAX {
                &args
            } else {
                &[]
            },
        )
    }

    /// `EvalExprToCharset`: the characters of a string, without the first `skip`.
    fn characters(cx: &mut EvalContext, id: ItemId, skip: usize) -> Val<Vec<u32>> {
        let mut text = Buf::new();
        if cx.val_str(id, &mut text)?.is_none() {
            return Ok(None);
        }
        let mut cs = text.charset();
        if text.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let start = cs.charpos(text.as_bytes(), skip);
        if start >= text.len() {
            return Err(cx.thd.my_error(errors::ER_REGEXP_INDEX_OUTOFBOUNDS_ERROR, &[]));
        }
        if cs == my_charset_bin {
            cs = my_charset_latin1;
        }
        let mut rest = &text.as_bytes()[start..];
        let mut out = Vec::with_capacity(rest.len());
        while !rest.is_empty() {
            let (length, wc) = cs.mb_wc(rest);
            if length <= 0 {
                let value = SqlString::from_bytes(rest, cs);
                let utf16 = strings::find_primary(b"utf16").expect("it is compiled in");
                return Err(cx.report_conversion_error(&value, utf16));
            }
            out.push(wc);
            rest = &rest[length as usize..];
        }
        Ok(Some(out))
    }

    /// `AssignResult`
    fn assign(me: &ItemBase, characters: &[u32], out: &mut SqlString) {
        let cs = me.collation.collation;
        let to: &'static CharsetInfo = if cs == my_charset_bin { my_charset_latin1 } else { cs };
        out.copy_from(b"", cs);
        for &wc in characters {
            let mut bytes = [0; 8];
            let length = to.wc_mb(wc, &mut bytes);
            out.append(if length > 0 { &bytes[..length as usize] } else { b"?" });
        }
    }

    fn limits(cx: &EvalContext) -> Limits {
        let _ = cx;
        Limits {
            time: session::GLOBAL.regexp_time_limit.get() as i64,
            stack: session::GLOBAL.regexp_stack_limit.get() as i64,
        }
    }

    /// `check_icu_status` of a search that did not fail.
    fn check_status(thd: &mut Thd, regexp: &Regexp) {
        if regexp.used_default_locale() {
            thd.push_warning(Severity::Note, errors::ER_WARN_REGEXP_USING_DEFAULT, &[]);
        }
    }

    /// `set_pattern`: `None` where the pattern or the match parameter is NULL.
    fn set_pattern(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<()> {
        let is_case_sensitive = me.collation.collation.state & (MY_CS_CSSORT | MY_CS_BINSORT) != 0;
        let mut flags = if is_case_sensitive { 0 } else { UREGEX_CASE_INSENSITIVE };
        if let Some(&arg) = args.get(self.places().2) {
            let mut options = Buf::new();
            if cx.val_str(arg, &mut options)?.is_none() {
                return Ok(None);
            }
            for &option in options.as_bytes() {
                match option {
                    b'c' => flags &= !UREGEX_CASE_INSENSITIVE,
                    b'i' => flags |= UREGEX_CASE_INSENSITIVE,
                    b'm' => flags |= UREGEX_MULTILINE,
                    b'n' => flags |= UREGEX_DOTALL,
                    b'u' => flags |= UREGEX_UNIX_LINES,
                    _ => return Err(self.wrong_arguments(cx, self.func_name())),
                }
            }
        }
        let is_const = cx.items[args[1]].base.const_for_execution();
        if is_const && let Some((known, regexp)) = &*self.compiled.borrow() {
            // `Regexp_engine::flags` looks at the status that the last search left.
            ItemFuncRegexp::check_status(cx.thd, regexp);
            if *known == flags {
                return Ok(Some(()));
            }
        }
        *self.compiled.borrow_mut() = None;
        let Some(pattern) = ItemFuncRegexp::characters(cx, args[1], 0)? else {
            return Ok(None);
        };
        if pattern.is_empty() {
            return Err(cx.thd.my_error(errors::ER_REGEXP_ILLEGAL_ARGUMENT, &[]));
        }
        let regexp = Regexp::new(&pattern, flags).map_err(|e| ItemFuncRegexp::raise(cx, e))?;
        *self.compiled.borrow_mut() = Some((flags, regexp));
        Ok(Some(()))
    }

    /// An integer argument, or what holds where it is not given.
    fn option(cx: &mut EvalContext, args: &[ItemId], place: Option<usize>, default: i64) -> Val<i64> {
        match place.and_then(|p| args.get(p)) {
            Some(&arg) => cx.val_int(arg),
            None => Ok(Some(default)),
        }
    }
}

impl FuncImpl for ItemFuncRegexp {
    fn func_name(&self) -> &'static str {
        match self.kind {
            RegexpKind::Like => "regexp_like",
            RegexpKind::Instr => "regexp_instr",
            RegexpKind::Replace => "regexp_replace",
            RegexpKind::Substr => "regexp_substr",
        }
    }
    fn base(&self) -> Base {
        if matches!(self.kind, RegexpKind::Like | RegexpKind::Instr) {
            Base::Int
        } else {
            Base::Str
        }
    }
    crate::func_boilerplate!();
    fn is_bool_func(&self) -> bool {
        self.kind == RegexpKind::Like
    }
    fn nullable_in_strict_mode(&self) -> bool {
        false
    }
    fn init(&mut self, me: &mut ItemBase) {
        if self.kind == RegexpKind::Like {
            me.set_data_type_bool();
        }
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(&args[..2], FieldType::Varchar)?;
        let mismatch = |cx: &mut ResolveContext, a: &'static CharsetInfo, b: &'static CharsetInfo, name: &str| {
            let args = [a.m_coll_name.into(), b.m_coll_name.into(), name.into()];
            Err(cx.thd.my_error(errors::ER_CHARACTER_SET_MISMATCH, &args))
        };
        let [subject, pattern] = [args[0], args[1]].map(|a| cx.items.charset_for_protocol(a));
        if is_binary_string(cx, args[0]) && !is_binary_compatible(cx, args[1])
            || is_binary_string(cx, args[1]) && !is_binary_compatible(cx, args[0])
        {
            return mismatch(cx, subject, pattern, self.func_name());
        }
        me.collation = cx.agg_for_comparison(self.func_name(), &mut args[..2])?;
        if self.kind == RegexpKind::Replace {
            cx.param_type_is_default(&args[2..3], FieldType::Varchar)?;
            let is_wrong = (is_binary_string(cx, args[0]) || is_binary_string(cx, args[1]))
                && !is_binary_compatible(cx, args[2])
                || is_binary_string(cx, args[2])
                    && !(is_binary_compatible(cx, args[0]) && is_binary_compatible(cx, args[1]));
            if is_wrong {
                let replacement = cx.items.charset_for_protocol(args[2]);
                return mismatch(cx, me.collation.collation, replacement, self.func_name());
            }
        }
        let (position, retopt, parameter) = self.places();
        // `param_type_is_rejected`: what resolving looks at
        let known = retopt.unwrap_or(parameter).min(args.len());
        cx.param_type_is_default(&args[position.min(known)..known], FieldType::Longlong)?;
        if args[known..]
            .iter()
            .any(|&a| cx.base(a).data_type == FieldType::Invalid)
        {
            return Err(cx.thd.my_error(errors::ER_INVALID_PARAMETER_USE, &["?".into()]));
        }
        match self.kind {
            RegexpKind::Replace => {
                me.set_data_type_string(MAX_BLOB_WIDTH as u64);
                me.nullable |= cx.thd.is_strict_mode();
            }
            RegexpKind::Substr => {
                me.set_data_type_string_32(cx.base(args[0]).max_char_length());
                me.nullable = true;
            }
            _ => {}
        }
        if let Some(&arg) = retopt.and_then(|r| args.get(r))
            && cx.may_evaluate_const(arg)
            && !matches!(cx.eval_const(&[arg], |cx| cx.val_int(arg))?, None | Some(0 | 1))
        {
            return Err(self.wrong_arguments(&mut cx.eval(), "regexp_instr: return_option must be 1 or 0."));
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let (position, retopt, _) = self.places();
        let start = ItemFuncRegexp::option(cx, args, Some(position), 1)?;
        let occurrence = ItemFuncRegexp::option(cx, args, Some(position + 1), 1)?;
        let retopt = ItemFuncRegexp::option(cx, args, retopt, 0)?;
        if !matches!(retopt, None | Some(0 | 1)) {
            return Err(self.wrong_arguments(cx, "regexp_instr: return_option must be 1 or 0."));
        }
        let (Some(()), Some(start), Some(occurrence), Some(retopt)) =
            (self.set_pattern(cx, me, args)?, start, occurrence, retopt)
        else {
            return Ok(None);
        };
        let Some(subject) = ItemFuncRegexp::characters(cx, args[0], (start - 1) as usize)? else {
            return Ok(None);
        };
        let compiled = self.compiled.borrow();
        let (_, regexp) = compiled.as_ref().expect("it was just compiled");
        let found = regexp.find(&subject, 0, occurrence, ItemFuncRegexp::limits(cx));
        let found = found.map_err(|e| ItemFuncRegexp::raise(cx, e))?;
        ItemFuncRegexp::check_status(cx.thd, regexp);
        if self.kind == RegexpKind::Like {
            return Ok(Some(found.is_some() as i64));
        }
        let place = found.and_then(|groups| groups[(retopt == 1) as usize]);
        Ok(Some(place.map_or(0, |place| place as i64 + start)))
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let (position, _, _) = self.places();
        let is_replace = self.kind == RegexpKind::Replace;
        let start = ItemFuncRegexp::option(cx, args, Some(position), 1)?;
        let occurrence = ItemFuncRegexp::option(cx, args, Some(position + 1), if is_replace { 0 } else { 1 })?;
        let (Some(()), Some(start), Some(occurrence)) = (self.set_pattern(cx, me, args)?, start, occurrence) else {
            return Ok(None);
        };
        if start < 1 {
            let args = [self.func_name().into()];
            return Err(cx.thd.my_error(errors::ER_WRONG_PARAMETERS_TO_NATIVE_FCT, &args));
        }
        let replacement = match is_replace {
            true => match ItemFuncRegexp::characters(cx, args[2], 0)? {
                Some(replacement) => replacement,
                None => return Ok(None),
            },
            false => Vec::new(),
        };
        let Some(subject) = ItemFuncRegexp::characters(cx, args[0], 0)? else {
            return Ok(None);
        };
        let start = start as usize - 1;
        if start > subject.len() {
            return Err(cx.thd.my_error(errors::ER_REGEXP_INDEX_OUTOFBOUNDS_ERROR, &[]));
        }
        let compiled = self.compiled.borrow();
        let (_, regexp) = compiled.as_ref().expect("it was just compiled");
        let limits = ItemFuncRegexp::limits(cx);
        if is_replace {
            let made = regexp.replace(&subject, &replacement, start, occurrence, limits);
            let made = made.map_err(|e| ItemFuncRegexp::raise(cx, e))?;
            ItemFuncRegexp::check_status(cx.thd, regexp);
            ItemFuncRegexp::assign(me, &made, out);
            return Ok(Some(()));
        }
        let found = regexp.find(&subject, start, occurrence, limits);
        let found = found.map_err(|e| ItemFuncRegexp::raise(cx, e))?;
        // `Matches`, then `CheckError`
        ItemFuncRegexp::check_status(cx.thd, regexp);
        ItemFuncRegexp::check_status(cx.thd, regexp);
        Ok(found.and_then(|groups| {
            let (start, end) = (groups[0]?, groups[1]?);
            ItemFuncRegexp::assign(me, &subject[start..end], out);
            Some(())
        }))
    }
    fn cleanup(&self) {
        *self.compiled.borrow_mut() = None;
    }
}
