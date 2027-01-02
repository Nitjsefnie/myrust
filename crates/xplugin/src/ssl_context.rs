// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/ssl_context.cc, plugin/x/src/server/builder/ssl_context_builder.cc,
// plugin/x/src/ssl_context_options.cc.

//! TLS on the port of the X protocol: with the options `mysqlx_ssl_…`, or with those of the server if none of them is given.

use crate::log_plugin;
use error_log::{INFORMATION_LEVEL, WARNING_LEVEL};
use errors::*;
use session::GLOBAL;
use session::sys_vars::CellStr;
use std::sync::Arc;
use tls::{Channel, Parameters};

pub struct SslContext {
    parameters: Parameters,
    pub channel: Arc<Channel>,
}

fn given(option: &CellStr) -> Option<String> {
    let text = String::from_utf8_lossy(&option.get()?).into_owned();
    Some(text).filter(|text| !text.is_empty())
}

/// `choose_ssl_config`
fn choose_parameters() -> Parameters {
    let mut of_server = tls::main_parameters();
    // `Config::Value`: an empty one is none, which allows all versions.
    of_server.version = of_server.version.filter(|version| !version.is_empty());
    let own = Parameters {
        ca: given(&GLOBAL.mysqlx_ssl_ca),
        capath: given(&GLOBAL.mysqlx_ssl_capath),
        cert: given(&GLOBAL.mysqlx_ssl_cert),
        key: given(&GLOBAL.mysqlx_ssl_key),
        crl: given(&GLOBAL.mysqlx_ssl_crl),
        crlpath: given(&GLOBAL.mysqlx_ssl_crlpath),
        cipher: given(&GLOBAL.mysqlx_ssl_cipher),
        version: of_server.version.clone(),
        ..Default::default()
    };
    let options = [
        &own.ca,
        &own.capath,
        &own.cert,
        &own.key,
        &own.crl,
        &own.crlpath,
        &own.cipher,
    ];
    if options.iter().any(|option| option.is_some()) {
        log_plugin!(INFORMATION_LEVEL, ER_XPLUGIN_USING_SSL_CONF_FROM_MYSQLX);
        return own;
    }
    if tls::main_channel().is_some() {
        log_plugin!(INFORMATION_LEVEL, ER_XPLUGIN_USING_SSL_CONF_FROM_SERVER);
        return Parameters {
            ciphersuites: None,
            session_cache_mode: false,
            session_cache_timeout: 0,
            ..of_server
        };
    }
    log_plugin!(INFORMATION_LEVEL, ER_XPLUGIN_FAILED_TO_USE_SSL_CONF);
    own
}

fn build(parameters: Parameters) -> Arc<Channel> {
    let (channel, error) = parameters.build_unverified("mysqlx");
    if let Some(error) = error {
        log_plugin!(WARNING_LEVEL, ER_XPLUGIN_FAILED_AT_SSL_CONF, error);
    }
    Arc::new(channel)
}

impl SslContext {
    /// Until the server has its certificates
    pub fn without_tls() -> SslContext {
        let parameters = Parameters::default();
        let channel = Arc::new(parameters.clone().build_unverified("mysqlx").0);
        SslContext { parameters, channel }
    }

    /// `setup_ssl_context`
    pub fn setup() -> SslContext {
        let parameters = choose_parameters();
        let channel = build(parameters.clone());
        match channel.have_ssl() {
            true => log_plugin!(INFORMATION_LEVEL, ER_XPLUGIN_USING_SSL_FOR_TLS_CONNECTION, "OpenSSL"),
            false => log_plugin!(INFORMATION_LEVEL, ER_XPLUGIN_REFERENCE_TO_SECURE_CONN_WITH_XPLUGIN),
        };
        SslContext { parameters, channel }
    }

    /// `reset`: its counts begin anew.
    pub fn reset(&mut self) {
        if self.channel.have_ssl() {
            self.channel = build(self.parameters.clone());
        }
    }

    /// What one of the status variables `Ssl_…` shows
    pub fn property(&self, name: &str) -> String {
        let properties = self.channel.properties();
        let found = properties.into_iter().find(|(known, _)| *known == name);
        found.map_or(String::new(), |(_, value)| value)
    }
}
