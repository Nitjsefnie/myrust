// Copyright (c) 2023, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, vector-common/vector_conversion.cc, sql/item_strfunc.cc and sql/item_func.h (Item_func_to_vector, Item_func_from_vector,
// Item_func_vector_dim).

//! Vectors from text and back: floats of four bytes each, one after the other.

use crate::*;
use errors::*;
use handler::{FieldType, ItemResult, VECTOR_MAX_DIMENSIONS, VECTOR_PRECISION};
use session::{Reported, Thd};
use strings::{SqlString, my_charset_bin, my_charset_latin1, my_charset_utf8mb4_bin};

/// `Item_func_from_vector::per_value_chars`
const PER_VALUE_CHARS: u32 = 16;

fn skip_space(text: &[u8]) -> &[u8] {
    let is_space = |c: &u8| matches!(c, b' ' | 9..=13);
    &text[text.iter().take_while(|c| is_space(c)).count()..]
}

/// `strtof`: the number at the begin of a text, and what follows it. `None`: there is none, or it does not fit.
/// shortcut: hexadecimal numbers, which the C function takes, are refused; add them when somebody writes a vector so.
fn read_float(text: &[u8]) -> Option<(f32, &[u8])> {
    let text = skip_space(text);
    let digits = |from: usize| text[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    let mut end = usize::from(matches!(text.first(), Some(b'+' | b'-')));
    let whole = digits(end);
    end += whole;
    let mut fraction = 0;
    if text.get(end) == Some(&b'.') {
        fraction = digits(end + 1);
        end += if whole + fraction > 0 { 1 + fraction } else { 0 };
    }
    if whole + fraction == 0 {
        return None;
    }
    let mantissa = &text[..end];
    if matches!(text.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(text.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits(end + 1 + sign);
        end += if exponent > 0 { 1 + sign + exponent } else { 0 };
    }
    let value: f32 = std::str::from_utf8(&text[..end]).ok()?.parse().ok()?;
    let is_zero = !mantissa.iter().any(|c| matches!(c, b'1'..=b'9'));
    let fits = value.is_finite() && (is_zero || value.abs() >= f32::MIN_POSITIVE);
    fits.then_some((value, &text[end..]))
}

/// `from_string_to_vector`; the error is the number of values that were read before it.
fn from_string_to_vector(text: &[u8], out: &mut Vec<u8>) -> Result<(), u32> {
    let mut rest = skip_space(text).strip_prefix(b"[").ok_or(0u32)?;
    let mut dimensions = 0;
    loop {
        let Some((value, after)) = read_float(rest).filter(|_| dimensions < VECTOR_MAX_DIMENSIONS) else {
            return Err(dimensions);
        };
        out.extend(value.to_le_bytes());
        match skip_space(after).split_first() {
            Some((b',', after)) => (rest, dimensions) = (after, dimensions + 1),
            Some((b']', after)) => return if skip_space(after).is_empty() { Ok(()) } else { Err(0) },
            _ => return Err(dimensions),
        }
    }
}

/// `printf("%.5e")`
fn put_float(out: &mut Vec<u8>, value: f32) {
    let text = match value {
        v if v.is_nan() => if v.is_sign_negative() { "-nan" } else { "nan" }.to_owned(),
        v if v.is_infinite() => if v > 0.0 { "inf" } else { "-inf" }.to_owned(),
        v => {
            let text = format!("{:.5e}", f64::from(v));
            let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
            let sign = if exponent.starts_with('-') { '-' } else { '+' };
            format!("{mantissa}e{sign}{:0>2}", exponent.trim_start_matches('-'))
        }
    };
    out.extend(text.as_bytes());
}

fn cannot_convert(thd: &mut Thd, text: &[u8]) -> Reported {
    // The message takes a C string.
    let shown = text.split(|&c| c == 0).next().unwrap_or_default();
    thd.my_error(ER_TO_VECTOR_CONVERSION, &[shown.into()])
}

/// It is too long to be shown whole.
fn out_of_range(thd: &mut Thd, text: &[u8], func: &str) -> Reported {
    let shown = [&text[..text.len().min(32)], b"... "].concat();
    thd.my_error(ER_DATA_OUT_OF_RANGE, &[(&shown).into(), func.into()])
}

/// A VECTOR, or bytes that may be one
fn check_vector_arg(cx: &mut ResolveContext, arg: ItemId, func: &str) -> Result<(), Reported> {
    cx.param_type_is_default(&[arg], FieldType::Vector)?;
    let base = cx.base(arg);
    let is_bytes = cx.result_type(arg) == ItemResult::String && std::ptr::eq(base.collation.collation, my_charset_bin);
    match base.data_type == FieldType::Vector || is_bytes {
        true => Ok(()),
        false => Err(cx.thd.my_error(ER_WRONG_ARGUMENTS, &[func.into()])),
    }
}

/// `TO_VECTOR`, `STRING_TO_VECTOR`
#[derive(Clone)]
pub struct ItemFuncToVector;

impl FuncImpl for ItemFuncToVector {
    fn func_name(&self) -> &'static str {
        "to_vector"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Varchar)?;
        if cx.result_type(args[0]) != ItemResult::String
            || matches!(cx.base(args[0]).data_type, FieldType::Json | FieldType::Geometry)
        {
            return Err(cx.thd.my_error(ER_WRONG_ARGUMENTS, &[self.func_name().into()]));
        }
        me.set_data_type_vector(VECTOR_MAX_DIMENSIONS * VECTOR_PRECISION);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut buf = Buf::new();
        if cx.val_str(args[0], &mut buf)?.is_none() {
            return Ok(None);
        }
        let mut text = SqlString::default();
        let lost = match buf.charset().is_ascii_based() {
            true => 0,
            false => text.copy_converted(buf.as_bytes(), buf.charset(), my_charset_utf8mb4_bin),
        };
        let source = if buf.charset().is_ascii_based() { &*buf } else { &text };
        out.copy_from(b"", my_charset_bin);
        let read = match lost {
            0 => from_string_to_vector(source.as_bytes(), out.as_mut_vec()),
            _ => Err(0),
        };
        match read {
            Ok(()) => Ok(Some(())),
            Err(VECTOR_MAX_DIMENSIONS) => Err(out_of_range(cx.thd, buf.as_bytes(), self.func_name())),
            Err(_) => Err(cannot_convert(cx.thd, buf.as_bytes())),
        }
    }
}

/// `FROM_VECTOR`, `VECTOR_TO_STRING`
#[derive(Clone)]
pub struct ItemFuncFromVector;

impl FuncImpl for ItemFuncFromVector {
    fn func_name(&self) -> &'static str {
        "from_vector"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        check_vector_arg(cx, args[0], self.func_name())?;
        me.collation = DTCollation::new(cx.default_charset(), Derivation::Coercible);
        me.collation.repertoire = MY_REPERTOIRE_ASCII;
        me.set_data_type_string_32(VECTOR_MAX_DIMENSIONS * PER_VALUE_CHARS);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut buf = Buf::new();
        if cx.val_str(args[0], &mut buf)?.is_none() {
            return Ok(None);
        }
        let (values, rest) = buf.as_bytes().as_chunks::<4>();
        if values.is_empty() || !rest.is_empty() {
            return Err(cannot_convert(cx.thd, buf.as_bytes()));
        }
        if values.len() > VECTOR_MAX_DIMENSIONS as usize {
            return Err(out_of_range(cx.thd, buf.as_bytes(), self.func_name()));
        }
        let mut text = Vec::with_capacity(values.len() * PER_VALUE_CHARS as usize);
        for (i, value) in values.iter().enumerate() {
            text.push(if i == 0 { b'[' } else { b',' });
            put_float(&mut text, f32::from_le_bytes(*value));
        }
        text.push(b']');
        out.copy_converted(&text, my_charset_latin1, me.collation.collation);
        Ok(Some(()))
    }
}

/// `VECTOR_DIM`
#[derive(Clone)]
pub struct ItemFuncVectorDim;

impl FuncImpl for ItemFuncVectorDim {
    fn func_name(&self) -> &'static str {
        "vector_dim"
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        check_vector_arg(cx, args[0], self.func_name())?;
        me.max_length = 10;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let mut buf = Buf::new();
        if cx.val_str(args[0], &mut buf)?.is_none() {
            return Ok(None);
        }
        let precision = VECTOR_PRECISION as usize;
        match buf.len() {
            n if n > 0 && n % precision == 0 => Ok(Some((n / precision) as i64)),
            _ => Err(cannot_convert(cx.thd, buf.as_bytes())),
        }
    }
}
