// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/ssl_init_callback.cc, sql/ssl_acceptor_context_operator.cc, sql/mysqld.cc (init_ssl_communication, the status
// variables), sql/auth/sql_authentication.cc (do_auto_cert_generation, init_rsa_keys).

//! The channels of the server itself, and the keys for passwords without TLS.

use crate::certificates::{self, CA_CERT, PRIVATE_KEY, PUBLIC_KEY, RsaKeys, SERVER_CERT, SERVER_KEY};
use crate::channel::{Channel, Parameters};
use crate::x509;
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, Logged, SYSTEM_LEVEL, WARNING_LEVEL, log_err};
use errors::*;
use session::status_vars::register_status;
use session::sys_vars::CellStr;
use session::sys_vars_hooks::ADMIN_TLS_CONFIGURED;
use session::{GLOBAL, Severity, SysStr, Thd, Value};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, OnceLock, RwLock};

/// `SSL_INITERR_INVALID_CERTIFICATES`
const INVALID_CERTIFICATES: &str = "Invalid certificates";

pub const MAIN_CHANNEL: &str = "mysql_main";
pub const ADMIN_CHANNEL: &str = "mysql_admin";

/// `mysql_main`, `mysql_admin`: that of administrators is there only if they have an address of their own.
static MAIN: RwLock<Option<Arc<Channel>>> = RwLock::new(None);
static ADMIN: RwLock<Option<Arc<Channel>>> = RwLock::new(None);

/// `g_admin_ssl_configured`: the options of administrators, as they were when the channel was made, are more than none.
static ADMIN_IS_CONFIGURED: AtomicBool = AtomicBool::new(false);

static SHA256_RSA_KEYS: OnceLock<Option<Arc<RsaKeys>>> = OnceLock::new();
static CACHING_SHA2_RSA_KEYS: OnceLock<Option<Arc<RsaKeys>>> = OnceLock::new();

fn read(channel: &RwLock<Option<Arc<Channel>>>) -> Option<Arc<Channel>> {
    channel.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The channel of the main port, if it has TLS
pub fn main_channel() -> Option<Arc<Channel>> {
    read(&MAIN).filter(|channel| channel.have_ssl())
}

/// The channel of a session, if it has TLS
pub fn channel_of(is_admin_connection: bool) -> Option<Arc<Channel>> {
    match is_admin_connection && ADMIN_IS_CONFIGURED.load(Relaxed) {
        true => read(&ADMIN).filter(|channel| channel.have_ssl()),
        false => main_channel(),
    }
}

pub fn sha256_rsa_keys() -> Option<&'static RsaKeys> {
    SHA256_RSA_KEYS.get()?.as_deref()
}

pub fn caching_sha2_rsa_keys() -> Option<&'static RsaKeys> {
    CACHING_SHA2_RSA_KEYS.get()?.as_deref()
}

fn text(option: &CellStr) -> Option<String> {
    Some(String::from_utf8_lossy(&option.get()?).into_owned())
}

/// `Ssl_init_callback_server_main::read_parameters`
fn main_parameters() -> Parameters {
    Parameters {
        ca: text(&GLOBAL.ssl_ca),
        capath: text(&GLOBAL.ssl_capath),
        cert: text(&GLOBAL.ssl_cert),
        key: text(&GLOBAL.ssl_key),
        crl: text(&GLOBAL.ssl_crl),
        crlpath: text(&GLOBAL.ssl_crlpath),
        version: text(&GLOBAL.tls_version),
        cipher: text(&GLOBAL.ssl_cipher),
        ciphersuites: text(&GLOBAL.tls_ciphersuites),
        session_cache_mode: GLOBAL.ssl_session_cache_mode.get(),
        session_cache_timeout: GLOBAL.ssl_session_cache_timeout.get() as u32,
    }
}

/// `Ssl_init_callback_server_admin::read_parameters`
fn admin_parameters() -> Parameters {
    ADMIN_IS_CONFIGURED.store(ADMIN_TLS_CONFIGURED.load(Relaxed), Relaxed);
    Parameters {
        ca: text(&GLOBAL.admin_ssl_ca),
        capath: text(&GLOBAL.admin_ssl_capath),
        cert: text(&GLOBAL.admin_ssl_cert),
        key: text(&GLOBAL.admin_ssl_key),
        crl: text(&GLOBAL.admin_ssl_crl),
        crlpath: text(&GLOBAL.admin_ssl_crlpath),
        version: text(&GLOBAL.admin_tls_version),
        cipher: text(&GLOBAL.admin_ssl_cipher),
        ciphersuites: text(&GLOBAL.admin_tls_ciphersuites),
        session_cache_mode: GLOBAL.ssl_session_cache_mode.get(),
        session_cache_timeout: GLOBAL.ssl_session_cache_timeout.get() as u32,
    }
}

fn exists(file: &str) -> bool {
    Path::new(file).exists()
}

/// `Ssl_init_callback_server_main::provision_certs`: in the data directory, which is the current one
fn provision_certs() -> Result<(), Logged> {
    let no_option = main_parameters().is_empty();
    let found = [SERVER_CERT, SERVER_KEY, CA_CERT].map(exists);
    let all = no_option && found == [true; 3];
    let use_them = || {
        for (option, file) in [
            (&GLOBAL.ssl_ca, CA_CERT),
            (&GLOBAL.ssl_cert, SERVER_CERT),
            (&GLOBAL.ssl_key, SERVER_KEY),
        ] {
            option.set(Some(file.as_bytes().into()));
        }
    };
    if all {
        use_them();
        log_err!(
            INFORMATION_LEVEL,
            ER_SSL_TRYING_DATADIR_DEFAULTS,
            CA_CERT,
            SERVER_CERT,
            SERVER_KEY
        );
    }
    if !GLOBAL.auto_generate_certs.get() {
        log_err!(INFORMATION_LEVEL, ER_AUTH_CERT_GENERATION_DISABLED);
    } else if !no_option {
        log_err!(INFORMATION_LEVEL, ER_AUTH_SSL_CONF_PREVENTS_CERT_GENERATION);
    } else if found != [false; 3] {
        log_err!(INFORMATION_LEVEL, ER_AUTH_USING_EXISTING_CERTS);
    } else {
        certificates::generate_certificates(Path::new(""))?;
        use_them();
    }
    Ok(())
}

/// `TLS_channel::singleton_init`
fn singleton_init(parameters: Parameters, name: &'static str, initialize: bool) -> Result<Channel, Logged> {
    if !parameters.verify() && GLOBAL.tls_certificates_enforced_validation.get() {
        log_err!(ERROR_LEVEL, ER_FAILED_TO_VALIDATE_CERTIFICATES_SERVER_EXIT);
        return Err(Logged);
    }
    let authorities = parameters.authorities();
    let (channel, error) = parameters.build(name);
    if let Some(error) = error {
        log_err!(WARNING_LEVEL, ER_WARN_TLS_CHANNEL_INITIALIZATION_ERROR, name);
        log_err!(WARNING_LEVEL, ER_SSL_LIBRARY_ERROR, error);
    } else if !initialize {
        // `warn_self_signed_ca_certs`
        for file in authorities {
            if x509::about_file(&file).is_some_and(|about| about.issuer == about.subject) {
                log_err!(WARNING_LEVEL, ER_CA_SELF_SIGNED, &file.to_string_lossy().into_owned());
            }
        }
        log_err!(SYSTEM_LEVEL, ER_TLS_CONFIGURED_FOR_CHANNEL, name);
    }
    Ok(channel)
}

fn put(place: &RwLock<Option<Arc<Channel>>>, channel: Channel) {
    *place.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(channel));
}

/// `init_ssl_communication`
pub fn init(initialize: bool) -> Result<(), Logged> {
    register();
    provision_certs()?;
    let main = singleton_init(main_parameters(), MAIN_CHANNEL, initialize)?;
    let have_ssl = main.have_ssl();
    put(&MAIN, main);
    if !initialize && GLOBAL.admin_address.get().is_some() {
        put(&ADMIN, singleton_init(admin_parameters(), ADMIN_CHANNEL, initialize)?);
        if !ADMIN_IS_CONFIGURED.load(Relaxed) && have_ssl {
            log_err!(SYSTEM_LEVEL, ER_TLS_CONFIGURATION_REUSED, ADMIN_CHANNEL, MAIN_CHANNEL);
        }
    }
    init_rsa_keys()
}

/// `generate_rsa_keys`
fn generate_rsa_keys(auto: bool, paths: &(SysStr, SysStr), option: &str) -> Result<(), Logged> {
    if !auto {
        log_err!(INFORMATION_LEVEL, ER_AUTH_KEY_GENERATION_DISABLED, option);
    } else if !are_default(paths) {
        log_err!(INFORMATION_LEVEL, ER_AUTH_RSA_CONF_PREVENTS_KEY_GENERATION, option);
    } else if exists(PRIVATE_KEY) || exists(PUBLIC_KEY) {
        log_err!(INFORMATION_LEVEL, ER_AUTH_KEY_GENERATION_SKIPPED_PAIR_PRESENT, option);
    } else {
        certificates::generate_rsa_keys(Path::new(""))?;
        log_err!(INFORMATION_LEVEL, ER_AUTH_KEYS_SAVED_TO_DATADIR, option);
    }
    Ok(())
}

/// What a server left that ended while it made the keys: a private key whose public one has still its first name is half a pair.
fn remove_half_made_keys() {
    let temp = |name: &str| format!("{name}.temp");
    if exists(PRIVATE_KEY) && !exists(PUBLIC_KEY) && exists(&temp(PUBLIC_KEY)) && !exists(&temp(PRIVATE_KEY)) {
        let _ = std::fs::remove_file(PRIVATE_KEY);
    }
    let _ = std::fs::remove_file(temp(PRIVATE_KEY));
    let _ = std::fs::remove_file(temp(PUBLIC_KEY));
}

fn are_default(paths: &(SysStr, SysStr)) -> bool {
    let is = |path: &SysStr, name: &str| path.as_deref() == Some(name.as_bytes());
    is(&paths.0, PRIVATE_KEY) && is(&paths.1, PUBLIC_KEY)
}

/// `init_rsa_keys`
fn init_rsa_keys() -> Result<(), Logged> {
    let sha256 = (
        GLOBAL.sha256_password_private_key_path.get(),
        GLOBAL.sha256_password_public_key_path.get(),
    );
    let caching_sha2 = (
        GLOBAL.caching_sha2_password_private_key_path.get(),
        GLOBAL.caching_sha2_password_public_key_path.get(),
    );
    if are_default(&sha256) || are_default(&caching_sha2) {
        remove_half_made_keys();
    }
    let auto = GLOBAL.sha256_password_auto_generate_rsa_keys.get();
    generate_rsa_keys(auto, &sha256, "--sha256_password_auto_generate_rsa_keys")?;
    let auto = GLOBAL.caching_sha2_password_auto_generate_rsa_keys.get();
    let option = "--caching_sha2_password_auto_generate_rsa_keys";
    generate_rsa_keys(auto, &caching_sha2, option)?;
    let keys = RsaKeys::read(&sha256.0, &sha256.1)?.map(Arc::new);
    // Both have the same files unless an option says otherwise. What is not there is told for each.
    let same = keys.clone().filter(|_| sha256 == caching_sha2);
    let _ = SHA256_RSA_KEYS.set(keys);
    let _ = CACHING_SHA2_RSA_KEYS.set(match same {
        Some(keys) => Some(keys),
        None => RsaKeys::read(&caching_sha2.0, &caching_sha2.1)?.map(Arc::new),
    });
    Ok(())
}

/// `Alter_instance_reload_tls`: new connections get what the options say now.
pub fn reload(thd: &mut Thd, channel: &[u8], rollback_on_error: bool) -> Result<(), session::Reported> {
    let is_admin = channel.eq_ignore_ascii_case(ADMIN_CHANNEL.as_bytes());
    let (place, parameters, name) = match is_admin {
        true => (&ADMIN, admin_parameters as fn() -> Parameters, ADMIN_CHANNEL),
        false => (&MAIN, main_parameters as fn() -> Parameters, MAIN_CHANNEL),
    };
    if read(place).is_none() {
        return Ok(());
    }
    let parameters = parameters();
    let is_valid = parameters.verify();
    let (channel, error) = parameters.build(name);
    if let Some(error) = error.or((!is_valid).then_some(INVALID_CERTIFICATES)) {
        if rollback_on_error {
            return Err(thd.my_error(ER_DA_SSL_LIBRARY_ERROR, &[error.into()]));
        }
        thd.push_warning(Severity::Warning, ER_DA_SSL_LIBRARY_ERROR, &[error.into()]);
        log_err!(WARNING_LEVEL, ER_SSL_LIBRARY_ERROR, error);
    }
    put(place, channel);
    Ok(())
}

/// The rows of `performance_schema.tls_channel_status`: channel, property, value
pub fn channel_status() -> Vec<[String; 3]> {
    let channels = [read(&MAIN), read(&ADMIN)];
    let rows = channels.iter().flatten().flat_map(|channel| {
        let enabled = if channel.have_ssl() { "Yes" } else { "No" };
        let enabled = std::iter::once(("Enabled", enabled.to_string()));
        enabled
            .chain(channel.properties())
            .map(|(name, value)| [channel.name.into(), name.into(), value])
    });
    rows.collect()
}

/// What the main channel has of this name
fn property(name: &str) -> String {
    let found = read(&MAIN).and_then(|channel| channel.properties().into_iter().find(|(known, _)| *known == name));
    found.map_or(String::new(), |(_, value)| value)
}

/// The status variables `Ssl_…`; those of a session are in its shared part.
fn register() {
    fn text(text: String) -> Value {
        Value::Str(text.as_bytes().into())
    }
    macro_rules! of_channel {
        ($($name:literal)*) => {
            $(register_status($name, |_| Value::Uint(property($name).parse::<i64>().unwrap_or(0) as u64));)*
        };
    }
    of_channel! {
        "Ssl_accepts" "Ssl_finished_accepts" "Ssl_ctx_verify_mode" "Ssl_ctx_verify_depth" "Ssl_session_cache_hits"
        "Ssl_session_cache_size" "Ssl_session_cache_timeout"
    }
    register_status("Ssl_server_not_before", |_| text(property("Ssl_server_not_before")));
    register_status("Ssl_server_not_after", |_| text(property("Ssl_server_not_after")));
    register_status("Ssl_session_cache_mode", |_| text(property("Ssl_session_cache_mode")));
    register_status("Ssl_cipher", |thd| {
        text(thd.shared.ssl().map_or(String::new(), |ssl| ssl.cipher))
    });
    register_status("Ssl_version", |thd| {
        text(thd.shared.ssl().map_or(String::new(), |ssl| ssl.version))
    });
    register_status("Ssl_cipher_list", |thd| {
        let channel = thd.shared.ssl().and_then(|_| channel_of(thd.is_admin_connection));
        text(channel.map_or(String::new(), |channel| channel.ciphers()))
    });
    macro_rules! of_session {
        ($($name:literal: $value:expr;)*) => {
            $(register_status($name, |thd| Value::Uint(thd.shared.ssl().map_or(0, $value)));)*
        };
    }
    of_session! {
        "Ssl_sessions_reused": |ssl| ssl.is_reused.into();
        "Ssl_verify_mode": |_| 5;
        "Ssl_verify_depth": |_| u64::MAX;
        "Ssl_default_timeout": |_| 7200;
    }
    register_status("Rsa_public_key", |_| {
        text(sha256_rsa_keys().map_or(String::new(), RsaKeys::public_text))
    });
    register_status("Caching_sha2_password_rsa_public_key", |_| {
        text(caching_sha2_rsa_keys().map_or(String::new(), RsaKeys::public_text))
    });
}
