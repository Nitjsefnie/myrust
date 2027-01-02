// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/capabilities/*.cc, and the handlers that are in headers there.

//! What the two sides agree on before the client logs in.

use crate::auth::mechanisms_for;
use crate::client::Client;
use crate::compression::{CompressionAlgorithm, CompressionOptions, adjusted_level};
use crate::getter_any::*;
use crate::messages::*;
use crate::xpl_error::*;
use protocol::mysql_com::net_store_length;
use session::GLOBAL;
use std::sync::atomic::Ordering::Relaxed;

const MAX_KEY_SIZE: usize = 32;
const MAX_VALUE_SIZE: usize = 1024;
const MAX_BUFFER_SIZE: usize = 64 * 1024;

const COMPRESSION_ALGORITHMS: [(&str, CompressionAlgorithm); 3] = [
    ("deflate_stream", CompressionAlgorithm::Deflate),
    ("lz4_message", CompressionAlgorithm::Lz4),
    ("zstd_stream", CompressionAlgorithm::Zstd),
];

/// A capability that was taken, and does its work once all of them were
pub enum Prepared {
    Tls,
    Interactive(bool),
    /// Names and values, each with its length before it
    ConnectionAttributes(Vec<u8>),
    ExpiredPasswords(bool),
    Compression(CompressionOptions),
}

impl Prepared {
    pub fn commit(self, client: &mut Client) {
        match self {
            Prepared::Tls => client.activate_tls(),
            Prepared::Interactive(on) => client.set_is_interactive(on),
            Prepared::ConnectionAttributes(attributes) => client.set_connection_attributes(attributes),
            Prepared::ExpiredPasswords(on) => client.supports_expired_passwords = on,
            Prepared::Compression(options) => client.compression = Some(options),
        }
    }
}

/// `Set_variable_adaptor`
fn allowed_algorithms() -> impl Iterator<Item = (&'static str, CompressionAlgorithm)> {
    let allowed = GLOBAL.mysqlx_compression_algorithms.get();
    let numbered = COMPRESSION_ALGORITHMS.into_iter().enumerate();
    numbered.filter(move |(i, _)| allowed & 1 << i != 0).map(|(_, a)| a)
}

/// `Capabilities_configurator::get`. `tls` is not among them without a certificate.
pub fn get(client: &Client) -> Capabilities {
    let algorithms = any_array(allowed_algorithms().map(|(name, _)| name));
    let has_tls = client.server.ssl().channel.have_ssl();
    let tls = has_tls.then(|| ("tls", any_bool(client.shared.ssl().is_some())));
    let values = [
        (
            "authentication.mechanisms",
            any_array(mechanisms_for(client.shared.is_secure())),
        ),
        ("doc.formats", any_scalar(string_scalar(b"text"))),
        (
            "client.interactive",
            any_bool(client.shared.is_interactive.load(Relaxed)),
        ),
        ("compression", any_object(vec![("algorithm", algorithms)])),
        ("node_type", any_scalar(string_scalar(b"mysql"))),
        ("client.pwd_expire_ok", any_bool(client.supports_expired_passwords)),
    ];
    let capability = |(name, value): (&str, Any)| Capability {
        name: name.as_bytes().to_vec(),
        value,
        ..Default::default()
    };
    Capabilities {
        capabilities: tls.into_iter().chain(values).map(capability).collect(),
        ..Default::default()
    }
}

fn prepare_failed(name: &str) -> ErrorCode {
    let text = format!("Capability prepare failed for '{name}'");
    ErrorCode::new(ER_X_CAPABILITIES_PREPARE_FAILED, text)
}

/// `Capabilities_configurator::prepare_set`: all of them, or none.
pub fn prepare_set(client: &Client, capabilities: &Capabilities) -> Result<Vec<Prepared>> {
    let mut prepared = Vec::new();
    for (i, capability) in capabilities.capabilities.iter().enumerate() {
        let name = lossy(&capability.name);
        let before = &capabilities.capabilities[..i];
        if before.iter().any(|c| c.name == capability.name) {
            let text = format!("Duplicated capability: '{name}'");
            return Err(ErrorCode::new(ER_X_DUPLICATED_CAPABILITIES, text));
        }
        let flag = || get_numeric_value(&capability.value).map(Number::as_bool);
        prepared.push(match name.as_str() {
            "client.interactive" => Prepared::Interactive(flag().map_err(|_| prepare_failed(&name))?),
            "client.pwd_expire_ok" => Prepared::ExpiredPasswords(flag().map_err(|_| prepare_failed(&name))?),
            "session_connect_attrs" => Prepared::ConnectionAttributes(connection_attributes(&capability.value)?),
            "compression" => Prepared::Compression(compression(&capability.value)?),
            "tls" => {
                let wants = get_numeric_value(&capability.value).is_ok_and(|value| value.as_i64() as i32 != 0);
                if !wants || client.shared.ssl().is_some() || !client.server.ssl().channel.have_ssl() {
                    return Err(prepare_failed(&name));
                }
                Prepared::Tls
            }
            "authentication.mechanisms" | "doc.formats" | "node_type" => {
                let text = format!("CapabilitiesSet not supported for the {name} capability");
                return Err(ErrorCode::new(ER_X_CAPABILITIES_PREPARE_FAILED, text));
            }
            _ => {
                let text = format!("Capability '{name}' doesn't exist");
                return Err(ErrorCode::new(ER_X_CAPABILITY_NOT_FOUND, text));
            }
        });
    }
    Ok(prepared)
}

/// `Capability_connection_attributes::set_impl`, `create_buffer`
fn connection_attributes(value: &Any) -> Result<Vec<u8>> {
    const NAME: &str = "session_connect_attrs";
    let fields = match &value.obj {
        Some(object) if !object.fld.is_empty() => &object.fld,
        _ => return Err(prepare_failed(NAME)),
    };
    let mut buffer = Vec::new();
    for ObjectField { key, value, .. } in fields {
        let Some(scalar) = &value.scalar else {
            return Err(prepare_failed(NAME));
        };
        let Some(value) = &scalar.v_string else {
            return Err(ErrorCode::new(
                ER_X_BAD_CONNECTION_SESSION_ATTRIBUTE_TYPE,
                "Key and values support only string values",
            ));
        };
        if key.len() > MAX_KEY_SIZE {
            let start = lossy(&key[..MAX_KEY_SIZE]);
            let text = format!("Key name beginning with '{start}'... is too long, currently limited to {MAX_KEY_SIZE}");
            return Err(ErrorCode::new(ER_X_BAD_CONNECTION_SESSION_ATTRIBUTE_KEY_LENGTH, text));
        }
        if value.value.len() > MAX_VALUE_SIZE {
            let key = lossy(key);
            let text = format!("Value is too long for '{key}' attribute, currently limited to {MAX_VALUE_SIZE}");
            return Err(ErrorCode::new(ER_X_BAD_CONNECTION_SESSION_ATTRIBUTE_VALUE_LENGTH, text));
        }
        if key.is_empty() {
            return Err(ErrorCode::new(
                ER_X_BAD_CONNECTION_SESSION_ATTRIBUTE_EMPTY_KEY,
                "Empty key name given",
            ));
        }
        for part in [key, &value.value] {
            net_store_length(&mut buffer, part.len() as u64);
            buffer.extend_from_slice(part);
        }
    }
    if buffer.len() > MAX_BUFFER_SIZE {
        let text = format!(
            "There are too many bytes in connection session attributes the capability is limited to {MAX_BUFFER_SIZE}"
        );
        return Err(ErrorCode::new(ER_X_BAD_CONNECTION_SESSION_ATTRIBUTE_LENGTH, text));
    }
    Ok(buffer)
}

/// `Capability_compression::set_impl`
fn compression(value: &Any) -> Result<CompressionOptions> {
    const NAME: &str = "compression";
    let failed = |_| prepare_failed(NAME);
    let fields = value.obj.as_ref().ok_or_else(|| prepare_failed(NAME))?;
    let (mut algorithm, mut max_messages, mut combines, mut level) = (None, -1, true, None);
    for ObjectField { key, value, .. } in &fields.fld {
        match &key.to_ascii_lowercase()[..] {
            b"algorithm" => {
                let wanted = lossy(get_string_value(value).map_err(failed)?).to_ascii_lowercase();
                algorithm = allowed_algorithms().find(|(name, _)| *name == wanted);
                if algorithm.is_none() {
                    let text = format!("Invalid or unsupported value for '{NAME}.algorithm'");
                    return Err(ErrorCode::new(ER_X_CAPABILITY_COMPRESSION_INVALID_ALGORITHM, text));
                }
            }
            b"server_max_combine_messages" => {
                max_messages = i64::from(get_numeric_value(value).map_err(failed)?.as_i64() as i32);
            }
            b"server_combine_mixed_messages" => combines = get_numeric_value(value).map_err(failed)?.as_bool(),
            b"level" => level = Some(get_numeric_value(value).map_err(failed)?.as_i64()),
            _ => {
                let text = format!("Invalid or unsupported option '{NAME}.{}'", lossy(key));
                return Err(ErrorCode::new(ER_X_CAPABILITY_COMPRESSION_INVALID_OPTION, text));
            }
        }
    }
    let Some((_, algorithm)) = algorithm else {
        let text = format!("The algorithm is required for '{NAME}'");
        return Err(ErrorCode::new(
            ER_X_CAPABILITY_COMPRESSION_MISSING_REQUIRED_FIELDS,
            text,
        ));
    };
    Ok(CompressionOptions {
        algorithm,
        max_messages,
        combines,
        level: adjusted_level(algorithm, level),
    })
}
