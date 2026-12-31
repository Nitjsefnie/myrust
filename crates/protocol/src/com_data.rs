// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/mysql/com_data.h, sql/protocol_classic.cc (parse_packet, parse_query_bind_params).

//! What the packet of a command says.

use crate::mysql_com::*;
use handler::FieldType;
use session::EnumServerCommand;

/// `PS_PARAM`: the value of a parameter, or a query attribute, in the form of the binary protocol.
#[derive(Clone, Copy, Debug)]
pub struct PsParam<'a> {
    pub field_type: FieldType,
    pub unsigned_type: bool,
    /// `None` is SQL's NULL. For a parameter with `StmtParam::long_data` it is empty, and the value is what was sent before.
    pub value: Option<&'a [u8]>,
    /// Empty when it has none.
    pub name: &'a [u8],
}

/// What a prepared statement knows of one of its parameters.
#[derive(Clone, Copy, Debug)]
pub struct StmtParam {
    /// `data_type_source`: the type that the client gave when it last sent types.
    pub field_type: FieldType,
    /// Its value came by COM_STMT_SEND_LONG_DATA.
    pub long_data: bool,
}

/// `COM_DATA`
#[derive(Clone, Debug)]
pub enum ComData<'a> {
    InitDb(&'a [u8]),
    SetOption(u16),
    StmtExecute {
        stmt_id: u32,
        /// `CURSOR_TYPE_…`, `PARAMETER_COUNT_AVAILABLE`
        open_cursor: u8,
        /// The parameters of the statement, then the query attributes.
        parameters: Vec<PsParam<'a>>,
        has_new_types: bool,
    },
    StmtFetch {
        stmt_id: u32,
        num_rows: u32,
    },
    StmtSendLongData {
        stmt_id: u32,
        param_number: u16,
        data: &'a [u8],
    },
    StmtPrepare(&'a [u8]),
    StmtClose(u32),
    StmtReset(u32),
    Query {
        query: &'a [u8],
        parameters: Vec<PsParam<'a>>,
    },
    FieldList {
        table_name: &'a [u8],
        /// The pattern of the columns.
        wild: &'a [u8],
    },
    /// The commands whose packet its own code reads, or that have none.
    Other(&'a [u8]),
}

/// The packet is not what it should be: `ER_MALFORMED_PACKET`.
#[derive(Debug, PartialEq, Eq)]
pub struct Malformed;

fn field_type(code: u8) -> Option<FieldType> {
    use FieldType::*;
    const TYPES: [FieldType; 35] = [
        Decimal, Tiny, Short, Long, Float, Double, Null, Timestamp, Longlong, Int24, Date, Time, Datetime, Year,
        Newdate, Varchar, Bit, Timestamp2, Datetime2, Time2, TypedArray, Vector, Invalid, Bool, Json, Newdecimal, Enum,
        Set, TinyBlob, MediumBlob, LongBlob, Blob, VarString, String, Geometry,
    ];
    TYPES.into_iter().find(|&t| t as u8 == code)
}

/// `get_param_length`: 0 bytes of header are an error.
fn get_param_length(packet: &[u8]) -> (usize, usize) {
    let number = |header: usize| {
        let bytes = packet.get(1..header)?;
        // Of eight bytes MySQL reads four.
        Some(bytes.iter().take(4).rev().fold(0, |n, &b| n << 8 | b as usize))
    };
    let header = match packet.first() {
        None | Some(255) => return (0, 0),
        Some(252) => 3,
        Some(253) => 4,
        Some(254) => 9,
        Some(&n) => return (n as usize, 1),
    };
    number(header).map_or((0, 0), |n| (n, header))
}

/// `get_ps_param_len`: the length of the value and of the number before it.
fn get_ps_param_len(typ: FieldType, packet: &[u8]) -> Option<(usize, usize)> {
    use FieldType::*;
    let fixed = match typ {
        Bool | Tiny => 1,
        Short => 2,
        Float | Long => 4,
        Double | Longlong => 8,
        _ => 0,
    };
    if fixed != 0 {
        return (packet.len() >= fixed).then_some((fixed, 0));
    }
    let (length, header) = get_param_length(packet);
    if header == 0 {
        return None;
    }
    let lengths: &[usize] = match typ {
        Decimal | Newdecimal => return (packet.len() >= header + length).then_some((length, header)),
        Date => &[0, 4],
        Time => &[0, 8, 12],
        Datetime | Timestamp => &[0, 4, 7, 11, 13],
        // Text that is too short is taken as it is.
        _ => return Some((length.min(packet.len() - header), header)),
    };
    (packet.len() >= header + length && lengths.contains(&length)).then_some((length, header))
}

/// `parse_query_bind_params`. `stmt` is `None` for COM_QUERY; `named` when the client sends query attributes.
fn parse_query_bind_params<'a>(
    packet: &mut PacketReader<'a>,
    stmt: Option<&[StmtParam]>,
    named: bool,
) -> Option<(Vec<PsParam<'a>>, bool)> {
    let mut param_count = stmt.map_or(0, <[StmtParam]>::len);
    if named {
        param_count = packet.length()? as usize;
        if stmt.is_none() && packet.length()? != 1 || param_count > 65535 {
            return None;
        }
    }
    if param_count == 0 {
        return Some((Vec::new(), false));
    }
    let null_bits = packet.bytes(param_count.div_ceil(8))?;
    let has_new_types = packet.u8()? != 0;
    if !has_new_types && stmt.is_none() {
        return None;
    }
    let known = |i: usize| stmt.and_then(|s| s.get(i));
    let mut params = Vec::with_capacity(param_count);
    for _ in 0..param_count {
        let mut param = PsParam {
            field_type: FieldType::Decimal,
            unsigned_type: false,
            value: None,
            name: b"",
        };
        if has_new_types {
            let code = packet.u16()?;
            // An unknown number is text to MySQL.
            param.field_type = field_type(code as u8).unwrap_or(FieldType::VarString);
            param.unsigned_type = code & 1 << 15 != 0;
            if named {
                param.name = packet.string()?;
            }
        }
        params.push(param);
    }
    for (i, param) in params.iter_mut().enumerate() {
        if null_bits[i / 8] & 1 << (i & 7) != 0 {
            continue;
        }
        if !has_new_types {
            param.field_type = known(i)?.field_type;
        }
        let typ = param.field_type;
        if typ == FieldType::Bool {
            return None;
        }
        if known(i).is_some_and(|k| k.long_data) {
            if !(FieldType::TinyBlob as u8..=FieldType::String as u8).contains(&(typ as u8)) {
                return None;
            }
            param.value = Some(b"");
            continue;
        }
        let (length, header) = get_ps_param_len(typ, packet.left)?;
        packet.bytes(header)?;
        param.value = Some(packet.bytes(length)?);
    }
    Some((params, has_new_types))
}

/// `Protocol_classic::parse_packet`. `stmt_params` finds a prepared statement of the session; an unknown one is no error
/// here but the dispatcher's.
pub fn parse_packet(
    command: EnumServerCommand,
    packet: &[u8],
    query_attributes: bool,
    stmt_params: impl FnOnce(u32) -> Option<Vec<StmtParam>>,
) -> Result<ComData<'_>, Malformed> {
    parse(command, packet, query_attributes, stmt_params).ok_or(Malformed)
}

fn parse(
    command: EnumServerCommand,
    packet: &[u8],
    query_attributes: bool,
    stmt_params: impl FnOnce(u32) -> Option<Vec<StmtParam>>,
) -> Option<ComData<'_>> {
    use EnumServerCommand as Com;
    let mut p = PacketReader::new(packet);
    Some(match command {
        Com::InitDb => ComData::InitDb(packet),
        Com::SetOption => ComData::SetOption(p.u16()?),
        Com::StmtExecute => {
            let stmt_id = p.u32()?;
            let open_cursor = p.u8()?;
            // The number of executions, which is always 1.
            p.u32()?;
            let known = stmt_params(stmt_id);
            let attributes = query_attributes && open_cursor & PARAMETER_COUNT_AVAILABLE != 0;
            let (parameters, has_new_types) = match known {
                Some(known) if !known.is_empty() || attributes => {
                    parse_query_bind_params(&mut p, Some(&known), query_attributes)?
                }
                _ => (Vec::new(), false),
            };
            ComData::StmtExecute {
                stmt_id,
                open_cursor,
                parameters,
                has_new_types,
            }
        }
        Com::StmtFetch => ComData::StmtFetch {
            stmt_id: p.u32()?,
            num_rows: p.u32()?,
        },
        Com::StmtSendLongData => ComData::StmtSendLongData {
            stmt_id: p.u32()?,
            param_number: p.u16()?,
            data: p.left,
        },
        Com::StmtPrepare => ComData::StmtPrepare(packet),
        Com::StmtClose => ComData::StmtClose(p.u32()?),
        Com::StmtReset => ComData::StmtReset(p.u32()?),
        Com::Query => {
            let mut parameters = Vec::new();
            if query_attributes {
                parameters = parse_query_bind_params(&mut p, None, true)?.0;
            }
            ComData::Query {
                query: p.left,
                parameters,
            }
        }
        Com::FieldList => {
            let table_name = p.c_string().filter(|n| n.len() <= NAME_LEN)?;
            ComData::FieldList {
                table_name,
                wild: p.left,
            }
        }
        _ => ComData::Other(packet),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_are_taken_apart() {
        let none = |_| None;
        // As the mysql client sends "select 1": no attributes in one set.
        match parse_packet(EnumServerCommand::Query, b"\0\x01select 1", true, none) {
            Ok(ComData::Query { query, parameters }) => assert_eq!((query, parameters.len()), (&b"select 1"[..], 0)),
            other => panic!("{other:?}"),
        }
        // One attribute: null bits, new types, type VAR_STRING, name, value.
        let packet = b"\x01\x01\x00\x01\xfd\x00\x02n1\x03abcselect 2";
        match parse_packet(EnumServerCommand::Query, packet, true, none) {
            Ok(ComData::Query { query, parameters }) => {
                assert_eq!((query, parameters[0].name), (&b"select 2"[..], &b"n1"[..]));
                assert_eq!(parameters[0].value, Some(&b"abc"[..]));
            }
            other => panic!("{other:?}"),
        }
        assert!(parse_packet(EnumServerCommand::Query, b"\x01\x02\x00\x01", true, none).is_err());
        assert!(parse_packet(EnumServerCommand::StmtFetch, b"\x01\x02\x00\x01", true, none).is_err());
        // Two parameters, the first NULL, the types from before.
        let known = |_| {
            let long = StmtParam {
                field_type: FieldType::Long,
                long_data: false,
            };
            Some(vec![long, long])
        };
        let packet = b"\x01\0\0\0\0\x01\0\0\0\x01\0\x07\0\0\0";
        match parse_packet(EnumServerCommand::StmtExecute, packet, false, known) {
            Ok(ComData::StmtExecute { parameters, .. }) => {
                let values: Vec<_> = parameters.iter().map(|p| p.value).collect();
                assert_eq!(values, [None, Some(&b"\x07\0\0\0"[..])]);
            }
            other => panic!("{other:?}"),
        }
    }
}
