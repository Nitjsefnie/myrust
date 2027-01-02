// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/query_result.cc (Query_result_export, Query_result_dump), sql/sql_class.cc (Query_dumpvar).

//! SELECT ... INTO: variables, OUTFILE and DUMPFILE.

use errors::*;
use handler::ItemResult;
use item::item_func_var::ItemFuncSetUserVar;
use item::{EvalContext, ItemId, Items, SpFrame};
use parser::{
    IntoDestinationKind, LexString, OutfileDestination, PtIntoDestination, PtIntoDestinationOutfile, PtSelectVar,
    PtString,
};
use query::{QueryResult, Resolver};
use session::sql_mode::MODE_NO_BACKSLASH_ESCAPES;
use session::{GLOBAL, Reported, Severity, Thd};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use strings::{CharsetInfo, SqlString, my_charset_bin};

const MAX_BLOB_WIDTH: u32 = 16_777_216;

/// The bytes of a separator, or its default.
pub fn separator(given: &Option<PtString>, default: &[u8]) -> Vec<u8> {
    given.as_ref().map_or(default.to_vec(), |s| s.str.to_vec())
}

/// The path of a file that a statement names, if `secure_file_priv` allows it (`is_secure_file_path`).
pub fn path_of_file(thd: &mut Thd, name: &str) -> Result<PathBuf, Reported> {
    // The current directory is that of the data.
    let mut path = PathBuf::new();
    if !name.contains('/') {
        path.push(String::from_utf8_lossy(thd.db().map_or(&[][..], |db| db)).into_owned());
    }
    path.push(name);
    let allowed = GLOBAL.secure_file_priv.get();
    let allowed = allowed.as_deref().map(|p| String::from_utf8_lossy(p).into_owned());
    let is_secure = match allowed.as_deref() {
        Some("") => true,
        None | Some("NULL") => false,
        Some(root) => {
            let place = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let root = Path::new(root).canonicalize();
            place
                .canonicalize()
                .is_ok_and(|place| root.is_ok_and(|root| place.starts_with(root)))
        }
    };
    if !is_secure {
        return Err(thd.my_error(ER_OPTION_PREVENTS_STATEMENT, &["--secure-file-priv".into()]));
    }
    Ok(path)
}

/// `create_file`
fn create_file(thd: &mut Thd, name: &LexString) -> Result<BufWriter<File>, Reported> {
    let name = String::from_utf8_lossy(name).into_owned();
    let path = path_of_file(thd, &name)?;
    if path.exists() {
        return Err(thd.my_error(ER_FILE_EXISTS_ERROR, &[(&name).into()]));
    }
    File::create_new(&path).map(BufWriter::new).map_err(|e| {
        let number = e.raw_os_error().unwrap_or(0);
        let text = HaError(number).text();
        thd.my_error(ER_CANT_CREATE_FILE, &[(&name).into(), number.into(), (&text).into()])
    })
}

fn write_error(thd: &mut Thd, error: std::io::Error) -> Reported {
    let number = error.raw_os_error().unwrap_or(0);
    let text = HaError(number).text();
    thd.my_error(ER_ERROR_ON_WRITE, &["".into(), number.into(), (&text).into()])
}

/// The result that INTO asks for.
pub fn new_result(
    r: &mut Resolver,
    into: PtIntoDestination,
    fields: &[ItemId],
) -> Result<Box<dyn QueryResult>, Reported> {
    match into.kind {
        IntoDestinationKind::SelectVarList(vars) => {
            if vars.len() != fields.len() {
                return Err(r.thd.my_error(ER_WRONG_NUMBER_OF_COLUMNS_IN_SELECT, &[]));
            }
            Ok(Box::new(QueryDumpvar { vars, row_count: 0 }))
        }
        IntoDestinationKind::Dumpfile { file_name } => Ok(Box::new(QueryResultDump {
            file: create_file(r.thd, &file_name)?,
            row_count: 0,
        })),
        IntoDestinationKind::Outfile(outfile) => new_export(r, *outfile, fields),
    }
}

/// `Query_dumpvar`
struct QueryDumpvar {
    vars: Vec<PtSelectVar>,
    row_count: u64,
}

impl QueryResult for QueryDumpvar {
    fn send_result_set_metadata(&mut self, _: &mut Thd, _: &Items, _: &[ItemId], _: u32) -> Result<(), Reported> {
        Ok(())
    }
    fn send_data(&mut self, cx: &mut EvalContext, fields: &[ItemId]) -> Result<(), Reported> {
        self.row_count += 1;
        if self.row_count > 1 {
            return Err(cx.thd.my_error(ER_TOO_MANY_ROWS, &[]));
        }
        let shown = fields.iter().filter(|&&f| !cx.items[f].base.hidden);
        for (&field, var) in shown.zip(&self.vars) {
            let Some(offset) = var.sp_offset else {
                let update = ItemFuncSetUserVar::new(&var.name).check(cx, &[field])?;
                update.update(cx.thd)?;
                continue;
            };
            let frame = SpFrame::of(cx.thd).expect("the variable is one of the program that runs");
            cx.sp_eval_expr(field, &frame.share.fields[offset as usize], &frame.variables)?;
        }
        cx.thd.check_error()
    }
    fn send_eof(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        if self.row_count == 0 {
            thd.push_warning(Severity::Warning, ER_SP_FETCH_NO_DATA, &[]);
        }
        thd.check_error()?;
        thd.my_ok(self.row_count, 0, b"");
        Ok(())
    }
}

/// `Query_result_dump`
struct QueryResultDump {
    file: BufWriter<File>,
    row_count: u64,
}

impl QueryResult for QueryResultDump {
    fn send_result_set_metadata(&mut self, _: &mut Thd, _: &Items, _: &[ItemId], _: u32) -> Result<(), Reported> {
        Ok(())
    }
    fn send_data(&mut self, cx: &mut EvalContext, fields: &[ItemId]) -> Result<(), Reported> {
        self.row_count += 1;
        // MySQL notices only the third.
        if self.row_count > 2 {
            return Err(cx.thd.my_error(ER_TOO_MANY_ROWS, &[]));
        }
        for &field in fields.iter().filter(|&&f| !cx.items[f].base.hidden) {
            let mut text = item::Buf::new();
            let is_null = cx.val_str(field, &mut text)?.is_none();
            let bytes = if is_null { b"\0" } else { text.as_bytes() };
            self.file.write_all(bytes).map_err(|e| write_error(cx.thd, e))?;
        }
        Ok(())
    }
    fn send_eof(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        self.file.flush().map_err(|e| write_error(thd, e))?;
        thd.check_error()?;
        thd.my_ok(self.row_count, 0, b"");
        Ok(())
    }
}

/// `Query_result_export`
struct QueryResultExport {
    file: BufWriter<File>,
    row_count: u64,
    write_cs: &'static CharsetInfo,
    field_term: Vec<u8>,
    enclosed: Vec<u8>,
    opt_enclosed: bool,
    escape_char: Option<u8>,
    line_start: Vec<u8>,
    line_term: Vec<u8>,
    field_sep_char: Option<u8>,
    is_ambiguous_field_sep: bool,
    is_ambiguous_field_term: bool,
    is_unsafe_field_sep: bool,
    fixed_row_size: bool,
}

/// `Query_result_export::prepare`, `start_execution`
fn new_export(
    r: &mut Resolver,
    outfile: PtIntoDestinationOutfile,
    fields: &[ItemId],
) -> Result<Box<dyn QueryResult>, Reported> {
    const ESCAPE_CHARS: &[u8] = b"ntrb0ZN";
    const NUMERIC_CHARS: &[u8] = b".0123456789e+-";
    let OutfileDestination::File(name) = &outfile.destination else {
        return Err(r.not_supported("INTO OUTFILE to an object store"));
    };
    let field = &outfile.field_term;
    let (escaped, enclosed) = (separator(&field.escaped, b"\\"), separator(&field.enclosed, b""));
    let field_term = separator(&field.field_term, b"\t");
    let line_start = separator(&outfile.line_term.line_start, b"");
    let mut line_term = separator(&outfile.line_term.line_term, b"\n");
    if escaped.len() > 1 || enclosed.len() > 1 {
        return Err(r.thd.my_error(ER_WRONG_FIELD_TERMINATORS, &[]));
    }
    let texts = [&escaped, &enclosed, &field_term, &line_term, &line_start];
    if texts.iter().any(|t| !t.is_ascii()) {
        r.thd
            .push_warning(Severity::Warning, WARN_NON_ASCII_SEPARATOR_NOT_IMPLEMENTED, &[]);
    }
    let has_blob = fields.iter().any(|&f| r.items[f].base.max_length >= MAX_BLOB_WIDTH);
    let is_text = |&f: &ItemId| r.items[f].result_type() == ItemResult::String;
    let (texts, others) = (fields.iter().any(is_text), fields.iter().any(|f| !is_text(f)));
    if line_term.is_empty() {
        line_term = field_term.clone();
    }
    let field_sep_char = enclosed.first().or(field_term.first()).copied();
    let without_escapes = field.escaped.is_none() && r.thd.variables.sql_mode & MODE_NO_BACKSLASH_ESCAPES != 0;
    let opt_enclosed = field.opt_enclosed && !field_term.is_empty() || enclosed.is_empty();
    let is_ambiguous_field_sep = field_sep_char.is_some_and(|c| ESCAPE_CHARS.contains(&c));
    let is_unsafe_field_sep = field_sep_char.is_some_and(|c| NUMERIC_CHARS.contains(&c));
    let is_numeric_term = field_term.first().is_some_and(|c| NUMERIC_CHARS.contains(c));
    let is_ambiguous_field_term = is_ambiguous_field_sep && enclosed.is_empty() && (texts || is_unsafe_field_sep)
        || opt_enclosed && others && is_numeric_term;
    if is_ambiguous_field_term {
        r.thd.push_warning(Severity::Warning, ER_AMBIGUOUS_FIELD_TERM, &[]);
    }
    Ok(Box::new(QueryResultExport {
        file: create_file(r.thd, name)?,
        row_count: 0,
        write_cs: outfile.file_info.cs.unwrap_or(my_charset_bin),
        fixed_row_size: field_term.is_empty() && enclosed.is_empty() && !has_blob,
        field_term,
        enclosed,
        opt_enclosed,
        escape_char: escaped.first().copied().filter(|_| !without_escapes),
        line_start,
        line_term,
        field_sep_char,
        is_ambiguous_field_sep,
        is_ambiguous_field_term,
        is_unsafe_field_sep,
    }))
}

impl QueryResultExport {
    /// `NEED_ESCAPING`
    fn needs_escaping(&self, byte: u8, is_enclosed: bool) -> bool {
        let separator = if is_enclosed {
            self.field_sep_char
        } else {
            self.field_term.first().copied()
        };
        [self.escape_char, separator, self.line_term.first().copied(), Some(0)].contains(&Some(byte))
    }

    fn write_escaped(&self, text: &[u8], cs: &'static CharsetInfo, is_enclosed: bool, out: &mut Vec<u8>) {
        let escape = self.escape_char.expect("the caller looked");
        let mut at = 0;
        while at < text.len() {
            let length = cs.ismbchar(&text[at..]);
            if length > 1 {
                out.extend(&text[at..at + length]);
                at += length;
                continue;
            }
            let byte = text[at];
            at += 1;
            let is_field_term = Some(byte) == self.field_term.first().copied();
            if self.needs_escaping(byte, is_enclosed)
                && (is_enclosed || !self.is_ambiguous_field_term || !is_field_term)
            {
                let doubled = Some(byte) == self.field_sep_char && self.is_ambiguous_field_sep;
                out.push(if doubled { byte } else { escape });
                out.push(if byte == 0 { b'0' } else { byte });
            } else {
                out.push(byte);
            }
        }
    }
}

impl QueryResult for QueryResultExport {
    fn send_result_set_metadata(&mut self, _: &mut Thd, _: &Items, _: &[ItemId], _: u32) -> Result<(), Reported> {
        Ok(())
    }

    fn send_data(&mut self, cx: &mut EvalContext, fields: &[ItemId]) -> Result<(), Reported> {
        self.row_count += 1;
        let mut out = self.line_start.clone();
        let shown: Vec<ItemId> = fields.iter().copied().filter(|&f| !cx.items[f].base.hidden).collect();
        for (i, &field) in shown.iter().enumerate() {
            if i > 0 {
                out.extend(&self.field_term);
            }
            let is_text = cx.items[field].result_type() == ItemResult::String
                || cx.items[field].base.data_type == handler::FieldType::Bit;
            let is_enclosed = !self.enclosed.is_empty() && (!self.opt_enclosed || is_text);
            let max_length = cx.items[field].base.max_length as usize;
            let mut text = item::Buf::new();
            let mut used_length = 0;
            if cx.val_str(field, &mut text)?.is_none() {
                match self.escape_char {
                    _ if self.fixed_row_size => {}
                    Some(escape) => out.extend([escape, b'N']),
                    None => out.extend(b"NULL"),
                }
            } else {
                let mut cs = text.charset();
                let mut converted = SqlString::default();
                let mut bytes = text.as_bytes();
                if self.write_cs != my_charset_bin && !strings::my_charset_same(self.write_cs, cs) {
                    let room = (bytes.len() / cs.mbminlen as usize + 1) * self.write_cs.mbmaxlen as usize + 1;
                    converted.copy_from(&vec![0; room], self.write_cs);
                    let done =
                        handler::well_formed_copy_nchars(self.write_cs, converted.as_mut_vec(), cs, bytes, usize::MAX);
                    if let Some(at) = done.well_formed_error.or(done.cannot_convert_error) {
                        let shown = strings::convert_to_printable(32, &bytes[at..], cs, 6);
                        let name = cx.items[field].base.item_name.as_bytes().to_vec();
                        let args = ["string".into(), (&shown).into(), (&name).into(), self.row_count.into()];
                        cx.thd
                            .push_warning(Severity::Warning, ER_TRUNCATED_WRONG_VALUE_FOR_FIELD, &args);
                    }
                    converted.truncate(done.length);
                    (bytes, cs) = (converted.as_bytes(), self.write_cs);
                }
                if self.fixed_row_size {
                    bytes = &bytes[..bytes.len().min(max_length)];
                }
                used_length = bytes.len();
                if is_enclosed {
                    out.extend(&self.enclosed);
                }
                if (is_text || self.is_unsafe_field_sep) && self.escape_char.is_some() {
                    self.write_escaped(bytes, cs, is_enclosed, &mut out);
                } else {
                    out.extend(bytes);
                }
                if is_enclosed {
                    out.extend(&self.enclosed);
                }
            }
            if self.fixed_row_size {
                out.resize(out.len() + max_length.saturating_sub(used_length), b' ');
            }
        }
        out.extend(&self.line_term);
        cx.thd.check_error()?;
        self.file.write_all(&out).map_err(|e| write_error(cx.thd, e))
    }

    fn send_eof(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        self.file.flush().map_err(|e| write_error(thd, e))?;
        thd.check_error()?;
        thd.my_ok(self.row_count, 0, b"");
        Ok(())
    }
}
