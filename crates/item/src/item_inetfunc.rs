// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_inetfunc.h, sql/item_inetfunc.cc.

//! The functions of network addresses.

use crate::*;
use handler::{FieldType, ItemResult};
use session::Reported;
use std::net::{Ipv4Addr, Ipv6Addr};

/// The warning about an argument that is no address.
fn warn_wrong_value(cx: &mut EvalContext, arg: ItemId, what: &'static str, name: &'static str) -> Result<(), Reported> {
    let text = cx.items.to_text(cx.thd, arg, QT_NO_DATA_EXPANSION);
    cx.warn_checked(
        errors::ER_WRONG_VALUE_FOR_TYPE,
        &[what.into(), (&text).into(), name.into()],
    )
}

/// `INET_ATON()`
#[derive(Clone)]
pub struct ItemFuncInetAton;

/// The number of an address, whose middle parts may be missing: `1.2` is `1.0.0.2`.
fn inet_aton(text: &[u8]) -> Option<i64> {
    let (mut result, mut byte, mut dots) = (0u64, 0u64, 0);
    for &c in text {
        match c {
            b'0'..=b'9' => {
                byte = byte * 10 + (c - b'0') as u64;
                if byte > 255 {
                    return None;
                }
            }
            b'.' => {
                dots += 1;
                result = (result << 8).wrapping_add(byte);
                byte = 0;
            }
            _ => return None,
        }
    }
    if matches!(text.last(), None | Some(b'.')) || dots > 3 {
        return None;
    }
    result <<= match dots {
        1 => 16,
        2 => 8,
        _ => 0,
    };
    Some((result << 8).wrapping_add(byte) as i64)
}

impl FuncImpl for ItemFuncInetAton {
    fn func_name(&self) -> &'static str {
        "inet_aton"
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn init(&mut self, me: &mut ItemBase) {
        me.unsigned_flag = true;
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Varchar)?;
        me.nullable = true;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let mut text = Buf::new();
        if cx.val_str_ascii(args[0], &mut text)?.is_none() {
            return Ok(None);
        }
        let value = inet_aton(text.as_bytes());
        if value.is_none() {
            warn_wrong_value(cx, args[0], "string", "inet_aton")?;
        }
        Ok(value)
    }
}

/// `INET_NTOA()`
#[derive(Clone)]
pub struct ItemFuncInetNtoa;

impl FuncImpl for ItemFuncInetNtoa {
    fn func_name(&self) -> &'static str {
        "inet_ntoa"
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
        cx.param_type_is_default(args, FieldType::Longlong)?;
        let cs = cx.default_charset();
        me.set_string_in(3 * 8 + 7, cs);
        me.nullable = true;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let Some(value) = cx.val_int(args[0])? else {
            return Ok(None);
        };
        let Ok(value) = u32::try_from(value as u64) else {
            warn_wrong_value(cx, args[0], "integer", "inet_ntoa")?;
            return Ok(None);
        };
        out.copy_from(Ipv4Addr::from(value).to_string().as_bytes(), my_charset_numeric);
        cx.ascii_result(me, out);
        Ok(Some(()))
    }
}

/// `str_to_ipv4`: four parts of one to three digits.
fn str_to_ipv4(text: &[u8]) -> Option<[u8; 4]> {
    if !(7..=15).contains(&text.len()) {
        return None;
    }
    let mut bytes = [0; 4];
    let mut parts = text.split(|&c| c == b'.');
    for byte in &mut bytes {
        let part = parts
            .next()
            .filter(|p| (1..=3).contains(&p.len()) && p.iter().all(u8::is_ascii_digit))?;
        *byte = u8::try_from(part.iter().fold(0, |v, &c| v * 10 + (c - b'0') as u32)).ok()?;
    }
    parts.next().is_none().then_some(bytes)
}

/// `str_to_ipv6`
fn str_to_ipv6(text: &[u8]) -> Option<[u8; 16]> {
    if !(2..=8 * 4 + 7).contains(&text.len()) || text[0] == b':' && text[1] != b':' {
        return None;
    }
    let mut bytes = Vec::with_capacity(16);
    let mut gap = None;
    let mut rest = if text[0] == b':' { &text[1..] } else { text };
    while !rest.is_empty() {
        let digits = rest.iter().take_while(|c| c.is_ascii_hexdigit()).count();
        match rest.get(digits) {
            Some(b':') if digits == 0 => {
                if gap.replace(bytes.len()).is_some() {
                    return None;
                }
                rest = &rest[1..];
                continue;
            }
            // Something has to follow the colon.
            Some(b':') if rest.len() == digits + 1 => return None,
            Some(b':') | None => {}
            Some(b'.') if bytes.len() <= 12 => {
                bytes.extend(str_to_ipv4(rest)?);
                break;
            }
            Some(_) => return None,
        }
        if digits > 4 || bytes.len() == 16 {
            return None;
        }
        let value = std::str::from_utf8(&rest[..digits])
            .ok()
            .and_then(|d| u16::from_str_radix(d, 16).ok())?;
        bytes.extend(value.to_be_bytes());
        rest = &rest[(digits + 1).min(rest.len())..];
    }
    if let Some(gap) = gap {
        if bytes.len() == 16 {
            return None;
        }
        let zeros = std::iter::repeat_n(0, 16 - bytes.len());
        bytes.splice(gap..gap, zeros);
    }
    bytes.try_into().ok()
}

/// `ipv6_to_str`: the longest run of zeros is `::`, also one of a single group; an IPv4 address in it has its own form.
fn ipv6_to_str(bytes: &[u8; 16]) -> String {
    let words = Ipv6Addr::from(*bytes).segments();
    let (mut gap, mut gap_length) = (usize::MAX, 0);
    let mut i = 0;
    while i < words.len() {
        let length = words[i..].iter().take_while(|w| **w == 0).count();
        if length > gap_length {
            (gap, gap_length) = (i, length);
        }
        i += length.max(1);
    }
    let mut text = String::new();
    i = 0;
    while i < words.len() {
        if i == gap {
            text += if i == 0 { "::" } else { ":" };
            i += gap_length;
            continue;
        }
        if i == 6 && gap == 0 && (gap_length == 6 || gap_length == 5 && words[5] == 0xffff) {
            text += &Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]).to_string();
            break;
        }
        text += &format!("{:x}", words[i]);
        if i != words.len() - 1 {
            text.push(':');
        }
        i += 1;
    }
    text
}

/// `INET6_ATON()`, `INET6_NTOA()`: `Item_func_inet_str_base`
#[derive(Clone)]
pub struct ItemFuncInet6 {
    pub to_text: bool,
}

impl FuncImpl for ItemFuncInet6 {
    fn func_name(&self) -> &'static str {
        if self.to_text { "inet6_ntoa" } else { "inet6_aton" }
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
        if self.to_text {
            let cs = cx.default_charset();
            me.set_string_in(8 * 4 + 7, cs);
        } else {
            me.set_string_in(16, my_charset_bin);
        }
        me.nullable = true;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut value = Buf::new();
        if cx.val_str(args[0], &mut value)?.is_none() {
            return Ok(None);
        }
        let is_text = cx.items[args[0]].result_type() == ItemResult::String;
        let bytes = value.as_bytes();
        let made = if !is_text || self.to_text && value.charset() != my_charset_bin {
            None
        } else if !self.to_text {
            str_to_ipv4(bytes)
                .map(|b| b.to_vec())
                .or_else(|| str_to_ipv6(bytes).map(|b| b.to_vec()))
        } else if let Ok(ipv4) = <[u8; 4]>::try_from(bytes) {
            Some(Ipv4Addr::from(ipv4).to_string().into_bytes())
        } else {
            <&[u8; 16]>::try_from(bytes)
                .ok()
                .map(|ipv6| ipv6_to_str(ipv6).into_bytes())
        };
        let Some(made) = made else {
            warn_wrong_value(cx, args[0], "string", self.func_name())?;
            return Ok(None);
        };
        out.copy_from(&made, my_charset_bin);
        cx.ascii_result(me, out);
        Ok(Some(()))
    }
}

/// `IS_IPV4()` and the others: `Item_func_inet_bool_base`
#[derive(Clone)]
pub struct ItemFuncIsIp(pub &'static str);

impl FuncImpl for ItemFuncIsIp {
    fn func_name(&self) -> &'static str {
        self.0
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn is_bool_func(&self) -> bool {
        true
    }
    fn init(&mut self, me: &mut ItemBase) {
        me.set_data_type_bool();
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        _me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Varchar)?;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        if cx.items[args[0]].result_type() != ItemResult::String {
            return Ok(Some(0));
        }
        let mut value = Buf::new();
        if cx.val_str(args[0], &mut value)?.is_none() {
            return Ok(None);
        }
        let bytes = value.as_bytes();
        let binary = <&[u8; 16]>::try_from(bytes)
            .ok()
            .filter(|_| value.charset() == my_charset_bin);
        Ok(Some(match self.0 {
            "is_ipv4" => str_to_ipv4(bytes).is_some(),
            "is_ipv6" => str_to_ipv6(bytes).is_some(),
            "is_ipv4_compat" => {
                binary.is_some_and(|b| b[..12] == [0; 12] && u32::from_be_bytes([b[12], b[13], b[14], b[15]]) > 1)
            }
            _ => binary.is_some_and(|b| b[..10] == [0; 10] && b[10..12] == [0xff; 2]),
        } as i64))
    }
}
