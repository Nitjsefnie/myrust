// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/string_type.h.

//! `dd::String_type`: the strings of the dictionary's objects are counted, as `memory/sql/dd::String_type`. MySQL's allocator counts each of them;
//! here an object counts its own when it is read or stored, and takes them away when it goes.

use std::sync::OnceLock;

static KEY: psi::Key = psi::Key::new("memory/sql/dd::String_type");

/// How many strings, and their bytes
#[derive(Clone, Copy, Debug, Default)]
pub struct Strings {
    count: u32,
    bytes: u32,
}

impl Strings {
    /// An empty one needs no memory.
    pub(crate) fn add(&mut self, length: usize) {
        if length > 0 {
            self.count += 1;
            self.bytes += length as u32;
        }
    }
}

/// The strings of one object, once it is counted; none if the instrument was off then. A copy has strings of its own.
#[derive(Debug, Default)]
pub struct StringTally(OnceLock<Strings>);

impl StringTally {
    pub(crate) fn count(&self, strings: impl FnOnce() -> Strings) {
        self.0.get_or_init(|| {
            let Some(class) = KEY.class().filter(|class| class.is_enabled()) else {
                return Strings::default();
            };
            let strings = strings();
            class.memory().count_alloc(strings.count.into(), strings.bytes.into());
            strings
        });
    }
}

impl Clone for StringTally {
    fn clone(&self) -> StringTally {
        let copy = StringTally::default();
        if let Some(strings) = self.0.get() {
            copy.count(|| *strings);
        }
        copy
    }
}

impl Drop for StringTally {
    fn drop(&mut self) {
        if let Some(strings) = self.0.get().filter(|strings| strings.count > 0)
            && let Some(class) = KEY.class()
        {
            class.memory().count_free(strings.count.into(), strings.bytes.into());
        }
    }
}

/// The counts are no property of the object.
impl PartialEq for StringTally {
    fn eq(&self, _: &StringTally) -> bool {
        true
    }
}
