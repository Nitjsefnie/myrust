// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/temptable/src/row.cc, storage/temptable/src/column.cc, storage/temptable/include/temptable/{row,column,cell,cell_calculator}.h.

//! A row whose columns have values of any length: the ends of all values with a bit for NULL, then the values.

use handler::*;
use strings::{CharsetInfo, Pad, my_charset_bin};

/// `sizeof(Cell)` of MySQL, and of the length in front of a row.
const SIZEOF_CELL: usize = 16;
const SIZEOF_LENGTH: usize = 8;

/// `Row` in memory of its own.
pub type Row = Box<[u8]>;

const NULL_BIT: u32 = 1 << 31;

/// `Cell`: a value, `None` for NULL.
pub type Cell<'a> = Option<&'a [u8]>;

/// The value of a column in a record of the server, as MySQL's `Column` reads it.
pub fn user_data<'r>(field: &Field, record: &'r Record) -> &'r [u8] {
    match field.kind {
        FieldKind::Varstring { .. } if field.is_null(record) => &[],
        FieldKind::Varstring { .. } => field.string_data(record),
        _ if field.is_blob() && field.is_null(record) => &[],
        _ if field.is_blob() => field.blob_data(record),
        _ => &record.buf[field.offset as usize..][..field.pack_length_in_rec() as usize],
    }
}

/// `is_field_type_fixed_size`
pub fn is_fixed_size(field: &Field) -> bool {
    !field.is_blob() && !matches!(field.kind, FieldKind::Varstring { .. })
}

/// How many bytes MySQL takes for the row in a record.
pub fn row_bytes(fields: &[Field], record: &Record) -> usize {
    let values = fields.iter().map(|f| SIZEOF_CELL + user_data(f, record).len());
    SIZEOF_LENGTH + values.sum::<usize>()
}

/// The same for a row that is stored.
pub fn stored_row_bytes(row: &Row, columns: usize) -> usize {
    SIZEOF_LENGTH + columns * SIZEOF_CELL + row.len() - columns * 4
}

/// `copy_to_own_memory`
pub fn make_row(fields: &[Field], record: &Record) -> Row {
    let length: usize = fields.iter().map(|f| 4 + user_data(f, record).len()).sum();
    let mut row = vec![0; length];
    let mut end = fields.len() * 4;
    for (i, field) in fields.iter().enumerate() {
        let data = user_data(field, record);
        row[end..end + data.len()].copy_from_slice(data);
        end += data.len();
        let null = if field.is_null(record) { NULL_BIT } else { 0 };
        row[i * 4..i * 4 + 4].copy_from_slice(&(end as u32 | null).to_le_bytes());
    }
    row.into()
}

/// The value of column `i` of so many, and whether it is NULL.
fn stored_cell(row: &[u8], columns: usize, i: usize) -> (&[u8], bool) {
    let end = |i: usize| u32::from_le_bytes([row[i * 4], row[i * 4 + 1], row[i * 4 + 2], row[i * 4 + 3]]);
    let start = if i == 0 {
        columns * 4
    } else {
        (end(i - 1) & !NULL_BIT) as usize
    };
    let end = end(i);
    (&row[start..(end & !NULL_BIT) as usize], end & NULL_BIT != 0)
}

pub fn cell_of_row(row: &[u8], columns: usize, i: usize) -> Cell<'_> {
    let (data, is_null) = stored_cell(row, columns, i);
    (!is_null).then_some(data)
}

/// `copy_to_mysql_row`
pub fn row_to_record(row: &[u8], fields: &[Field], record: &mut Record) {
    for (i, field) in fields.iter().enumerate() {
        let (data, is_null) = stored_cell(row, fields.len(), i);
        if field.null_bit != 0 {
            let null_byte = &mut record.buf[field.null_offset as usize];
            *null_byte = *null_byte & !field.null_bit | if is_null { field.null_bit } else { 0 };
        }
        let at = field.offset as usize;
        match field.kind {
            FieldKind::Varstring { length_bytes } => {
                let start = at + length_bytes as usize;
                let length = (data.len() as u16).to_le_bytes();
                record.buf[at..start].copy_from_slice(&length[..length_bytes as usize]);
                record.buf[start..start + data.len()].copy_from_slice(data);
            }
            _ if field.is_blob() => field.set_blob_data(record, data),
            _ => record.buf[at..at + data.len()].copy_from_slice(data),
        }
    }
}

/// `Cell_calculator`: compares and hashes the values of a column in an index.
#[derive(Debug)]
pub struct CellCalculator {
    pub field: Field,
    /// `None`: bytes with a meaning of their own.
    charset: Option<&'static CharsetInfo>,
    is_floating_point: bool,
    is_space_padded: bool,
    /// Of a prefix: so many characters count.
    char_length: Option<usize>,
}

impl CellCalculator {
    pub fn new(part: &KeyPart, field: &Field) -> CellCalculator {
        let key_type = field.key_type();
        let charset = match key_type {
            KeyType::Text | KeyType::Vartext1 | KeyType::Vartext2 | KeyType::Varbinary1 | KeyType::Varbinary2 => {
                Some(match field.kind {
                    FieldKind::Enum { .. } | FieldKind::Set { .. } => my_charset_bin,
                    _ => field.charset_for_protocol(),
                })
            }
            _ => None,
        };
        let is_prefix = part.key_part_flag & HA_PART_KEY_SEG != 0;
        let chars = charset.filter(|cs| cs.mbmaxlen > 1 && is_prefix);
        CellCalculator {
            field: field.clone(),
            charset,
            is_floating_point: matches!(key_type, KeyType::Float | KeyType::Double),
            is_space_padded: key_type == KeyType::Text,
            char_length: chars.map(|cs| usize::from(part.length) / cs.mbmaxlen as usize),
        }
    }

    /// The part of a text that counts.
    fn text<'a>(&self, cs: &CharsetInfo, mut data: &'a [u8]) -> &'a [u8] {
        if let Some(chars) = self.char_length {
            data = &data[..data.len().min(cs.charpos(data, chars))];
        }
        if self.is_space_padded && cs.pad_attribute == Pad::NoPad {
            data = &data[..cs.lengthsp(data)];
        }
        data
    }

    /// `hash`; the number itself nobody sees, only that equal values have the same.
    pub fn hash(&self, cell: Cell, hash: &mut u64) {
        let Some(data) = cell else {
            return my_hash_combine(hash, 1);
        };
        if let Some(cs) = self.charset {
            let (mut h1, mut h2) = (1, 4);
            cs.hash_sort(self.text(cs, data), &mut h1, &mut h2);
            return my_hash_combine(hash, h1);
        }
        let is_zero = match *data {
            [a, b, c, d] => f32::from_le_bytes([a, b, c, d]) == 0.0,
            [a, b, c, d, e, f, g, h] => f64::from_le_bytes([a, b, c, d, e, f, g, h]) == 0.0,
            _ => false,
        };
        if self.is_floating_point && is_zero {
            return my_hash_combine(hash, 0);
        }
        for piece in data.chunks(8) {
            let mut bytes = [0; 8];
            bytes[..piece.len()].copy_from_slice(piece);
            my_hash_combine(hash, u64::from_le_bytes(bytes));
        }
    }

    /// `compare`: NULL is less than any value.
    pub fn compare(&self, a: Cell, b: Cell) -> std::cmp::Ordering {
        let (Some(a), Some(b)) = (a, b) else {
            return a.is_some().cmp(&b.is_some());
        };
        if a == b {
            return std::cmp::Ordering::Equal;
        }
        match self.charset {
            Some(cs) => cs.strnncollsp(self.text(cs, a), self.text(cs, b)).cmp(&0),
            None => self.field.key_cmp_keys(0, a, b),
        }
    }
}
