// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sys_vars_resource_mgr.h.

use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

/// The text of a string variable: a compiled-in default, or a shared one, so that a new session copies no text.
#[derive(Clone)]
pub enum Str {
    Static(&'static str),
    Shared(Arc<[u8]>),
}

/// The value of a string variable; `None` is SQL's NULL.
pub type SysStr = Option<Str>;

impl Deref for Str {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Str::Static(s) => s.as_bytes(),
            Str::Shared(s) => s,
        }
    }
}

impl From<&[u8]> for Str {
    fn from(s: &[u8]) -> Str {
        Str::Shared(s.into())
    }
}

impl PartialEq for Str {
    fn eq(&self, other: &Str) -> bool {
        **self == **other
    }
}

impl fmt::Debug for Str {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", String::from_utf8_lossy(self))
    }
}
