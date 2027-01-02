// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, libmysql/errmsg.cc, include/errmsg.h.

//! The errors that the client side of a connection finds itself.

use errors::{Arg, format};

pub const CR_UNKNOWN_ERROR: u32 = 2000;
pub const CR_CONNECTION_ERROR: u32 = 2002;
pub const CR_CONN_HOST_ERROR: u32 = 2003;
pub const CR_UNKNOWN_HOST: u32 = 2005;
pub const CR_SERVER_GONE_ERROR: u32 = 2006;
pub const CR_VERSION_ERROR: u32 = 2007;
pub const CR_SERVER_HANDSHAKE_ERR: u32 = 2012;
pub const CR_SERVER_LOST: u32 = 2013;
pub const CR_NET_PACKET_TOO_LARGE: u32 = 2020;
pub const CR_SSL_CONNECTION_ERROR: u32 = 2026;
pub const CR_MALFORMED_PACKET: u32 = 2027;
pub const CR_SERVER_LOST_EXTENDED: u32 = 2055;
pub const CR_AUTH_PLUGIN_CANNOT_LOAD: u32 = 2059;
pub const CR_AUTH_PLUGIN_ERR: u32 = 2061;
pub const CR_COMPRESSION_WRONGLY_CONFIGURED: u32 = 2066;

/// `mysql_errno`, `mysql_error`: what the server said, or one of the numbers above
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientError {
    pub errno: u32,
    pub text: Vec<u8>,
}

/// `ER_CLIENT`
fn text(errno: u32) -> &'static str {
    match errno {
        CR_CONNECTION_ERROR => "Can't connect to local MySQL server through socket '%-.100s' (%d)",
        CR_CONN_HOST_ERROR => "Can't connect to MySQL server on '%-.100s:%u' (%d)",
        CR_UNKNOWN_HOST => "Unknown MySQL server host '%-.100s' (%d)",
        CR_SERVER_GONE_ERROR => "MySQL server has gone away",
        CR_VERSION_ERROR => "Protocol mismatch; server version = %d, client version = %d",
        CR_SERVER_HANDSHAKE_ERR => "Error in server handshake",
        CR_SERVER_LOST => "Lost connection to MySQL server during query",
        CR_NET_PACKET_TOO_LARGE => "Got packet bigger than 'max_allowed_packet' bytes",
        CR_SSL_CONNECTION_ERROR => "SSL connection error: %-.100s",
        CR_MALFORMED_PACKET => "Malformed packet",
        CR_SERVER_LOST_EXTENDED => "Lost connection to MySQL server at '%s', system error: %d",
        CR_AUTH_PLUGIN_CANNOT_LOAD => "Authentication plugin '%s' cannot be loaded: %s",
        CR_AUTH_PLUGIN_ERR => "Authentication plugin '%s' reported error: %s",
        CR_COMPRESSION_WRONGLY_CONFIGURED => "Connection failed due to wrongly configured compression algorithm",
        _ => "Unknown MySQL error",
    }
}

impl ClientError {
    pub fn new(errno: u32, args: &[Arg]) -> ClientError {
        ClientError {
            errno,
            text: format(text(errno), args),
        }
    }
}
