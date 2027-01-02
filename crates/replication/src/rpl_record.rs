// Copyright (c) 2007, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_record.cc (unpack_row), sql/rpl_utility.cc, libs/mysql/binlog/event/rows_event.cpp, sql/log_event.cc (calc_field_size).

//! The rows of an event as rows of a table here, whose columns may have other types.

use binlog_event::Reader;
use binlog_event::rows_event::TableMapEvent;
use errors::{ER_CORRUPTED_JSON_DIFF, ER_COULD_NOT_APPLY_JSON_DIFF};
use handler::*;
use json::json_diff::read_diffs;
use json::{JsonDom, JsonRef};
use mysys::MyDecimal;
use session::{GLOBAL, Reported, Thd};

/// `table_def`: a column of the source's table
#[derive(Clone, Copy, Debug)]
pub struct ColumnDef {
    pub type_: FieldType,
    pub metadata: u32,
}

/// `table_def::table_def`
pub fn columns_of(map: &TableMapEvent) -> Option<Vec<ColumnDef>> {
    let mut data = map.field_metadata.iter();
    let mut byte = || data.next().map(|b| u32::from(*b));
    let mut columns = Vec::with_capacity(map.column_types.len());
    for type_ in &map.column_types {
        let mut type_ = FieldType::from_number(*type_)?;
        use FieldType::*;
        let metadata = match type_ {
            TinyBlob | Blob | MediumBlob | LongBlob | Double | Float | Geometry | Json | Vector | Time2 | Datetime2
            | Timestamp2 => byte()?,
            Set | Enum | String | Newdecimal => byte()? << 8 | byte()?,
            Bit | Varchar => byte()? | byte()? << 8,
            _ => 0,
        };
        if type_ == String {
            // ENUM and SET come as CHAR, and say here what they are.
            if let Some(real @ (Enum | Set)) = FieldType::from_number((metadata >> 8) as u8) {
                type_ = real;
            }
        }
        columns.push(ColumnDef { type_, metadata });
    }
    Some(columns)
}

fn char_length(metadata: u32) -> u32 {
    ((metadata >> 4 & 0x300) ^ 0x300) + (metadata & 0xff)
}

fn number(bytes: &[u8]) -> usize {
    bytes.iter().rev().fold(0, |n, b| n << 8 | usize::from(*b))
}

impl ColumnDef {
    /// `calc_field_size`: how many bytes the value has; `None` when the row ends before.
    fn size(&self, from: &[u8]) -> Option<usize> {
        use FieldType::*;
        let fraction = self.metadata.div_ceil(2) as usize;
        let size = match self.type_ {
            Newdecimal => {
                let (precision, scale) = ((self.metadata >> 8) as i32, (self.metadata & 0xff) as i32);
                mysys::decimal::decimal_bin_size(precision, scale) as usize
            }
            Float | Double => self.metadata as usize,
            Set | Enum => (self.metadata & 0xff) as usize,
            String if char_length(self.metadata) > 255 => 2 + number(from.get(..2)?),
            String => 1 + number(from.get(..1)?),
            Year | Tiny => 1,
            Short => 2,
            Int24 | Date | Newdate | Time => 3,
            Long | Timestamp => 4,
            Longlong | Datetime => 8,
            Time2 => 3 + fraction,
            Timestamp2 => 4 + fraction,
            Datetime2 => 5 + fraction,
            Bit => (self.metadata >> 8) as usize + usize::from(self.metadata & 0xff > 0),
            Varchar | VarString if self.metadata > 255 => 2 + number(from.get(..2)?),
            Varchar | VarString => 1 + number(from.get(..1)?),
            TinyBlob | Blob | MediumBlob | LongBlob | Geometry | Json | Vector => {
                let bytes = self.metadata as usize;
                bytes + number(from.get(..bytes)?)
            }
            _ => 0,
        };
        (size <= from.len()).then_some(size)
    }

    /// The name of the type, as a message has it: `show_sql_type`
    fn name(&self) -> std::string::String {
        use FieldType::*;
        let m = self.metadata;
        match self.type_ {
            Tiny => "tinyint".into(),
            Short => "smallint".into(),
            Int24 => "mediumint".into(),
            Long => "int".into(),
            Longlong => "bigint".into(),
            Float => "float".into(),
            Double => "double".into(),
            Newdecimal => format!("decimal({},{})", m >> 8, m & 0xff),
            Year => "year".into(),
            Date | Newdate => "date".into(),
            Time | Time2 => "time".into(),
            Datetime | Datetime2 => "datetime".into(),
            Timestamp | Timestamp2 => "timestamp".into(),
            Bit => format!("bit({})", 8 * (m >> 8) + (m & 0xff)),
            Enum => "enum".into(),
            Set => "set".into(),
            Varchar | VarString => format!("varchar({m}(bytes))"),
            String => format!("char({}(bytes))", char_length(m)),
            TinyBlob | Blob | MediumBlob | LongBlob => {
                ["tinyblob", "blob", "mediumblob", "longblob"][(m.clamp(1, 4) - 1) as usize].into()
            }
            Geometry => "geometry".into(),
            Json => "json".into(),
            Vector => "vector".into(),
            _ => "unknown type".into(),
        }
    }
}

/// How a value of the source comes into a column here
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Convert {
    /// Its bytes are those of the column.
    Same,
    /// It is read and stored as any value is.
    Value,
}

// `replica_type_conversions`
const ALL_LOSSY: u64 = 1;
const ALL_NON_LOSSY: u64 = 2;

fn int_bytes(type_: FieldType) -> Option<u32> {
    use FieldType::*;
    Some(match type_ {
        Tiny => 1,
        Short => 2,
        Int24 => 3,
        Long => 4,
        Longlong => 8,
        _ => return None,
    })
}

/// `can_convert_field_to`, without the check of `replica_type_conversions`: how, and the sign of the change; less than 0 loses nothing.
fn conversion(from: &ColumnDef, field: &Field) -> Option<(Convert, i32)> {
    use FieldType::*;
    let to = field.binlog_type();
    let real = field.real_type();
    if let (Some(from), Some(to)) = (int_bytes(from.type_), int_bytes(to)) {
        let kind = if from == to { Convert::Same } else { Convert::Value };
        return Some((kind, from as i32 - to as i32));
    }
    let is_blob = |t| matches!(t, TinyBlob | Blob | MediumBlob | LongBlob);
    let length = |t: FieldType, m: u32| match t {
        String => char_length(m),
        t if is_blob(t) => (1u64 << (8 * m.min(4))).saturating_sub(1).min(u32::MAX.into()) as u32,
        _ => m,
    };
    let is_text = |t| matches!(t, String | Varchar | VarString) || is_blob(t);
    match (from.type_, real) {
        (Enum, Enum) | (Set, Set) => {
            let own = field.pack_length() as i32;
            Some((Convert::Same, (from.metadata & 0xff) as i32 - own)).filter(|(_, order)| *order == 0)
        }
        (Newdecimal, _) if to == Newdecimal => {
            let FieldKind::NewDecimal { precision, .. } = &field.kind else {
                return None;
            };
            let (p, s) = (from.metadata >> 8, from.metadata & 0xff);
            let (own_p, own_s) = (u32::from(*precision), u32::from(field.dec));
            match (p, s) == (own_p, own_s) {
                true => Some((Convert::Same, 0)),
                false if p - s <= own_p - own_s && s <= own_s => Some((Convert::Value, -1)),
                false => Some((Convert::Value, 1)),
            }
        }
        (Newdecimal, _) if matches!(to, Float | Double) => Some((Convert::Value, 1)),
        (Float | Double, _) if matches!(to, Float | Double) => {
            let order = from.metadata as i32 - field.pack_length() as i32;
            Some((if order == 0 { Convert::Same } else { Convert::Value }, order))
        }
        (Float | Double, _) if to == Newdecimal => Some((Convert::Value, 1)),
        (Bit, _) if to == Bit => {
            let bits = |m: u32| 8 * (m >> 8) + (m & 0xff);
            let order = bits(from.metadata) as i32 - field.field_length as i32;
            (order == 0).then_some((Convert::Same, 0))
        }
        (Time2 | Time, _) if matches!(to, Time | Time2) => Some((Convert::Same, 0)),
        (Datetime2 | Datetime, _) if matches!(to, Datetime | Datetime2) => Some((Convert::Same, 0)),
        (Timestamp2 | Timestamp, _) if matches!(to, Timestamp | Timestamp2) => Some((Convert::Same, 0)),
        (Year, _) if to == Year => Some((Convert::Same, 0)),
        (Date | Newdate, _) if matches!(to, Date | Newdate) => Some((Convert::Same, 0)),
        (Json, _) if real == Json => Some((Convert::Same, 0)),
        (Geometry, _) if real == Geometry => Some((Convert::Same, 0)),
        (Vector, _) if real == Vector => Some((Convert::Same, 0)),
        (t, _) if is_text(t) && is_text(to) && !matches!(real, Enum | Set | Json | Geometry | Vector) => {
            let own = if is_blob(to) {
                (1u64 << (8 * field.blob_packlength().min(4)))
                    .saturating_sub(1)
                    .min(u32::MAX.into()) as u32
            } else {
                field.field_length
            };
            let theirs = length(t, from.metadata);
            let same_kind = is_blob(t) == is_blob(to) && (t == String) == (to == String);
            let order = match theirs.cmp(&own) {
                std::cmp::Ordering::Less => -1,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            };
            match same_kind {
                true if order == 0 => Some((Convert::Same, 0)),
                true => Some((Convert::Value, order)),
                // Another kind of text is a conversion at any length.
                false => Some((Convert::Value, if order == 0 { -1 } else { order })),
            }
        }
        _ => None,
    }
}

/// `compatible_with`: a column of the source whose values the replica may not take. Its place and the names of both types.
pub fn incompatible_column(
    columns: &[ColumnDef],
    share: &TableShare,
) -> Option<(usize, std::string::String, std::string::String)> {
    let allowed = GLOBAL.replica_type_conversions.get();
    for (i, (column, field)) in columns.iter().zip(logged_fields(share)).enumerate() {
        let fits = conversion(column, field).is_some_and(|(_, order)| match order {
            0 => true,
            ..0 => allowed & ALL_NON_LOSSY != 0,
            _ => allowed & ALL_LOSSY != 0,
        });
        if !fits {
            let mut name = strings::SqlString::default();
            field.sql_type(&mut name);
            return Some((
                i,
                column.name(),
                std::string::String::from_utf8_lossy(name.as_bytes()).into_owned(),
            ));
        }
    }
    None
}

/// The columns that the log has: all but the hidden ones of functional indexes
pub fn logged_fields(share: &TableShare) -> impl Iterator<Item = &Field> {
    share.fields.iter().filter(|f| !f.is_field_for_functional_index())
}

pub fn is_set(bits: &[u8], i: usize) -> bool {
    bits.get(i / 8).is_some_and(|b| b >> (i % 8) & 1 != 0)
}

/// The value of another type, as the column takes any value
fn store_value(thd: &mut Thd, field: &Field, row: &mut Record, column: &ColumnDef, from: &[u8]) {
    use FieldType::*;
    let signed = |bytes: &[u8]| {
        let shift = 64 - 8 * bytes.len();
        ((number(bytes) as u64) << shift) as i64 >> shift
    };
    let _ = match column.type_ {
        Tiny | Short | Int24 | Long | Longlong => {
            // The sign is what the column here says it is.
            let unsigned = field.flags & UNSIGNED_FLAG != 0;
            let n = if unsigned { number(from) as i64 } else { signed(from) };
            field.store_int(thd, row, n, unsigned)
        }
        Float => field.store_real(thd, row, f32::from_le_bytes(from.try_into().unwrap_or_default()).into()),
        Double => field.store_real(thd, row, f64::from_le_bytes(from.try_into().unwrap_or_default())),
        Newdecimal => {
            let mut value = MyDecimal::default();
            let (precision, scale) = ((column.metadata >> 8) as i32, (column.metadata & 0xff) as i32);
            mysys::decimal::bin2decimal(from, &mut value, precision, scale, false);
            field.store_decimal(thd, row, &value)
        }
        _ => {
            let skip = match column.type_ {
                String => 1 + usize::from(char_length(column.metadata) > 255),
                Varchar | VarString => 1 + usize::from(column.metadata > 255),
                _ => column.metadata as usize,
            };
            field.store_str(thd, row, &from[skip..], field.charset)
        }
    };
}

/// `start_partial_bit_reader`: what stands before the image after the change in an event of partial updates: a number, and when it is 1 a
/// bit for each JSON column, whether its value is a list of changes. Gives the bits and their length with the number.
fn partial_bits<'a>(columns: &[ColumnDef], from: &'a [u8]) -> Option<(&'a [u8], usize)> {
    let mut reader = Reader(from);
    let options = reader.packed().ok().filter(|&options| options <= 1)?;
    let json_columns = columns.iter().filter(|c| c.type_ == FieldType::Json).count();
    let bits = match options {
        0 => &[][..],
        _ => reader.bytes(json_columns.div_ceil(8)).ok()?,
    };
    Some((bits, from.len() - reader.0.len()))
}

/// `Field_json::unpack_diff`, `apply_json_diffs`: changes the document that the row has.
fn unpack_diff(thd: &mut Thd, field: &Field, row: &mut Record, mut value: &[u8]) -> Result<(), Reported> {
    let names = [(&field.table_name[..]).into(), (&field.field_name).into()];
    let Some(diffs) = read_diffs(&mut value) else {
        return Err(thd.my_error(ER_CORRUPTED_JSON_DIFF, &names));
    };
    let mut document = match field.is_null(row) {
        true => None,
        false => JsonDom::from_binary(field.val_json(thd, row)?),
    };
    let applied = document.as_mut().is_some_and(|document| {
        let mut diffs = diffs.iter();
        diffs.all(|diff| !diff.path.legs.is_empty() && diff.apply(document))
    });
    let Some(document) = document.filter(|_| applied) else {
        return Err(thd.my_error(ER_COULD_NOT_APPLY_JSON_DIFF, &names));
    };
    let _ = field.store_json(thd, row, JsonRef::Dom(&document));
    thd.check_error()
}

/// How `unpack_row` reads an image
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Image {
    Plain,
    /// The one after the change in an event of partial updates
    Partial,
    /// The same when the row was not found: its changes are passed over.
    PassedOver,
}

/// `unpack_row`: one image of a row into `row`. Gives how many bytes it has; `None` when they are no row.
pub fn unpack_row(
    thd: &mut Thd,
    share: &TableShare,
    row: &mut Record,
    columns: &[ColumnDef],
    present: &[u8],
    from: &[u8],
    image: Image,
) -> Result<Option<usize>, Reported> {
    let (partial, skipped) = match image != Image::Plain {
        true => match partial_bits(columns, from) {
            Some(read) => read,
            None => return Ok(None),
        },
        false => (&[][..], 0),
    };
    let (from, mut json_columns) = (&from[skipped..], 0);
    let count = (0..columns.len()).filter(|i| is_set(present, *i)).count();
    let nulls_len = count.div_ceil(8);
    let Some(nulls) = from.get(..nulls_len) else {
        return Ok(None);
    };
    let (mut at, mut n) = (nulls_len, 0);
    let mut fields = logged_fields(share);
    for (i, column) in columns.iter().enumerate() {
        let field = fields.next();
        let is_json = column.type_ == FieldType::Json;
        let is_partial = is_json && is_set(partial, json_columns);
        json_columns += usize::from(is_json);
        if !is_set(present, i) {
            continue;
        }
        let is_null = is_set(nulls, n);
        n += 1;
        if is_null {
            if let Some(field) = field {
                if field.is_nullable() {
                    field.set_null(thd, row);
                } else {
                    // A column that takes no NULL here gets its default.
                    field.set_default(thd, row, &share.default_values);
                }
            }
            continue;
        }
        let Some(size) = column.size(&from[at..]) else {
            return Ok(None);
        };
        let value = &from[at..at + size];
        at += size;
        let Some(field) = field else { continue };
        if is_partial && image == Image::PassedOver {
            continue;
        }
        if is_partial {
            if field.field_type() != FieldType::Json {
                return Ok(None);
            }
            unpack_diff(thd, field, row, value)?;
            continue;
        }
        field.set_notnull(row);
        match conversion(column, field) {
            Some((Convert::Same, _)) => {
                field.unpack(thd, row, value, column.metadata);
            }
            _ => store_value(thd, field, row, column, value),
        }
    }
    thd.check_error()?;
    Ok(Some(skipped + at))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_columns_of_a_map_and_the_sizes_of_their_values() {
        // INT, VARCHAR(20), DECIMAL(10,3), ENUM of one byte, DATETIME(3), BIT(9), TEXT
        let map = TableMapEvent {
            column_types: vec![3, 15, 246, 254, 18, 16, 252],
            field_metadata: vec![20, 0, 10, 3, 247, 1, 3, 1, 1, 2],
            ..TableMapEvent::default()
        };
        let columns = columns_of(&map).unwrap();
        assert_eq!(columns[3].type_, FieldType::Enum);
        let sizes: Vec<_> = columns
            .iter()
            .map(|c| c.size(&[3, 0, 0, 0, 0, 0, 0, 0]).unwrap())
            .collect();
        assert_eq!(sizes, [4, 4, 6, 1, 7, 2, 5]);
        assert_eq!(columns[1].size(&[3, 0]), None);
        assert_eq!(columns[2].name(), "decimal(10,3)");
    }

    #[test]
    fn the_options_before_an_image_of_a_partial_update() {
        let map = TableMapEvent {
            column_types: vec![245, 3, 245],
            field_metadata: vec![4, 4],
            ..TableMapEvent::default()
        };
        let columns = columns_of(&map).unwrap();
        assert_eq!(partial_bits(&columns, &[0, 9]), Some((&[][..], 1)));
        assert_eq!(partial_bits(&columns, &[1, 2, 9]), Some((&[2][..], 2)));
        assert_eq!(partial_bits(&columns, &[2, 2, 9]), None);
        assert_eq!(partial_bits(&columns, &[1]), None);
    }
}
