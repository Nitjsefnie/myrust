// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/field.cc (Field_str, Field_longstr, Field_string, Field_varstring, Field_blob, Field_vector, Field_enum,
// Field_set, Field_bit), sql-common/sql_string.cc (well_formed_copy_nchars).

//! Text, bytes, the values of ENUM and SET, and bits in a record.

use crate::field::{err_conv, only_end_space, truncated_wrong_value};
use crate::field_num::{first, test_if_important_data};
use crate::{Field, FieldKind, Record, TypeConversionStatus, TypeConversionStatus::*, Typelib};
use mysys::MyDecimal;
use mysys::decimal::{E_DEC_FATAL_ERROR, E_DEC_OK, E_DEC_OVERFLOW, decimal2double};
use mysys::dtoa::{FLOATING_POINT_BUFFER, GcvtArg, my_gcvt};
use mysys::my_decimal::{DecimalCheck, int2my_decimal};
use session::{CheckFields, MODE_PAD_CHAR_TO_FULL_LENGTH, Reported, Severity, SqlMode, Thd};
use strings::*;

/// What `well_formed_copy_nchars` has done.
#[derive(Clone, Copy, Debug, Default)]
pub struct WellFormedCopy {
    /// The bytes written.
    pub length: usize,
    /// Where the first byte is that belongs to no character.
    pub well_formed_error: Option<usize>,
    /// Where the first character is that the other character set does not have.
    pub cannot_convert_error: Option<usize>,
    /// Where copying ended.
    pub from_end: usize,
}

/// Copies `nchars` characters at most to another character set, wrong ones as '?' if they have to be converted, else up to the first.
pub fn well_formed_copy_nchars(
    to_cs: &CharsetInfo,
    to: &mut [u8],
    from_cs: &CharsetInfo,
    from: &[u8],
    mut nchars: usize,
) -> WellFormedCopy {
    let mut done = WellFormedCopy::default();
    if to_cs == my_charset_bin || from_cs == my_charset_bin || my_charset_same(from_cs, to_cs) {
        let (min, max) = (to_cs.mbminlen as usize, to_cs.mbmaxlen as usize);
        if to.len() < min || nchars == 0 {
            return done;
        }
        if to_cs == my_charset_bin {
            let length = nchars.min(to.len()).min(from.len());
            to[..length].copy_from_slice(&from[..length]);
            (done.length, done.from_end) = (length, length);
            return done;
        }
        let (mut start, mut written) = (0, 0);
        let offset = from.len() % min;
        if offset != 0 && from_cs == my_charset_bin {
            // The first character is not whole: zeros go before it.
            to[..min - offset].fill(0);
            to[min - offset..min].copy_from_slice(&from[..offset]);
            if to_cs.well_formed_len(&to[..min], 1).0 != min {
                done.well_formed_error = Some(0);
                return done;
            }
            nchars -= 1;
            (start, written) = (offset, min);
        }
        let rest = &from[start..];
        let to = &mut to[written..];
        let mut min_length = rest.len().min(to.len());
        if max > 1 && max == min {
            min_length -= min_length % max;
        }
        let (length, mut wrong) = to_cs.well_formed_len(&rest[..min_length], nchars);
        to[..length].copy_from_slice(&rest[..length]);
        if wrong && max > 1 && length + max > min_length {
            // The last character may only be cut off by the end of `to`.
            let (extra, _) = to_cs.well_formed_len(&rest[length..rest.len().min(length + max)], 1);
            wrong = length + extra < min_length;
        }
        done.from_end = start + length;
        done.well_formed_error = wrong.then_some(done.from_end);
        done.length = written + length;
        return done;
    }
    let (mut f, mut t) = (0, 0);
    while nchars > 0 {
        let prev = f;
        let (len, mut wc) = from_cs.mb_wc(&from[f..]);
        if len > 0 {
            f += len as usize;
        } else if len == MY_CS_ILSEQ {
            done.well_formed_error.get_or_insert(f);
            f += 1;
            wc = b'?' as u32;
        } else if len > MY_CS_TOOSMALL {
            done.cannot_convert_error.get_or_insert(f);
            f += len.unsigned_abs() as usize;
            wc = b'?' as u32;
        } else {
            break;
        }
        let mut len = to_cs.wc_mb(wc, &mut to[t..]);
        if len == MY_CS_ILUNI && wc != b'?' as u32 {
            done.cannot_convert_error.get_or_insert(prev);
            len = to_cs.wc_mb(b'?' as u32, &mut to[t..]);
        }
        if len <= 0 {
            f = prev;
            break;
        }
        t += len as usize;
        nchars -= 1;
    }
    (done.length, done.from_end) = (t, f);
    done
}

/// Bits of a value among the null bits: `len` of them from bit `ofs` on.
fn get_rec_bits(ptr: &[u8], ofs: u8, len: u8) -> u8 {
    let mut n = ptr[0] as u16;
    if ofs + len > 8 {
        n |= (ptr[1] as u16) << 8;
    }
    (n >> ofs & ((1 << len) - 1)) as u8
}

fn set_rec_bits(bits: u8, ptr: &mut [u8], ofs: u8, len: u8) {
    let mask = ((1u16 << len) - 1) << ofs;
    let bits = (bits as u16) << ofs & mask;
    ptr[0] = ptr[0] & !(mask as u8) | bits as u8;
    if ofs + len > 8 {
        ptr[1] = ptr[1] & !((mask >> 8) as u8) | (bits >> 8) as u8;
    }
}

/// An ENUM or SET in its 1 to 8 bytes.
#[inline]
pub(crate) fn enum_at(ptr: &[u8], packlength: usize) -> u64 {
    let mut bytes = [0; 8];
    bytes[..packlength].copy_from_slice(&ptr[..packlength]);
    u64::from_le_bytes(bytes)
}

/// The value of a VARCHAR with its length bytes before it.
#[inline]
pub(crate) fn varstring_at(ptr: &[u8], length_bytes: usize) -> &[u8] {
    if length_bytes == 1 {
        &ptr[1..1 + ptr[0] as usize]
    } else {
        let length = u16::from_le_bytes([ptr[0], ptr[1]]) as usize;
        &ptr[2..2 + length]
    }
}

/// `my_charpos`: the length of the first `n` characters.
#[inline]
pub(crate) fn prefix<'a>(cs: &CharsetInfo, s: &'a [u8], n: usize) -> &'a [u8] {
    if s.len() <= n {
        return s;
    }
    &s[..cs.charpos(s, n).min(s.len())]
}

/// Storing text and bytes.
impl Field {
    /// `check_string_copy_error`, `report_if_important_data`: what was lost of `from`.
    fn check_string_copy_error(
        &self,
        thd: &mut Thd,
        done: WellFormedCopy,
        from: &[u8],
        from_cs: &CharsetInfo,
        count_spaces: bool,
    ) -> TypeConversionStatus {
        if let Some(pos) = done.well_formed_error.or(done.cannot_convert_error) {
            let text = convert_to_printable(32, &from[pos..], from_cs, 6);
            if self.conversion_is_strict {
                let args = [(&text).into(), from_cs.csname.into(), self.charset.csname.into()];
                let _ = thd.my_error(errors::ER_CANNOT_CONVERT_STRING, &args);
                return ErrBadValue;
            }
            self.wrong_value(thd, "string", &text);
            return if done.well_formed_error.is_some() {
                WarnInvalidString
            } else {
                WarnTruncated
            };
        }
        if done.from_end >= from.len() {
            return Ok;
        }
        if test_if_important_data(self.charset, &from[done.from_end..]) {
            self.too_long(thd);
            return WarnTruncated;
        }
        if count_spaces {
            self.set_warning(thd, Severity::Note, errors::WARN_DATA_TRUNCATED, 1);
            return NoteTruncated;
        }
        Ok
    }

    pub(crate) fn longstr_store(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        from: &[u8],
        cs: &CharsetInfo,
    ) -> TypeConversionStatus {
        let to_cs = self.charset;
        let at = self.offset as usize;
        let length = self.field_length as usize;
        let nchars = length / to_cs.mbmaxlen as usize;
        match self.kind {
            FieldKind::String => {
                let to = &mut row.buf[at..at + length];
                let done = well_formed_copy_nchars(to_cs, to, cs, from, nchars);
                if done.length < length {
                    to_cs.fill(&mut to[done.length..], to_cs.pad_char.into());
                }
                self.check_string_copy_error(thd, done, from, cs, false)
            }
            FieldKind::Varstring { length_bytes } => {
                let ptr = &mut row.buf[at..at + length_bytes as usize + length];
                let (before, to) = ptr.split_at_mut(length_bytes as usize);
                let done = well_formed_copy_nchars(to_cs, to, cs, from, nchars);
                before.copy_from_slice(&(done.length as u16).to_le_bytes()[..length_bytes as usize]);
                self.check_string_copy_error(thd, done, from, cs, true)
            }
            _ => self.blob_store(thd, row, from, cs),
        }
    }

    /// `Field_blob::store_internal`
    fn blob_store(&self, thd: &mut Thd, row: &mut Record, from: &[u8], cs: &CharsetInfo) -> TypeConversionStatus {
        let to_cs = self.charset_of_bytes();
        let max_length = self.max_data_length() as usize;
        let value = &mut row.blobs[self.blob_index as usize];
        value.clear();
        let done;
        if to_cs == my_charset_bin || (my_charset_same(to_cs, cs) && to_cs.mbmaxlen == 1) {
            let length = from.len().min(max_length);
            value.extend_from_slice(&from[..length]);
            done = WellFormedCopy {
                length,
                from_end: length,
                ..WellFormedCopy::default()
            };
        } else {
            let growth = if my_charset_same(to_cs, cs) {
                1
            } else {
                to_cs.mbmaxlen as usize
            };
            let new_length = (from.len() * growth)
                .next_multiple_of(to_cs.mbminlen as usize)
                .min(max_length);
            value.resize(new_length, 0);
            done = well_formed_copy_nchars(to_cs, value, cs, from, from.len());
            value.truncate(done.length);
        }
        self.store_blob_length(row, done.length);
        self.check_string_copy_error(thd, done, from, cs, true)
    }

    /// The character set of the bytes that lie in the record: that of JSON's binary form is `binary`.
    pub(crate) fn charset_of_bytes(&self) -> &'static CharsetInfo {
        match self.kind {
            FieldKind::Json | FieldKind::TypedArray { .. } => my_charset_bin,
            _ => self.charset,
        }
    }

    /// `store_length`
    pub fn store_blob_length(&self, row: &mut Record, length: usize) {
        let (at, packlength) = (self.offset as usize, self.blob_packlength());
        row.buf[at..at + packlength].copy_from_slice(&(length as u32).to_le_bytes()[..packlength]);
    }

    /// `set_ptr`: puts bytes in a blob as they are.
    pub fn set_blob_data(&self, row: &mut Record, data: &[u8]) {
        let value = &mut row.blobs[self.blob_index as usize];
        value.clear();
        value.extend_from_slice(data);
        self.store_blob_length(row, data.len());
    }

    /// `get_blob_data`, `data_length`
    #[inline]
    pub fn blob_data<'r>(&self, row: &'r Record) -> &'r [u8] {
        let mut length = [0; 4];
        let (at, packlength) = (self.offset as usize, self.blob_packlength());
        length[..packlength].copy_from_slice(&row.buf[at..at + packlength]);
        // The length counts: a record that was cleared still has the memory of its last value.
        let data = &row.blobs[self.blob_index as usize];
        &data[..data.len().min(u32::from_le_bytes(length) as usize)]
    }

    /// The bytes of a CHAR with its spaces, of a VARCHAR or of a blob.
    #[inline]
    pub fn string_data<'r>(&self, row: &'r Record) -> &'r [u8] {
        let ptr = &row.buf[self.offset as usize..];
        match self.kind {
            FieldKind::String => &ptr[..self.field_length as usize],
            FieldKind::Varstring { length_bytes } => varstring_at(ptr, length_bytes.into()),
            _ => self.blob_data(row),
        }
    }

    pub(crate) fn str_store_real(&self, thd: &mut Thd, row: &mut Record, nr: f64) -> TypeConversionStatus {
        if matches!(self.kind, FieldKind::Blob { .. }) {
            let mut text = SqlString::new(self.charset);
            text.set_real(nr, crate::DECIMAL_NOT_SPECIFIED.into(), self.charset);
            return self.blob_store(thd, row, text.as_bytes(), self.charset);
        }
        let char_length = (self.field_length / self.charset.mbmaxlen) as usize;
        let mut buf = [0; FLOATING_POINT_BUFFER];
        let (length, error) = if char_length == 0 {
            (0, true)
        } else {
            my_gcvt(nr, GcvtArg::Double, char_length, &mut buf)
        };
        if error {
            self.too_long(thd);
        }
        self.store_str(thd, row, &buf[..length], my_charset_latin1)
    }

    pub(crate) fn longstr_store_int(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        nr: i64,
        unsigned: bool,
    ) -> TypeConversionStatus {
        let mut text = Vec::with_capacity(20 * self.charset.mbminlen as usize);
        self.charset.longlong10_to_str(nr, unsigned, &mut text);
        self.longstr_store(thd, row, &text, self.charset)
    }

    /// `Field_str::store_decimal`, for ENUM and SET.
    pub(crate) fn enum_store_decimal(&self, thd: &mut Thd, row: &mut Record, d: &MyDecimal) -> TypeConversionStatus {
        let (err, nr) = decimal2double(d);
        thd.check_result(E_DEC_FATAL_ERROR & !E_DEC_OVERFLOW, err, d);
        self.warn_if_overflow(thd, err);
        let status = self.store_real(thd, row, nr);
        if err != E_DEC_OK {
            crate::field_num::decimal_err_to_type_conv_status(err)
        } else {
            status
        }
    }

    /// `store_type`: the number of an ENUM's value, or the bits of a SET.
    pub fn store_type(&self, row: &mut Record, value: u64) {
        let (at, packlength) = (self.offset as usize, self.enum_packlength());
        row.buf[at..at + packlength].copy_from_slice(&value.to_le_bytes()[..packlength]);
    }

    pub(crate) fn enum_store_str(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        from: &[u8],
        cs: &CharsetInfo,
    ) -> TypeConversionStatus {
        let own = self.charset;
        let converted;
        let mut from = from;
        if needs_conversion_on_storage(from.len(), cs, own) {
            let mut text = SqlString::new(own);
            text.copy_converted(from, cs, own);
            converted = text;
            from = converted.as_bytes();
        }
        let typelib = self.typelib().expect("the values of an ENUM or SET");
        if matches!(self.kind, FieldKind::Set { .. }) {
            return self.set_store_str(thd, row, from, cs, typelib);
        }
        let from = &from[..own.lengthsp(from)];
        let mut status = Ok;
        let mut value = typelib.find_type2(from, own);
        if value == 0 {
            if from.len() < 6 {
                // A number in quotes: for those who read a text file.
                let read = cs.strntoul(from, 10);
                value = read.value as u32;
                if read.error != 0 || read.end != from.len() || value > typelib.count() {
                    value = 0;
                    status = self.truncated(thd);
                }
                if thd.check_for_truncated_fields == CheckFields::Ignore {
                    status = Ok;
                }
            } else {
                let _ = self.truncated(thd);
            }
        }
        self.store_type(row, value.into());
        status
    }

    fn set_store_str(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        from: &[u8],
        cs: &CharsetInfo,
        typelib: &Typelib,
    ) -> TypeConversionStatus {
        let mut status = Ok;
        let (mut value, unknown) = typelib.find_set(from, self.charset);
        if value == 0 && !from.is_empty() && from.len() < 22 {
            let read = cs.strntoull(from, 10);
            value = read.value;
            let count = typelib.count();
            if read.error != 0 || read.end != from.len() || (count < 64 && value >= 1 << count) {
                value = 0;
                status = self.truncated(thd);
            }
        } else if unknown {
            let _ = self.truncated(thd);
        }
        self.store_type(row, value);
        status
    }

    pub(crate) fn enum_store_int(&self, thd: &mut Thd, row: &mut Record, nr: i64) -> TypeConversionStatus {
        let count = self.typelib().expect("the values of an ENUM or SET").count();
        let mut nr = nr as u64;
        let mut status = Ok;
        if matches!(self.kind, FieldKind::Set { .. }) {
            let max = if count >= 64 { u64::MAX } else { (1 << count) - 1 };
            if nr > max {
                nr &= max;
                status = self.truncated(thd);
            }
        } else if nr > count as u64 || nr == 0 {
            let warned = self.truncated(thd);
            if nr != 0 || thd.check_for_truncated_fields != CheckFields::Ignore {
                nr = 0;
                status = warned;
            }
        }
        self.store_type(row, nr);
        status
    }

    /// `bytes_in_rec`
    pub(crate) fn bytes_in_rec(&self) -> usize {
        self.pack_length_in_rec() as usize
    }

    /// The odd bits: how many there are, and the place of the first.
    fn bit_place(&self) -> (u8, usize, u8) {
        match self.kind {
            FieldKind::Bit {
                bit_len,
                bit_ofs,
                bit_offset,
            } => (bit_len, bit_offset as usize, bit_ofs),
            _ => (0, 0, 0),
        }
    }

    pub(crate) fn bit_odd_bits(&self, row: &Record) -> u8 {
        match self.bit_place() {
            (0, ..) => 0,
            (len, at, ofs) => get_rec_bits(&row.buf[at..], ofs, len),
        }
    }

    pub(crate) fn bit_set_odd_bits(&self, row: &mut Record, bits: u8) {
        let (len, at, ofs) = self.bit_place();
        if len > 0 {
            set_rec_bits(bits, &mut row.buf[at..], ofs, len);
        }
    }

    pub(crate) fn bit_store_str(&self, thd: &mut Thd, row: &mut Record, from: &[u8]) -> TypeConversionStatus {
        let from = &from[from.iter().position(|&c| c != 0).unwrap_or(from.len())..];
        let (at, whole) = (self.offset as usize, self.bytes_in_rec());
        let (odd, ..) = self.bit_place();
        let top = (self.field_length & 7) as u8;
        // BitAsChar has the odd bits in its first byte.
        let too_long = if odd == 0 {
            from.len() > whole || (from.len() == whole && top != 0 && from[0] >> top != 0)
        } else {
            from.len() > whole + 1 || (from.len() == whole + 1 && from[0] >> odd != 0)
        };
        let to = &mut row.buf[at..at + whole];
        if too_long {
            to.fill(0xff);
            if odd == 0 && top != 0 {
                to[0] = (1 << top) - 1;
            }
            self.bit_set_odd_bits(row, 0xff);
            if thd.is_strict_mode() {
                self.set_warning(thd, Severity::Warning, errors::ER_DATA_TOO_LONG, 1);
                return WarnOutOfRange;
            }
            return self.out_of_range(thd);
        }
        let zeros = whole.saturating_sub(from.len());
        to[..zeros].fill(0);
        to[zeros..].copy_from_slice(&from[from.len() - (whole - zeros)..]);
        self.bit_set_odd_bits(row, if from.len() > whole { from[0] } else { 0 });
        Ok
    }

    pub(crate) fn bit_val(&self, row: &Record) -> u64 {
        let (at, whole) = (self.offset as usize, self.bytes_in_rec());
        (row.buf[at..at + whole].iter()).fold(self.bit_odd_bits(row).into(), |n: u64, &b| n << 8 | b as u64)
    }
}

/// Reading text as something else.
impl Field {
    /// `push_numerical_conversion_warning` of a VARCHAR, whose text stands in the message as it is, up to a zero; that of a CHAR is made
    /// readable, and a blob says nothing.
    #[cold]
    fn conversion_warning(&self, thd: &mut Thd, type_name: &str, s: &[u8]) -> Result<(), Reported> {
        match self.kind {
            FieldKind::String => {
                let text = err_conv(&s[..self.charset.lengthsp(s)], self.charset);
                truncated_wrong_value(thd, type_name, text.as_bytes())
            }
            FieldKind::Varstring { .. } => {
                let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
                truncated_wrong_value(thd, type_name, &s[..end])
            }
            _ => Result::Ok(()),
        }
    }

    fn check_read<T>(&self, thd: &mut Thd, type_name: &str, s: &[u8], read: StrNum<T>) -> Result<T, Reported> {
        if read.error != 0 || (read.end != s.len() && !only_end_space(self.charset, &s[read.end..])) {
            self.conversion_warning(thd, type_name, s)?;
        }
        Result::Ok(read.value)
    }

    pub(crate) fn longstr_val_int(&self, thd: &mut Thd, row: &Record) -> Result<i64, Reported> {
        let s = self.string_data(row);
        self.check_read(thd, "INTEGER", s, self.charset.strntoll(s, 10))
    }

    pub(crate) fn longstr_val_real(&self, thd: &mut Thd, row: &Record) -> Result<f64, Reported> {
        let s = self.string_data(row);
        self.check_read(thd, "DOUBLE", s, self.charset.strntod(s))
    }

    pub(crate) fn longstr_val_decimal(&self, thd: &mut Thd, row: &Record) -> Result<MyDecimal, Reported> {
        let s = self.string_data(row);
        let mut value = MyDecimal::ZERO;
        if strings::str2my_decimal(thd, E_DEC_FATAL_ERROR, s, self.charset, &mut value) != E_DEC_OK {
            self.conversion_warning(thd, "DECIMAL", s)?;
        }
        thd.check_error()?;
        Result::Ok(value)
    }

    /// The value of a CHAR as a client gets it: its spaces are cut off, unless the SQL mode wants them.
    #[inline]
    pub(crate) fn char_value<'r>(&self, sql_mode: SqlMode, row: &'r Record) -> &'r [u8] {
        let (s, cs) = (self.string_data(row), self.charset);
        if sql_mode & MODE_PAD_CHAR_TO_FULL_LENGTH != 0 {
            prefix(cs, s, (self.field_length / cs.mbmaxlen) as usize)
        } else {
            &s[..cs.lengthsp(s)]
        }
    }

    pub(crate) fn enum_val(&self, row: &Record) -> u64 {
        enum_at(&row.buf[self.offset as usize..], self.enum_packlength())
    }

    pub(crate) fn enum_val_str<'a>(&'a self, row: &Record, buf: &'a mut SqlString) -> &'a [u8] {
        let value = self.enum_val(row);
        let names = &self.typelib().expect("the values of an ENUM or SET").names;
        if matches!(self.kind, FieldKind::Enum { .. }) {
            return (value as u32 as usize)
                .checked_sub(1)
                .and_then(|n| names.get(n))
                .map_or(b"", |name| name);
        }
        buf.set_charset(self.charset);
        buf.clear();
        for (i, name) in names.iter().enumerate() {
            if value >> i & 1 != 0 {
                if !buf.is_empty() {
                    buf.append_ascii(b",");
                }
                buf.append(name);
            }
        }
        buf.as_bytes()
    }

    pub(crate) fn bit_val_decimal(&self, row: &Record) -> MyDecimal {
        let mut value = MyDecimal::ZERO;
        int2my_decimal(self.bit_val(row) as i64, true, &mut value);
        value
    }

    /// `Field_vector::store(const char *, …)`
    pub(crate) fn vector_store(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        from: &[u8],
        cs: &CharsetInfo,
    ) -> TypeConversionStatus {
        let incompatible = |thd: &mut Thd, what: &str, length: usize| {
            let _ = thd.my_error(errors::ER_DATA_INCOMPATIBLE_WITH_VECTOR, &[what.into(), length.into()]);
            ErrBadValue
        };
        let precision = crate::VECTOR_PRECISION as usize;
        if from.is_empty() || !from.len().is_multiple_of(precision) || cs != my_charset_bin {
            return incompatible(thd, "string", from.len());
        }
        if from.len() / precision > self.get_max_dimensions() as usize {
            self.set_warning(thd, Severity::Warning, errors::ER_DATA_TOO_LONG, 1);
            return WarnTruncated;
        }
        if from
            .chunks_exact(precision)
            .any(|x| !f32::from_le_bytes(first(x)).is_finite())
        {
            return incompatible(thd, "NAN or INF", from.len());
        }
        self.blob_store(thd, row, from, cs)
    }
}
