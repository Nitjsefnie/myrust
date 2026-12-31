// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/mysql_com.h, sql-common/pack.cc.

//! The numbers of the protocol: what the client and the server can, and lengths of variable size.

pub const CLIENT_LONG_PASSWORD: u32 = 1;
/// The affected rows of an UPDATE are the found ones, not the changed ones.
pub const CLIENT_FOUND_ROWS: u32 = 2;
pub const CLIENT_LONG_FLAG: u32 = 4;
/// The handshake names a database.
pub const CLIENT_CONNECT_WITH_DB: u32 = 8;
pub const CLIENT_NO_SCHEMA: u32 = 16;
pub const CLIENT_COMPRESS: u32 = 32;
pub const CLIENT_ODBC: u32 = 64;
pub const CLIENT_LOCAL_FILES: u32 = 128;
pub const CLIENT_IGNORE_SPACE: u32 = 256;
pub const CLIENT_PROTOCOL_41: u32 = 512;
/// The session waits `interactive_timeout`, not `wait_timeout`.
pub const CLIENT_INTERACTIVE: u32 = 1024;
pub const CLIENT_SSL: u32 = 2048;
pub const CLIENT_IGNORE_SIGPIPE: u32 = 4096;
pub const CLIENT_TRANSACTIONS: u32 = 8192;
pub const CLIENT_RESERVED: u32 = 16384;
pub const CLIENT_RESERVED2: u32 = 32768;
pub const CLIENT_MULTI_STATEMENTS: u32 = 1 << 16;
pub const CLIENT_MULTI_RESULTS: u32 = 1 << 17;
/// A CALL prepared by COM_STMT_PREPARE may give result sets and OUT parameters.
pub const CLIENT_PS_MULTI_RESULTS: u32 = 1 << 18;
pub const CLIENT_PLUGIN_AUTH: u32 = 1 << 19;
pub const CLIENT_CONNECT_ATTRS: u32 = 1 << 20;
pub const CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA: u32 = 1 << 21;
pub const CLIENT_CAN_HANDLE_EXPIRED_PASSWORDS: u32 = 1 << 22;
pub const CLIENT_SESSION_TRACK: u32 = 1 << 23;
/// A result set ends with an OK packet, and no EOF packet follows the columns.
pub const CLIENT_DEPRECATE_EOF: u32 = 1 << 24;
pub const CLIENT_OPTIONAL_RESULTSET_METADATA: u32 = 1 << 25;
pub const CLIENT_ZSTD_COMPRESSION_ALGORITHM: u32 = 1 << 26;
pub const CLIENT_QUERY_ATTRIBUTES: u32 = 1 << 27;
pub const MULTI_FACTOR_AUTHENTICATION: u32 = 1 << 28;
pub const CLIENT_CAPABILITY_EXTENSION: u32 = 1 << 29;
pub const CLIENT_SSL_VERIFY_SERVER_CERT: u32 = 1 << 30;
pub const CLIENT_REMEMBER_OPTIONS: u32 = 1 << 31;

/// All but `CLIENT_CAPABILITY_EXTENSION`.
pub const CLIENT_ALL_FLAGS: u32 = !CLIENT_CAPABILITY_EXTENSION;
pub const CLIENT_BASIC_FLAGS: u32 = CLIENT_ALL_FLAGS
    & !(CLIENT_SSL | CLIENT_COMPRESS | CLIENT_SSL_VERIFY_SERVER_CERT | CLIENT_ZSTD_COMPRESSION_ALGORITHM);

pub const PROTOCOL_VERSION: u8 = 10;
pub const MAX_PACKET_LENGTH: usize = (1 << 24) - 1;
pub const NAME_CHAR_LEN: usize = 64;
/// `NAME_CHAR_LEN * SYSTEM_CHARSET_MBMAXLEN`
pub const NAME_LEN: usize = 192;
pub const USERNAME_CHAR_LENGTH: usize = 32;
pub const USERNAME_LENGTH: usize = 96;
pub const SCRAMBLE_LENGTH: usize = 20;
pub const AUTH_PLUGIN_DATA_PART_1_LENGTH: usize = 8;

// `enum_cursor_type`, the flags of COM_STMT_EXECUTE.
pub const CURSOR_TYPE_NO_CURSOR: u8 = 0;
pub const CURSOR_TYPE_READ_ONLY: u8 = 1;
pub const CURSOR_TYPE_FOR_UPDATE: u8 = 2;
pub const CURSOR_TYPE_SCROLLABLE: u8 = 4;
/// The packet tells the number of its parameters: query attributes stand behind the ones of the statement.
pub const PARAMETER_COUNT_AVAILABLE: u8 = 8;

/// `net_store_length`: a number of one to nine bytes.
#[inline]
pub fn net_store_length(out: &mut Vec<u8>, length: u64) {
    match length {
        0..=250 => out.push(length as u8),
        251..=0xFFFF => {
            out.push(252);
            out.extend_from_slice(&(length as u16).to_le_bytes());
        }
        0x1_0000..=0xFF_FFFF => {
            out.push(253);
            out.extend_from_slice(&length.to_le_bytes()[..3]);
        }
        _ => {
            out.push(254);
            out.extend_from_slice(&length.to_le_bytes());
        }
    }
}

/// `net_store_data`: a length and that many bytes.
#[inline]
pub fn net_store_data(out: &mut Vec<u8>, data: &[u8]) {
    net_store_length(out, data.len() as u64);
    out.extend_from_slice(data);
}

/// Reads a packet from its front. Every function returns `None` when the packet is too short.
#[derive(Clone, Copy, Debug)]
pub struct PacketReader<'a> {
    pub left: &'a [u8],
}

impl<'a> PacketReader<'a> {
    pub fn new(packet: &'a [u8]) -> PacketReader<'a> {
        PacketReader { left: packet }
    }

    pub fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, left) = self.left.split_at_checked(n)?;
        self.left = left;
        Some(head)
    }

    pub fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }

    pub fn u16(&mut self) -> Option<u16> {
        self.bytes(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }

    pub fn u32(&mut self) -> Option<u32> {
        self.bytes(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// `net_field_length_ll`. 251, SQL's NULL, and 255, which is none, are not told apart from a missing number.
    pub fn length(&mut self) -> Option<u64> {
        let first = self.u8()?;
        let n = match first {
            252 => 2,
            253 => 3,
            254 => 8,
            251 | 255 => return None,
            _ => return Some(first.into()),
        };
        let mut bytes = [0; 8];
        bytes[..n].copy_from_slice(self.bytes(n)?);
        Some(u64::from_le_bytes(bytes))
    }

    /// A length and that many bytes.
    pub fn string(&mut self) -> Option<&'a [u8]> {
        let n = self.length()?;
        self.bytes(usize::try_from(n).ok()?)
    }

    /// Text up to a zero byte, which is taken too.
    pub fn c_string(&mut self) -> Option<&'a [u8]> {
        let end = self.left.iter().position(|&c| c == 0)?;
        let text = &self.left[..end];
        self.left = &self.left[end + 1..];
        Some(text)
    }
}
