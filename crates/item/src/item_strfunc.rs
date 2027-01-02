// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_strfunc.h, sql/item_strfunc.cc.

//! The string functions.

use crate::item_func::my_double_round;
use crate::*;
use handler::{FieldType, ItemResult};
use mysys::my_decimal::my_decimal_round;
use session::sql_locale::{Locale, my_locale_by_name, my_locale_by_number};
use session::sql_time::ErrConvString;
use session::{Reported, Severity, Thd};
use std::borrow::Cow;
use strings::{CharsetInfo, my_charset_latin1, my_charset_same, my_charset_utf8mb3_general_ci as system_charset_info};

const INT_MAX32: i64 = i32::MAX as i64;
const INT_MIN32: i64 = i32::MIN as i64;

impl ItemBase {
    /// `max_char_length(cs)`: in bytes where text is taken as bytes.
    fn max_char_length_in(&self, cs: &CharsetInfo) -> u64 {
        let is_bytes = cs == my_charset_bin && self.result_type() == ItemResult::String;
        (if is_bytes {
            self.max_length
        } else {
            self.max_char_length()
        }) as u64
    }

    /// `set_data_type_string(max_l, cs)`: how strong the collation is stays.
    pub fn set_string_in(&mut self, max_chars: u32, cs: &'static CharsetInfo) {
        self.collation.collation = cs;
        self.set_data_type_string_32(max_chars);
    }
}

impl ResolveContext<'_> {
    /// `set_nullable(is_nullable() || max_length > thd->variables.max_allowed_packet)`
    fn nullable_if_too_long(&self, me: &mut ItemBase) {
        me.nullable |= me.max_length as u64 > self.max_allowed_packet();
    }

    fn max_allowed_packet(&self) -> u64 {
        self.thd.variables.max_allowed_packet
    }

    /// An integer argument that is known now; `None` in it: it is NULL. The value may be above `i64::MAX`, hence the wide type.
    fn known_int(&mut self, arg: ItemId) -> Result<Option<Option<i128>>, Reported> {
        if !self.may_eval_const_item(arg) {
            return Ok(None);
        }
        let unsigned = self.base(arg).unsigned_flag;
        let value = self.eval_const(&[arg], |cx| cx.val_int(arg))?;
        Ok(Some(value.map(|v| wide(v, unsigned))))
    }

    /// `agg_arg_charsets_for_string_result(collation, args, 1)`
    fn collation_of_first(&mut self, name: &str, me: &mut ItemBase, args: &mut [ItemId]) -> Result<(), Reported> {
        me.collation = self.agg_for_string_result(name, &mut args[..1])?;
        Ok(())
    }

    pub fn reject_vector(&mut self, name: &'static str, args: &[ItemId]) -> Result<(), Reported> {
        self.reject_args(name, args, FieldType::Vector)
    }
}

/// `Integer_value`
fn wide(v: i64, unsigned: bool) -> i128 {
    if unsigned { v as u64 as i128 } else { v as i128 }
}

impl EvalContext<'_> {
    /// `push_packet_overflow_warning`
    pub(crate) fn packet_overflow<T>(&mut self, name: &str) -> Val<T> {
        let args = [name.into(), self.thd.variables.max_allowed_packet.into()];
        self.warn_checked(errors::ER_WARN_ALLOWED_PACKET_OVERFLOWED, &args)?;
        Ok(None)
    }

    fn is_too_long(&self, length: u64) -> bool {
        length > self.thd.variables.max_allowed_packet
    }

    fn wide_int(&mut self, arg: ItemId) -> Val<i128> {
        let unsigned = self.items[arg].base.unsigned_flag;
        Ok(self.val_int(arg)?.map(|v| wide(v, unsigned)))
    }

    /// Text of ASCII letters (`val_str_ascii`), in the collation of the item (`val_str_from_val_str_ascii`).
    pub fn ascii_result(&self, me: &ItemBase, out: &mut SqlString) {
        let cs = me.collation.collation;
        if cs.is_ascii_based() {
            out.set_charset(cs);
        } else {
            let text = std::mem::take(out.as_mut_vec());
            out.copy_converted(&text, my_charset_latin1, cs);
        }
    }

    /// `val_str_ascii`
    pub(crate) fn val_str_ascii(&mut self, id: ItemId, out: &mut SqlString) -> Val<()> {
        if self.val_str(id, out)?.is_none() {
            return Ok(None);
        }
        if !out.charset().is_ascii_based() {
            let text = std::mem::take(out.as_mut_vec());
            let from = out.charset();
            out.copy_converted(&text, from, my_charset_latin1);
        }
        Ok(Some(()))
    }
}

/// `make_empty_result`
fn empty(me: &ItemBase, out: &mut SqlString) -> Val<()> {
    out.copy_from(b"", me.collation.collation);
    Ok(Some(()))
}

/// Keeps the bytes from one place to another (`tmp_value.set(*res, offset, length)`).
fn keep(out: &mut SqlString, range: std::ops::Range<usize>) -> Val<()> {
    let bytes = out.as_mut_vec();
    bytes.truncate(range.end);
    bytes.drain(..range.start);
    Ok(Some(()))
}

/// The length of the character that `s` begins with, where one may have several bytes; 0 for one byte.
fn mb_length(cs: &CharsetInfo, s: &[u8]) -> usize {
    if cs.use_mb() { cs.ismbchar(s) } else { 0 }
}

/// `SHA2()`
#[derive(Clone)]
pub struct ItemFuncSha2;

impl FuncImpl for ItemFuncSha2 {
    fn func_name(&self) -> &'static str {
        "sha2"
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
        cx.param_type_is_default(&args[..1], FieldType::Varchar)?;
        cx.param_type_is_default(&args[1..], FieldType::Longlong)?;
        me.nullable = true;
        let variant = cx.known_int(args[1])?.map_or(512, |v| v.unwrap_or(-1));
        let cs = cx.default_charset();
        let bits = match variant {
            512 | 384 | 224 => variant as u32,
            256 | 0 => 256,
            _ => {
                let args = ["sha2".into()];
                cx.thd
                    .push_warning(Severity::Warning, errors::ER_WRONG_PARAMETERS_TO_NATIVE_FCT, &args);
                256
            }
        };
        me.set_string_in(bits / 4, cs);
        // `get_checksum_charset`: the bytes count.
        let from = cx.base(args[0]).collation.collation.csname;
        let cs = strings::find_default_binary(from.as_bytes()).unwrap_or(my_charset_bin);
        cx.items[args[0]].base.collation = DTCollation::new(cs, Derivation::Coercible);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        use sha2::Digest;
        if cx.val_str(args[0], out)?.is_none() {
            return Ok(None);
        }
        let bits = cx.val_int(args[1])?.unwrap_or(-1);
        let text = out.as_bytes();
        let digest = match bits {
            512 => sha2::Sha512::digest(text).to_vec(),
            384 => sha2::Sha384::digest(text).to_vec(),
            224 => sha2::Sha224::digest(text).to_vec(),
            256 | 0 => sha2::Sha256::digest(text).to_vec(),
            _ => {
                if !cx.items[args[1]].base.const_item() {
                    cx.warn_checked(errors::ER_WRONG_PARAMETERS_TO_NATIVE_FCT, &["sha2".into()])?;
                }
                return Ok(None);
            }
        };
        out.clear();
        for byte in digest {
            out.append(format!("{byte:02x}").as_bytes());
        }
        cx.ascii_result(me, out);
        Ok(Some(()))
    }
}

/// `AES_ENCRYPT()`, `AES_DECRYPT()`
#[derive(Clone)]
pub struct ItemFuncAes {
    pub encrypts: bool,
}

const MAX_KDF_OPTION_SIZE: usize = 256;

impl ItemFuncAes {
    fn mode(thd: &Thd) -> mysys::my_aes::MyAesOpmode {
        mysys::my_aes::MyAesOpmode(thd.variables.block_encryption_mode as u32)
    }

    /// `iv_argument::retrieve_iv_ptr`
    fn iv(&self, cx: &mut EvalContext, args: &[ItemId]) -> Result<[u8; 16], Reported> {
        let mut iv = [0; 16];
        if !ItemFuncAes::mode(cx.thd).needs_iv() {
            if args.len() == 3 {
                cx.warn_checked(errors::WARN_OPTION_IGNORED, &["IV".into()])?;
            }
            return Ok(iv);
        }
        let Some(&arg) = args.get(2) else {
            let args = [self.func_name().into()];
            return Err(cx.thd.my_error(errors::ER_WRONG_PARAMCOUNT_TO_NATIVE_FCT, &args));
        };
        let mut buf = Buf::new();
        let some = cx.val_str(arg, &mut buf)?;
        let Some(given) = buf.as_bytes().first_chunk::<16>().filter(|_| some.is_some()) else {
            let args = [self.func_name().into(), 16.into()];
            return Err(cx.thd.my_error(errors::ER_AES_INVALID_IV, &args));
        };
        iv.copy_from_slice(given);
        Ok(iv)
    }

    fn kdf_option(cx: &mut EvalContext, arg: ItemId, max_size: usize) -> Result<Vec<u8>, Reported> {
        let mut buf = Buf::new();
        if cx.val_str(arg, &mut buf)?.is_none() || buf.len() > max_size - 1 {
            let args = [(max_size as u64).into()];
            return Err(cx.thd.my_error(errors::ER_AES_INVALID_KDF_OPTION_SIZE, &args));
        }
        Ok(buf.as_bytes().to_vec())
    }

    /// The key of the cipher: made by the function that `args` name (`retrieve_kdf_options`), or folded.
    fn key(&self, cx: &mut EvalContext, key: &[u8], args: &[ItemId]) -> Result<Vec<u8>, Reported> {
        const MIN_ITERATIONS: i32 = 1000;
        const MAX_ITERATIONS: i32 = 65535;
        let size = ItemFuncAes::mode(cx.thd).key_size();
        let Some(&name) = args.get(3) else {
            if self.encrypts && key.len() > size {
                cx.warn_checked(errors::WARN_AES_KEY_SIZE, &[(size as u32).into()])?;
            }
            return Ok(mysys::my_aes::my_aes_create_key(key, size));
        };
        let name = ItemFuncAes::kdf_option(cx, name, MAX_KDF_OPTION_SIZE)?;
        if name != b"hkdf" && name != b"pbkdf2_hmac" {
            let args = [self.func_name().into()];
            return Err(cx.thd.my_error(errors::ER_AES_INVALID_KDF_NAME, &args));
        }
        let salt = match args.get(4) {
            Some(&salt) => ItemFuncAes::kdf_option(cx, salt, MAX_KDF_OPTION_SIZE)?,
            None => Vec::new(),
        };
        let (mut info, mut iterations) = (Vec::new(), MIN_ITERATIONS);
        if let Some(&arg) = args.get(5) {
            let is_number = name == b"pbkdf2_hmac";
            info = ItemFuncAes::kdf_option(cx, arg, if is_number { 6 } else { MAX_KDF_OPTION_SIZE })?;
            if is_number {
                iterations = mysys::my_strtoll10::my_strtoll10(&info).value as i32;
                if !(MIN_ITERATIONS..=MAX_ITERATIONS).contains(&iterations) {
                    let args = [self.func_name().into()];
                    return Err(cx.thd.my_error(errors::ER_AES_INVALID_KDF_ITERATIONS, &args));
                }
            }
        }
        Ok(mysys::my_aes::create_kdf_key(
            key,
            size,
            &name,
            &salt,
            &info,
            iterations as u32,
        ))
    }
}

impl FuncImpl for ItemFuncAes {
    fn func_name(&self) -> &'static str {
        if self.encrypts { "aes_encrypt" } else { "aes_decrypt" }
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
        if self.encrypts {
            let length = ItemFuncAes::mode(cx.thd).get_size(cx.base(args[0]).max_length.into());
            me.set_data_type_string(length as u32 as u64);
            return Ok(());
        }
        cx.reject_vector("aes_decrypt", args)?;
        me.set_data_type_string_32(cx.base(args[0]).max_char_length());
        me.nullable = true;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut key = Buf::new();
        if cx.val_str(args[0], out)?.is_none() || cx.val_str(args[1], &mut key)?.is_none() {
            return Ok(None);
        }
        let iv = self.iv(cx, args)?;
        let key = self.key(cx, key.as_bytes(), args)?;
        let mode = ItemFuncAes::mode(cx.thd);
        let made = if self.encrypts {
            Some(mysys::my_aes::my_aes_encrypt(out.as_bytes(), &key, mode, &iv))
        } else {
            mysys::my_aes::my_aes_decrypt(out.as_bytes(), &key, mode, &iv)
        };
        Ok(made.map(|made| *out = SqlString::from_vec(made, my_charset_bin)))
    }
}

/// `RANDOM_BYTES()`
#[derive(Clone)]
pub struct ItemFuncRandomBytes;

impl FuncImpl for ItemFuncRandomBytes {
    fn func_name(&self) -> &'static str {
        "random_bytes"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    fn initial_pseudo_tables(&self) -> TableMap {
        RAND_TABLE_BIT
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Longlong)?;
        cx.reject_vector("random_bytes", args)?;
        me.set_string_in(1024, my_charset_bin);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let Some(length) = cx.val_int(args[0])? else {
            return Ok(None);
        };
        if !(1..=1024).contains(&(length as u64)) {
            let args = ["length".into(), "random_bytes".into()];
            return Err(cx.thd.my_error(errors::ER_DATA_OUT_OF_RANGE, &args));
        }
        let mut bytes = vec![0; length as usize];
        let read = std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes));
        if read.is_err() {
            let args = ["random_bytes".into(), "SSL library can't generate random bytes".into()];
            return Err(cx.thd.my_error(errors::ER_ERROR_WHEN_EXECUTING_COMMAND, &args));
        }
        *out = SqlString::from_vec(bytes, my_charset_bin);
        Ok(Some(()))
    }
}

/// `TO_BASE64()`
#[derive(Clone)]
pub struct ItemFuncToBase64;

impl FuncImpl for ItemFuncToBase64 {
    fn func_name(&self) -> &'static str {
        "to_base64"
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
        me.collation = DTCollation {
            collation: cx.default_charset(),
            derivation: Derivation::Coercible,
            repertoire: MY_REPERTOIRE_ASCII,
        };
        let from = cx.base(args[0]);
        let (length, nullable) = (from.max_length, from.nullable);
        me.set_data_type_string(mysys::base64::base64_encoded_length(length.into()));
        me.nullable = nullable || me.max_length as u64 > cx.max_allowed_packet();
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut text = Buf::new();
        if cx.val_str(args[0], &mut text)?.is_none() {
            return Ok(None);
        }
        // With the zero byte at the end.
        if cx.is_too_long(mysys::base64::base64_encoded_length(text.len() as u64) + 1) {
            return cx.packet_overflow("to_base64");
        }
        mysys::base64::base64_encode(text.as_bytes(), out.clear());
        cx.ascii_result(me, out);
        Ok(Some(()))
    }
}

/// `FROM_BASE64()`
#[derive(Clone)]
pub struct ItemFuncFromBase64;

impl FuncImpl for ItemFuncFromBase64 {
    fn func_name(&self) -> &'static str {
        "from_base64"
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
        cx.reject_vector("from_base64", args)?;
        me.set_data_type_string(cx.base(args[0]).max_length as u64 * 3 / 4);
        me.nullable = true;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        if cx.val_str_ascii(args[0], out)?.is_none() {
            return Ok(None);
        }
        if cx.is_too_long(out.len() as u64 * 3 / 4) {
            return cx.packet_overflow("from_base64");
        }
        let decoded = mysys::base64::base64_decode(out.as_bytes());
        Ok(decoded.map(|bytes| *out = SqlString::from_vec(bytes, my_charset_bin)))
    }
}

/// `CONCAT()`
#[derive(Clone)]
pub struct ItemFuncConcat;

impl FuncImpl for ItemFuncConcat {
    fn func_name(&self) -> &'static str {
        "concat"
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
        cx.reject_vector("concat", args)?;
        me.collation = cx.agg_for_string_result("concat", args)?;
        let mut length = 0;
        for &arg in &*args {
            let base = &mut cx.items[arg].base;
            base.cmp_context = Some(ItemResult::String);
            length += base.max_char_length_in(me.collation.collation);
        }
        me.set_data_type_string(length);
        cx.nullable_if_too_long(me);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let cs = me.collation.collation;
        out.copy_from(b"", cs);
        let mut part = Buf::new();
        for (i, &arg) in args.iter().enumerate() {
            if i == 0 {
                if cx.eval_string_arg(cs, arg, out)?.is_none() {
                    return Ok(None);
                }
                continue;
            }
            if cx.eval_string_arg(cs, arg, &mut part)?.is_none() {
                return Ok(None);
            }
            if cx.is_too_long((part.len() + out.len()) as u64) {
                return cx.packet_overflow("concat");
            }
            out.append(part.as_bytes());
        }
        out.set_charset(cs);
        Ok(Some(()))
    }
}

/// `CONCAT_WS()`
#[derive(Clone)]
pub struct ItemFuncConcatWs;

impl FuncImpl for ItemFuncConcatWs {
    fn func_name(&self) -> &'static str {
        "concat_ws"
    }
    fn base(&self) -> Base {
        Base::Str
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
        cx.param_type_is_default(args, FieldType::Varchar)?;
        cx.reject_vector("concat_ws", args)?;
        me.collation = cx.agg_for_string_result("concat_ws", args)?;
        let cs = me.collation.collation;
        let mut length = cx.base(args[0]).max_char_length_in(cs) * (args.len() as u64 - 2);
        for &arg in &args[1..] {
            let base = &mut cx.items[arg].base;
            base.cmp_context = Some(ItemResult::String);
            length += base.max_char_length_in(cs);
        }
        me.set_data_type_string(length);
        cx.nullable_if_too_long(me);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let cs = me.collation.collation;
        let (mut separator, mut part) = (Buf::new(), Buf::new());
        if cx.eval_string_arg(cs, args[0], &mut separator)?.is_none() {
            return Ok(None);
        }
        out.copy_from(b"", cs);
        let mut is_first = true;
        for &arg in &args[1..] {
            if cx.eval_string_arg(cs, arg, &mut part)?.is_none() {
                continue;
            }
            if cx.is_too_long((out.len() + separator.len() + part.len()) as u64) {
                return cx.packet_overflow("concat_ws");
            }
            if !is_first {
                out.append(separator.as_bytes());
            }
            is_first = false;
            out.append(part.as_bytes());
        }
        Ok(Some(()))
    }
}

/// `REVERSE()`
#[derive(Clone)]
pub struct ItemFuncReverse;

impl FuncImpl for ItemFuncReverse {
    fn func_name(&self) -> &'static str {
        "reverse"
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
        cx.reject_vector("reverse", args)?;
        cx.collation_of_first("reverse", me, args)?;
        me.set_data_type_string_32(cx.base(args[0]).max_char_length());
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        if cx.eval_string_arg(me.collation.collation, args[0], out)?.is_none() {
            return Ok(None);
        }
        let cs = out.charset();
        let bytes = out.as_mut_vec();
        if cs.use_mb() {
            // The bytes of each character first, then all of them: the characters are turned round, and stay whole.
            let mut at = 0;
            while at < bytes.len() {
                let length = cs.ismbchar(&bytes[at..]).max(1);
                bytes[at..at + length].reverse();
                at += length;
            }
        }
        bytes.reverse();
        Ok(Some(()))
    }
}

/// `REPLACE()`
#[derive(Clone)]
pub struct ItemFuncReplace;

impl FuncImpl for ItemFuncReplace {
    fn func_name(&self) -> &'static str {
        "replace"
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
        cx.reject_vector("replace", args)?;
        cx.collation_of_first("replace", me, args)?;
        let collation = me.collation;
        cx.simplify_string_args(&collation, &mut args[1..3])?;
        let cs = me.collation.collation;
        let mut length = cx.base(args[0]).max_char_length_in(cs);
        let by = cx.base(args[2]).max_char_length_in(cs);
        if by > 1 {
            length *= by - 1;
        }
        me.set_data_type_string(length);
        cx.nullable_if_too_long(me);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let cs = me.collation.collation;
        let (mut text, mut from, mut to) = (Buf::new(), Buf::new(), Buf::new());
        if cx.val_str(args[0], &mut text)?.is_none()
            || cx.eval_string_arg(cs, args[1], &mut from)?.is_none()
            || cx.eval_string_arg(cs, args[2], &mut to)?.is_none()
        {
            return Ok(None);
        }
        if text.is_empty() || from.is_empty() {
            out.copy_from(text.as_bytes(), cs);
            return Ok(Some(()));
        }
        out.copy_from(b"", cs);
        let (mut rest, from, to) = (text.as_bytes(), from.as_bytes(), to.as_bytes());
        while !rest.is_empty() {
            if rest.starts_with(from) {
                if to.len() > from.len() && cx.is_too_long((out.len() + to.len() - from.len() + rest.len()) as u64) {
                    return cx.packet_overflow("replace");
                }
                out.append(to);
                rest = &rest[from.len()..];
            } else {
                let (character, next) = rest.split_at(mb_length(cs, rest).max(1));
                out.append(character);
                rest = next;
            }
        }
        Ok(Some(()))
    }
}

/// `INSERT()`
#[derive(Clone)]
pub struct ItemFuncInsert;

impl FuncImpl for ItemFuncInsert {
    fn func_name(&self) -> &'static str {
        "insert"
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
        cx.param_type_is_default(&args[..1], FieldType::Varchar)?;
        cx.param_type_is_default(&args[1..3], FieldType::Longlong)?;
        cx.param_type_is_default(&args[3..], FieldType::Varchar)?;
        cx.reject_vector("insert", args)?;
        cx.collation_of_first("insert", me, args)?;
        let collation = me.collation;
        cx.simplify_string_args(&collation, &mut args[3..])?;
        let cs = me.collation.collation;
        me.set_data_type_string(cx.base(args[0]).max_char_length_in(cs) + cx.base(args[3]).max_char_length_in(cs));
        cx.nullable_if_too_long(me);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let cs = me.collation.collation;
        let mut by = Buf::new();
        if cx.eval_string_arg(cs, args[0], out)?.is_none() || cx.eval_string_arg(cs, args[3], &mut by)?.is_none() {
            return Ok(None);
        }
        let Some(start) = cx.val_int(args[1])? else {
            return Ok(None);
        };
        let Some(length) = cx.val_int(args[2])? else {
            return Ok(None);
        };
        let bytes = out.len() as i64;
        if start < 1 || start > bytes {
            return Ok(Some(()));
        }
        let length = if length < 0 || length > bytes { bytes } else { length };
        let start = out.charpos(start as usize - 1, 0);
        if start >= out.len() {
            return Ok(Some(()));
        }
        let length = out.charpos(length as usize, start).min(out.len() - start);
        if cx.is_too_long((out.len() - length + by.len()) as u64) {
            return cx.packet_overflow("insert");
        }
        out.as_mut_vec()
            .splice(start..start + length, by.as_bytes().iter().copied());
        out.set_charset(cs);
        Ok(Some(()))
    }
}

/// `LOWER()`, `UPPER()`: `Item_str_conv`
#[derive(Clone)]
pub struct ItemStrConv {
    pub upper: bool,
}

impl FuncImpl for ItemStrConv {
    fn func_name(&self) -> &'static str {
        if self.upper { "upper" } else { "lower" }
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
        let name = self.func_name();
        cx.param_type_is_default(args, FieldType::Varchar)?;
        cx.collation_of_first(name, me, args)?;
        cx.reject_vector(name, args)?;
        let cs = me.collation.collation;
        let multiply = if self.upper {
            cs.caseup_multiply
        } else {
            cs.casedn_multiply
        };
        me.set_data_type_string_32(cx.base(args[0]).max_char_length() * multiply as u32);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        if cx.val_str(args[0], out)?.is_none() {
            return Ok(None);
        }
        let cs = me.collation.collation;
        if self.upper {
            cs.caseup(out.as_mut_vec());
        } else {
            cs.casedn(out.as_mut_vec());
        }
        Ok(Some(()))
    }
}

/// `LEFT()`, `RIGHT()`
#[derive(Clone)]
pub struct ItemFuncLeftRight {
    pub right: bool,
}

impl FuncImpl for ItemFuncLeftRight {
    fn func_name(&self) -> &'static str {
        if self.right { "right" } else { "left" }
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
        let name = self.func_name();
        cx.param_type_is_default(&args[..1], FieldType::Varchar)?;
        cx.param_type_is_default(&args[1..], FieldType::Longlong)?;
        cx.collation_of_first(name, me, args)?;
        cx.reject_vector(name, args)?;
        // `left_right_max_length`
        let mut length = cx.base(args[0]).max_char_length();
        if let Some(Some(wanted)) = cx.known_int(args[1])?
            && wanted <= INT_MAX32 as i128
        {
            length = length.min(wanted.max(0) as u32);
        }
        me.set_data_type_string_32(length);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        if cx.val_str(args[0], out)?.is_none() {
            return Ok(None);
        }
        let Some(length) = cx.wide_int(args[1])? else {
            return Ok(None);
        };
        if length < 0 || length == 0 && !cx.items[args[1]].base.unsigned_flag {
            return empty(me, out);
        }
        if out.len() as i128 <= length {
            return Ok(Some(()));
        }
        let length = length as usize;
        if !self.right {
            let end = out.charpos(length, 0).min(out.len());
            return keep(out, 0..end);
        }
        let chars = out.numchars();
        if chars <= length {
            return Ok(Some(()));
        }
        let start = out.charpos(chars - length, 0);
        let end = out.len();
        keep(out, start..end)
    }
}

/// `SUBSTRING()`
#[derive(Clone)]
pub struct ItemFuncSubstr;

impl FuncImpl for ItemFuncSubstr {
    fn func_name(&self) -> &'static str {
        "substr"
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
        cx.param_type_is_default(&args[..1], FieldType::Varchar)?;
        cx.param_type_is_default(&args[1..], FieldType::Longlong)?;
        cx.reject_vector("substr", args)?;
        let mut chars = cx.base(args[0]).max_char_length();
        cx.collation_of_first("substr", me, args)?;
        let start = cx.known_int(args[1])?;
        if let Some(Some(start)) = start
            && start > INT_MIN32 as i128
            && start <= INT_MAX32 as i128
        {
            if start < 0 {
                chars = if -start > chars as i128 { 0 } else { -start as u32 };
            } else {
                chars -= (start as u32).wrapping_sub(1).min(chars);
            }
        }
        if start != Some(None)
            && let Some(&length) = args.get(2)
            && let Some(Some(length)) = cx.known_int(length)?
            && length <= INT_MAX32 as i128
        {
            chars = chars.min(length.max(0) as u32);
        }
        me.set_data_type_string_32(chars);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        if cx.val_str(args[0], out)?.is_none() {
            return Ok(None);
        }
        let Some(start) = cx.wide_int(args[1])? else {
            return Ok(None);
        };
        let mut length = INT_MAX32 as i128;
        if let Some(&arg) = args.get(2) {
            match cx.wide_int(arg)? {
                None => return Ok(None),
                Some(v) if v <= 0 => return empty(me, out),
                Some(v) => length = v.min(length),
            }
        }
        if start < INT_MIN32 as i128 || start > INT_MAX32 as i128 {
            return empty(me, out);
        }
        let start = if start < 0 {
            out.numchars() as i128 + start
        } else {
            start - 1
        };
        if start < 0 {
            return empty(me, out);
        }
        let start = out.charpos(start as usize, 0);
        if start >= out.len() {
            return empty(me, out);
        }
        let end = start + out.charpos(length as usize, start).min(out.len() - start);
        keep(out, start..end)
    }
}

/// `SUBSTRING_INDEX()`
#[derive(Clone)]
pub struct ItemFuncSubstrIndex;

impl FuncImpl for ItemFuncSubstrIndex {
    fn func_name(&self) -> &'static str {
        "substring_index"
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
        cx.param_type_is_default(&args[..2], FieldType::Varchar)?;
        cx.param_type_is_default(&args[2..], FieldType::Longlong)?;
        cx.reject_vector("substring_index", args)?;
        cx.collation_of_first("substring_index", me, args)?;
        me.set_data_type_string_32(cx.base(args[0]).max_char_length());
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        if cx.val_str(args[0], out)?.is_none() {
            return Ok(None);
        }
        let Some(count) = cx.wide_int(args[2])? else {
            return Ok(None);
        };
        let cs = me.collation.collation;
        out.set_charset(cs);
        let mut delimiter = Buf::new();
        if cx.eval_string_arg(cs, args[1], &mut delimiter)?.is_none() {
            return Ok(None);
        }
        if out.is_empty() || delimiter.is_empty() || count == 0 {
            return empty(me, out);
        }
        if !(INT_MIN32 as i128..=INT_MAX32 as i128).contains(&count) {
            return Ok(Some(()));
        }
        let (text, delimiter) = (out.as_bytes(), delimiter.as_bytes());
        let end = text.len();
        // From the left, as characters may have several bytes; from the right where each has one.
        let mut places = Vec::new();
        if count > 0 || cs.use_mb() {
            let mut at = 0;
            while at + delimiter.len() <= end {
                if text[at..].starts_with(delimiter) {
                    places.push(at);
                    if places.len() as i128 == count {
                        return keep(out, 0..at);
                    }
                    at += delimiter.len();
                } else {
                    at += mb_length(cs, &text[at..]).max(1);
                }
            }
        } else {
            let mut limit = end;
            while limit >= delimiter.len() {
                match text[..limit].windows(delimiter.len()).rposition(|w| w == delimiter) {
                    Some(at) => {
                        places.insert(0, at);
                        limit = at;
                    }
                    None => break,
                }
            }
        }
        if count > 0 || places.len() as i128 + count < 0 {
            return Ok(Some(()));
        }
        let start = places[(places.len() as i128 + count) as usize] + delimiter.len();
        keep(out, start..end)
    }
}

/// `Item_func_trim::TRIM_MODE`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrimMode {
    BothDefault,
    Both,
    Leading,
    Trailing,
    Ltrim,
    Rtrim,
}

/// `TRIM()`, `LTRIM()`, `RTRIM()`: the string, and what is taken away.
#[derive(Clone)]
pub struct ItemFuncTrim(pub TrimMode);

impl FuncImpl for ItemFuncTrim {
    fn func_name(&self) -> &'static str {
        match self.0 {
            TrimMode::BothDefault | TrimMode::Both => "trim",
            TrimMode::Leading | TrimMode::Ltrim => "ltrim",
            TrimMode::Trailing | TrimMode::Rtrim => "rtrim",
        }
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
        let name = self.func_name();
        cx.param_type_is_default(args, FieldType::Varchar)?;
        cx.reject_vector(name, args)?;
        cx.collation_of_first(name, me, args)?;
        me.set_data_type_string_32(cx.base(args[0]).max_char_length());
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let cs = me.collation.collation;
        if cx.eval_string_arg(cs, args[0], out)?.is_none() {
            return Ok(None);
        }
        let mut remove = Buf::new();
        match args.get(1) {
            Some(&arg) => {
                if cx.eval_string_arg(cs, arg, &mut remove)?.is_none() {
                    return Ok(None);
                }
            }
            None => {
                remove.copy_converted(b" ", my_charset_latin1, cs);
            }
        }
        let (text, remove) = (out.as_bytes(), remove.as_bytes());
        if remove.is_empty() || remove.len() > text.len() {
            return Ok(Some(()));
        }
        let (mut start, mut end) = (0, text.len());
        let is_mb = cs.use_mb();
        // Whether `length` bytes from here on are whole characters.
        let is_whole = |at: usize| {
            let mut length = 0;
            while length < remove.len() {
                length += mb_length(cs, &text[at + length..]).max(1);
            }
            length == remove.len()
        };
        if !matches!(self.0, TrimMode::Trailing | TrimMode::Rtrim) {
            while text[start..end].starts_with(remove) && (!is_mb || is_whole(start)) {
                start += remove.len();
            }
        }
        if !matches!(self.0, TrimMode::Leading | TrimMode::Ltrim) {
            while text[start..end].ends_with(remove) {
                if is_mb {
                    // It has to begin where a character does.
                    let mut at = start;
                    while at + remove.len() < end {
                        at += mb_length(cs, &text[at..end]).max(1);
                    }
                    if at + remove.len() != end {
                        break;
                    }
                }
                end -= remove.len();
            }
        }
        keep(out, start..end)
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text(match self.0 {
            TrimMode::Ltrim => "ltrim(",
            TrimMode::Rtrim => "rtrim(",
            _ => "trim(",
        });
        p.text(match self.0 {
            TrimMode::Both => "both ",
            TrimMode::Leading => "leading ",
            TrimMode::Trailing => "trailing ",
            _ => "",
        });
        if let Some(&remove) = args.get(1) {
            p.item(remove);
            p.text(" from ");
        }
        p.item(args[0]);
        p.text(")");
    }
}

/// `DATABASE()`
#[derive(Clone)]
pub struct ItemFuncDatabase;

/// `Item_func_sysconst`
fn sysconst() -> DTCollation {
    DTCollation::new(system_charset_info, Derivation::Sysconst)
}

impl FuncImpl for ItemFuncDatabase {
    fn func_name(&self) -> &'static str {
        "database"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    fn init(&mut self, me: &mut ItemBase) {
        me.collation = sysconst();
    }
    fn resolve_type(
        &mut self,
        _cx: &mut ResolveContext,
        me: &mut ItemBase,
        _args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.set_data_type_string_32(64);
        me.nullable = true;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let db = cx.thd.db().cloned();
        Ok(db.map(|db| out.copy_from(&db, system_charset_info)))
    }
}

/// `USER()`, the account that logged in, and `CURRENT_USER()`, whose privileges count
#[derive(Clone, Default)]
pub struct ItemFuncUser {
    pub current: bool,
    /// `m_name_resolution_ctx`
    pub context: Option<u32>,
    /// `m_definer_priv_user`, `m_definer_priv_host`: `CURRENT_USER()` in a view
    pub definer: Option<Vec<u8>>,
}

impl FuncImpl for ItemFuncUser {
    fn func_name(&self) -> &'static str {
        if self.current { "current_user" } else { "user" }
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    fn init(&mut self, me: &mut ItemBase) {
        me.collation = sysconst();
    }
    fn initial_pseudo_tables(&self) -> TableMap {
        INNER_TABLE_BIT
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        _args: &mut [ItemId],
    ) -> Result<(), Reported> {
        // `USERNAME_CHAR_LENGTH`, `HOSTNAME_LENGTH`
        me.set_data_type_string_32(32 + 255 + 1);
        let definer = self.context.and_then(|context| cx.names.security_ctx(context));
        self.definer = definer.map(|ctx| [&ctx.priv_user, &b"@"[..], &ctx.priv_host].concat());
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let (main, now) = (cx.thd.main_security_ctx(), &cx.thd.security_ctx);
        let (user, host) = match self.current {
            true => (&now.priv_user, &now.priv_host[..]),
            false => (&main.user, main.host_or_ip()),
        };
        match &self.definer {
            Some(definer) => out.copy_from(definer, system_charset_info),
            None => out.copy_from(&[user, &b"@"[..], host].concat(), system_charset_info),
        }
        Ok(Some(()))
    }
}

/// `SOUNDEX()`
#[derive(Clone)]
pub struct ItemFuncSoundex;

/// `get_scode`
fn get_scode(wc: u32) -> u8 {
    match u8::try_from(wc).map(|c| c.to_ascii_uppercase()) {
        Ok(c @ b'A'..=b'Z') => b"01230120022455012623010202"[(c - b'A') as usize],
        _ => b'0',
    }
}

impl FuncImpl for ItemFuncSoundex {
    fn func_name(&self) -> &'static str {
        "soundex"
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
        cx.reject_vector("soundex", args)?;
        let chars = cx.base(args[0]).max_char_length();
        cx.collation_of_first("soundex", me, args)?;
        me.set_data_type_string_32(chars.max(4));
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut text = Buf::new();
        if cx.val_str(args[0], &mut text)?.is_none() {
            return Ok(None);
        }
        let cs = me.collation.collation;
        let mut rest = text.as_bytes();
        let mut next_letter = || loop {
            let (length, wc) = cs.mb_wc(rest);
            if length <= 0 {
                return None;
            }
            // Of a letter that is one byte the character set says what it is.
            let byte = (length == 1 && cs.ctype.is_some()).then_some(rest[0]);
            rest = &rest[length as usize..];
            let is_letter = match byte {
                Some(byte) => cs.isalpha(byte),
                None => u8::try_from(wc).is_ok_and(|c| c.is_ascii_alphabetic()) || wc >= 0xC0,
            };
            if is_letter {
                return Some((wc, byte));
            }
        };
        let Some((first, byte)) = next_letter() else {
            return empty(me, out);
        };
        let push = |out: &mut SqlString, wc: u32| {
            let mut character = [0; 8];
            let length = cs.wc_mb(wc, &mut character);
            out.append(&character[..length.max(0) as usize]);
            length > 0
        };
        out.copy_from(b"", cs);
        let upper = |wc: u32| u8::try_from(wc).map_or(wc, |c| c.to_ascii_uppercase() as u32);
        match byte {
            Some(byte) => out.push(byte.to_ascii_uppercase()),
            None if push(out, upper(first)) => {}
            None => return empty(me, out),
        }
        let first = byte.map_or(first, u32::from);
        let mut last = get_scode(first);
        let mut chars = 1;
        while let Some((wc, _)) = next_letter() {
            let code = get_scode(wc);
            if code != b'0' && code != last {
                if !push(out, code as u32) {
                    break;
                }
                chars += 1;
                last = code;
            }
        }
        while chars < 4 {
            push(out, b'0' as u32);
            chars += 1;
        }
        Ok(Some(()))
    }
}

/// `FORMAT()`
#[derive(Clone, Default)]
pub struct ItemFuncFormat {
    /// `None`: it is known for each row only.
    locale: Option<&'static Locale>,
}

fn my_locale_en_us() -> &'static Locale {
    my_locale_by_number(0).expect("the first one")
}

/// `get_locale`: the one named, or en_US with a warning.
pub(crate) fn get_locale(cx: &mut EvalContext, arg: ItemId) -> Result<&'static Locale, Reported> {
    let mut name = Buf::new();
    let some = cx.val_str_ascii(arg, &mut name)?;
    if some.is_some()
        && let Some(locale) = my_locale_by_name(name.as_bytes())
    {
        return Ok(locale);
    }
    let name = if some.is_some() { name.as_bytes() } else { b"NULL" };
    cx.warn_checked(errors::ER_UNKNOWN_LOCALE, &[name.into()])?;
    Ok(my_locale_en_us())
}

impl FuncImpl for ItemFuncFormat {
    fn func_name(&self) -> &'static str {
        "format"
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
        const FORMAT_MAX_DECIMALS: u32 = 30;
        cx.param_type_is_default(&args[..1], FieldType::Newdecimal)?;
        cx.param_type_is_default(&args[1..2], FieldType::Longlong)?;
        cx.param_type_is_default(&args[2..], FieldType::Varchar)?;
        cx.reject_vector("format", args)?;
        let chars = cx.base(args[0]).max_char_length();
        let cs = cx.default_charset();
        me.set_string_in(chars.wrapping_add(chars / 3 + 2 + FORMAT_MAX_DECIMALS), cs);
        self.locale = match args.get(2) {
            None => Some(my_locale_en_us()),
            Some(&arg) if cx.items[arg].basic_const_item() => Some(get_locale(&mut cx.eval(), arg)?),
            _ => None,
        };
        cx.reject_args("format", args, FieldType::Geometry)
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let Some(dec) = cx.val_int(args[1])? else {
            return Ok(None);
        };
        let locale = match self.locale {
            Some(locale) => locale,
            None => get_locale(cx, args[2])?,
        };
        let dec = (dec as i32).clamp(0, 30);
        if matches!(cx.items[args[0]].result_type(), ItemResult::Decimal | ItemResult::Int) {
            let Some(value) = cx.val_decimal(args[0])? else {
                return Ok(None);
            };
            let mut rounded = MyDecimal::default();
            let mask = mysys::decimal::E_DEC_FATAL_ERROR;
            my_decimal_round(cx.thd, mask, &value, dec, false, &mut rounded);
            strings::my_decimal2string(cx.thd, mask, &rounded, 0, 0, out);
        } else {
            let Some(value) = cx.val_real(args[0])? else {
                return Ok(None);
            };
            let value = my_double_round(value, dec as i64, false, false);
            out.set_real(value, dec as u32, my_charset_numeric);
            if !value.is_finite() {
                cx.ascii_result(me, out);
                return Ok(Some(()));
            }
        }
        let fraction = if dec > 0 { dec as usize + 1 } else { 0 };
        let first_group = locale.grouping.first().map_or(0, |&g| g as i8).max(0) as usize;
        let text = out.as_mut_vec();
        if first_group > 0 && text.len() > fraction + first_group {
            let sign = (text[0] == b'-') as usize;
            let whole = &text[sign..text.len() - fraction];
            let mut made: Vec<u8> = Vec::with_capacity(text.len() * 2);
            if fraction > 0 {
                made.extend(text[text.len() - fraction + 1..].iter().rev());
                made.push(locale.decimal_point);
            }
            let mut groups = locale.grouping.iter().map(|&g| g as usize);
            let mut group = first_group;
            let mut count = first_group;
            groups.next();
            for &digit in whole.iter().rev() {
                if count == 0 {
                    made.push(locale.thousand_sep);
                    group = groups.next().unwrap_or(group);
                    count = group;
                }
                made.push(digit);
                count -= 1;
            }
            if sign > 0 {
                made.push(b'-');
            }
            made.reverse();
            *text = made;
        } else if fraction > 0 && locale.decimal_point != b'.' {
            let at = text.len() - fraction;
            text[at] = locale.decimal_point;
        }
        cx.ascii_result(me, out);
        Ok(Some(()))
    }
}

/// `ELT()`
#[derive(Clone)]
pub struct ItemFuncElt;

impl ItemFuncElt {
    /// The argument that the first one counts to.
    fn chosen(cx: &mut EvalContext, args: &[ItemId]) -> Val<ItemId> {
        let n = cx.val_int(args[0])?;
        Ok(n.filter(|&n| n > 0 && n < args.len() as i64).map(|n| args[n as usize]))
    }
}

impl FuncImpl for ItemFuncElt {
    fn func_name(&self) -> &'static str {
        "elt"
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
        cx.param_type_is_default(&args[..1], FieldType::Longlong)?;
        cx.param_type_is_default(&args[1..], FieldType::Varchar)?;
        cx.reject_vector("elt", args)?;
        me.collation = cx.agg_for_string_result("elt", &mut args[1..])?;
        let chars = args[1..].iter().map(|&a| cx.base(a).max_char_length());
        me.set_data_type_string_32(chars.max().unwrap_or(0));
        me.nullable = true;
        Ok(())
    }
    fn val_int(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        match ItemFuncElt::chosen(cx, args)? {
            Some(arg) => cx.val_int(arg),
            None => Ok(None),
        }
    }
    fn val_real(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        match ItemFuncElt::chosen(cx, args)? {
            Some(arg) => cx.val_real(arg),
            None => Ok(None),
        }
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let Some(arg) = ItemFuncElt::chosen(cx, args)? else {
            return Ok(None);
        };
        let cs = me.collation.collation;
        let some = cx.eval_string_arg(cs, arg, out)?;
        out.set_charset(cs);
        Ok(some)
    }
}

/// `MAKE_SET()`
#[derive(Clone)]
pub struct ItemFuncMakeSet;

impl FuncImpl for ItemFuncMakeSet {
    fn func_name(&self) -> &'static str {
        "make_set"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    fn nullable_in_strict_mode(&self) -> bool {
        false
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(&args[..1], FieldType::Longlong)?;
        cx.param_type_is_default(&args[1..], FieldType::Varchar)?;
        cx.reject_vector("make_set", args)?;
        me.collation = cx.agg_for_string_result("make_set", &mut args[1..])?;
        let separators = args.len() as u32 - 2;
        let chars = args[1..].iter().map(|&a| cx.base(a).max_char_length());
        me.set_data_type_string_32(chars.fold(separators, u32::wrapping_add));
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let Some(bits) = cx.val_int(args[0])? else {
            return Ok(None);
        };
        let cs = me.collation.collation;
        out.copy_from(b"", cs);
        let mut part = Buf::new();
        let mut is_first = true;
        for (i, &arg) in args[1..].iter().enumerate().take(64) {
            if bits >> i & 1 == 0 || cx.eval_string_arg(cs, arg, &mut part)?.is_none() {
                continue;
            }
            if !is_first {
                out.append_converted(b",", my_charset_bin);
            }
            is_first = false;
            out.append(part.as_bytes());
        }
        Ok(Some(()))
    }
}

/// `CHAR(... USING charset)`
#[derive(Clone)]
pub struct ItemFuncChar(pub Option<&'static CharsetInfo>);

impl FuncImpl for ItemFuncChar {
    fn func_name(&self) -> &'static str {
        "char"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    fn init(&mut self, me: &mut ItemBase) {
        me.collation.set_collation(self.0.unwrap_or(my_charset_bin));
    }
    fn null_on_null(&self) -> bool {
        false
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Longlong)?;
        cx.reject_vector("char", args)?;
        me.set_data_type_string_32(args.len() as u32 * 4);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        out.copy_from(b"", me.collation.collation);
        for &arg in args {
            let Some(number) = cx.val_int(arg)? else {
                continue;
            };
            let bytes = (number as u32).to_be_bytes();
            let zeros = bytes.iter().position(|&b| b != 0).unwrap_or(3);
            // As `String::append` does it: a character that is not whole gets zeros before it.
            out.append_converted(&bytes[zeros..], my_charset_bin);
        }
        cx.check_well_formed_result(out, false, true)
    }
}

/// `REPEAT()`
#[derive(Clone)]
pub struct ItemFuncRepeat;

/// `resolve_type` of what is as long as an argument says: `chars` of that number, or as long as text can be.
fn length_by_argument(
    cx: &mut ResolveContext,
    me: &mut ItemBase,
    arg: ItemId,
    chars: impl Fn(u64) -> u64,
) -> Result<(), Reported> {
    match cx.known_int(arg)? {
        Some(Some(count)) => {
            me.set_data_type_string(chars((count as u64).min(INT_MAX32 as u64)));
            cx.nullable_if_too_long(me);
        }
        _ => {
            me.set_data_type_string_32(MAX_BLOB_WIDTH);
            me.nullable = true;
        }
    }
    Ok(())
}

impl FuncImpl for ItemFuncRepeat {
    fn func_name(&self) -> &'static str {
        "repeat"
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
        cx.param_type_is_default(&args[..1], FieldType::Varchar)?;
        cx.param_type_is_default(&args[1..], FieldType::Longlong)?;
        cx.reject_vector("repeat", args)?;
        cx.collation_of_first("repeat", me, args)?;
        let chars = cx.base(args[0]).max_char_length() as u64;
        length_by_argument(cx, me, args[1], |count| chars * count)
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        if cx.val_str(args[0], out)?.is_none() {
            return Ok(None);
        }
        let Some(count) = cx.wide_int(args[1])? else {
            return Ok(None);
        };
        if count <= 0 {
            return empty(me, out);
        }
        let count = count.min(INT_MAX32 as i128) as u64;
        if out.is_empty() || count == 1 {
            return Ok(Some(()));
        }
        let length = out.len() as u64;
        if length > cx.thd.variables.max_allowed_packet / count {
            return cx.packet_overflow("repeat");
        }
        let bytes = out.as_mut_vec();
        bytes.reserve_exact((length * (count - 1)) as usize);
        for _ in 1..count {
            bytes.extend_from_within(..length as usize);
        }
        Ok(Some(()))
    }
}

/// `SPACE()`
#[derive(Clone)]
pub struct ItemFuncSpace;

impl FuncImpl for ItemFuncSpace {
    fn func_name(&self) -> &'static str {
        "space"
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
        cx.reject_vector("space", args)?;
        me.collation = DTCollation {
            collation: cx.default_charset(),
            derivation: Derivation::Coercible,
            repertoire: MY_REPERTOIRE_ASCII,
        };
        match cx.known_int(args[0])? {
            Some(count) => {
                let count = count.unwrap_or(0).clamp(0, INT_MAX32 as i128);
                me.set_data_type_string(count as u64);
                cx.nullable_if_too_long(me);
            }
            None => {
                me.set_data_type_string_32(MAX_BLOB_WIDTH);
                me.nullable = true;
            }
        }
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let Some(count) = cx.wide_int(args[0])? else {
            return Ok(None);
        };
        if count <= 0 {
            return empty(me, out);
        }
        let cs = me.collation.collation;
        let length = count.min(INT_MAX32 as i128) as u64 * cs.mbminlen as u64;
        if cx.is_too_long(length) {
            return cx.packet_overflow("space");
        }
        out.copy_from(b"", cs);
        out.as_mut_vec().resize(length as usize, b' ');
        if cs.mbminlen > 1 {
            cs.fill(out.as_mut_vec(), b' ' as u32);
        }
        Ok(Some(()))
    }
}

/// `LPAD()`, `RPAD()`
#[derive(Clone)]
pub struct ItemFuncPad {
    pub right: bool,
}

impl FuncImpl for ItemFuncPad {
    fn func_name(&self) -> &'static str {
        if self.right { "rpad" } else { "lpad" }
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
        let name = self.func_name();
        cx.param_type_is_default(&args[1..2], FieldType::Longlong)?;
        cx.param_type_is_default(args, FieldType::Varchar)?;
        cx.reject_vector(name, args)?;
        cx.collation_of_first(name, me, args)?;
        let collation = me.collation;
        cx.simplify_string_args(&collation, &mut args[2..])?;
        length_by_argument(cx, me, args[1], |count| count)
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let cs = me.collation.collation;
        let (mut text, mut pad) = (Buf::new(), Buf::new());
        if cx.eval_string_arg(cs, args[0], &mut text)?.is_none() || cx.eval_string_arg(cs, args[2], &mut pad)?.is_none()
        {
            return Ok(None);
        }
        let Some(count) = cx.wide_int(args[1])?.filter(|&n| n >= 0) else {
            return Ok(None);
        };
        let count = count.min(INT_MAX32 as i128) as usize;
        let chars = text.numchars();
        if count <= chars {
            let end = text.charpos(count, 0).min(text.len());
            out.copy_from(&text.as_bytes()[..end], text.charset());
            return Ok(Some(()));
        }
        let missing = count - chars;
        if cx.is_too_long(text.len() as u64 + missing as u64 * cs.mbmaxlen as u64) {
            return cx.packet_overflow(self.func_name());
        }
        out.copy_from(if self.right { text.as_bytes() } else { b"" }, cs);
        let pad_chars = pad.numchars().max(1);
        for _ in 0..if pad.is_empty() { 0 } else { missing / pad_chars } {
            out.append(pad.as_bytes());
        }
        let rest = pad.charpos(missing % pad_chars, 0).min(pad.len());
        out.append(&pad.as_bytes()[..rest]);
        if !self.right {
            out.append(text.as_bytes());
        }
        Ok(Some(()))
    }
}

fn wrong_uuid(cx: &mut EvalContext, value: &SqlString, name: &'static str) -> Reported {
    let shown = ErrConvString::from_bytes(value.as_bytes(), value.charset());
    let args = ["string".into(), shown.as_bytes().into(), name.into()];
    cx.thd.my_error(errors::ER_WRONG_VALUE_FOR_TYPE, &args)
}

/// `UUID_TO_BIN()`
#[derive(Clone)]
pub struct ItemFuncUuidToBin;

impl FuncImpl for ItemFuncUuidToBin {
    fn func_name(&self) -> &'static str {
        "uuid_to_bin"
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
        cx.param_type_is_default(&args[1..], FieldType::Longlong)?;
        cx.param_type_is_default(args, FieldType::Varchar)?;
        cx.reject_vector("uuid_to_bin", args)?;
        me.set_string_in(16, my_charset_bin);
        me.nullable = true;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut text = Buf::new();
        if cx.val_str(args[0], &mut text)?.is_none() {
            return Ok(None);
        }
        if !session::uuid::is_valid(text.as_bytes()) {
            return Err(wrong_uuid(cx, &text, "uuid_to_bin"));
        }
        let mut digits = text.as_bytes().iter().filter_map(|&c| (c as char).to_digit(16));
        let mut bytes: [u8; 16] = std::array::from_fn(|_| {
            let mut next = || digits.next().unwrap_or(0) as u8;
            next() << 4 | next()
        });
        if let Some(&swap) = args.get(1)
            && cx.val_bool(swap)? == Some(true)
        {
            // Time high, time mid, time low.
            bytes[..8].rotate_left(4);
            bytes[..4].rotate_left(2);
        }
        out.copy_from(&bytes, my_charset_bin);
        Ok(Some(()))
    }
}

/// `BIN_TO_UUID()`
#[derive(Clone)]
pub struct ItemFuncBinToUuid;

impl FuncImpl for ItemFuncBinToUuid {
    fn func_name(&self) -> &'static str {
        "bin_to_uuid"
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
        cx.param_type_is_default(&args[1..], FieldType::Longlong)?;
        cx.param_type_is_default(args, FieldType::Varchar)?;
        cx.reject_vector("bin_to_uuid", args)?;
        let cs = cx.default_charset();
        me.set_string_in(36, cs);
        me.nullable = true;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut value = Buf::new();
        if cx.val_str(args[0], &mut value)?.is_none() {
            return Ok(None);
        }
        let Ok(mut bytes) = <[u8; 16]>::try_from(value.as_bytes()) else {
            return Err(wrong_uuid(cx, &value, "bin_to_uuid"));
        };
        if let Some(&swap) = args.get(1)
            && cx.val_bool(swap)? == Some(true)
        {
            bytes[..4].rotate_left(2);
            bytes[..8].rotate_left(4);
        }
        out.clear();
        for (i, byte) in bytes.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                out.push(b'-');
            }
            out.append(format!("{byte:02x}").as_bytes());
        }
        cx.ascii_result(me, out);
        Ok(Some(()))
    }
}

/// `IS_UUID()`
#[derive(Clone)]
pub struct ItemFuncIsUuid;

impl FuncImpl for ItemFuncIsUuid {
    fn func_name(&self) -> &'static str {
        "is_uuid"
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
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_vector("is_uuid", args)?;
        cx.param_type_is_default(args, FieldType::Varchar)?;
        me.nullable = true;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let mut text = Buf::new();
        let some = cx.val_str(args[0], &mut text)?;
        Ok(some.map(|()| session::uuid::is_valid(text.as_bytes()) as i64))
    }
}

/// `CONV()`
#[derive(Clone)]
pub struct ItemFuncConv;

/// `longlong2str`: digits in upper case; with a negative base the number has a sign.
fn longlong2str(value: i64, base: i32) -> String {
    let mut rest = if base < 0 { value.unsigned_abs() } else { value as u64 };
    let radix = base.unsigned_abs() as u64;
    let mut digits = Vec::new();
    loop {
        digits.push(
            char::from_digit((rest % radix) as u32, 36)
                .unwrap_or('0')
                .to_ascii_uppercase(),
        );
        rest /= radix;
        if rest == 0 {
            break;
        }
    }
    if base < 0 && value < 0 {
        digits.push('-');
    }
    digits.iter().rev().collect()
}

impl FuncImpl for ItemFuncConv {
    fn func_name(&self) -> &'static str {
        "conv"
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
        cx.reject_vector("conv", args)?;
        let cs = cx.default_charset();
        me.set_string_in(65, cs);
        me.nullable = true;
        cx.reject_args("conv", args, FieldType::Geometry)
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut text = Buf::new();
        if cx.val_str(args[0], &mut text)?.is_none() {
            return Ok(None);
        }
        let Some(from_base) = cx.val_int(args[1])? else {
            return Ok(None);
        };
        let Some(to_base) = cx.val_int(args[2])? else {
            return Ok(None);
        };
        let (from_base, to_base) = (from_base as i32, to_base as i32);
        let fits = |base: i32| (2..=36).contains(&base.unsigned_abs());
        if !fits(from_base) || !fits(to_base) || text.is_empty() {
            return Ok(None);
        }
        let item = &cx.items[args[0]];
        let value = if item.base.data_type == FieldType::Bit || matches!(item.kind, ItemKind::HexBin(_)) {
            cx.val_int(args[0])?.unwrap_or(0)
        } else {
            let cs = text.charset();
            let base = from_base.unsigned_abs();
            let (mut value, error) = if from_base < 0 {
                let read = cs.strntoll(text.as_bytes(), base);
                (read.value, read.error)
            } else {
                let read = cs.strntoull(text.as_bytes(), base);
                (read.value as i64, read.error)
            };
            if error != 0 {
                if from_base > 0 {
                    let mut decimal = MyDecimal::default();
                    strings::str2my_decimal(&mut (), 0, text.as_bytes(), cs, &mut decimal);
                    if decimal.sign {
                        value = 0;
                    }
                }
                let shown = ErrConvString::from_bytes(text.as_bytes(), cs);
                let args = ["DECIMAL".into(), shown.as_bytes().into()];
                cx.warn_checked(errors::ER_TRUNCATED_WRONG_VALUE, &args)?;
            }
            value
        };
        out.copy_from(longlong2str(value, to_base).as_bytes(), me.collation.collation);
        Ok(Some(()))
    }
}

/// `HEX()`
#[derive(Clone)]
pub struct ItemFuncHex;

impl FuncImpl for ItemFuncHex {
    fn func_name(&self) -> &'static str {
        "hex"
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
        let length = match cx.result_type(args[0]) {
            ItemResult::String => cx.base(args[0]).max_length.wrapping_mul(2),
            _ => 16,
        };
        let cs = cx.default_charset();
        me.set_string_in(length, cs);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        if cx.items[args[0]].result_type() != ItemResult::String {
            let Some(value) = cx.val_int(args[0])? else {
                return Ok(None);
            };
            out.copy_from(format!("{value:X}").as_bytes(), my_charset_numeric);
            cx.ascii_result(me, out);
            return Ok(Some(()));
        }
        let mut value = Buf::new();
        if cx.val_str(args[0], &mut value)?.is_none() {
            return Ok(None);
        }
        const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
        let digits = |b: &u8| [DIGITS[(b >> 4) as usize], DIGITS[(b & 15) as usize]];
        out.clear().extend(value.as_bytes().iter().flat_map(digits));
        cx.ascii_result(me, out);
        Ok(Some(()))
    }
}

/// `UNHEX()`
#[derive(Clone)]
pub struct ItemFuncUnhex;

impl FuncImpl for ItemFuncUnhex {
    fn func_name(&self) -> &'static str {
        "unhex"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    fn init(&mut self, me: &mut ItemBase) {
        me.nullable = true;
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Varchar)?;
        cx.reject_vector("unhex", args)?;
        let length = (cx.base(args[0]).max_length as u64).div_ceil(2);
        me.collation.collation = my_charset_bin;
        me.set_data_type_string(length);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut text = Buf::new();
        if cx.val_str(args[0], &mut text)?.is_none() {
            return Ok(None);
        }
        out.copy_from(b"", my_charset_bin);
        let mut is_hex = true;
        for pair in text.as_bytes().rchunks(2).rev() {
            let value = pair
                .iter()
                .try_fold(0, |v, &c| Some(v << 4 | (c as char).to_digit(16)?));
            match value {
                Some(value) => out.push(value as u8),
                None => is_hex = false,
            }
        }
        if !is_hex {
            let shown = cx.items.to_text(cx.thd, args[0], QT_NO_DATA_EXPANSION);
            let args = ["string".into(), (&shown).into(), "unhex".into()];
            cx.warn_checked(errors::ER_WRONG_VALUE_FOR_TYPE, &args)?;
            return Ok(None);
        }
        Ok(Some(()))
    }
}

/// `CAST(a AS CHAR(n) CHARACTER SET cs)`, `CAST(a AS BINARY(n))` and `CONVERT(a USING cs)`: `Item_charset_conversion`
#[derive(Clone)]
pub struct ItemCharsetConversion {
    cast_cs: &'static CharsetInfo,
    /// -1: none is given.
    cast_length: i64,
    is_cast: bool,
    from_cs: Option<&'static CharsetInfo>,
}

impl ItemCharsetConversion {
    /// `Item_typecast_char`
    pub fn cast(cast_cs: &'static CharsetInfo, cast_length: i64) -> ItemCharsetConversion {
        ItemCharsetConversion {
            cast_cs,
            cast_length,
            is_cast: true,
            from_cs: None,
        }
    }
    /// `Item_func_conv_charset`
    pub fn convert(cast_cs: &'static CharsetInfo) -> ItemCharsetConversion {
        ItemCharsetConversion {
            is_cast: false,
            ..ItemCharsetConversion::cast(cast_cs, -1)
        }
    }
}

impl FuncImpl for ItemCharsetConversion {
    fn func_name(&self) -> &'static str {
        if self.is_cast { "cast_as_char" } else { "convert" }
    }
    fn functype(&self) -> Functype {
        if self.is_cast {
            Functype::Typecast
        } else {
            Functype::Unknown
        }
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
        /// `MAX_FIELD_BLOBLENGTH`
        const LONGEST: i64 = u32::MAX as i64;
        let to = self.cast_cs;
        if self.cast_length > LONGEST / to.mbmaxlen as i64 {
            let args = ["char(n)".into(), self.func_name().into()];
            return Err(cx.thd.my_error(errors::ER_DATA_OUT_OF_RANGE, &args));
        }
        if to != my_charset_bin {
            cx.reject_vector(self.func_name(), args)?;
        }
        let text = TypeProperties {
            data_type: FieldType::Varchar,
            unsigned_flag: false,
            collation: DTCollation::new(to, Derivation::Coercible),
        };
        cx.propagate_inherited_type(args[0], text)?;
        me.collation = DTCollation::new(to, Derivation::Implicit);
        let from = cx.base(args[0]);
        let from_cs = from.collation.collation;
        let is_ascii =
            from.collation.repertoire == MY_REPERTOIRE_ASCII && to.is_ascii_based() && from_cs.is_ascii_based();
        self.from_cs = Some(if is_ascii { to } else { from_cs });
        let chars = if self.cast_length >= 0 {
            self.cast_length as u32
        } else if to == my_charset_bin {
            from.max_length
        } else if from_cs == my_charset_bin {
            from.max_length.div_ceil(to.mbminlen)
        } else {
            from.max_char_length()
        };
        me.set_data_type_string_32(chars);
        cx.nullable_if_too_long(me);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let to = self.cast_cs;
        if self.cast_length >= 0 && cx.is_too_long(self.cast_length as u64) {
            return cx.packet_overflow(if to == my_charset_bin {
                "cast_as_binary"
            } else {
                self.func_name()
            });
        }
        let mut value = Buf::new();
        if cx.val_str(args[0], &mut value)?.is_none() {
            return Ok(None);
        }
        out.copy_converted(value.as_bytes(), self.from_cs.expect("it is resolved"), to);
        if cx.check_well_formed_result(out, false, true)?.is_none() {
            return Ok(None);
        }
        if self.cast_length < 0 {
            return Ok(Some(()));
        }
        let length = out.charpos(self.cast_length as usize, 0);
        if out.len() > length {
            let is_binary = to == my_charset_bin;
            let char_type = format!("{}({length})", if is_binary { "BINARY" } else { "CHAR" });
            let shown = ErrConvString::from_bytes(out.as_bytes(), to);
            let args = [char_type.as_str().into(), shown.as_bytes().into()];
            cx.warn_checked(errors::ER_TRUNCATED_WRONG_VALUE, &args)?;
            out.truncate(length);
        } else if to == my_charset_bin {
            out.as_mut_vec().resize(self.cast_length as usize, 0);
        }
        Ok(Some(()))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text(if self.is_cast { "cast(" } else { "convert(" });
        p.item(args[0]);
        if !self.is_cast {
            p.text(" using ");
        } else {
            p.text(" as char");
            if self.cast_length >= 0 {
                p.text(&format!("({})", self.cast_length));
            }
            p.text(" charset ");
        }
        p.text(self.cast_cs.csname);
        p.text(")");
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        let other = other.as_any().downcast_ref::<ItemCharsetConversion>();
        other.is_some_and(|o| {
            o.cast_cs == self.cast_cs && o.cast_length == self.cast_length && o.is_cast == self.is_cast
        })
    }
}

/// `COLLATE`
#[derive(Clone)]
pub struct ItemFuncSetCollation {
    pub name: Box<[u8]>,
}

impl FuncImpl for ItemFuncSetCollation {
    fn func_name(&self) -> &'static str {
        "collate"
    }
    fn functype(&self) -> Functype {
        Functype::Collate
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
        cx.reject_vector("collate", args)?;
        let Some(cs) = mysqld_collation_get_by_name(&self.name) else {
            let shown = ErrConvString::from_bytes(&self.name, system_charset_info);
            return Err(cx
                .thd
                .my_error(errors::ER_UNKNOWN_COLLATION, &[shown.as_bytes().into()]));
        };
        let text = TypeProperties {
            data_type: FieldType::Varchar,
            unsigned_flag: false,
            collation: DTCollation::new(cs, Derivation::Coercible),
        };
        cx.propagate_type(args[0], text)?;
        let from = cx.base(args[0]).collation;
        if !my_charset_same(from.collation, cs) && from.derivation != Derivation::Numeric {
            let args = [cs.m_coll_name.into(), from.collation.csname.into()];
            return Err(cx.thd.my_error(errors::ER_COLLATION_CHARSET_MISMATCH, &args));
        }
        me.collation = DTCollation {
            collation: cs,
            derivation: Derivation::Explicit,
            repertoire: from.repertoire,
        };
        me.set_data_type_string_32(cx.base(args[0]).max_char_length());
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let some = cx.val_str(args[0], out)?;
        cx.thd.check_error()?;
        out.set_charset(me.collation.collation);
        Ok(some)
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("(");
        p.item(args[0]);
        p.text(" collate ");
        p.bytes(&self.name);
        p.text(")");
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        let other = other.as_any().downcast_ref::<ItemFuncSetCollation>();
        other.is_some_and(|o| o.name.eq_ignore_ascii_case(&self.name))
    }
}

/// `mysqld_collation_get_by_name`; `utf8_...` is `utf8mb3_...`.
pub fn mysqld_collation_get_by_name(name: &[u8]) -> Option<&'static CharsetInfo> {
    strings::find_by_name(name).or_else(|| match name.split_at_checked(5) {
        Some((prefix, rest)) if prefix.eq_ignore_ascii_case(b"utf8_") => {
            strings::find_by_name(&[b"utf8mb3_", rest].concat())
        }
        _ => None,
    })
}

/// `CHARSET()`, `COLLATION()`
#[derive(Clone)]
pub struct ItemFuncCharset {
    pub collation: bool,
}

impl FuncImpl for ItemFuncCharset {
    fn func_name(&self) -> &'static str {
        if self.collation { "collation" } else { "charset" }
    }
    fn base(&self) -> Base {
        Base::Str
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
        cx.param_type_is_default(args, FieldType::Varchar)?;
        me.set_string_in(64, system_charset_info);
        me.nullable = false;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let cs = cx.items.charset_for_protocol(args[0]);
        let name = if self.collation { cs.m_coll_name } else { cs.csname };
        out.copy_from(name.as_bytes(), system_charset_info);
        Ok(Some(()))
    }
}

/// `WEIGHT_STRING()`
#[derive(Clone)]
pub struct ItemFuncWeightString {
    pub result_length: u32,
    pub num_codepoints: u32,
    pub flags: u32,
    pub as_binary: bool,
}

impl ItemFuncWeightString {
    /// `m_field_ref`: a column of a date or time, whose sort key is the longest it gives.
    fn field_ref(items: &Items, arg: ItemId) -> Option<&handler::Field> {
        let Item { base, kind } = &items[arg];
        let is_date = matches!(kind, ItemKind::Field(_)) && base.is_temporal() && base.data_type != FieldType::Year;
        items.field_of(arg).filter(|_| is_date)
    }
}

impl FuncImpl for ItemFuncWeightString {
    fn func_name(&self) -> &'static str {
        "weight_string"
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
        cx.reject_vector("weight_string", args)?;
        let from = cx.base(args[0]);
        let cs = from.collation.collation;
        me.collation = DTCollation::new(my_charset_bin, from.collation.derivation);
        self.flags &= strings::MY_STRXFRM_PAD_TO_MAXLEN;
        let length = if let Some(field) = ItemFuncWeightString::field_ref(cx.items, args[0]) {
            field.pack_length()
        } else if self.result_length > 0 {
            self.result_length
        } else {
            let chars = from.max_char_length_in(my_charset_bin).max(self.num_codepoints.into());
            cs.strnxfrmlen(cs.mbmaxlen as usize * chars as usize) as u32
        };
        me.set_data_type_string_32(length.max(8));
        me.nullable = true;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let item = &cx.items[args[0]];
        let cs = item.base.collation.collation;
        let max_length = cx.thd.variables.max_allowed_packet;
        let is_temporal = item.base.is_temporal() && item.base.data_type != FieldType::Year;
        // The number of an ENUM or SET is what it is sorted by.
        let is_enum = cx
            .items
            .field_of(args[0])
            .is_some_and(|f| matches!(f.kind, handler::FieldKind::Enum { .. } | handler::FieldKind::Set { .. }));
        if is_temporal || is_enum || item.result_type() == ItemResult::Int {
            let value = match item.base.data_type {
                FieldType::Time => cx.val_time(args[0])?.map(|t| t.for_comparison()),
                FieldType::Date => cx.val_date(args[0], 0)?.map(|d| d.for_comparison().into()),
                _ if is_temporal => cx.val_date_temporal(args[0])?,
                _ => cx.val_int(args[0])?,
            };
            let sign = if item.base.unsigned_flag { 0 } else { 1 << 63 };
            return Ok(value.map(|v| out.copy_from(&(v as u64 ^ sign).to_be_bytes(), my_charset_bin)));
        }
        if item.result_type() != ItemResult::String {
            return Ok(None);
        }
        let mut input = Buf::new();
        if cx.val_str(args[0], &mut input)?.is_none() {
            return Ok(None);
        }
        let wanted = self.num_codepoints as usize;
        let size = match self.result_length {
            0 => cs.strnxfrmlen(cs.mbmaxlen as usize * input.len().max(wanted)),
            length => length as usize,
        };
        let even = size + size % 2;
        if even as u64 > max_length {
            return cx.packet_overflow("weight_string");
        }
        out.copy_from(b"", my_charset_bin);
        out.as_mut_vec().resize(even, 0);
        let mut text = input.as_bytes();
        let mut codepoints = wanted;
        if wanted > 0 {
            text = &text[..cs.charpos(text, wanted).min(text.len())];
        } else {
            codepoints = cs.numchars(text);
        }
        let length = cs.strnxfrm(out.as_mut_vec(), codepoints as u32, text, self.flags);
        out.truncate(if length == even { size } else { length });
        Ok(Some(()))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("weight_string(");
        p.item(args[0]);
        if self.num_codepoints != 0 && !self.as_binary {
            p.text(&format!(" as char({})", self.num_codepoints));
        }
        p.text(")");
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        let other = other.as_any().downcast_ref::<ItemFuncWeightString>();
        other.is_some_and(|o| o.num_codepoints == self.num_codepoints && o.flags == self.flags)
    }
}

/// `LOAD_FILE()`
#[derive(Clone)]
pub struct ItemLoadFile;

/// `is_secure_file_path`: whether `--secure-file-priv` allows the file.
fn is_secure_file_path(path: &std::path::Path) -> bool {
    let allowed = session::GLOBAL.secure_file_priv.get();
    let allowed = allowed.as_deref().unwrap_or_default();
    if allowed.is_empty() {
        return true;
    }
    if allowed.eq_ignore_ascii_case(b"NULL") {
        return false;
    }
    let allowed = String::from_utf8_lossy(allowed);
    match (path.canonicalize(), std::path::Path::new(&*allowed).canonicalize()) {
        (Ok(path), Ok(allowed)) => path.starts_with(allowed),
        _ => false,
    }
}

impl FuncImpl for ItemLoadFile {
    fn func_name(&self) -> &'static str {
        "load_file"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    fn initial_pseudo_tables(&self) -> TableMap {
        INNER_TABLE_BIT
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Varchar)?;
        cx.reject_vector("load_file", args)?;
        me.collation = DTCollation::new(my_charset_bin, Derivation::Coercible);
        me.set_data_type_blob(FieldType::LongBlob, MAX_BLOB_WIDTH);
        me.nullable = true;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        const FILE_ACL: u64 = 1 << 9;
        let mut name = Buf::new();
        if cx.val_str(args[0], &mut name)?.is_none() || !cx.thd.security_ctx.check_access(FILE_ACL) {
            return Ok(None);
        }
        let data_home = session::GLOBAL.datadir.get();
        let data_home = String::from_utf8_lossy(data_home.as_deref().unwrap_or_default()).into_owned();
        let path = std::path::Path::new(&data_home).join(&*String::from_utf8_lossy(name.as_bytes()));
        if !is_secure_file_path(&path) {
            return Ok(None);
        }
        let Ok(about) = std::fs::metadata(&path) else {
            return Ok(None);
        };
        if !about.is_file() {
            return Err(cx
                .thd
                .my_error(errors::ER_TEXTFILE_NOT_READABLE, &[name.as_bytes().into()]));
        }
        if cx.is_too_long(about.len()) {
            return cx.packet_overflow("load_file");
        }
        let Ok(bytes) = std::fs::read(&path) else {
            return Ok(None);
        };
        *out = SqlString::from_vec(bytes, my_charset_bin);
        Ok(Some(()))
    }
}

/// `EXPORT_SET()`
#[derive(Clone)]
pub struct ItemFuncExportSet;

impl FuncImpl for ItemFuncExportSet {
    fn func_name(&self) -> &'static str {
        "export_set"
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
        cx.reject_vector("export_set", args)?;
        let texts = args.len().min(4);
        cx.param_type_is_default(&args[..1], FieldType::Longlong)?;
        cx.param_type_is_default(&args[1..texts], FieldType::Varchar)?;
        cx.param_type_is_default(&args[texts..], FieldType::Longlong)?;
        me.collation = cx.agg_for_string_result("export_set", &mut args[1..texts])?;
        let cs = me.collation.collation;
        let chars = |i: usize| cx.base(args[i]).max_char_length_in(cs);
        let separator = if args.len() > 3 { chars(3) } else { 1 };
        me.set_data_type_string(chars(1).max(chars(2)) * 64 + separator * 63);
        cx.nullable_if_too_long(me);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let cs = me.collation.collation;
        let Some(set) = cx.val_int(args[0])? else {
            return Ok(None);
        };
        let (mut yes, mut no, mut separator) = (Buf::new(), Buf::new(), Buf::new());
        if cx.eval_string_arg(cs, args[1], &mut yes)?.is_none() || cx.eval_string_arg(cs, args[2], &mut no)?.is_none() {
            return Ok(None);
        }
        let mut count = 64;
        if let Some(&arg) = args.get(4) {
            match cx.val_int(arg)? {
                Some(n) => count = (n as u64).min(64),
                None => return Ok(None),
            }
        }
        match args.get(3) {
            Some(&arg) => {
                if cx.eval_string_arg(cs, arg, &mut separator)?.is_none() {
                    return Ok(None);
                }
            }
            None => {
                separator.copy_converted(b",", my_charset_latin1, cs);
            }
        }
        let longest = count * yes.len().max(no.len()) as u64 + count.saturating_sub(1) * separator.len() as u64;
        if cx.is_too_long(longest) {
            return cx.packet_overflow("export_set");
        }
        out.copy_from(b"", cs);
        for i in 0..count {
            if i > 0 {
                out.append(separator.as_bytes());
            }
            out.append(if set >> i & 1 != 0 {
                yes.as_bytes()
            } else {
                no.as_bytes()
            });
        }
        Ok(Some(()))
    }
}

/// `QUOTE()`
#[derive(Clone)]
pub struct ItemFuncQuote;

impl FuncImpl for ItemFuncQuote {
    fn func_name(&self) -> &'static str {
        "quote"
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
        cx.reject_vector("quote", args)?;
        cx.param_type_is_default(args, FieldType::Varchar)?;
        let length = cx.base(args[0]).max_char_length() as u64 * 2 + 2;
        me.collation = cx.base(args[0]).collation;
        if me.collation.collation == my_charset_bin {
            let cs = cx.default_charset();
            me.collation.set_collation(cs);
        }
        me.set_data_type_string(length.max(4));
        cx.nullable_if_too_long(me);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let cs = me.collation.collation;
        let mut text = Buf::new();
        if cx.eval_string_arg(cs, args[0], &mut text)?.is_none() {
            out.copy_converted(b"NULL", my_charset_latin1, cs);
            return Ok(Some(()));
        }
        out.copy_from(b"", cs);
        let mut push = |wc: u32| {
            let mut character = [0; 8];
            let length = if cs.mbmaxlen == 1 {
                character[0] = wc as u8;
                1
            } else {
                cs.wc_mb(wc, &mut character).max(0) as usize
            };
            out.append(&character[..length]);
        };
        push(b'\'' as u32);
        let mut rest = text.as_bytes();
        while !rest.is_empty() {
            let (length, wc) = if cs.mbmaxlen == 1 {
                (1, rest[0] as u32)
            } else {
                cs.mb_wc(rest)
            };
            let (length, wc) = match length {
                // Bytes that are no character of Unicode.
                -2 | -3 => (-length, b'?' as u32),
                ..=0 => return empty(me, out),
                _ => (length, wc),
            };
            rest = &rest[(length as usize).min(rest.len())..];
            let escaped = match wc {
                0 => Some(b'0'),
                0x1a => Some(b'Z'),
                0x27 | 0x5c => Some(wc as u8),
                _ => None,
            };
            if escaped.is_some() {
                push(b'\\' as u32);
            }
            push(escaped.map_or(wc, u32::from));
        }
        push(b'\'' as u32);
        if cx.is_too_long(out.len() as u64) {
            return cx.packet_overflow("quote");
        }
        Ok(Some(()))
    }
}

/// `CRC32()`
#[derive(Clone)]
pub struct ItemFuncCrc32;

impl FuncImpl for ItemFuncCrc32 {
    fn func_name(&self) -> &'static str {
        "crc32"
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
        me.max_length = 10;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let mut value = Buf::new();
        let some = cx.val_str(args[0], &mut value)?;
        Ok(some.map(|()| mysys::my_checksum(0, value.as_bytes()) as i64))
    }
}

/// `UNCOMPRESSED_LENGTH()`
#[derive(Clone)]
pub struct ItemFuncUncompressedLength;

impl FuncImpl for ItemFuncUncompressedLength {
    fn func_name(&self) -> &'static str {
        "uncompressed_length"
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
        cx.param_type_is_default(args, FieldType::Varchar)?;
        cx.reject_vector("uncompressed_length", args)?;
        me.max_length = 11;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let mut value = Buf::new();
        if cx.val_str(args[0], &mut value)?.is_none() {
            return Ok(None);
        }
        match value.as_bytes() {
            [] => Ok(Some(0)),
            [a, b, c, d, _, ..] => Ok(Some((u32::from_le_bytes([*a, *b, *c, *d]) & 0x3FFF_FFFF) as i64)),
            _ => {
                cx.warn_checked(errors::ER_ZLIB_Z_DATA_ERROR, &[])?;
                Ok(Some(0))
            }
        }
    }
}

/// `COMPRESS()`: the length of the text, then its compressed form.
#[derive(Clone)]
pub struct ItemFuncCompress;

impl FuncImpl for ItemFuncCompress {
    fn func_name(&self) -> &'static str {
        "compress"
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
        me.set_data_type_string(5 + mysys::deflate::compress_bound(cx.base(args[0]).max_length.into()));
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        if cx.val_str(args[0], out)?.is_none() {
            return Ok(None);
        }
        if out.is_empty() {
            return Ok(Some(()));
        }
        let compressed = mysys::deflate::compress(out.as_bytes());
        let mut made = (out.len() as u32 & 0x3FFF_FFFF).to_le_bytes().to_vec();
        made.extend_from_slice(&compressed);
        // A space at the end would be lost in a CHAR.
        if made.last() == Some(&b' ') {
            made.push(b'.');
        }
        *out = SqlString::from_vec(made, my_charset_bin);
        Ok(Some(()))
    }
}

/// `UNCOMPRESS()`
#[derive(Clone)]
pub struct ItemFuncUncompress;

impl FuncImpl for ItemFuncUncompress {
    fn func_name(&self) -> &'static str {
        "uncompress"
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
        cx.reject_vector("uncompress", args)?;
        cx.param_type_is_default(args, FieldType::Varchar)?;
        me.nullable = true;
        me.set_data_type_string_32(MAX_BLOB_WIDTH);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        use miniz_oxide::inflate::{TINFLStatus, decompress_to_vec_zlib_with_limit};
        if cx.val_str(args[0], out)?.is_none() {
            return Ok(None);
        }
        let Some((length, data)) = out
            .as_bytes()
            .split_first_chunk::<4>()
            .filter(|(_, data)| !data.is_empty())
        else {
            if out.is_empty() {
                return Ok(Some(()));
            }
            cx.warn_checked(errors::ER_ZLIB_Z_DATA_ERROR, &[])?;
            return Ok(None);
        };
        let length = u32::from_le_bytes(*length) & 0x3FFF_FFFF;
        if cx.is_too_long(length.into()) {
            let args = [(cx.thd.variables.max_allowed_packet as i32).into()];
            cx.warn_checked(errors::ER_TOO_BIG_FOR_UNCOMPRESS, &args)?;
            return Ok(None);
        }
        match decompress_to_vec_zlib_with_limit(data, length as usize) {
            Ok(bytes) => {
                *out = SqlString::from_vec(bytes, my_charset_bin);
                Ok(Some(()))
            }
            Err(e) => {
                let code = match e.status {
                    TINFLStatus::HasMoreOutput => errors::ER_ZLIB_Z_BUF_ERROR,
                    _ => errors::ER_ZLIB_Z_DATA_ERROR,
                };
                cx.warn_checked(code, &[])?;
                Ok(None)
            }
        }
    }
}

/// `UUID()`
#[derive(Clone)]
pub struct ItemFuncUuid;

impl FuncImpl for ItemFuncUuid {
    fn func_name(&self) -> &'static str {
        "uuid"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    fn initial_pseudo_tables(&self) -> TableMap {
        RAND_TABLE_BIT
    }
    fn resolve_type(
        &mut self,
        _cx: &mut ResolveContext,
        me: &mut ItemBase,
        _args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.collation = DTCollation {
            collation: system_charset_info,
            derivation: Derivation::Coercible,
            repertoire: MY_REPERTOIRE_ASCII,
        };
        me.set_data_type_string_32(36);
        Ok(())
    }
    fn str_op(&self, _cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId], out: &mut SqlString) -> Val<()> {
        out.copy_from(session::uuid::mysql_generate_uuid().as_bytes(), system_charset_info);
        Ok(Some(()))
    }
}

/// `CURRENT_ROLE()`
#[derive(Clone)]
pub struct ItemFuncCurrentRole;

impl FuncImpl for ItemFuncCurrentRole {
    fn func_name(&self) -> &'static str {
        "current_role"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    fn init(&mut self, me: &mut ItemBase) {
        me.collation = sysconst();
    }
    fn resolve_type(
        &mut self,
        _cx: &mut ResolveContext,
        me: &mut ItemBase,
        _args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.set_data_type_string_32(MAX_BLOB_WIDTH);
        Ok(())
    }
    /// `func_current_role`
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut roles: Vec<_> = cx.thd.security_ctx.active_roles.iter().collect();
        roles.sort();
        let names: Vec<_> = roles.iter().map(|role| role.auth_str()).collect();
        let text = if names.is_empty() {
            b"NONE".to_vec()
        } else {
            names.join(&b","[..])
        };
        out.copy_from(&text, system_charset_info);
        Ok(Some(()))
    }
}

/// `VALIDATE_PASSWORD_STRENGTH()`
#[derive(Clone)]
pub struct ItemFuncValidatePasswordStrength;

impl FuncImpl for ItemFuncValidatePasswordStrength {
    fn func_name(&self) -> &'static str {
        "validate_password_strength"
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
        cx.param_type_is_default(args, FieldType::Varchar)?;
        me.max_length = 10;
        me.nullable = true;
        Ok(())
    }
    /// `calculate_password_strength`
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let mut given = Buf::new();
        if cx.val_str(args[0], &mut given)?.is_none() {
            return Ok(None);
        }
        // The bytes are taken for `utf8mb3`, whatever the character set of the argument is.
        let strength = session::services::calculate_password_strength(cx.thd, given.as_bytes());
        Ok(Some(strength.into()))
    }
}

/// `ETAG()`: the sum of the hashes of its arguments.
#[derive(Clone)]
pub struct ItemFuncEtag;

impl FuncImpl for ItemFuncEtag {
    fn func_name(&self) -> &'static str {
        "etag"
    }
    fn functype(&self) -> Functype {
        Functype::Etag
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
        let cs = cx.default_charset();
        me.set_string_in(32, cs);
        me.nullable = false;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut sum = 0u128;
        let mut value = Buf::new();
        for &arg in args {
            let hashed: Cow<[u8]> = match cx.items[arg].base.data_type {
                FieldType::Json => return Err(cx.thd.my_error(errors::ER_NOT_SUPPORTED_YET, &["ETAG of JSON".into()])),
                FieldType::Geometry | FieldType::Vector => {
                    return Err(cx.thd.my_error(errors::ER_ETAG_NOT_SUPPORTED, &["etag".into()]));
                }
                _ => match cx.val_str(arg, &mut value)? {
                    None => Cow::Borrowed(&[1, 0]),
                    Some(()) if value.is_empty() => Cow::Borrowed(&[0]),
                    Some(()) => Cow::Borrowed(value.as_bytes()),
                },
            };
            sum = sum.wrapping_add(xxhash_rust::xxh3::xxh3_128(&hashed));
        }
        out.copy_from(format!("{sum:032x}").as_bytes(), me.collation.collation);
        Ok(Some(()))
    }
}
