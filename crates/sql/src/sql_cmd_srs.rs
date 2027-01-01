// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_cmd_srs.cc, sql/parse_tree_nodes.cc (PT_create_srs, PT_drop_srs), sql/srs_fetcher.cc.

//! CREATE and DROP SPATIAL REFERENCE SYSTEM, and the systems that geometries are in.

use dd::SpatialReferenceSystem as Row;
use dd::utils::my_time_t_to_ull_datetime;
use errors::*;
use gis::SpatialReferenceSystem;
use gis::srs::SrsError;
use parking_lot::RwLock;
use parser::{CreateSrs, LexString};
use session::security_ctx::SUPER_ACL;
use session::{Reported, Severity, Thd};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

/// The systems that were asked for, as their definitions say.
static KNOWN: LazyLock<RwLock<HashMap<u32, Arc<SpatialReferenceSystem>>>> = LazyLock::new(RwLock::default);

fn parse(thd: &mut Thd, id: u32, definition: &str) -> Result<SpatialReferenceSystem, Reported> {
    SpatialReferenceSystem::parse(id, definition.as_bytes()).map_err(|error| match error {
        SrsError::Parse => thd.my_error(ER_SRS_PARSE_ERROR, &[id.into()]),
        SrsError::SemiMajorAxis => thd.my_error(ER_SRS_INVALID_SEMI_MAJOR_AXIS, &[]),
        SrsError::InverseFlattening => thd.my_error(ER_SRS_INVALID_INVERSE_FLATTENING, &[]),
        SrsError::AngularUnit => thd.my_error(ER_SRS_INVALID_ANGULAR_UNIT, &[]),
        SrsError::PrimeMeridian => thd.my_error(ER_SRS_INVALID_PRIME_MERIDIAN, &[]),
        SrsError::Axes(a, b) => {
            let args = [id.into(), a.name().into(), b.name().into()];
            thd.my_error(ER_SRS_GEOGCS_INVALID_AXES, &args)
        }
    })
}

/// `Srs_fetcher::acquire`
pub fn acquire(thd: &mut Thd, id: u32) -> Result<Option<Arc<SpatialReferenceSystem>>, Reported> {
    if let Some(srs) = KNOWN.read().get(&id) {
        return Ok(Some(srs.clone()));
    }
    let Some(row) = Row::acquire(thd, id)? else {
        return Ok(None);
    };
    let srs = Arc::new(parse(thd, id, &row.definition)?);
    KNOWN.write().insert(id, srs.clone());
    Ok(Some(srs))
}

/// `warn_if_in_reserved_range`
fn warn_if_in_reserved_range(thd: &mut Thd, srid: u32) {
    let reserved = [(0, 32_767), (60_000_000, 69_999_999), (2_000_000_000, 2_147_483_647)];
    if let Some((min, max)) = reserved.into_iter().find(|(min, max)| (*min..=*max).contains(&srid)) {
        thd.push_warning(
            Severity::Warning,
            ER_WARN_RESERVED_SRID_RANGE,
            &[min.into(), max.into()],
        );
    }
}

fn check_privilege(thd: &mut Thd, command: &str) -> Result<(), Reported> {
    let ctx = &thd.security_ctx;
    if ctx.check_access(SUPER_ACL) || ctx.has_global_grant("CREATE_SPATIAL_REFERENCE_SYSTEM") {
        return Ok(());
    }
    let code = ER_CMD_NEED_SUPER_OR_CREATE_SPATIAL_REFERENCE_SYSTEM;
    Err(thd.my_error(code, &[command.into()]))
}

/// One text of the statement: `blank` is the error of one that is empty or begins or ends with space.
fn attribute(
    thd: &mut Thd,
    text: &Option<LexString>,
    name: &str,
    most: usize,
    blank: Option<u32>,
) -> Result<Option<String>, Reported> {
    let Some(text) = text else {
        return Ok(None);
    };
    let text = String::from_utf8_lossy(text.as_bytes()).into_owned();
    let is_space = |c: Option<char>| c.is_none_or(|c| c == ' ' || ('\t'..='\r').contains(&c));
    if let Some(code) = blank
        && (is_space(text.chars().next()) || is_space(text.chars().last()))
    {
        return Err(thd.my_error(code, &[]));
    }
    if text.chars().any(|c| c.is_ascii_control()) {
        return Err(thd.my_error(ER_SRS_INVALID_CHARACTER_IN_ATTRIBUTE, &[name.into()]));
    }
    if text.chars().count() > most {
        return Err(thd.my_error(ER_SRS_ATTRIBUTE_STRING_TOO_LONG, &[name.into(), most.into()]));
    }
    Ok(Some(text))
}

fn check_srid(thd: &mut Thd, srid: u64, what: &str, command: &str) -> Result<u32, Reported> {
    u32::try_from(srid).map_err(|_| thd.my_error(ER_DATA_OUT_OF_RANGE, &[what.into(), command.into()]))
}

/// `Sql_cmd_create_srs`
pub fn create(thd: &mut Thd, stmt: &CreateSrs) -> Result<(), Reported> {
    let command = match stmt.or_replace {
        true => "CREATE OR REPLACE SPATIAL REFERENCE SYSTEM",
        false => "CREATE SPATIAL REFERENCE SYSTEM",
    };
    let id = check_srid(thd, stmt.srid, "SRID", command)?;
    if id == 0 {
        return Err(thd.my_error(ER_CANT_MODIFY_SRID_0, &[]));
    }
    let a = &stmt.attributes;
    let blank = Some(ER_SRS_NAME_CANT_BE_EMPTY_OR_WHITESPACE);
    let Some(name) = attribute(thd, &a.srs_name, "NAME", 80, blank)? else {
        return Err(thd.my_error(ER_SRS_MISSING_MANDATORY_ATTRIBUTE, &["NAME".into()]));
    };
    let Some(definition) = attribute(thd, &a.definition, "DEFINITION", 4096, None)? else {
        return Err(thd.my_error(ER_SRS_MISSING_MANDATORY_ATTRIBUTE, &["DEFINITION".into()]));
    };
    let blank = Some(ER_SRS_ORGANIZATION_CANT_BE_EMPTY_OR_WHITESPACE);
    let organization = match attribute(thd, &a.organization, "ORGANIZATION", 256, blank)? {
        None => None,
        Some(name) => {
            let code = check_srid(thd, a.organization_coordsys_id, "IDENTIFIED BY", command)?;
            Some((name, code))
        }
    };
    let description = attribute(thd, &a.description, "DESCRIPTION", 2048, None)?;
    check_privilege(thd, command)?;

    let old = Row::acquire(thd, id)?;
    if old.is_some() && stmt.if_not_exists {
        thd.push_warning(Severity::Warning, ER_WARN_SRS_ID_ALREADY_EXISTS, &[id.into()]);
        thd.my_ok(0, 0, b"");
        return Ok(());
    }
    if old.is_some() && !stmt.or_replace {
        return Err(thd.my_error(ER_SRS_ID_ALREADY_EXISTS, &[id.into()]));
    }
    let new = parse(thd, id, &definition)?;
    if let Some(old) = &old {
        // `can_be_modified_to`: only what does not matter to a geometry may differ.
        let same = parse(thd, id, &old.definition)? == new;
        if !same && Row::is_used(thd, id)? {
            return Err(thd.my_error(ER_CANT_MODIFY_SRS_USED_BY_COLUMN, &[id.into()]));
        }
    }
    warn_if_in_reserved_range(thd, id);
    let now = my_time_t_to_ull_datetime(thd.start_time / 1_000_000);
    let row = Row {
        id,
        name,
        last_altered: now,
        created: old.map_or(now, |old| old.created),
        organization,
        definition,
        description,
    };
    row.store(thd)?;
    KNOWN.write().remove(&id);
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `Sql_cmd_drop_srs`
pub fn drop(thd: &mut Thd, srid: u64, if_exists: bool) -> Result<(), Reported> {
    const COMMAND: &str = "DROP SPATIAL REFERENCE SYSTEM";
    let id = check_srid(thd, srid, "SRID", COMMAND)?;
    if id == 0 {
        return Err(thd.my_error(ER_CANT_MODIFY_SRID_0, &[]));
    }
    check_privilege(thd, COMMAND)?;
    if Row::acquire(thd, id)?.is_none() {
        if !if_exists {
            return Err(thd.my_error(ER_SRS_NOT_FOUND, &[id.into()]));
        }
        let text = format_error(thd, ER_SRS_NOT_FOUND, id);
        thd.push_warning_text(Severity::Warning, ER_WARN_SRS_NOT_FOUND, text);
        thd.my_ok(0, 0, b"");
        return Ok(());
    }
    warn_if_in_reserved_range(thd, id);
    if Row::is_used(thd, id)? {
        return Err(thd.my_error(ER_CANT_MODIFY_SRS_USED_BY_COLUMN, &[id.into()]));
    }
    Row::drop(thd, id)?;
    KNOWN.write().remove(&id);
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// The text of one error under the number of another.
fn format_error(thd: &Thd, code: u32, id: u32) -> Vec<u8> {
    let text = text_in(code, thd.message_language);
    text.replace("%u", &id.to_string()).into_bytes()
}
