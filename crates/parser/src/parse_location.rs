// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_location.h.

/// `Symbol_location`: offsets of the first byte and of the one after the last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SymbolLocation {
    pub start: u32,
    pub end: u32,
}

impl SymbolLocation {
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    pub fn len(&self) -> usize {
        (self.end - self.start) as usize
    }

    pub fn range(&self) -> std::ops::Range<usize> {
        self.start as usize..self.end as usize
    }
}

/// `POS`, where a symbol of the grammar stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pos {
    /// In the text without comments.
    pub cpp: SymbolLocation,
    /// In the text as it came.
    pub raw: SymbolLocation,
}

impl Pos {
    pub fn is_empty(&self) -> bool {
        self.cpp.is_empty()
    }

    /// `YYLLOC_DEFAULT` for a rule with symbols: from the start of the first to the end of the last.
    pub fn to(self, last: Pos) -> Pos {
        Pos {
            cpp: SymbolLocation {
                start: self.cpp.start,
                end: last.cpp.end,
            },
            raw: SymbolLocation {
                start: self.raw.start,
                end: last.raw.end,
            },
        }
    }

    /// `YYLLOC_DEFAULT` for an empty rule: the empty place right after what stands before it.
    pub fn after(self) -> Pos {
        Pos {
            cpp: SymbolLocation {
                start: self.cpp.end,
                end: self.cpp.end,
            },
            raw: SymbolLocation {
                start: self.raw.end,
                end: self.raw.end,
            },
        }
    }
}
