// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/manifest.h, sql/sql_component.cc (Deployed_components), sql/mysqld.cc
// (initialize_manifest_file_components, Manifest_file_option_parser_helper).

//! The components that a file beside the program names, `mysqld.my`, or one in the data directory if that file says so. They are loaded before
//! the options are read, and a server that cannot load them does not start.

use crate::Exit;
use crate::fix_paths::directories;
use crate::my_getopt::Word;
use crate::my_path::dirname_length;
use crate::options::{handle_component_options, handle_directory_options, program_name};
use components::{Component, Given};
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, Logged, WARNING_LEVEL, log_err};
use errors::*;
use json::{JsonDom, JsonObject};
use session::system_variables::variables_of;
use session::{Thd, ThdShared};
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::sync::Arc;

/// `Manifest_reader`
struct Manifest {
    file: String,
    /// `None`: it is not what a manifest has to be.
    data: Option<JsonObject>,
}

impl Manifest {
    /// `None`: there is no such file, or nothing is in it.
    fn read(dir: &str, executable: &str) -> Option<Manifest> {
        let file = format!("{dir}{executable}.my");
        let text = fs::read(&file).ok().filter(|text| !text.is_empty())?;
        if OpenOptions::new().append(true).open(&file).is_ok() {
            log_err!(WARNING_LEVEL, ER_WARN_COMPONENTS_INFRASTRUCTURE_MANIFEST_NOT_RO, &file);
        }
        let data = match json::parse(&text) {
            Ok(JsonDom::Object(data)) => Some(data).filter(is_valid),
            _ => None,
        };
        Some(Manifest { file, data })
    }

    fn read_local_manifest(&self) -> bool {
        let value = self.data.as_ref().and_then(|data| data.get(b"read_local_manifest"));
        matches!(value, Some(JsonDom::Boolean(true)))
    }

    fn components(&self) -> Option<String> {
        match self.data.as_ref()?.get(b"components")? {
            JsonDom::String(urns) => Some(String::from_utf8_lossy(urns).into_owned()),
            _ => None,
        }
    }
}

/// `manifest_version_1_0`
fn is_valid(data: &JsonObject) -> bool {
    matches!(data.get(b"read_local_manifest"), None | Some(JsonDom::Boolean(_)))
        && matches!(data.get(b"components"), None | Some(JsonDom::String(_)))
}

/// `Deployed_components::load`
pub fn load_components(words: &[Word]) -> Result<(), Exit> {
    handle_directory_options(words).map_err(|_| Exit::ABORT)?;
    let [_, data, plugins] = directories();
    let program = program_name();
    let (dir, executable) = program.split_at(dirname_length(&program));
    let Some(mut manifest) = Manifest::read(dir, executable) else {
        return Ok(());
    };
    if manifest.read_local_manifest() {
        let Some(local) = Manifest::read(&data, executable) else {
            return Ok(());
        };
        manifest = local;
    }
    let failed = |reason: &str| {
        log_err!(ERROR_LEVEL, ER_COMPONENTS_INFRASTRUCTURE_MANIFEST_INIT, reason);
        Exit::AT_ONCE
    };
    let Some(components) = manifest.components() else {
        return Err(failed("Could not parse 'components' attribute from manifest file."));
    };
    let urns = components.split(',').filter(|urn| !urn.is_empty());
    let urns = urns.filter(|urn| !is_unported(urn, &plugins)).map(Into::into).collect();
    load(words, urns).map_err(|Logged| failed("Failed to load components from manifest file"))?;
    if components.find("keyring") != components.rfind("keyring") {
        let code = ER_WARN_COMPONENTS_INFRASTRUCTURE_MANIFEST_MULTIPLE_KEYRING;
        log_err!(WARNING_LEVEL, code, &components, &manifest.file);
    }
    Ok(())
}

/// A component that MySQL has as a library and this server does not have yet: what needs it tells its error later.
fn is_unported(urn: &str, plugins: &str) -> bool {
    let is_unported = urn.strip_prefix("file://").is_some_and(|file| {
        let library = format!("{plugins}{file}.so");
        !file.contains('/') && components::find(file).is_none() && Path::new(&library).is_file()
    });
    if is_unported {
        log_err!(INFORMATION_LEVEL, ER_NOT_SUPPORTED_YET, urn);
    }
    is_unported
}

fn load(words: &[Word], urns: Vec<String>) -> Result<(), Logged> {
    let mut thd = Thd::from_shared(Arc::new(ThdShared::new_system(0)));
    let loaded = components::group_of(&mut thd, &urns)
        .map_err(|_| Logged)
        .and_then(|group| {
            group.iter().try_for_each(|component| read_options(words, component))?;
            components::load(&mut thd, &urns, &mut Given::new()).map_err(|_| Logged)
        });
    thd.da().conditions.iter().for_each(|c| tell(c.mysql_errno));
    loaded
}

fn read_options(words: &[Word], component: &Component) -> Result<(), Logged> {
    let owner = component.parts.owner;
    if let Some(first) = variables_of(owner).next()
        && handle_component_options(words, owner).is_err()
    {
        let name = first.name.rsplit('.').next().unwrap_or(first.name);
        log_err!(ERROR_LEVEL, ER_SYS_VAR_COMPONENT_FAILED_TO_PARSE_VARIABLE_OPTIONS, name);
        log_err!(ERROR_LEVEL, component.registration_failed, first.name);
        tell(ER_COMPONENTS_LOAD_CANT_INITIALIZE);
        return Err(Logged);
    }
    Ok(())
}

/// `my_message_stderr`: the messages themselves are not read yet.
fn tell(error: u32) {
    let program = program_name();
    eprintln!("{}: Unknown error {error}", &program[dirname_length(&program)..]);
}
