// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_load.cc (READ_INFO), mysys/mf_iocache.cc and sql/mf_iocache.cc (_my_b_net_read).

//! Takes the file of LOAD DATA and LOAD XML apart.

use errors::{EE_READ, ER_INVALID_CHARACTER_STRING, HaError};
use protocol::Protocol;
use protocol::net_serv::NetError;
use session::{Reported, Thd};
use std::fs::File;
use std::io::{ErrorKind, Read};
use strings::CharsetInfo;

/// `my_b_EOF`
const EOF: i32 = -1;
/// A character that is never read: there is no such separator.
const NONE: i32 = i32::MAX;
const CHUNK: usize = 1 << 16;
const CDATA_HEAD: &[u8] = b"![CDATA[";

/// Where the bytes come from.
pub enum Source<'a> {
    File(File),
    /// A file of the client: packets, the last one empty.
    Client(&'a mut Protocol),
    Ended,
}

/// What ended the reading too early; it is told when the row is over.
enum Failure {
    Net(NetError),
    Read(i32),
    Character,
}

/// How the statement says that the file is made.
pub struct Format {
    pub cs: &'static CharsetInfo,
    pub enclosed: Option<u8>,
    pub escape: Option<u8>,
    pub field_term: Vec<u8>,
    pub line_term: Vec<u8>,
    pub line_start: Vec<u8>,
}

/// `XML_TAG`: an element or attribute of a row with its text
pub struct XmlTag {
    level: i32,
    pub field: Vec<u8>,
    pub value: Vec<u8>,
}

/// `READ_INFO`
pub struct ReadInfo<'a> {
    source: Source<'a>,
    /// What was read of the source, and the place in it. Some bytes before the place stay, to be put back.
    data: Vec<u8>,
    at: usize,
    keep: usize,
    failure: Option<Failure>,
    pub cs: &'static CharsetInfo,
    /// The first byte of a character tells its length in all character sets but one.
    needs_second_byte: bool,
    enclosed_char: i32,
    escape_char: i32,
    field_term: Vec<u8>,
    line_term: Vec<u8>,
    line_start: Vec<u8>,
    buffer: Vec<u8>,
    row_start: usize,
    start_of_line: bool,
    found_end_of_line: bool,
    eof: bool,
    pub line_truncated: bool,
    pub found_null: bool,
    /// The last field stood in quotes.
    pub enclosed: bool,
    level: i32,
    /// The newest first
    pub taglist: Vec<XmlTag>,
}

fn first_of(text: &[u8]) -> i32 {
    text.first().map_or(NONE, |&c| c.into())
}

/// `my_tospace`
fn to_space(chr: i32) -> i32 {
    if [b'\t', b'\r', b'\n'].iter().any(|&c| chr == c.into()) {
        b' '.into()
    } else {
        chr
    }
}

/// `my_xml_entity_to_char`
fn entity(name: &[u8]) -> Option<u8> {
    Some(match name {
        b"gt" => b'>',
        b"lt" => b'<',
        b"amp" => b'&',
        b"quot" => b'"',
        b"apos" => b'\'',
        _ => return None,
    })
}

impl ReadInfo<'_> {
    pub fn new(source: Source<'_>, format: Format) -> ReadInfo<'_> {
        let Format {
            cs,
            field_term,
            mut line_term,
            line_start,
            ..
        } = format;
        if field_term == line_term {
            line_term.clear();
        }
        let longest = [
            field_term.len(),
            line_term.len(),
            line_start.len(),
            CDATA_HEAD.len(),
            cs.mbmaxlen as usize,
        ];
        ReadInfo {
            source,
            data: Vec::new(),
            at: 0,
            keep: longest.into_iter().max().unwrap_or(0) + 1,
            failure: None,
            cs,
            needs_second_byte: cs.csname == "gb18030",
            enclosed_char: format.enclosed.map_or(NONE, i32::from),
            escape_char: format.escape.map_or(NONE, i32::from),
            start_of_line: !line_start.is_empty(),
            field_term,
            line_term,
            line_start,
            buffer: Vec::new(),
            row_start: 0,
            found_end_of_line: false,
            eof: false,
            line_truncated: false,
            found_null: false,
            enclosed: false,
            level: 0,
            taglist: Vec::new(),
        }
    }

    /// What was read last.
    pub fn field(&self) -> &[u8] {
        &self.buffer[self.row_start..]
    }

    /// `error`
    pub fn check(&mut self, thd: &mut Thd, name: &str) -> Result<(), Reported> {
        match self.failure.take() {
            None => thd.check_error(),
            Some(Failure::Net(error)) => Err(error.report(thd)),
            Some(Failure::Read(number)) => {
                let text = HaError(number).text();
                Err(thd.my_error(EE_READ, &[name.into(), number.into(), (&text).into()]))
            }
            Some(Failure::Character) => {
                let text = self.buffer.split(|&c| c == 0).next().unwrap_or_default();
                Err(thd.my_error(ER_INVALID_CHARACTER_STRING, &[self.cs.csname.into(), text.into()]))
            }
        }
    }

    /// `skip_data_till_eof`: the client sends its file to the end, whatever became of the statement.
    pub fn skip_data_till_eof(&mut self) {
        while !matches!(self.source, Source::Ended) {
            self.at = self.data.len();
            self.refill();
        }
    }

    // `GET` and `PUSH`.

    #[inline]
    fn get(&mut self) -> i32 {
        match self.data.get(self.at) {
            Some(&byte) => {
                self.at += 1;
                byte.into()
            }
            None => self.refill(),
        }
    }

    #[cold]
    fn refill(&mut self) -> i32 {
        self.data.drain(..self.data.len() - self.data.len().min(self.keep));
        self.at = self.data.len();
        let read = match &mut self.source {
            Source::Ended => return EOF,
            Source::File(file) => {
                self.data.resize(self.at + CHUNK, 0);
                let read = loop {
                    match file.read(&mut self.data[self.at..]) {
                        Err(e) if e.kind() == ErrorKind::Interrupted => {}
                        read => break read,
                    }
                };
                let count = read.as_ref().map_or(0, |n| *n);
                self.data.truncate(self.at + count);
                read.map_err(|e| Failure::Read(e.raw_os_error().unwrap_or(0)))
            }
            Source::Client(protocol) => protocol.net.read().map_err(Failure::Net).map(|packet| {
                self.data.extend_from_slice(&packet);
                let count = packet.len();
                protocol.net.recycle(packet);
                count
            }),
        };
        match read {
            Ok(0) => self.source = Source::Ended,
            Ok(_) => return self.get(),
            Err(failure) => (self.failure, self.source) = (Some(failure), Source::Ended),
        }
        EOF
    }

    #[inline]
    fn push(&mut self, chr: i32) {
        if chr != EOF {
            self.at -= 1;
            self.data[self.at] = chr as u8;
        }
    }

    /// `GET_MBCHARLEN`
    #[inline]
    fn char_length(&mut self, chr: i32) -> u32 {
        let length = self.cs.mbcharlen(chr as u32);
        if length != 0 || !self.needs_second_byte {
            return length;
        }
        let second = self.get();
        if second == EOF {
            return 0;
        }
        let length = self.cs.mbcharlen((chr as u32) << 8 | second as u32);
        if length != 0 {
            self.push(second);
        }
        length
    }

    /// `terminator`: the text, whose first byte has been read, is there; then it is passed.
    fn terminator(&mut self, is_line: bool) -> bool {
        let length = if is_line {
            self.line_term.len()
        } else {
            self.field_term.len()
        };
        for i in 1..length {
            let expected = if is_line { self.line_term[i] } else { self.field_term[i] };
            let chr = self.get();
            if chr != expected.into() {
                self.at -= i - usize::from(chr == EOF);
                return false;
            }
        }
        true
    }

    fn unescape(&mut self, chr: i32) -> u8 {
        match chr as u8 {
            b'n' => b'\n',
            b't' => b'\t',
            b'r' => b'\r',
            b'b' => 8,
            b'0' => 0,
            b'Z' => 26,
            byte => {
                self.found_null |= byte == b'N';
                byte
            }
        }
    }

    /// `find_start_of_fields`: what stands before the start of a line is left out.
    fn find_start_of_fields(&mut self) -> bool {
        'again: loop {
            let chr = self.get();
            if chr == EOF {
                (self.found_end_of_line, self.eof) = (true, true);
                return false;
            }
            if chr != self.line_start[0].into() {
                continue;
            }
            for i in 1..self.line_start.len() {
                let chr = self.get();
                if chr != self.line_start[i].into() {
                    // The next character may begin it.
                    self.at -= i - usize::from(chr == EOF);
                    continue 'again;
                }
            }
            return true;
        }
    }

    /// Before a field or row. `false`: the line has no more.
    fn begin(&mut self) -> bool {
        self.found_null = false;
        (self.row_start, self.enclosed) = (0, false);
        self.buffer.clear();
        !self.found_end_of_line && (!std::mem::take(&mut self.start_of_line) || self.find_start_of_fields())
    }

    fn end_of_file(&mut self) -> bool {
        (self.found_end_of_line, self.eof, self.enclosed) = (true, true, false);
        true
    }

    /// The field ends with the quotes around it.
    fn end_enclosed(&mut self, ends_line: bool) -> bool {
        (self.enclosed, self.row_start) = (true, 1);
        self.found_end_of_line |= ends_line;
        true
    }

    /// `read_field`; `false`: the line has no more, or what came is no text.
    pub fn read_field(&mut self) -> bool {
        if !self.begin() {
            return false;
        }
        let (field_term, line_term) = (first_of(&self.field_term), first_of(&self.line_term));
        let (escape, enclosed) = (self.escape_char, self.enclosed_char);
        let mut chr = self.get();
        if chr == EOF {
            self.end_of_file();
            return false;
        }
        let mut quote = NONE;
        if chr == enclosed {
            quote = enclosed;
            // If the field turns out to have no end, the quote belongs to it.
            self.buffer.push(chr as u8);
        } else {
            self.push(chr);
        }
        let mut escaped_mb = false;
        loop {
            chr = self.get();
            if chr == EOF {
                return self.end_of_file();
            }
            if chr == escape {
                chr = self.get();
                if chr == EOF {
                    self.buffer.push(escape as u8);
                    return self.end_of_file();
                }
                // Where the quote is the escape, too, only itself is escaped with it.
                if escape != enclosed || chr == escape {
                    if self.char_length(chr) == 1 {
                        let byte = self.unescape(chr);
                        self.buffer.push(byte);
                    } else {
                        // The second byte of such a character may be a backslash, and is then escaped as well.
                        escaped_mb = true;
                        self.push(chr);
                    }
                    continue;
                }
                self.push(chr);
                chr = escape;
            }
            if quote == NONE {
                if chr == line_term && self.terminator(true) {
                    self.found_end_of_line = true;
                    return true;
                }
                if chr == field_term && self.terminator(false) {
                    return true;
                }
            } else if chr == quote {
                chr = self.get();
                if chr == quote {
                    self.buffer.push(chr as u8);
                    continue;
                }
                if chr == EOF || chr == line_term && self.terminator(true) {
                    return self.end_enclosed(true);
                }
                if chr == field_term && self.terminator(false) {
                    return self.end_enclosed(false);
                }
                self.push(chr);
                chr = quote;
            }
            let length = self.char_length(chr);
            if length == 0 {
                self.failure = Some(Failure::Character);
                return false;
            }
            if length > 1 {
                let start = self.buffer.len();
                self.buffer.push(chr as u8);
                for _ in 1..length {
                    chr = self.get();
                    if chr == EOF {
                        self.buffer.truncate(start);
                        return self.end_of_file();
                    }
                    if chr == escape && escaped_mb {
                        chr = self.get();
                        chr = self.unescape(chr).into();
                    }
                    self.buffer.push(chr as u8);
                }
                escaped_mb = false;
                if self.cs.ismbchar(&self.buffer[start..]) > 0 {
                    continue;
                }
                while self.buffer.len() > start {
                    let byte = self.buffer.pop().expect("longer than the start");
                    self.push(byte.into());
                }
                chr = self.get();
            }
            self.buffer.push(chr as u8);
        }
    }

    /// `read_fixed_length`: a row of `length` bytes; `false`: there is none.
    pub fn read_fixed_length(&mut self, length: usize) -> bool {
        if !self.begin() {
            return false;
        }
        let line_term = first_of(&self.line_term);
        while self.buffer.len() < length {
            let mut chr = self.get();
            if chr == self.escape_char && chr != EOF {
                chr = self.get();
                if chr == EOF {
                    self.buffer.push(self.escape_char as u8);
                } else {
                    chr = self.unescape(chr).into();
                    self.buffer.push(chr as u8);
                    continue;
                }
            }
            if chr == EOF {
                self.end_of_file();
                return !self.buffer.is_empty();
            }
            if chr == line_term && self.terminator(true) {
                self.found_end_of_line = true;
                return true;
            }
            self.buffer.push(chr as u8);
        }
        true
    }

    /// `next_line`: goes behind the end of the line; `true` at the end of the file.
    pub fn next_line(&mut self) -> bool {
        self.line_truncated = false;
        self.start_of_line = !self.line_start.is_empty();
        if std::mem::take(&mut self.found_end_of_line) || self.eof {
            return self.eof;
        }
        if self.line_term.is_empty() {
            return false;
        }
        let line_term = first_of(&self.line_term);
        loop {
            let mut chr = self.get();
            if chr != EOF {
                let length = self.char_length(chr);
                for _ in 1..length {
                    if chr != EOF {
                        chr = self.get();
                    }
                }
                if length > 1 && chr == self.escape_char {
                    continue;
                }
            }
            if chr == EOF {
                self.eof = true;
                return true;
            }
            if chr == self.escape_char {
                self.line_truncated = true;
                if self.get() == EOF {
                    return true;
                }
                continue;
            }
            if chr == line_term && self.terminator(true) {
                return false;
            }
            self.line_truncated = true;
        }
    }

    // LOAD XML.

    fn get_spaced(&mut self) -> i32 {
        to_space(self.get())
    }

    /// `read_value`: a text up to `delim`. Returns what came behind it.
    fn read_value(&mut self, delim: i32, out: &mut Vec<u8>) -> i32 {
        let mut chr = self.get();
        while to_space(chr) != delim && chr != EOF {
            let length = self.char_length(chr);
            if length == 0 {
                out.clear();
                return EOF;
            }
            for _ in 1..length {
                out.push(chr as u8);
                chr = self.get();
                if chr == EOF {
                    return EOF;
                }
            }
            if chr == b'&'.into() {
                let mut name = Vec::new();
                loop {
                    chr = self.get_spaced();
                    if chr == EOF {
                        return EOF;
                    }
                    if chr == b';'.into() {
                        break;
                    }
                    name.push(chr as u8);
                }
                match entity(&name) {
                    Some(byte) => out.push(byte),
                    None => {
                        out.push(b'&');
                        out.extend(name);
                        out.push(b';');
                    }
                }
            } else {
                out.push(chr as u8);
            }
            chr = self.get();
        }
        to_space(chr)
    }

    /// `read_cdata`, behind a `<`: `None` at the end of the file, otherwise whether there was such a section.
    fn read_cdata(&mut self, out: &mut Vec<u8>) -> Option<bool> {
        for (i, &expected) in CDATA_HEAD.iter().enumerate() {
            let chr = self.get();
            if chr != expected.into() {
                self.push(chr);
                self.at -= i;
                return Some(false);
            }
        }
        let start = out.len();
        loop {
            let chr = self.get();
            if chr == EOF {
                return None;
            }
            if chr == b'>'.into() && out[start..].ends_with(b"]]") {
                out.truncate(out.len() - 2);
                return Some(true);
            }
            out.push(chr as u8);
        }
    }

    /// Passes `<!-- … -->` behind the `!`: `None` at the end of the file. What is no comment is read on as a tag.
    fn read_comment(&mut self) -> Option<bool> {
        let dash = i32::from(b'-');
        let (mut second, mut third) = (self.get(), self.get());
        if second != dash || third != dash {
            return Some(false);
        }
        (second, third) = (0, 0);
        let mut chr = self.get_spaced();
        while chr != b'>'.into() || second != dash || third != dash {
            if chr == dash {
                (third, second) = (second, chr);
            } else if second == dash {
                (second, third) = (0, 0);
            }
            chr = self.get_spaced();
            if chr == EOF {
                return None;
            }
        }
        Some(true)
    }

    fn is_row_tag(&self, tag: &[u8]) -> bool {
        let length = self.line_term.len().saturating_sub(2);
        tag.len() == length && self.line_term.get(1..1 + length) == Some(tag)
    }

    fn keep_tag(&mut self, level: i32, field: &[u8], value: &[u8]) {
        if !field.is_empty() && !value.is_empty() {
            let (field, value) = (field.to_vec(), value.to_vec());
            self.taglist.insert(0, XmlTag { level, field, value });
        }
    }

    /// `read_xml`: what stands in the next row, in `taglist`; `false` at the end of the file.
    pub fn read_xml(&mut self) -> bool {
        let is = |chr: i32, byte: u8| chr == i32::from(byte);
        let (mut tag, mut attribute, mut value) = (Vec::new(), Vec::new(), Vec::new());
        let (mut delim, mut in_tag) = (0, false);
        let mut chr = self.get_spaced();
        while chr != EOF {
            match chr as u8 {
                b'<' => {
                    chr = self.get_spaced();
                    if is(chr, b'!') {
                        match self.read_comment() {
                            None => break,
                            Some(true) => {
                                chr = b'>'.into();
                                continue;
                            }
                            Some(false) => {}
                        }
                    }
                    tag.clear();
                    while !is(chr, b'>') && !is(chr, b' ') && !is(chr, b'/') && chr != EOF {
                        // `<field name="x">` comes here with the name in quotes.
                        if chr != delim {
                            tag.push(chr as u8);
                        }
                        chr = self.get_spaced();
                    }
                    in_tag = is(chr, b' ');
                    if in_tag || is(chr, b'>') {
                        self.level += 1;
                        // `clear_level`
                        let level = self.level;
                        self.taglist.retain(|t| t.level <= level);
                    }
                }
                b' ' => {
                    while is(chr, b' ') {
                        chr = self.get_spaced();
                    }
                    while in_tag && !is(chr, b'=') && !is(chr, b'/') && !is(chr, b'>') && chr != EOF {
                        attribute.push(chr as u8);
                        chr = self.get_spaced();
                    }
                }
                b'>' => {
                    in_tag = false;
                    while is(chr, b'>') || is(chr, b' ') {
                        chr = self.get_spaced();
                        if !is(chr, b' ') {
                            break;
                        }
                    }
                    self.push(chr);
                    loop {
                        if self.read_value(b'<'.into(), &mut value) == EOF {
                            self.eof = true;
                            return false;
                        }
                        match self.read_cdata(&mut value) {
                            None => {
                                self.eof = true;
                                return false;
                            }
                            Some(true) => {}
                            Some(false) => break,
                        }
                    }
                    chr = b'<'.into();
                    self.keep_tag(self.level, &tag, &value);
                    [&mut tag, &mut value, &mut attribute].map(Vec::clear);
                }
                b'/' => {
                    chr = self.get_spaced();
                    // `<tag/>` opened no level, `<row a="1"/>` and `</tag>` close one.
                    if !is(chr, b'>') || in_tag {
                        self.level -= 1;
                        in_tag = false;
                    }
                    if !is(chr, b'>') {
                        tag.clear();
                    }
                    while !is(chr, b'>') && chr != EOF {
                        tag.push(chr as u8);
                        chr = self.get_spaced();
                    }
                    if self.is_row_tag(&tag) {
                        return true;
                    }
                    chr = self.get_spaced();
                }
                b'=' => {
                    if tag.starts_with(b"field") && attribute.starts_with(b"name") {
                        // The name of the column is this attribute: taken for a tag.
                        delim = self.get_spaced();
                        [&mut tag, &mut attribute].map(Vec::clear);
                        chr = b'<'.into();
                        self.level -= 1;
                        continue;
                    }
                    chr = self.get();
                    if chr == EOF {
                        break;
                    }
                    if is(chr, b'"') || is(chr, b'\'') {
                        delim = chr;
                    } else {
                        delim = b' '.into();
                        self.push(chr);
                    }
                    chr = self.read_value(delim, &mut value);
                    self.keep_tag(self.level + 1, &attribute, &value);
                    [&mut attribute, &mut value].map(Vec::clear);
                    if !is(chr, b' ') {
                        chr = self.get_spaced();
                    }
                }
                _ => chr = self.get_spaced(),
            }
        }
        self.eof = true;
        false
    }
}
