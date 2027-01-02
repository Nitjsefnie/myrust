// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/my_vsnprintf.cc.

//! `my_vsnprintf`: the directives MySQL's messages use. A message is bytes: an argument may be in any character set.

/// An argument of a message.
#[derive(Clone, Copy, Debug)]
pub enum Arg<'a> {
    Int(i64),
    Uint(u64),
    Double(f64),
    Str(&'a [u8]),
}

macro_rules! from {
    ($($t:ty => $v:ident as $a:ty),*) => {$(
        impl From<$t> for Arg<'_> {
            fn from(v: $t) -> Self {
                Arg::$v(v as $a)
            }
        }
    )*};
}
from!(i32 => Int as i64, i64 => Int as i64, u16 => Uint as u64, u32 => Uint as u64, u64 => Uint as u64, usize => Uint as u64, f64 => Double as f64);

impl<'a> From<&'a str> for Arg<'a> {
    fn from(v: &'a str) -> Self {
        Arg::Str(v.as_bytes())
    }
}
impl<'a> From<&'a String> for Arg<'a> {
    fn from(v: &'a String) -> Self {
        Arg::Str(v.as_bytes())
    }
}
impl<'a> From<&'a [u8]> for Arg<'a> {
    fn from(v: &'a [u8]) -> Self {
        Arg::Str(v)
    }
}
impl<'a> From<&'a Vec<u8>> for Arg<'a> {
    fn from(v: &'a Vec<u8>) -> Self {
        Arg::Str(v)
    }
}

/// Puts the arguments into a message. `%s` cuts at the precision without splitting a UTF-8 character, as MySQL does.
/// `%.*s` takes its length from the argument itself, so it takes one argument here, not two.
pub fn format(text: &str, args: &[Arg]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 32);
    let bytes = text.as_bytes();
    let mut args = args.iter();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        let (mut left, mut zero, mut quote) = (false, false, false);
        while let Some(c @ (b'-' | b'0' | b'`' | b'#')) = bytes.get(i) {
            match c {
                b'-' => left = true,
                b'0' => zero = true,
                b'`' => quote = true,
                _ => {}
            }
            i += 1;
        }
        let number = |i: &mut usize| {
            let mut n = None;
            while let Some(d @ b'0'..=b'9') = bytes.get(*i) {
                n = Some(n.unwrap_or(0) * 10 + (d - b'0') as usize);
                *i += 1;
            }
            n
        };
        // A `*` has no argument: a text has its length.
        i += usize::from(bytes.get(i) == Some(&b'*'));
        let width = number(&mut i).unwrap_or(0);
        let mut precision = None;
        if bytes.get(i) == Some(&b'.') {
            i += 1;
            if bytes.get(i) == Some(&b'*') {
                i += 1;
            } else {
                precision = Some(number(&mut i).unwrap_or(0));
            }
        }
        while matches!(bytes.get(i), Some(b'l' | b'z' | b'h')) {
            i += 1;
        }
        let Some(&directive) = bytes.get(i) else { break };
        i += 1;
        if directive == b'%' {
            out.push(b'%');
            continue;
        }
        let mut part = Vec::new();
        match (directive, args.next()) {
            (b's', Some(Arg::Str(s))) => part.extend_from_slice(cut(s, precision)),
            (b'c', Some(Arg::Uint(n))) => part.push(*n as u8),
            (b'c', Some(Arg::Int(n))) => part.push(*n as u8),
            (b'x', Some(Arg::Int(n))) => part.extend(format!("{n:x}").bytes()),
            (b'x', Some(Arg::Uint(n))) => part.extend(format!("{n:x}").bytes()),
            (b'X', Some(Arg::Int(n))) => part.extend(format!("{n:X}").bytes()),
            (b'X', Some(Arg::Uint(n))) => part.extend(format!("{n:X}").bytes()),
            (b'f', Some(Arg::Double(n))) => part.extend(format!("{:.*}", precision.unwrap_or(6), n).bytes()),
            (b'g', Some(Arg::Double(n))) => part.extend(general(*n).bytes()),
            (_, Some(Arg::Int(n))) => part.extend(n.to_string().bytes()),
            (_, Some(Arg::Uint(n))) => part.extend(n.to_string().bytes()),
            (_, Some(Arg::Double(n))) => part.extend(n.to_string().bytes()),
            (_, Some(Arg::Str(s))) => part.extend_from_slice(s),
            (_, None) => part.extend_from_slice(b"(null)"),
        }
        if quote {
            part = [b"`", part.as_slice(), b"`"].concat();
        }
        let pad = width.saturating_sub(part.len());
        if !left {
            out.extend(std::iter::repeat_n(if zero { b'0' } else { b' ' }, pad));
        }
        out.append(&mut part);
        if left {
            out.extend(std::iter::repeat_n(b' ', pad));
        }
    }
    out
}

/// `%g`: six digits, without zeros at the end, with an exponent when the number is very large or small.
fn general(n: f64) -> String {
    if !n.is_finite() {
        return format!("{n}").to_lowercase();
    }
    let scientific = format!("{n:.5e}");
    let (digits, exponent) = scientific.split_once('e').expect("a number has an exponent");
    let exponent: i32 = exponent.parse().expect("a number");
    let strip = |s: &str| match s.contains('.') {
        true => s.trim_end_matches('0').trim_end_matches('.').to_string(),
        false => s.to_string(),
    };
    if (-4..6).contains(&exponent) {
        return strip(&format!("{n:.*}", (5 - exponent) as usize));
    }
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{}e{sign}{:02}", strip(digits), exponent.abs())
}

fn cut(s: &[u8], precision: Option<usize>) -> &[u8] {
    let Some(mut n) = precision.filter(|&n| n < s.len()) else {
        return s;
    };
    while n > 0 && s[n] & 0xC0 == 0x80 {
        n -= 1;
    }
    &s[..n]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directives() {
        let f = |t: &str, a: &[Arg]| String::from_utf8(format(t, a)).unwrap();
        assert_eq!(
            f("'%-.3s' %d%% %lu", &["abcdef".into(), (-5i64).into(), 7u64.into()]),
            "'abc' -5% 7"
        );
        assert_eq!(
            f(
                "%.2s|%5d|%05d|%-5d|",
                &["aé".into(), 42i64.into(), 42i64.into(), 42i64.into()]
            ),
            "a|   42|00042|42   |"
        );
        assert_eq!(f("%.*s %s", &["ab".into()]), "ab (null)");
        assert_eq!(f("%*s|", &["ab".into()]), "ab|");
        let general = [0.0, 90.0, 0.5, 31536000.0, 1e-5, 123456.7].map(|n| f("%g", &[n.into()]));
        assert_eq!(general, ["0", "90", "0.5", "3.1536e+07", "1e-05", "123457"]);
    }
}
