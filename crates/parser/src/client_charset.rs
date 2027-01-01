// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: strings/sql_chars.cc, and of strings/ctype-utf8.cc what the scanner needs.

//! What the scanner has to know about the character set of the statement's text (`character_set_client`).

use std::sync::{Mutex, OnceLock};
use strings::{CharsetInfo, MY_CHAR_L, MY_CHAR_NMR, MY_CHAR_SPC, MY_CHAR_U, copy_and_convert};

/// `my_lex_states`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LexState {
    Start,
    Char,
    Ident,
    IdentSep,
    IdentStart,
    Real,
    HexNumber,
    BinNumber,
    CmpOp,
    LongCmpOp,
    String,
    Comment,
    End,
    NumberIdent,
    IntOrReal,
    RealOrPoint,
    Bool,
    Eol,
    LongComment,
    EndLongComment,
    Semicolon,
    SetVar,
    UserEnd,
    Hostname,
    Skip,
    UserVariableDelimiter,
    SystemVar,
    IdentOrKeyword,
    IdentOrHex,
    IdentOrBin,
    IdentOrNchar,
    IdentOrDollarQuotedText,
    StringOrDelimiter,
}

/// `hint_lex_char_classes`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HintChar {
    Asterisk,
    At,
    Backquote,
    Char,
    Digit,
    Dot,
    Doublequote,
    Eof,
    Ident,
    Mb,
    Nl,
    Quote,
    Slash,
    Space,
}

/// `lex_state_maps_st` and `ident_map`: what each byte can begin.
pub struct StateMaps {
    pub main_map: [LexState; 256],
    pub ident_map: [bool; 256],
    pub hint_map: [HintChar; 256],
}

impl StateMaps {
    /// `init_state_maps`
    pub fn new(cs: &(impl ClientCharset + ?Sized)) -> StateMaps {
        let ctype = cs.ctype();
        let is = |c: usize, bits: u8| ctype[c] & bits != 0;
        let alpha = MY_CHAR_U | MY_CHAR_L;
        let (mut main, mut hint) = ([LexState::Char; 256], [HintChar::Char; 256]);
        for c in 0..256 {
            let first_of_many = cs.mbcharlen(c as u8) > 1;
            main[c] = match () {
                _ if is(c, alpha) => LexState::Ident,
                _ if is(c, MY_CHAR_NMR) => LexState::NumberIdent,
                _ if first_of_many => LexState::Ident,
                _ if is(c, MY_CHAR_SPC) => LexState::Skip,
                _ => LexState::Char,
            };
            hint[c] = match () {
                _ if first_of_many => HintChar::Mb,
                _ if is(c, alpha) => HintChar::Ident,
                _ if is(c, MY_CHAR_NMR) => HintChar::Digit,
                _ if is(c, MY_CHAR_SPC) => HintChar::Space,
                _ => HintChar::Char,
            };
        }
        for (c, state) in [
            (b'_', LexState::Ident),
            (b'$', LexState::Ident),
            (b'\'', LexState::String),
            (b'.', LexState::RealOrPoint),
            (b'>', LexState::CmpOp),
            (b'=', LexState::CmpOp),
            (b'!', LexState::CmpOp),
            (b'<', LexState::LongCmpOp),
            (b'&', LexState::Bool),
            (b'|', LexState::Bool),
            (b'#', LexState::Comment),
            (b';', LexState::Semicolon),
            (b':', LexState::SetVar),
            (0, LexState::Eol),
            (b'/', LexState::LongComment),
            (b'*', LexState::EndLongComment),
            (b'@', LexState::UserEnd),
            (b'`', LexState::UserVariableDelimiter),
            (b'"', LexState::StringOrDelimiter),
        ] {
            main[c as usize] = state;
        }
        let ident_map = main.map(|s| matches!(s, LexState::Ident | LexState::NumberIdent));
        for (c, state) in [
            (b'x', LexState::IdentOrHex),
            (b'X', LexState::IdentOrHex),
            (b'b', LexState::IdentOrBin),
            (b'B', LexState::IdentOrBin),
            (b'n', LexState::IdentOrNchar),
            (b'N', LexState::IdentOrNchar),
            (b'$', LexState::IdentOrDollarQuotedText),
        ] {
            main[c as usize] = state;
        }
        for (c, class) in [
            (b'*', HintChar::Asterisk),
            (b'@', HintChar::At),
            (b'`', HintChar::Backquote),
            (b'.', HintChar::Dot),
            (b'"', HintChar::Doublequote),
            (b'$', HintChar::Ident),
            (b'_', HintChar::Ident),
            (b'\n', HintChar::Nl),
            (b'\'', HintChar::Quote),
            (b'/', HintChar::Slash),
        ] {
            hint[c as usize] = class;
        }
        StateMaps {
            main_map: main,
            ident_map,
            hint_map: hint,
        }
    }
}

/// The character set of a statement's text. MySQL allows only those as `character_set_client` in which the bytes
/// below 0x80 at the start of a character are ASCII.
pub trait ClientCharset: Sync {
    fn info(&self) -> &'static CharsetInfo;

    /// `my_mbcharlen`: how long a character is that begins with this byte. 0: the byte can begin none.
    fn mbcharlen(&self, first: u8) -> usize;

    /// `my_ismbchar`: the length of the character of several bytes at the start of `text`, or 0.
    fn ismbchar(&self, text: &[u8]) -> usize;

    /// `StateMaps::new(self)`, made once.
    fn state_maps(&self) -> &'static StateMaps;

    /// `copy_and_convert` to `utf8mb3`, in which names are stored: returns the number of characters that became `?`.
    fn to_utf8mb3(&self, text: &[u8], out: &mut Vec<u8>) -> usize;

    fn ctype(&self) -> &'static [u8; 256] {
        self.info()
            .ctype
            .expect("a character set that is not ASCII at the start of its characters")
    }

    fn use_mb(&self) -> bool {
        self.info().mbmaxlen > 1
    }

    /// `THD::charset_is_system_charset`: names need no conversion.
    fn is_system_charset(&self) -> bool {
        matches!(self.info().csname, "utf8mb3" | "binary")
    }

    /// `my_mbmaxlenlen`: how many bytes tell the length of a character.
    fn mbmaxlenlen(&self) -> usize {
        1
    }
}

/// `utf8mb4`
pub struct Utf8mb4;

/// `utf8mb3`
pub struct Utf8mb3;

/// `latin1`: MySQL's is Windows' code page 1252.
pub struct Latin1;

/// `binary`
pub struct Binary;

/// `my_mb_wc_utf8mb4`
fn mb_wc(s: &[u8]) -> Result<char, WcError> {
    let len = match s.first() {
        None => return Err(WcError::TooSmall),
        Some(0..0x80) => 1,
        Some(0..0xc2) => return Err(WcError::Illegal),
        Some(0xc2..0xe0) => 2,
        Some(0xe0..0xf0) => 3,
        Some(0xf0..) => 4,
    };
    let bytes = s.get(..len).ok_or(WcError::TooSmall)?;
    let text = std::str::from_utf8(bytes).map_err(|_| WcError::Illegal)?;
    Ok(text.chars().next().unwrap())
}

enum WcError {
    /// `MY_CS_ILSEQ`
    Illegal,
    /// `MY_CS_TOOSMALL`
    TooSmall,
}

fn utf8_to_utf8mb3(mut text: &[u8], out: &mut Vec<u8>) -> usize {
    let mut errors = 0;
    loop {
        let ascii = text.iter().take_while(|c| c.is_ascii()).count();
        out.extend_from_slice(&text[..ascii]);
        text = &text[ascii..];
        match mb_wc(text) {
            Ok(c) if c.len_utf8() < 4 => {
                out.extend_from_slice(&text[..c.len_utf8()]);
                text = &text[c.len_utf8()..];
            }
            Ok(c) => {
                errors += 1;
                out.push(b'?');
                text = &text[c.len_utf8()..];
            }
            Err(WcError::Illegal) => {
                errors += 1;
                out.push(b'?');
                text = &text[1..];
            }
            Err(WcError::TooSmall) => return errors,
        }
    }
}

macro_rules! maps {
    () => {
        fn state_maps(&self) -> &'static StateMaps {
            static MAPS: OnceLock<StateMaps> = OnceLock::new();
            MAPS.get_or_init(|| StateMaps::new(self))
        }
    };
}

impl ClientCharset for Utf8mb4 {
    maps!();

    fn info(&self) -> &'static CharsetInfo {
        strings::my_charset_utf8mb4_0900_ai_ci
    }

    fn mbcharlen(&self, first: u8) -> usize {
        match first {
            0..0x80 => 1,
            0xc2..0xe0 => 2,
            0xe0..0xf0 => 3,
            0xf0..0xf8 => 4,
            _ => 0,
        }
    }

    fn ismbchar(&self, text: &[u8]) -> usize {
        mb_wc(text).ok().map(char::len_utf8).filter(|&n| n > 1).unwrap_or(0)
    }

    fn to_utf8mb3(&self, text: &[u8], out: &mut Vec<u8>) -> usize {
        utf8_to_utf8mb3(text, out)
    }
}

impl ClientCharset for Utf8mb3 {
    maps!();

    fn info(&self) -> &'static CharsetInfo {
        strings::my_charset_utf8mb3_general_ci
    }

    fn mbcharlen(&self, first: u8) -> usize {
        match first {
            0xf0.. => 0,
            _ => Utf8mb4.mbcharlen(first),
        }
    }

    fn ismbchar(&self, text: &[u8]) -> usize {
        Some(Utf8mb4.ismbchar(text)).filter(|&n| n < 4).unwrap_or(0)
    }

    fn to_utf8mb3(&self, text: &[u8], out: &mut Vec<u8>) -> usize {
        utf8_to_utf8mb3(text, out)
    }
}

impl ClientCharset for Latin1 {
    maps!();

    fn info(&self) -> &'static CharsetInfo {
        strings::my_charset_latin1
    }

    fn mbcharlen(&self, _: u8) -> usize {
        1
    }

    fn ismbchar(&self, _: &[u8]) -> usize {
        0
    }

    fn to_utf8mb3(&self, text: &[u8], out: &mut Vec<u8>) -> usize {
        /// `cs_to_uni` of `strings/ctype-latin1.cc`, for 0x80 to 0x9F.
        const HIGH: [u16; 32] = [
            0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152,
            0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122,
            0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
        ];
        for &c in text {
            let wide = match c {
                0x80..0xa0 => HIGH[c as usize - 0x80] as u32,
                _ => c as u32,
            };
            let mut buf = [0; 4];
            out.extend_from_slice(char::from_u32(wide).unwrap().encode_utf8(&mut buf).as_bytes());
        }
        0
    }
}

impl ClientCharset for Binary {
    maps!();

    fn info(&self) -> &'static CharsetInfo {
        strings::my_charset_bin
    }

    fn mbcharlen(&self, _: u8) -> usize {
        1
    }

    fn ismbchar(&self, _: &[u8]) -> usize {
        0
    }

    /// The bytes as they are: `String::needs_conversion` is false for `binary`.
    fn to_utf8mb3(&self, text: &[u8], out: &mut Vec<u8>) -> usize {
        out.extend_from_slice(text);
        0
    }
}

/// Any other character set that a client may have
struct Other {
    info: &'static CharsetInfo,
    maps: OnceLock<&'static StateMaps>,
}

impl ClientCharset for Other {
    fn info(&self) -> &'static CharsetInfo {
        self.info
    }

    fn mbcharlen(&self, first: u8) -> usize {
        self.info.mbcharlen(first.into()) as usize
    }

    fn ismbchar(&self, text: &[u8]) -> usize {
        self.info.ismbchar(text)
    }

    fn state_maps(&self) -> &'static StateMaps {
        self.maps.get_or_init(|| Box::leak(Box::new(StateMaps::new(self))))
    }

    fn to_utf8mb3(&self, text: &[u8], out: &mut Vec<u8>) -> usize {
        copy_and_convert(out, strings::my_charset_utf8mb3_general_ci, text, self.info) as usize
    }

    fn mbmaxlenlen(&self) -> usize {
        if self.info.csname == "gb18030" { 2 } else { 1 }
    }
}

/// What the scanner has to know of a character set.
pub fn client_charset(cs: &'static CharsetInfo) -> &'static dyn ClientCharset {
    static OTHERS: Mutex<Vec<&'static Other>> = Mutex::new(Vec::new());
    match cs.csname {
        "utf8mb4" => &Utf8mb4,
        "utf8mb3" => &Utf8mb3,
        "latin1" => &Latin1,
        "binary" => &Binary,
        name => {
            let mut others = OTHERS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(other) = others.iter().find(|other| other.info.csname == name) {
                return *other;
            }
            let info = strings::find_primary(name.as_bytes()).unwrap_or(cs);
            let other: &'static Other = Box::leak(Box::new(Other {
                info,
                maps: OnceLock::new(),
            }));
            others.push(other);
            other
        }
    }
}

/// `copy_and_convert` from any character set to `utf8mb3`.
pub(crate) fn convert_to_utf8mb3(cs: &CharsetInfo, text: &[u8], out: &mut Vec<u8>) {
    match cs.csname {
        "utf8mb4" | "utf8mb3" => utf8_to_utf8mb3(text, out),
        "latin1" => Latin1.to_utf8mb3(text, out),
        "binary" => Binary.to_utf8mb3(text, out),
        _ => copy_and_convert(out, strings::my_charset_utf8mb3_general_ci, text, cs) as usize,
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8() {
        assert_eq!(Utf8mb4.ismbchar("é".as_bytes()), 2);
        assert_eq!(Utf8mb4.ismbchar("€".as_bytes()), 3);
        assert_eq!(Utf8mb4.ismbchar("😀".as_bytes()), 4);
        assert_eq!(Utf8mb3.ismbchar("😀".as_bytes()), 0);
        for text in [&b"a"[..], b"", b"\xe2\x82", b"\xc0\x80", b"\xed\xa0\x80"] {
            assert_eq!(Utf8mb4.ismbchar(text), 0);
        }
        let mut out = Vec::new();
        assert_eq!(
            Utf8mb4.to_utf8mb3(b"a\xf0\x9f\x98\x80\xffb\xe2\x82\xac\xe2", &mut out),
            2
        );
        assert_eq!(out, "a??b€".as_bytes());
        out.clear();
        assert_eq!(Latin1.to_utf8mb3(b"\x80\xe9", &mut out), 0);
        assert_eq!(out, "€é".as_bytes());
    }
}
